//! Client side of the Agent Client Protocol (JSON-RPC 2.0 over the agent's stdio), shared by
//! `miso run` (supervisor.rs) and the conversation (chat/turn.rs). Same shape as
//! `chat/codex_app.rs`: a driver thread speaks the protocol and forwards what the rest of miso
//! needs as lines, parsed by `adapters::acp::parse_line`.
//!
//! Flow, one turn per process: initialize, session/new (or session/load when asked to resume
//! and the agent advertises `loadSession`), then session/set_mode and session/set_model when
//! wanted, session/prompt. `session/update` notifications are forwarded untouched; the answer
//! to the prompt ends the turn and stdin is closed. `session/cancel` interrupts.
//!
//! The client declares no filesystem and no terminal capability (`false`): the agent uses its
//! own tools. It answers `session/request_permission` itself, by the permission level, or hands
//! the request to the user when `approve` is set.

use crate::adapters::acp::{learn, Learned};
use base64::Engine;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

pub struct Params {
    /// Agent name (`[[acp]] name`), key of what is learned about it.
    pub name: String,
    pub cwd: PathBuf,
    pub prompt: String,
    pub images: Vec<PathBuf>,
    pub model: Option<String>,
    /// Session mode wanted by the profile; else the one that enforces `permissions`.
    pub mode: Option<String>,
    pub level_mode: Option<String>,
    pub resume: Option<String>,
    /// The `[chat] permissions` level.
    pub permissions: String,
}

/// Hands a permission request to the user: `(tool, input, reply)`.
pub type Approve = Box<dyn Fn(String, Value, Sender<Value>) + Send + Sync>;

pub struct Hooks {
    /// Lines for `adapters::acp::parse_line`.
    pub out: Box<dyn Fn(String) + Send + Sync>,
    /// Permission requests for the user: `(tool, input, reply)`; the reply is
    /// `{"decision": "accept" | "decline" | "cancel"}`. None: decided by the level.
    pub approve: Option<Approve>,
    /// The agent's stdout is closed.
    pub eof: Box<dyn Fn() + Send + Sync>,
}

/// Interrupts the running turn.
#[derive(Clone)]
pub struct Control {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    session: Arc<Mutex<String>>,
    cancelled: Arc<AtomicBool>,
}

impl Control {
    /// `session/cancel`: the agent ends the turn with `stopReason: cancelled`. False before the
    /// session exists.
    pub fn interrupt(&self) -> bool {
        let id = self.session.lock().map(|g| g.clone()).unwrap_or_default();
        if id.is_empty() {
            return false;
        }
        self.cancelled.store(true, Ordering::SeqCst);
        write_line(&self.stdin, &json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": id}}));
        true
    }
}

/// Whether a permission request of this tool kind is granted at `level` without asking anyone.
pub fn level_allows(level: &str, kind: &str) -> bool {
    match level {
        "all" => true,
        "read" => matches!(kind, "read" | "search" | "think"),
        // delete and move are never granted by the edit levels
        "edits" | "auto" => matches!(kind, "read" | "search" | "think" | "edit"),
        _ => false,
    }
}

/// The `outcome` answering a permission request: the option of the wanted kind, else cancelled.
pub fn outcome(options: &Value, decision: &str) -> Value {
    let wanted: &[&str] = match decision {
        "accept" => &["allow_once", "allow_always"],
        "decline" => &["reject_once", "reject_always"],
        _ => &[],
    };
    for kind in wanted {
        if let Some(id) = options.as_array().into_iter().flatten().find(|o| o["kind"] == *kind).and_then(|o| o["optionId"].as_str()) {
            return json!({"outcome": "selected", "optionId": id});
        }
    }
    json!({"outcome": "cancelled"})
}

/// What the user sees for a request: tool name and input in the shapes of the approval panel.
fn describe(p: &Value) -> (String, Value) {
    let t = &p["toolCall"];
    let title = t["title"].as_str().unwrap_or("tool call").to_string();
    let raw = &t["rawInput"];
    match t["kind"].as_str().unwrap_or("other") {
        "execute" => ("Bash".into(), json!({"command": raw["command"].as_str().unwrap_or(&title), "description": title})),
        k @ ("edit" | "delete" | "move") => {
            let file = t["locations"][0]["path"].as_str().or_else(|| raw["path"].as_str()).unwrap_or(&title).to_string();
            // each its own tool: a "don't ask again" on Edit never covers a delete or a move
            let tool = match k {
                "delete" => "Delete",
                "move" => "Move",
                _ => "Edit",
            };
            (tool.into(), json!({"file_path": file, "description": title}))
        }
        _ => (title, raw.clone()),
    }
}

fn mime(p: &std::path::Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "image/png",
    }
}

