//! Codex through `codex app-server` (JSON-RPC over stdio) for the turns Miso serves: unlike `codex
//! exec`, a turn takes a message while it works (`turn/steer`). Everything else is meant to stay
//! what `codex exec --json` gives: the same events reach the translator (commands, patches as
//! `files:` tools, subagents, usage), with the same sandbox and the same login and configuration
//! of the user (read, never written).
//!
//! Protocol of codex 0.179 (schema from `codex app-server generate-json-schema`): `initialize`,
//! `initialized`, `thread/start` or `thread/resume`, `turn/start`; the server streams `item/*`
//! and `turn/completed` notifications and exits when its stdin is closed.
//!
//! A driver thread speaks the protocol and forwards what the translation needs as lines: the
//! server's notifications as they are, and lines `{"sr": …}` of its own. [`parse`] reads both.

use super::{short, Event, Launch};
use crate::registry::AgentKind;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// In the extra arguments of a launch: this turn goes through `codex app-server` (added to served
/// turns only; `codex exec` never sees it, so the fallback's argv is the usual one).
pub const APP_FLAG: &str = "--miso-app-server";

/// How long the server has to start and answer `initialize` and `thread/start`.
fn handshake() -> Duration {
    let ms = std::env::var("MISO_APP_HANDSHAKE_MS").ok().and_then(|v| v.parse().ok());
    ms.map_or(Duration::from_secs(20), Duration::from_millis)
}
/// How long a steer waits for the server's answer.
const STEER_WAIT: Duration = Duration::from_secs(5);

/// Whether the launch asks for the app-server.
pub fn wanted(l: &Launch) -> bool {
    l.profile.agent == AgentKind::Codex && l.profile.extra_args.iter().any(|a| a == APP_FLAG)
}

/// What the app-server needs to run one turn.
pub struct Params<'a> {
    pub exe: &'a str,
    pub cwd: &'a std::path::Path,
    pub prompt: &'a str,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub resume: Option<&'a str>,
    /// Arguments of the profile (`-c key=value` pairs are the ones the server takes).
    pub extra_args: &'a [String],
}

/// Sends a message to the running turn (`turn/steer`) and waits for the server to accept it.
pub type SteerFn = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// `-c key=value` pairs of the arguments.
pub fn config_pairs(extra: &[String]) -> Vec<String> {
    let mut out = vec![];
    let mut it = extra.iter();
    while let Some(a) = it.next() {
        if a == "-c" || a == "--config" {
            if let Some(v) = it.next() {
                out.push(v.clone());
            }
        } else if let Some(v) = a.strip_prefix("--config=") {
            out.push(v.to_string());
        }
    }
    out
}

/// The value of `key` in the `-c` pairs, unquoted.
fn pair<'a>(pairs: &'a [String], key: &str) -> Option<&'a str> {
    pairs.iter().find_map(|p| p.strip_prefix(key)?.strip_prefix('=')).map(|v| v.trim_matches('"'))
}

/// The server's shared state: what the steer needs, and who waits for an answer.
struct Link {
    stdin: Mutex<Option<ChildStdin>>,
    /// Thread and turn ids, known once the turn started.
    ids: Mutex<(String, String)>,
    next: AtomicU64,
    waiters: Mutex<HashMap<u64, Sender<Result<(), String>>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Link {
    fn write(&self, v: &Value) {
        if let Some(s) = lock(&self.stdin).as_mut() {
            let _ = writeln!(s, "{v}");
            let _ = s.flush();
        }
    }

    fn close(&self) {
        lock(&self.stdin).take();
    }

    fn ids(&self) -> Option<(String, String)> {
        Some(lock(&self.ids).clone()).filter(|(t, u)| !t.is_empty() && !u.is_empty())
    }

    fn steer(&self, text: &str) -> Result<(), String> {
        let (thread, turn) = self.ids().ok_or("the turn has not started")?;
        if lock(&self.stdin).is_none() {
            return Err("the turn is ending".into());
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        lock(&self.waiters).insert(id, tx);
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": "turn/steer", "params": {
            "threadId": thread, "expectedTurnId": turn, "input": [{"type": "text", "text": text, "text_elements": []}]}}));
        let r = rx.recv_timeout(STEER_WAIT).unwrap_or_else(|_| Err("no answer from codex".into()));
        lock(&self.waiters).remove(&id);
        r
    }
}

