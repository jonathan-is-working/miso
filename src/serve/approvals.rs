//! `chat.permissions = "ask"`: what an agent wants to do is put to the user as the approval request
//! of the Codex app-server protocol (`item/*/requestApproval`), and the client's response goes back
//! to the agent.
//!
//! Each connection has its [`Client`]: the requests it has yet to answer and what was accepted
//! "for the session" (memory only, per thread). Each run of an agent has its [`Asks`]. Everything
//! ends in a refusal unless the user clearly said yes: an unknown or malformed response, a client
//! that left, an interrupt, a shutdown. Nothing is approved by a timeout.

use crate::adapters::{Answer, Approval, Asked, Event};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// What a refused agent reads (claude).
const DECLINED: &str = "The user declined this action. Continue without it.";
const NOBODY: &str = "Nobody can approve this action: it is refused.";
const NO_QUESTIONS: &str = "Miso cannot show this question to the user: ask it in your answer instead.";

/// One client connection.
#[derive(Default)]
pub struct Client {
    /// Requests sent and their answer, once there is one.
    requests: Mutex<HashMap<String, Option<Answer>>>,
    /// The connection is closed.
    gone: AtomicBool,
    /// `(thread, key)` accepted for the session.
    session: Mutex<HashSet<(String, String)>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Client>>> = const { RefCell::new(None) };
}

/// Held by the thread of a connection while it lasts.
pub struct Connection;

impl Connection {
    pub fn enter() -> Connection {
        CURRENT.with(|c| *c.borrow_mut() = Some(Default::default()));
        Connection
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(c) = CURRENT.with(|c| c.borrow_mut().take()) {
            c.gone.store(true, Ordering::SeqCst);
        }
    }
}

/// The client of the connection this thread serves.
pub fn current() -> Option<Arc<Client>> {
    CURRENT.with(|c| c.borrow().clone())
}

/// A message without a method: the response to one of the requests sent on this connection.
pub fn answer(v: &Value) {
    if let Some(c) = current() {
        c.answer(v);
    }
}

/// What a response says. Only the three known words are more than a plain refusal.
fn decision(v: &Value) -> Answer {
    if v.get("error").is_some() {
        return Answer::Decline;
    }
    match v["result"]["decision"].as_str() {
        Some("accept") => Answer::Accept,
        Some("acceptForSession") => Answer::AcceptForSession,
        Some("cancel") => Answer::Cancel,
        _ => Answer::Decline,
    }
}

impl Client {
    fn answer(&self, v: &Value) {
        let Some(id) = v["id"].as_str() else { return };
        // the first response counts
        if let Some(slot @ None) = lock(&self.requests).get_mut(id) {
            *slot = Some(decision(v));
        }
    }

    fn gone(&self) -> bool {
        self.gone.load(Ordering::SeqCst)
    }

    /// True the first time `what` is seen for `thread`.
    pub fn once(&self, thread: &str, what: &str) -> bool {
        lock(&self.session).insert((thread.to_string(), format!("\0{what}")))
    }
}

/// What "accept for this session" remembers: the same tool doing the same thing. None when it
/// cannot be told exactly, and the user is then asked again.
pub fn session_key(a: &Approval) -> Option<String> {
    match &a.ask {
        Asked::Tool { name, input, .. } => {
            let what = match name.as_str() {
                "Write" | "Edit" | "MultiEdit" => input["file_path"].as_str()?.to_string(),
                _ => {
                    // the wording of a call changes each time, what it does is the rest
                    let mut input = input.clone();
                    if let Some(o) = input.as_object_mut() {
                        o.remove("description");
                    }
                    input.to_string()
                }
            };
            Some(format!("{name}\0{what}"))
        }
        Asked::Command { params } => {
            if params["kind"].as_str().is_some_and(|k| k != "command") {
                return None;
            }
            let command = params["command"].as_str()?;
            Some(format!("command\0{}\0{command}\0{}", params["cwd"], params["networkApprovalContext"]))
        }
        Asked::Files { params, changes } => {
            if !params["grantRoot"].is_null() || changes.is_empty() {
                return None;
            }
            let mut paths: Vec<&str> = changes.iter().filter_map(|c| c["path"].as_str()).collect();
            paths.sort_unstable();
            Some(format!("files\0{}", paths.join("\0")))
        }
        Asked::Unsupported => None,
    }
}

/// Writes the answer to the agent: the request, the decision and what a refused model reads.
pub type Reply<'a> = dyn Fn(&Approval, Answer, &str) + 'a;

/// The requests of one run of an agent that wait for the user. Several may wait at once.
pub struct Asks {
    /// Whether this launch was set to ask; otherwise every request is refused.
    on: bool,
    client: Option<Arc<Client>>,
    thread: String,
    pending: Vec<Approval>,
    /// Refusals of claude tools since the last result: they are no news to the user.
    refused: usize,
}