fn write_line(stdin: &Mutex<Option<ChildStdin>>, v: &Value) {
    if let Ok(mut g) = stdin.lock() {
        if let Some(s) = g.as_mut() {
            let _ = writeln!(s, "{v}");
            let _ = s.flush();
        }
    }
}

fn close(stdin: &Mutex<Option<ChildStdin>>) {
    if let Ok(mut g) = stdin.lock() {
        g.take();
    }
}

const INIT: u64 = 0;
const SESSION: u64 = 1;
const PROMPT: u64 = 2;
const SET_MODE: u64 = 3;
const SET_MODEL: u64 = 4;

/// Start the agent (`cmd` carries argv and environment) and its driver. The child's stderr is
/// left for the caller.
pub fn spawn(mut cmd: Command, p: Params, hooks: Hooks) -> std::io::Result<(Child, Control)> {
    cmd.current_dir(&p.cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = cmd.spawn()?;
    let stdin = Arc::new(Mutex::new(child.stdin.take()));
    let stdout = child.stdout.take().expect("piped stdout");
    let ctl = Control { stdin: stdin.clone(), session: Arc::new(Mutex::new(String::new())), cancelled: Arc::new(AtomicBool::new(false)) };
    let control = ctl.clone();
    let hooks = Arc::new(hooks);
    std::thread::spawn(move || {
        let out = |v: Value| (hooks.out)(v.to_string());
        let send = |v: Value| write_line(&stdin, &v);
        let warn = |m: String| out(json!({"sr": "warning", "message": m}));
        let cwd = p.cwd.display().to_string();
        send(json!({"jsonrpc": "2.0", "id": INIT, "method": "initialize", "params": {
            "protocolVersion": 1,
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
            "clientInfo": {"name": "miso", "version": env!("CARGO_PKG_VERSION")}}}));
        let mut learned = Learned::default();
        let mut loading = false;
        let mut sid = String::new();
        let mut pending = 0;
        // the permission level's mode must be in force before the prompt: else the turn is refused
        let mut mode_required = false;
        let mut aborted = false;
        let mut rd = BufReader::new(stdout);
        let mut buf = String::new();
        let new_session = |send: &dyn Fn(Value)| {
            send(json!({"jsonrpc": "2.0", "id": SESSION, "method": "session/new", "params": {"cwd": cwd, "mcpServers": []}}))
        };
        loop {
            buf.clear();
            match rd.read_line(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = buf.trim_end().to_string();
            let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
            let method = m["method"].as_str().unwrap_or("");
            if method.is_empty() {
                // answer to one of our requests
                let Some(id) = m["id"].as_u64() else { continue };
                let failed = m.get("error").is_some();
                let r = &m["result"];
                let setup_done = |pending: &mut i32| -> bool {
                    *pending -= 1;
                    *pending <= 0
                };
                let mut start_prompt = false;
                match id {
                    INIT => {
                        if failed {
                            (hooks.out)(line);
                            close(&stdin);
                            continue;
                        }
                        let c = &r["agentCapabilities"];
                        learned = Learned {
                            load_session: c["loadSession"].as_bool().unwrap_or(false),
                            image: c["promptCapabilities"]["image"].as_bool().unwrap_or(false),
                            ..crate::adapters::acp::learned(&p.name)
                        };
                        learn(&p.name, &learned);
                        match &p.resume {
                            Some(id) if learned.load_session => {
                                loading = true;
                                sid = id.clone();
                                send(
                                    json!({"jsonrpc": "2.0", "id": SESSION, "method": "session/load", "params": {"sessionId": id, "cwd": cwd, "mcpServers": []}}),
                                );
                            }
                            Some(_) => {
                                warn("this agent cannot resume a session (no loadSession): starting a new one".into());
                                new_session(&send);
                            }
                            None => new_session(&send),
                        }
                    }
                    SESSION => {
                        if failed && loading {
                            loading = false;
                            sid.clear();
                            warn(format!(
                                "cannot resume the session ({}): starting a new one",
                                m["error"]["message"].as_str().unwrap_or("error")
                            ));
                            new_session(&send);
                            continue;
                        }
                        if failed {
                            (hooks.out)(line);
                            close(&stdin);
                            continue;
                        }
                        if !loading {
                            sid = r["sessionId"].as_str().unwrap_or("").to_string();
                        }
                        // stored before the id is announced, so an interrupt sent as soon as it is
                        // seen finds the session
                        if let Ok(mut g) = ctl.session.lock() {
                            *g = sid.clone();
                        }
                        if loading {
                            loading = false;
                            out(json!({"sr": "session", "id": sid}));
                        } else {
                            (hooks.out)(line.clone());
                        }
                        let modes: Option<Vec<String>> = r["modes"]["availableModes"]
                            .as_array()
                            .map(|a| a.iter().filter_map(|x| x["id"].as_str().map(String::from)).collect());
                        let models: Option<Vec<String>> = r["models"]["availableModels"]
                            .as_array()
                            .map(|a| a.iter().filter_map(|x| x["modelId"].as_str().map(String::from)).collect());
                        learn(
                            &p.name,
                            &Learned {
                                modes: modes.clone().unwrap_or_default(),
                                models: r["models"]["availableModels"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|x| {
                                        x["modelId"].as_str().map(|i| (i.to_string(), x["name"].as_str().unwrap_or(i).to_string()))
                                    })
                                    .collect(),
                                ..learned.clone()
                            },
                        );
                        let current_model = r["models"]["currentModelId"].as_str().map(String::from);
                        let current_mode = r["modes"]["currentModeId"].as_str().map(String::from);
                        // the level's mode wins; `mode` of the profile is only used when there is none
                        if let Some(mo) = p.level_mode.as_ref().or(p.mode.as_ref()).filter(|x| Some(*x) != current_mode.as_ref()) {
                            if modes.as_ref().is_none_or(|l| l.contains(mo)) {
                                send(
                                    json!({"jsonrpc": "2.0", "id": SET_MODE, "method": "session/set_mode", "params": {"sessionId": sid, "modeId": mo}}),
                                );
                                pending += 1;
                                mode_required = p.level_mode.is_some();
                            } else if p.level_mode.is_some() {
                                out(
                                    json!({"sr": "error", "message": format!("permission level \"{}\" needs the agent's mode \"{mo}\", which it does not advertise: turn refused", p.permissions)}),
                                );
                                aborted = true;
                                close(&stdin);
                                continue;
                            } else {
                                warn(format!(
                                    "mode \"{mo}\" is not advertised by the agent (available: {})",
                                    modes.iter().flatten().cloned().collect::<Vec<_>>().join(", ")
                                ));
                            }
                        }
                        if let Some(mo) = p.model.as_ref().filter(|x| Some(*x) != current_model.as_ref()) {
                            if models.as_ref().is_none_or(|l| l.contains(mo)) {
                                send(
                                    json!({"jsonrpc": "2.0", "id": SET_MODEL, "method": "session/set_model", "params": {"sessionId": sid, "modelId": mo}}),
                                );
                                pending += 1;
                            } else {
                                warn(format!("model \"{mo}\" is not advertised by the agent: its default model is used"));
                            }
                        }
                        start_prompt = pending == 0;
                    }
                    SET_MODE | SET_MODEL => {
                        if failed && id == SET_MODE && mode_required {
                            out(
                                json!({"sr": "error", "message": format!("the agent refused the mode of permission level \"{}\" ({}): turn refused", p.permissions, m["error"]["message"].as_str().unwrap_or("error"))}),
                            );
                            aborted = true;
                            close(&stdin);
                            continue;
                        }
                        if failed {
                            warn(format!(
                                "{}: {}",
                                if id == SET_MODE { "session/set_mode" } else { "session/set_model" },
                                m["error"]["message"].as_str().unwrap_or("refused")
                            ));
                        }
                        start_prompt = setup_done(&mut pending);
                    }
                    PROMPT => {
                        (hooks.out)(line);
                        // the turn is over: closing stdin ends the agent
                        close(&stdin);
                        continue;
                    }
                    _ => {}
                }
                if start_prompt && ctl.cancelled.load(Ordering::SeqCst) && !aborted {
                    // interrupted while the session was being set up: nothing to cancel any more
                    out(json!({"sr": "error", "message": "interrupted"}));
                    close(&stdin);
                } else if start_prompt && !aborted {
                    let mut content = vec![json!({"type": "text", "text": p.prompt})];
                    if learned.image {
                        for img in &p.images {
                            if let Ok(b) = std::fs::read(img) {
                                content.push(json!({"type": "image", "mimeType": mime(img), "data": base64::engine::general_purpose::STANDARD.encode(b)}));
                            }
                        }
                    }
                    send(
                        json!({"jsonrpc": "2.0", "id": PROMPT, "method": "session/prompt", "params": {"sessionId": sid, "prompt": content}}),
                    );
                }
                continue;
            }
            if let Some(id) = m.get("id").cloned() {
                // request from the agent
                if method != "session/request_permission" {
                    // no fs, no terminal: declared false at initialize
                    send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "not supported by miso"}}));
                    continue;
                }
                let params = &m["params"];
                let options = params["options"].clone();
                let kind = params["toolCall"]["kind"].as_str().unwrap_or("other").to_string();
                let (tool, input) = describe(params);
                let reply = {
                    let stdin = stdin.clone();
                    move |decision: &str| {
                        write_line(&stdin, &json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome(&options, decision)}}))
                    }
                };
                let ask = hooks.approve.is_some() && !matches!(p.permissions.as_str(), "read" | "all");
                if !ask {
                    if level_allows(&p.permissions, &kind) {
                        reply("accept");
                    } else {
                        reply("decline");
                        out(
                            json!({"sr": "blocked", "message": format!("denied: {tool} ({kind}) is not allowed at permission level \"{}\"", p.permissions)}),
                        );
                    }
                    continue;
                }
                let (rtx, rrx) = channel::<Value>();
                (hooks.approve.as_ref().expect("checked"))(tool, input, rtx);
                let cancelled = ctl.cancelled.clone();
                std::thread::spawn(move || loop {
                    match rrx.recv_timeout(std::time::Duration::from_millis(200)) {
                        Ok(v) => return reply(v["decision"].as_str().unwrap_or("decline")),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !cancelled.load(Ordering::SeqCst) => {}
                        // interrupted, or nobody left to answer
                        Err(_) => return reply("cancel"),
                    }
                });
                continue;
            }
            // notification: the history replayed by session/load stays out of the turn
            if !loading {
                (hooks.out)(line);
            }
        }
        (hooks.eof)();
    });
    Ok((child, control))
}