/// Starts `codex app-server`, runs the handshake and begins the turn. `out` receives the driver's
/// lines. An error (the server did not start, did not answer, refused the thread) means nothing was
/// sent to the model: the caller can run `codex exec` instead. The child's stderr is left to the caller.
pub fn start(p: Params, out: Box<dyn Fn(String) + Send>) -> Result<(Child, SteerFn), String> {
    let mut pairs = config_pairs(p.extra_args);
    if let Some(e) = p.effort {
        pairs.push(format!("model_reasoning_effort=\"{e}\""));
    }
    let mut cmd = Command::new(p.exe);
    cmd.arg("app-server");
    for c in &pairs {
        cmd.args(["-c", c]);
    }
    cmd.current_dir(p.cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let link = Arc::new(Link {
        stdin: Mutex::new(child.stdin.take()),
        ids: Mutex::new((String::new(), String::new())),
        next: AtomicU64::new(100),
        waiters: Mutex::new(HashMap::new()),
    });
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (ready_tx, ready_rx) = channel::<Result<(), String>>();
    // the sandbox and approvals of the arguments; `codex exec` never asks, so neither does this
    let setup = Setup {
        cwd: p.cwd.display().to_string(),
        sandbox: pair(&pairs, "sandbox_mode").map(String::from),
        approval: pair(&pairs, "approval_policy").unwrap_or("never").to_string(),
        prompt: p.prompt.to_string(),
        model: p.model.map(String::from),
        effort: p.effort.map(String::from),
        resume: p.resume.map(String::from),
    };
    let l = link.clone();
    std::thread::spawn(move || drive(l, stdout, out, ready_tx, setup));
    match ready_rx.recv_timeout(handshake()) {
        Ok(Ok(())) => {
            let l = link.clone();
            Ok((child, Arc::new(move |t: &str| l.steer(t))))
        }
        other => {
            let why = match other {
                Ok(Err(e)) => e,
                _ => format!("no answer from codex app-server within {} ms", handshake().as_millis()),
            };
            // SAFETY: kill(2) on the process group of the child we spawned.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.wait();
            link.close();
            Err(why)
        }
    }
}

struct Setup {
    cwd: String,
    sandbox: Option<String>,
    approval: String,
    prompt: String,
    model: Option<String>,
    effort: Option<String>,
    resume: Option<String>,
}

fn drive(link: Arc<Link>, stdout: std::process::ChildStdout, out: Box<dyn Fn(String) + Send>, ready: Sender<Result<(), String>>, s: Setup) {
    let mut ready = Some(ready);
    let mut finished = false;
    // before the handshake is over an error is the caller's to handle (it falls back); later it is the turn's
    let fail = |msg: String, ready: &mut Option<Sender<Result<(), String>>>| match ready.take() {
        Some(r) => drop(r.send(Err(msg))),
        None => out(json!({"sr": "error", "message": msg}).to_string()),
    };
    link.write(&json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"clientInfo": {"name": "miso", "version": env!("CARGO_PKG_VERSION")}}}));
    let (mut usage_base, mut usage_now) = (None::<(u64, u64)>, None::<(u64, u64)>);
    let mut rd = BufReader::new(stdout);
    let mut buf = String::new();
    loop {
        buf.clear();
        match rd.read_line(&mut buf) {
            Ok(0) | Err(_) => {
                if !finished {
                    fail("codex app-server stopped".into(), &mut ready);
                }
                break;
            }
            Ok(_) => {}
        }
        let Ok(m) = serde_json::from_str::<Value>(buf.trim_end()) else { continue };
        let method = m["method"].as_str().unwrap_or("");
        if method.is_empty() {
            // an answer to one of our requests
            let id = m["id"].as_u64();
            if let Some(e) = m.get("error") {
                let msg = e["message"].as_str().unwrap_or("codex app-server error").to_string();
                if let Some(w) = id.and_then(|i| lock(&link.waiters).remove(&i)) {
                    let _ = w.send(Err(msg));
                } else if id.is_some_and(|i| i >= 100) {
                    // a steer that gave up waiting: the turn goes on
                } else {
                    fail(msg, &mut ready);
                    link.close();
                }
                continue;
            }
            match id {
                Some(0) => {
                    link.write(&json!({"jsonrpc": "2.0", "method": "initialized"}));
                    let mut p = json!({"cwd": s.cwd, "approvalPolicy": s.approval});
                    if let Some(sb) = &s.sandbox {
                        p["sandbox"] = json!(sb);
                    }
                    if let Some(mo) = &s.model {
                        p["model"] = json!(mo);
                    }
                    let meth = match &s.resume {
                        Some(id) => {
                            p["threadId"] = json!(id);
                            "thread/resume"
                        }
                        None => "thread/start",
                    };
                    link.write(&json!({"jsonrpc": "2.0", "id": 1, "method": meth, "params": p}));
                }
                Some(1) => {
                    let r = &m["result"];
                    let thread = r["thread"]["id"].as_str().unwrap_or("").to_string();
                    if thread.is_empty() {
                        fail("the thread did not start".into(), &mut ready);
                        link.close();
                        continue;
                    }
                    out(json!({"sr": "session", "id": thread}).to_string());
                    if let Some(mo) = r["model"].as_str() {
                        out(json!({"sr": "model", "model": mo}).to_string());
                    }
                    lock(&link.ids).0 = thread.clone();
                    let mut p = json!({"threadId": thread, "input": [{"type": "text", "text": s.prompt, "text_elements": []}]});
                    if let Some(e) = &s.effort {
                        p["effort"] = json!(e);
                    }
                    link.write(&json!({"jsonrpc": "2.0", "id": 2, "method": "turn/start", "params": p}));
                    if let Some(r) = ready.take() {
                        let _ = r.send(Ok(()));
                    }
                }
                Some(2) => {
                    if let Some(t) = m["result"]["turn"]["id"].as_str() {
                        lock(&link.ids).1 = t.to_string();
                    }
                }
                Some(i) => {
                    if let Some(w) = lock(&link.waiters).remove(&i) {
                        let _ = w.send(Ok(()));
                    }
                }
                None => {}
            }
            continue;
        }
        // a request of the server: nothing is approved by anyone (`codex exec` never asks either)
        if let Some(id) = m.get("id").cloned() {
            let mut r = json!({"jsonrpc": "2.0", "id": id});
            if matches!(method, "item/commandExecution/requestApproval" | "item/fileChange/requestApproval") {
                r["result"] = json!({"decision": "decline"});
            } else {
                r["error"] = json!({"code": -32601, "message": "not supported by miso"});
            }
            link.write(&r);
            continue;
        }
        match method {
            "thread/tokenUsage/updated" => {
                let u = &m["params"]["tokenUsage"];
                let pair = |x: &Value| (x["inputTokens"].as_u64().unwrap_or(0), x["outputTokens"].as_u64().unwrap_or(0));
                let (total, last) = (pair(&u["total"]), pair(&u["last"]));
                // the totals cover the whole thread: this turn starts where its first call began
                usage_base.get_or_insert((total.0.saturating_sub(last.0), total.1.saturating_sub(last.1)));
                usage_now = Some(total);
            }
            "item/started" | "item/completed" | "error" => out(buf.trim_end().to_string()),
            "turn/completed" => {
                if let (Some(b), Some(n)) = (usage_base, usage_now) {
                    out(json!({"sr": "usage", "input": n.0.saturating_sub(b.0), "output": n.1.saturating_sub(b.1)}).to_string());
                }
                out(buf.trim_end().to_string());
                // the turn is over: closing stdin ends the server
                finished = true;
                link.close();
            }
            _ => {}
        }
    }
}

