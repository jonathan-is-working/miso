//! Agent Client Protocol (https://agentclientprotocol.com): any agent that speaks JSON-RPC 2.0
//! over stdio, declared by an `[[acp]]` entry. Unlike the other adapters the process is not
//! one-shot: `acp_client.rs` drives the conversation (initialize, session/new, session/prompt,
//! permission requests, cancel) and forwards what the agent sends, line by line, to
//! [`Acp::parse_line`], which turns it into normalized events. The lines are the agent's own
//! messages plus a few `{"sr": ...}` lines of the client (a warning, a session id).
//!
//! Checked against `agy acp` 1.5.28 and `gemini --acp` 0.67.0 (fixtures in tests/fixtures/acp).

use super::{short, Adapter, Capabilities, Event, Launch};
use crate::registry::AcpAgent;
use serde_json::Value;
use std::process::Command;

#[derive(Default)]
pub struct Acp {
    pub def: Option<AcpAgent>,
}

/// What the agent said about itself in its `initialize` answer, kept between runs so that
/// capabilities can be declared before the next one.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Learned {
    pub load_session: bool,
    pub image: bool,
    /// Session modes (ids) and models (id, name) the agent advertised in `session/new`.
    #[serde(default)]
    pub modes: Vec<String>,
    #[serde(default)]
    pub models: Vec<(String, String)>,
}

fn cache_path(name: &str) -> std::path::PathBuf {
    crate::sessions::default_dir().join("acp").join(format!("{name}.json"))
}

pub fn learn(name: &str, l: &Learned) {
    let p = cache_path(name);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(t) = serde_json::to_string(l) {
        let _ = std::fs::write(p, t);
    }
}