/// Result of a short probe of an agent: what `initialize` and `session/new` say.
#[derive(Debug, Default)]
pub struct Probe {
    pub agent: Option<String>,
    pub load_session: bool,
    pub image: bool,
    pub modes: Vec<String>,
    pub models: Vec<(String, String)>,
    pub error: Option<String>,
}

/// Start the agent, ask for its capabilities and a session (no prompt, no quota), stop it.
pub fn probe(mut cmd: Command, cwd: &std::path::Path, name: &str, timeout: std::time::Duration) -> Probe {
    let mut pr = Probe::default();
    cmd.current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            pr.error = Some(e.to_string());
            return pr;
        }
    };
    let mut stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let (tx, rx) = channel::<Value>();
    std::thread::spawn(move || {
        for l in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&l) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        }
    });
    let mut send = |v: Value| {
        let _ = writeln!(stdin, "{v}");
        let _ = stdin.flush();
    };
    send(
        json!({"jsonrpc": "2.0", "id": INIT, "method": "initialize", "params": {"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false}, "clientInfo": {"name": "miso", "version": env!("CARGO_PKG_VERSION")}}}),
    );
    let end = std::time::Instant::now() + timeout;
    loop {
        let left = end.saturating_duration_since(std::time::Instant::now());
        let Ok(m) = rx.recv_timeout(left) else {
            pr.error.get_or_insert("no answer".into());
            break;
        };
        if m.get("method").is_some() {
            continue;
        }
        if let Some(e) = m.get("error") {
            pr.error = Some(e["message"].as_str().unwrap_or("error").to_string());
            break;
        }
        let r = &m["result"];
        match m["id"].as_u64() {
            Some(INIT) => {
                pr.agent = r["agentInfo"]["name"]
                    .as_str()
                    .map(|n| format!("{n} {}", r["agentInfo"]["version"].as_str().unwrap_or("")).trim().to_string());
                let c = &r["agentCapabilities"];
                pr.load_session = c["loadSession"].as_bool().unwrap_or(false);
                pr.image = c["promptCapabilities"]["image"].as_bool().unwrap_or(false);
                learn(name, &Learned { load_session: pr.load_session, image: pr.image, ..Default::default() });
                send(
                    json!({"jsonrpc": "2.0", "id": SESSION, "method": "session/new", "params": {"cwd": cwd.display().to_string(), "mcpServers": []}}),
                );
            }
            Some(SESSION) => {
                pr.modes = r["modes"]["availableModes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x["id"].as_str().map(String::from))
                    .collect();
                pr.models = r["models"]["availableModels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x["modelId"].as_str().map(|i| (i.to_string(), x["name"].as_str().unwrap_or(i).to_string())))
                    .collect();
                learn(
                    name,
                    &Learned { load_session: pr.load_session, image: pr.image, modes: pr.modes.clone(), models: pr.models.clone() },
                );
                break;
            }
            _ => {}
        }
    }
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    pr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_grant_by_kind() {
        assert!(level_allows("read", "read") && !level_allows("read", "edit") && !level_allows("read", "execute"));
        assert!(
            level_allows("edits", "edit")
                && level_allows("auto", "edit")
                && !level_allows("edits", "execute")
                && !level_allows("edits", "delete")
                && !level_allows("auto", "move")
        );
        assert!(level_allows("all", "execute"));
        assert!(!level_allows("bogus", "read"));
    }

    #[test]
    fn outcome_picks_the_option_of_the_decision() {
        let o = json!([{"optionId": "a", "kind": "allow_always"}, {"optionId": "b", "kind": "allow_once"}, {"optionId": "c", "kind": "reject_once"}]);
        assert_eq!(outcome(&o, "accept"), json!({"outcome": "selected", "optionId": "b"}));
        assert_eq!(outcome(&o, "decline"), json!({"outcome": "selected", "optionId": "c"}));
        assert_eq!(outcome(&o, "cancel"), json!({"outcome": "cancelled"}));
        // nothing to refuse with: cancelled, never an allow
        assert_eq!(outcome(&json!([{"optionId": "a", "kind": "allow_once"}]), "decline"), json!({"outcome": "cancelled"}));
    }

    // --- a fake agent (tests/fake/acp, python3) over real pipes ---

    use crate::adapters::acp::parse_line;
    use crate::adapters::Event;
    use std::sync::mpsc::Receiver;
    use std::time::Duration;

    fn fake_cmd(mode: &str, log: &std::path::Path) -> Option<Command> {
        std::process::Command::new("python3").arg("--version").output().ok()?;
        // what the client learns about the agent is kept in the state folder: not the user's
        static STATE: std::sync::Once = std::sync::Once::new();
        STATE.call_once(|| {
            std::env::set_var("MISO_STATE_DIR", std::env::temp_dir().join(format!("miso-test-state-{}", std::process::id())))
        });
        let mut c = Command::new("python3");
        c.arg(format!("{}/tests/fake/acp", env!("CARGO_MANIFEST_DIR"))).env("FAKE_MODE", mode).env("FAKE_LOG", log);
        Some(c)
    }

    fn params(level: &str, resume: Option<&str>) -> Params {
        Params {
            name: "fake-test".into(),
            cwd: std::env::temp_dir(),
            prompt: "hi".into(),
            images: vec![],
            model: Some("m-b".into()),
            mode: None,
            level_mode: Some("plan".into()),
            resume: resume.map(String::from),
            permissions: level.into(),
        }
    }

    type Asked = std::sync::Arc<Mutex<Vec<(String, Value)>>>;

    /// Run one turn: all events, the requests shown to the user, and the log of the agent.
    fn turn(mode: &str, p: Params, answer: Option<&'static str>) -> (Vec<Event>, Asked, String) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let log = std::env::temp_dir().join(format!("miso-fake-acp-{}-{}.log", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_file(&log);
        let Some(cmd) = fake_cmd(mode, &log) else { return (vec![], Default::default(), String::new()) };
        let (tx, rx): (Sender<String>, Receiver<String>) = channel();
        let (etx, erx) = channel::<()>();
        let asked: Asked = Default::default();
        let asked2 = asked.clone();
        let hooks = Hooks {
            out: Box::new(move |l| {
                let _ = tx.send(l);
            }),
            approve: answer.map(|a| {
                Box::new(move |tool: String, input: Value, reply: Sender<Value>| {
                    asked2.lock().unwrap().push((tool, input));
                    let _ = reply.send(json!({"decision": a}));
                }) as Approve
            }),
            eof: Box::new(move || {
                let _ = etx.send(());
            }),
        };
        let (mut child, ctl) = spawn(cmd, p, hooks).unwrap();
        if mode == "cancel" {
            // wait for the agent's first message, then interrupt
            let first = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let mut lines = vec![first];
            while !lines.iter().any(|l| l.contains("echo: hi")) {
                lines.push(rx.recv_timeout(Duration::from_secs(10)).unwrap());
            }
            assert!(ctl.interrupt());
            erx.recv_timeout(Duration::from_secs(10)).unwrap();
            let _ = child.wait();
            lines.extend(rx.try_iter());
            let ev = lines.iter().flat_map(|l| parse_line(l)).collect();
            return (ev, asked, std::fs::read_to_string(&log).unwrap_or_default());
        }
        erx.recv_timeout(Duration::from_secs(10)).expect("agent stdout closed");
        let _ = child.wait();
        let ev = rx.try_iter().flat_map(|l| parse_line(&l)).collect();
        (ev, asked, std::fs::read_to_string(&log).unwrap_or_default())
    }

    fn text(ev: &[Event]) -> String {
        ev.iter().filter_map(|e| if let Event::TextDelta(t) = e { Some(t.as_str()) } else { None }).collect()
    }
    fn tool_result(ev: &[Event]) -> Option<(bool, String)> {
        ev.iter().find_map(|e| if let Event::ToolResult { ok, output, .. } = e { Some((*ok, output.clone())) } else { None })
    }

    #[test]
    fn a_turn_streams_text_tool_plan_and_asks_the_user() {
        let (ev, asked, log) = turn("", params("edits", None), Some("accept"));
        if log.is_empty() {
            return; // no python3
        }
        assert_eq!(text(&ev), "echo: hi done");
        assert!(ev.contains(&Event::Session("fake-acp-1".into())) && ev.contains(&Event::Model("m-a".into())));
        assert!(ev.iter().any(|e| matches!(e, Event::ToolCall { id, title, .. } if id == "t1" && title == "Write b.txt")));
        assert_eq!(tool_result(&ev), Some((true, "written".into())));
        assert!(ev.iter().any(|e| matches!(e, Event::Plan(p) if p == &[("in_progress".to_string(), "do it".to_string())])));
        assert!(ev.contains(&Event::Usage { input_tokens: Some(7), output_tokens: Some(3), cost_usd: None }));
        assert!(matches!(ev.last(), Some(Event::Result { ok: true, .. })));
        // the user saw an edit request in the shape of the approval panel
        let a = asked.lock().unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].0, "Edit");
        assert_eq!(a[0].1["file_path"], "/tmp/work/b.txt");
        // what the client sent: no fs, no terminal; the model and the level's mode were set before the prompt
        assert!(log.contains(r#""terminal":false"#) && log.contains(r#""readTextFile":false"#), "{log}");
        let pos = |k: &str| log.find(k).unwrap_or_else(|| panic!("{k} missing in {log}"));
        assert!(pos("session/set_mode") < pos("session/prompt") && pos("session/set_model") < pos("session/prompt"));
        assert!(log.contains(r#""modeId":"plan""#) && log.contains(r#""modelId":"m-b""#));
        assert!(log.contains(r#""optionId":"yes""#), "the allow option was chosen: {log}");
    }

    #[test]
    fn user_refusal_is_sent_as_a_reject_option() {
        let (ev, _, log) = turn("", params("edits", None), Some("decline"));
        if log.is_empty() {
            return;
        }
        assert_eq!(tool_result(&ev), Some((false, "refused".into())));
        assert!(log.contains(r#""optionId":"no""#), "{log}");
    }

    #[test]
    fn headless_answers_by_level_and_says_what_it_denied() {
        // read: an edit is refused, visibly
        let (ev, _, log) = turn("", params("read", None), None);
        if log.is_empty() {
            return;
        }
        assert_eq!(tool_result(&ev), Some((false, "refused".into())));
        assert!(ev.iter().any(|e| matches!(e, Event::Blocked(b) if b.contains("denied") && b.contains("read"))), "{ev:?}");
        // edits: the same request is granted
        let (ev, _, _) = turn("", params("edits", None), None);
        assert_eq!(tool_result(&ev), Some((true, "written".into())));
        assert!(!ev.iter().any(|e| matches!(e, Event::Blocked(_))));
    }

    #[test]
    fn resume_loads_the_session_and_hides_the_replayed_history() {
        let (ev, _, log) = turn("", params("all", Some("old-session")), None);
        if log.is_empty() {
            return;
        }
        assert!(log.contains("session/load") && !log.contains("session/new"), "{log}");
        assert!(ev.contains(&Event::Session("old-session".into())));
        assert!(!text(&ev).contains("OLD HISTORY") && text(&ev).starts_with("echo: hi"));
    }

    #[test]
    fn resume_without_load_session_starts_a_new_one_with_a_warning() {
        let (ev, _, log) = turn("noload", params("all", Some("old-session")), None);
        if log.is_empty() {
            return;
        }
        assert!(log.contains("session/new") && !log.contains("session/load"));
        assert!(ev.iter().any(|e| matches!(e, Event::Warning(w) if w.contains("cannot resume"))));
        assert!(ev.contains(&Event::Session("fake-acp-1".into())));
    }

    #[test]
    fn a_session_error_ends_the_turn_as_a_failure() {
        let (ev, _, log) = turn("autherr", params("all", None), None);
        if log.is_empty() {
            return;
        }
        assert!(matches!(ev.last(), Some(Event::Result { ok: false, detail: Some(d), .. }) if d.contains("please log in")), "{ev:?}");
    }

    #[test]
    fn interrupt_sends_session_cancel_and_the_turn_ends_cancelled() {
        let (ev, _, log) = turn("cancel", params("all", None), None);
        if log.is_empty() {
            return;
        }
        assert!(log.contains("session/cancel"));
        assert!(matches!(ev.last(), Some(Event::Result { ok: false, detail: Some(d), .. }) if d == "interrupted"), "{ev:?}");
    }

    #[test]
    fn a_level_mode_the_agent_does_not_advertise_refuses_the_turn() {
        let mut p = params("read", None);
        p.level_mode = Some("nope".into());
        let (ev, _, log) = turn("", p, None);
        if log.is_empty() {
            return;
        }
        assert!(!log.contains("session/prompt"), "no prompt without the mode in force: {log}");
        assert!(matches!(ev.last(), Some(Event::Result { ok: false, detail: Some(d), .. }) if d.contains("turn refused")), "{ev:?}");
    }

    #[test]
    fn a_refused_set_mode_for_the_level_refuses_the_turn_but_a_profile_mode_only_warns() {
        let (ev, _, log) = turn("modefail", params("read", None), None);
        if log.is_empty() {
            return;
        }
        assert!(!log.contains("session/prompt"), "{log}");
        assert!(matches!(ev.last(), Some(Event::Result { ok: false, detail: Some(d), .. }) if d.contains("refused the mode")), "{ev:?}");
        // the profile's own mode is a preference, not an enforcement
        let mut p = params("edits", None);
        p.level_mode = None;
        p.mode = Some("plan".into());
        let (ev, _, log) = turn("modefail", p, Some("accept"));
        assert!(log.contains("session/prompt"));
        assert!(ev.iter().any(|e| matches!(e, Event::Warning(w) if w.contains("set_mode"))));
    }

    #[test]
    fn the_level_mode_wins_over_the_profile_mode() {
        let mut p = params("read", None);
        p.mode = Some("default".into());
        let (_, _, log) = turn("", p, None);
        if log.is_empty() {
            return;
        }
        assert!(log.contains(r#""modeId":"plan""#) && !log.contains(r#""modeId":"default""#), "{log}");
    }

    #[test]
    fn an_interrupt_before_the_prompt_is_not_lost() {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1000);
        let log = std::env::temp_dir().join(format!("miso-fake-acp-{}-{}.log", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let Some(cmd) = fake_cmd("slowmode", &log) else { return };
        let (tx, rx) = channel::<String>();
        let hooks = Hooks { out: Box::new(move |l| drop(tx.send(l))), approve: None, eof: Box::new(|| {}) };
        let (mut child, ctl) = spawn(cmd, params("read", None), hooks).unwrap();
        // the session exists, set_mode is still pending: interrupt now
        loop {
            let l = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            if l.contains("fake-acp-1") {
                break;
            }
        }
        assert!(ctl.interrupt());
        let _ = child.wait();
        let ev: Vec<Event> = rx.try_iter().flat_map(|l| parse_line(&l)).collect();
        let sent = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(sent.contains("session/cancel") && !sent.contains("session/prompt"), "{sent}");
        assert!(matches!(ev.last(), Some(Event::Result { ok: false, detail: Some(d), .. }) if d == "interrupted"), "{ev:?}");
    }

    #[test]
    fn delete_and_move_are_their_own_tools_never_covered_by_an_edit_rule() {
        let req = |kind: &str| json!({"toolCall": {"title": "x", "kind": kind, "locations": [{"path": "/p/a"}]}});
        assert_eq!(describe(&req("edit")).0, "Edit");
        assert_eq!(describe(&req("delete")).0, "Delete");
        assert_eq!(describe(&req("move")).0, "Move");
        let rules = vec![crate::chat::approve::rule_for("Edit", &json!({}))];
        let (tool, input) = describe(&req("delete"));
        assert!(!crate::chat::approve::covered(&rules, &tool, &input));
        assert!(crate::chat::approve::covered(&rules, &describe(&req("edit")).0, &input));
    }
}