/// The events of one line of the driver.
pub fn parse(v: &Value) -> Vec<Event> {
    match v["sr"].as_str() {
        Some("session") => return vec![Event::Session(v["id"].as_str().unwrap_or("").into())],
        Some("model") => return vec![Event::Model(v["model"].as_str().unwrap_or("").into())],
        Some("usage") => {
            return vec![Event::Usage { input_tokens: v["input"].as_u64(), output_tokens: v["output"].as_u64(), cost_usd: None }]
        }
        Some("error") => {
            return vec![Event::Result { ok: false, detail: Some(short(v["message"].as_str().unwrap_or("error"), 300)), final_text: None }]
        }
        _ => {}
    }
    let p = &v["params"];
    let it = &p["item"];
    let id = it["id"].as_str().unwrap_or("").to_string();
    let mut ev = vec![];
    match v["method"].as_str().unwrap_or("") {
        "item/started" => {
            if it["type"] == "commandExecution" {
                ev.push(Event::ToolCall {
                    id,
                    title: format!("Shell {}", short(&super::codex::unwrap_shell(it["command"].as_str().unwrap_or("")), 140)),
                    input: Value::Null,
                });
            } else if it["type"] == "mcpToolCall" {
                ev.push(Event::Tool(format!("MCP {}.{}", it["server"].as_str().unwrap_or("?"), it["tool"].as_str().unwrap_or("?"))));
            } else if it["type"] == "webSearch" {
                ev.push(Event::Tool(format!("web search: {}", short(it["query"].as_str().unwrap_or(""), 100))));
            }
        }
        "item/completed" => match it["type"].as_str() {
            Some("agentMessage") => {
                if let Some(t) = it["text"].as_str().filter(|t| !t.is_empty()) {
                    ev.push(Event::Text(t.into()));
                }
            }
            Some("userMessage") => {
                let text: Vec<&str> = it["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect();
                ev.push(Event::UserText(text.join("\n")));
            }
            Some("commandExecution") => {
                let code = it["exitCode"].as_i64();
                let ok = it["status"] == "completed" && code.is_none_or(|c| c == 0);
                let mut output = it["aggregatedOutput"].as_str().unwrap_or("").to_string();
                if !ok && output.trim().is_empty() {
                    output = format!("exit code {}", code.map(|c| c.to_string()).unwrap_or("?".into()));
                }
                ev.push(Event::ToolResult { id, ok, output });
            }
            // a patch that failed (or was declined) wrote nothing: it names no file
            Some("fileChange") if it["status"].as_str().is_some_and(|s| s != "completed") => {}
            Some("fileChange") => {
                // one event per file, like `codex exec`: a long list would be cut, and its last paths lost
                for c in it["changes"].as_array().into_iter().flatten() {
                    ev.push(Event::Tool(format!(
                        "files: {}",
                        short(&format!("{} ({})", c["path"].as_str().unwrap_or("?"), c["kind"]["type"].as_str().unwrap_or("?")), 400)
                    )));
                }
            }
            Some("collabAgentToolCall") => collab(it, &mut ev),
            _ => {}
        },
        "error" => {
            if p["willRetry"] != true {
                ev.push(Event::Warning(short(p["error"]["message"].as_str().unwrap_or("error"), 200)));
            }
        }
        "turn/completed" => {
            let t = &p["turn"];
            let ok = t["status"] == "completed";
            let detail = (!ok).then(|| match t["status"].as_str() {
                Some("interrupted") => "interrupted".to_string(),
                _ => short(t["error"]["message"].as_str().unwrap_or("the turn failed"), 300),
            });
            ev.push(Event::Result { ok, detail, final_text: None });
        }
        _ => {}
    }
    ev
}

/// A collab tool call: `spawnAgent` starts one agent per receiver thread, and any call that
/// reports an agent in a final state (wait, closeAgent...) ends it.
fn collab(it: &Value, ev: &mut Vec<Event>) {
    if it["tool"] == "spawnAgent" {
        for r in it["receiverThreadIds"].as_array().into_iter().flatten().filter_map(|r| r.as_str()) {
            ev.push(Event::SubagentStart { id: r.into(), name: "agent".into(), task: short(it["prompt"].as_str().unwrap_or(""), 120) });
        }
    }
    for (r, st) in it["agentsStates"].as_object().into_iter().flatten() {
        match st["status"].as_str() {
            Some("completed") => ev.push(Event::SubagentEnd { id: r.clone(), ok: true }),
            Some("errored" | "interrupted" | "shutdown" | "notFound") => ev.push(Event::SubagentEnd { id: r.clone(), ok: false }),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(line: &str) -> Vec<Event> {
        parse(&serde_json::from_str(line).unwrap())
    }

    #[test]
    fn the_sandbox_and_approval_come_from_the_arguments() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let pairs = config_pairs(&a(&["-c", "sandbox_mode=\"workspace-write\"", "--json", "--config=approval_policy=\"never\"", APP_FLAG]));
        assert_eq!(pair(&pairs, "sandbox_mode"), Some("workspace-write"));
        assert_eq!(pair(&pairs, "approval_policy"), Some("never"));
        assert_eq!(pair(&pairs, "model"), None);
    }

    #[test]
    fn notifications_become_the_events_codex_exec_gives() {
        let started = r#"{"method":"item/started","params":{"item":{"type":"commandExecution","id":"c1","command":"/bin/zsh -lc 'ls'","status":"inProgress"}}}"#;
        assert_eq!(events(started), vec![Event::ToolCall { id: "c1".into(), title: "Shell ls".into(), input: Value::Null }]);
        let done = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","id":"c1","status":"completed","aggregatedOutput":"a\n","exitCode":0}}}"#;
        assert_eq!(events(done), vec![Event::ToolResult { id: "c1".into(), ok: true, output: "a\n".into() }]);
        let bad = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","id":"c2","status":"failed","aggregatedOutput":"","exitCode":2}}}"#;
        assert_eq!(events(bad), vec![Event::ToolResult { id: "c2".into(), ok: false, output: "exit code 2".into() }]);
        let msg = r#"{"method":"item/completed","params":{"item":{"type":"agentMessage","id":"m","text":"done"}}}"#;
        assert_eq!(events(msg), vec![Event::Text("done".into())]);
        let patch = r#"{"method":"item/completed","params":{"item":{"type":"fileChange","id":"f","status":"completed","changes":[{"path":"a.txt","kind":{"type":"update"},"diff":"x"},{"path":"b.txt","kind":{"type":"add"},"diff":"y"}]}}}"#;
        assert_eq!(events(patch), vec![Event::Tool("files: a.txt (update)".into()), Event::Tool("files: b.txt (add)".into())]);
        assert!(events(&patch.replace("\"completed\"", "\"declined\"")).is_empty());
        let user = r#"{"method":"item/completed","params":{"item":{"type":"userMessage","id":"u","content":[{"type":"text","text":"go left","text_elements":[]}]}}}"#;
        assert_eq!(events(user), vec![Event::UserText("go left".into())]);
        let end = r#"{"method":"turn/completed","params":{"turn":{"id":"u","status":"completed","error":null}}}"#;
        assert_eq!(events(end), vec![Event::Result { ok: true, detail: None, final_text: None }]);
        let cut = r#"{"method":"turn/completed","params":{"turn":{"id":"u","status":"interrupted","error":null}}}"#;
        assert_eq!(events(cut), vec![Event::Result { ok: false, detail: Some("interrupted".into()), final_text: None }]);
        assert_eq!(
            events(r#"{"sr":"usage","input":10,"output":2}"#),
            vec![Event::Usage { input_tokens: Some(10), output_tokens: Some(2), cost_usd: None }]
        );
    }

    #[test]
    fn a_spawned_subagent_starts_a_row_and_a_final_state_ends_it() {
        let spawn = r#"{"method":"item/completed","params":{"item":{"type":"collabAgentToolCall","id":"x","tool":"spawnAgent","senderThreadId":"main","receiverThreadIds":["sub-1"],"prompt":"List the files","agentsStates":{"sub-1":{"status":"running","message":null}},"status":"completed"}}}"#;
        assert_eq!(events(spawn), vec![Event::SubagentStart { id: "sub-1".into(), name: "agent".into(), task: "List the files".into() }]);
        let wait = r#"{"method":"item/completed","params":{"item":{"type":"collabAgentToolCall","id":"y","tool":"wait","receiverThreadIds":["sub-1"],"agentsStates":{"sub-1":{"status":"completed","message":"3"}},"status":"completed"}}}"#;
        assert_eq!(events(wait), vec![Event::SubagentEnd { id: "sub-1".into(), ok: true }]);
    }
}