pub fn learned(name: &str) -> Learned {
    std::fs::read_to_string(cache_path(name)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Permission levels the agent enforces through a session mode, plus `all` (nothing is
/// restricted). Without a configured mode only the client's answers to permission requests
/// limit the agent, and an agent that never asks is not limited: not claimed.
fn levels(def: Option<&AcpAgent>) -> &'static [&'static str] {
    let has = |l: &str| def.is_some_and(|d| d.modes.contains_key(l));
    match (has("read"), has("edits"), has("auto")) {
        (false, false, false) => &["all"],
        (true, false, false) => &["read", "all"],
        (false, true, false) => &["edits", "all"],
        (false, false, true) => &["auto", "all"],
        (true, true, false) => &["read", "edits", "all"],
        (true, false, true) => &["read", "auto", "all"],
        (false, true, true) => &["edits", "auto", "all"],
        (true, true, true) => &["read", "edits", "auto", "all"],
    }
}

impl Adapter for Acp {
    fn capabilities(&self) -> Capabilities {
        let l = self.def.as_ref().map(|d| learned(&d.name)).unwrap_or_default();
        Capabilities {
            permission_levels: levels(self.def.as_ref()),
            live_approvals: true,
            app_server: false,
            steer: false,
            interrupt: true,
            resume: l.load_session,
            choose_session_id: false,
            efforts: false,
            reports_limits_in_stream: false,
            images: l.image,
            compact: false,
        }
    }

    fn command(&self, l: &Launch) -> Command {
        let argv = self.def.as_ref().map(|d| d.command.clone()).unwrap_or_else(|| vec![l.exe.to_string()]);
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        if let Some(d) = &self.def {
            c.envs(&d.env);
        }
        c.args(&l.profile.extra_args);
        c
    }

    /// The prompt travels in a `session/prompt` request, sent by the client driver.
    fn prompt_on_stdin(&self) -> bool {
        false
    }

    fn parse_line(&self, line: &str) -> Vec<Event> {
        parse_line(line)
    }

    fn interactive_resume_hint(&self, exe: &str, _session: &str) -> String {
        format!("{exe} (ACP agent: no native interactive resume from miso)")
    }

    fn interactive_args(&self, _l: &Launch, _new_session: &str) -> Vec<String> {
        vec![]
    }
}

fn text_of(c: &Value) -> Option<&str> {
    (c["type"] == "text").then(|| c["text"].as_str()).flatten()
}

/// Output of a tool call: its text content, a note for diffs and terminals, else `rawOutput`.
fn tool_output(u: &Value) -> String {
    let mut parts = vec![];
    for c in u["content"].as_array().into_iter().flatten() {
        match c["type"].as_str() {
            Some("content") => {
                if let Some(t) = text_of(&c["content"]) {
                    parts.push(t.to_string());
                }
            }
            Some("diff") => parts.push(format!("edited {}", c["path"].as_str().unwrap_or("?"))),
            Some("terminal") => parts.push(format!("terminal {}", c["terminalId"].as_str().unwrap_or("?"))),
            _ => {}
        }
    }
    if parts.is_empty() {
        match &u["rawOutput"] {
            Value::Null => {}
            Value::String(s) => parts.push(s.clone()),
            v if v.as_object().is_some_and(|o| o.is_empty()) => {}
            v => parts.push(v.to_string()),
        }
    }
    parts.join("\n")
}

fn tool_title(u: &Value) -> String {
    ["title", "name", "kind"].iter().find_map(|k| u[*k].as_str().filter(|s| !s.is_empty())).unwrap_or("tool").to_string()
}

/// Events of one message of the agent (or one line of the client driver).
pub fn parse_line(line: &str) -> Vec<Event> {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![] };
    let mut ev = vec![];
    match v["sr"].as_str() {
        Some("session") => return vec![Event::Session(v["id"].as_str().unwrap_or("").into())],
        Some("warning") => return vec![Event::Warning(v["message"].as_str().unwrap_or("").into())],
        Some("blocked") => return vec![Event::Blocked(v["message"].as_str().unwrap_or("").into())],
        Some("error") => {
            return vec![Event::Result { ok: false, detail: Some(v["message"].as_str().unwrap_or("ACP error").into()), final_text: None }]
        }
        _ => {}
    }
    if v["method"] == "session/update" {
        let u = &v["params"]["update"];
        match u["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                if let Some(t) = text_of(&u["content"]).filter(|t| !t.is_empty()) {
                    ev.push(Event::TextDelta(t.into()));
                }
            }
            Some("tool_call") => {
                let id = u["toolCallId"].as_str().unwrap_or("").to_string();
                let input = if u["rawInput"].is_null() {
                    serde_json::json!({"kind": u["kind"], "locations": u["locations"]})
                } else {
                    u["rawInput"].clone()
                };
                ev.push(Event::ToolCall { id: id.clone(), title: tool_title(u), input });
                match u["status"].as_str() {
                    Some("completed") => ev.push(Event::ToolResult { id, ok: true, output: tool_output(u) }),
                    Some("failed") => ev.push(Event::ToolResult { id, ok: false, output: tool_output(u) }),
                    _ => {}
                }
            }
            Some("tool_call_update") => {
                let id = u["toolCallId"].as_str().unwrap_or("").to_string();
                match u["status"].as_str() {
                    Some("completed") => ev.push(Event::ToolResult { id, ok: true, output: tool_output(u) }),
                    Some("failed") => ev.push(Event::ToolResult { id, ok: false, output: tool_output(u) }),
                    _ => {}
                }
            }
            Some("plan") => {
                let steps = u["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|e| (e["status"].as_str().unwrap_or("pending").to_string(), e["content"].as_str().unwrap_or("").to_string()))
                    .collect();
                ev.push(Event::Plan(steps));
            }
            Some("usage_update") => ev.push(Event::Context { used: u["used"].as_u64(), window: u["size"].as_u64() }),
            _ => {}
        }
        return ev;
    }
    if let Some(e) = v.get("error").filter(|_| v.get("method").is_none()) {
        ev.push(Event::Result { ok: false, detail: Some(short(e["message"].as_str().unwrap_or("ACP error"), 300)), final_text: None });
        return ev;
    }
    let r = &v["result"];
    if let Some(id) = r["sessionId"].as_str() {
        ev.push(Event::Session(id.into()));
        if let Some(m) = r["models"]["currentModelId"].as_str() {
            ev.push(Event::Model(m.into()));
        }
    }
    if let Some(stop) = r["stopReason"].as_str() {
        let u = &r["usage"];
        if u.is_object() {
            ev.push(Event::Usage { input_tokens: u["inputTokens"].as_u64(), output_tokens: u["outputTokens"].as_u64(), cost_usd: None });
        }
        match stop {
            "end_turn" => ev.push(Event::Result { ok: true, detail: None, final_text: None }),
            "max_tokens" | "max_turn_requests" => {
                ev.push(Event::Warning(format!("the agent stopped early ({stop})")));
                ev.push(Event::Result { ok: true, detail: None, final_text: None });
            }
            "cancelled" => ev.push(Event::Result { ok: false, detail: Some("interrupted".into()), final_text: None }),
            other => ev.push(Event::Result { ok: false, detail: Some(format!("the agent stopped: {other}")), final_text: None }),
        }
    }
    ev
}