impl Asks {
    pub fn new(on: bool, client: Option<Arc<Client>>, thread: &str) -> Asks {
        Asks { on, client, thread: thread.to_string(), pending: vec![], refused: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn take_refused(&mut self) -> usize {
        std::mem::take(&mut self.refused)
    }

    fn refuse(&mut self, a: &Approval, d: Answer, why: &str, reply: &Reply) {
        if matches!(a.ask, Asked::Tool { .. }) {
            self.refused += 1;
        }
        reply(a, d, why);
    }

    /// A new request of the agent: answered at once, or sent on to the client through `emit`.
    pub fn ask(&mut self, mut a: Approval, request: String, reply: &Reply, emit: &mut dyn FnMut(Event)) {
        if matches!(&a.ask, Asked::Tool { name, .. } if name == "AskUserQuestion") {
            return self.refuse(&a, Answer::Decline, NO_QUESTIONS, reply);
        }
        let client = self.client.clone().filter(|c| self.on && !c.gone() && a.ask != Asked::Unsupported);
        let Some(client) = client else { return self.refuse(&a, Answer::Decline, NOBODY, reply) };
        if session_key(&a).is_some_and(|k| lock(&client.session).contains(&(self.thread.clone(), k))) {
            return reply(&a, Answer::Accept, "");
        }
        lock(&client.requests).insert(request.clone(), None);
        a.request = request;
        self.pending.push(a.clone());
        emit(Event::Approval(Box::new(a)));
    }

    fn resolved(&self, a: &Approval, allowed: bool, emit: &mut dyn FnMut(Event)) {
        if let Some(c) = &self.client {
            lock(&c.requests).remove(&a.request);
        }
        emit(Event::ApprovalResolved { request: a.request.clone(), call: a.call.clone(), allowed });
    }

    /// Passes on the answers that arrived; true when the user asked for the turn to stop. A client
    /// that left refuses everything.
    pub fn poll(&mut self, reply: &Reply, emit: &mut dyn FnMut(Event)) -> bool {
        let Some(client) = self.client.clone() else { return false };
        if client.gone() {
            self.deny_all(reply, emit);
            return false;
        }
        let mut stop = false;
        let mut i = 0;
        while i < self.pending.len() {
            let Some(d) = lock(&client.requests).get(&self.pending[i].request).copied().flatten() else {
                i += 1;
                continue;
            };
            let a = self.pending.remove(i);
            if d == Answer::AcceptForSession {
                if let Some(k) = session_key(&a) {
                    lock(&client.session).insert((self.thread.clone(), k));
                }
            }
            if d.allows() {
                reply(&a, d, "");
            } else {
                self.refuse(&a, d, DECLINED, reply);
            }
            stop |= d == Answer::Cancel;
            self.resolved(&a, d.allows(), emit);
        }
        stop
    }

    /// The agent gave up on its request `id`: nothing is answered.
    pub fn cancelled(&mut self, id: &Value, emit: &mut dyn FnMut(Event)) {
        while let Some(i) = self.pending.iter().position(|a| a.id == *id) {
            let a = self.pending.remove(i);
            self.resolved(&a, false, emit);
        }
    }

    pub fn deny_all(&mut self, reply: &Reply, emit: &mut dyn FnMut(Event)) {
        for a in std::mem::take(&mut self.pending) {
            self.refuse(&a, Answer::Decline, NOBODY, reply);
            self.resolved(&a, false, emit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str, input: Value) -> Approval {
        Approval { id: json!("r"), call: "t".into(), ask: Asked::Tool { name: name.into(), input, note: None }, request: String::new() }
    }

    #[test]
    fn only_the_known_words_of_a_result_say_yes() {
        let d = |v: Value| decision(&v);
        assert_eq!(d(json!({"result": {"decision": "accept"}})), Answer::Accept);
        assert_eq!(d(json!({"result": {"decision": "acceptForSession"}})), Answer::AcceptForSession);
        assert_eq!(d(json!({"result": {"decision": "cancel"}})), Answer::Cancel);
        for v in [
            json!({}),
            json!({"result": null}),
            json!({"result": "accept"}),
            json!({"result": {"decision": "yes"}}),
            json!({"result": {"decision": {"acceptWithExecpolicyAmendment": {}}}}),
            json!({"error": {"code": 1}, "result": {"decision": "accept"}}),
        ] {
            assert_eq!(d(v.clone()), Answer::Decline, "{v}");
        }
    }

    #[test]
    fn the_session_key_is_the_same_tool_doing_the_same_thing() {
        let key = |name: &str, input: Value| session_key(&tool(name, input));
        let ls = key("Bash", json!({"command": "ls", "description": "a"}));
        assert_eq!(ls, key("Bash", json!({"command": "ls", "description": "b"})));
        assert_ne!(ls, key("Bash", json!({"command": "ls -a"})));
        assert_ne!(ls, key("Bash", json!({"command": "ls", "dangerouslyDisableSandbox": true})));
        assert_ne!(key("Write", json!({"file_path": "a"})), key("Edit", json!({"file_path": "a"})));
    }
}
