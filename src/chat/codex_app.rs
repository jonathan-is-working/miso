//! Codex through `codex app-server` (JSON-RPC over stdio) for the unified conversation: unlike
//! `codex exec`, it asks for approvals (`item/commandExecution/requestApproval`,
//! `item/fileChange/requestApproval`) and gives file changes as diffs.
//!
//! Verified with codex-cli 0.172.0 (schema from `codex app-server generate-json-schema`, then a
//! real turn): initialize → initialized → thread/start (or thread/resume) → turn/start; the
//! server streams `item/*` and `turn/completed` notifications, sends approval requests that wait
//! for `{decision: accept|decline|cancel}`, and exits when its stdin is closed.
//!
//! A driver thread speaks the protocol; what the conversation needs is forwarded as lines
//! (`Msg::Out`), parsed by [`parse_line`]. Lines `{"sr": …}` are the driver's own.

use super::approve::{Asker, Request};
use super::Msg;
use crate::adapters::{codex::unwrap_shell, short, Event};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

pub struct Launch<'a> {
    pub exe: &'a str,
    pub cwd: &'a std::path::Path,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub resume: Option<String>,
    /// `-c key=value` overrides of the profile
    pub config: Vec<String>,
    /// the `[chat] permissions` level
    pub permissions: &'a str,
    /// images attached to the message
    pub images: Vec<std::path::PathBuf>,
}

/// Talks to the running turn: steer it (a message sent while it works) or interrupt it.
#[derive(Clone)]
pub struct Control {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    /// thread and turn ids, known once the turn has started
    ids: Arc<Mutex<(String, String)>>,
    next: Arc<std::sync::atomic::AtomicU64>,
}

impl Control {
    fn ids(&self) -> Option<(String, String)> {
        self.ids.lock().ok().map(|g| g.clone()).filter(|(t, u)| !t.is_empty() && !u.is_empty())
    }
    fn id(&self) -> u64 {
        self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    }
    /// Add a message to the running turn (`turn/steer`). False before the turn has started.
    pub fn steer(&self, text: &str) -> bool {
        let Some((thread, turn)) = self.ids() else { return false };
        write_line(
            &self.stdin,
            &json!({"jsonrpc": "2.0", "id": self.id(), "method": "turn/steer", "params": {"threadId": thread, "expectedTurnId": turn, "input": [{"type": "text", "text": text, "text_elements": []}]}}),
        );
        true
    }
    /// Ask codex to stop the turn (`turn/interrupt`); it then completes as "interrupted".
    pub fn interrupt(&self) -> bool {
        let Some((thread, turn)) = self.ids() else { return false };
        write_line(
            &self.stdin,
            &json!({"jsonrpc": "2.0", "id": self.id(), "method": "turn/interrupt", "params": {"threadId": thread, "turnId": turn}}),
        );
        true
    }
}

/// User input items: the text, then the images (`localImage`).
fn input_items(text: &str, images: &[std::path::PathBuf]) -> Value {
    let mut v = vec![json!({"type": "text", "text": text, "text_elements": []})];
    v.extend(images.iter().map(|p| json!({"type": "localImage", "path": p.display().to_string()})));
    Value::Array(v)
}

/// Sandbox and approval policy of a permissions level: `read` never asks (read-only sandbox);
/// otherwise codex asks when it needs more (`on-request`): in the writable workspace, or, for
/// `all`, without sandbox, where miso accepts every request itself. (`never` would make codex
/// refuse what the user's own `~/.codex/rules` mark `prompt`, e.g. `git commit`: "approval
/// required by policy".) A `forbidden` rule stays forbidden.
pub fn policy(level: &str) -> (&'static str, &'static str) {
    match level {
        "read" | crate::adapters::REVIEW => ("read-only", "never"),
        "all" => ("danger-full-access", "on-request"),
        _ => ("workspace-write", "on-request"),
    }
}

/// `-c` pairs of a profile's extra arguments (the only ones `app-server` accepts).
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

/// Start `codex app-server` and its driver. The child's stderr is left for the caller.
pub fn spawn(l: Launch, gen: u64, tx: Sender<Msg>) -> std::io::Result<(Child, Control)> {
    let mut cmd = Command::new(l.exe);
    cmd.arg("app-server");
    for c in &l.config {
        cmd.args(["-c", c]);
    }
    cmd.current_dir(l.cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = cmd.spawn()?;
    let stdin = Arc::new(Mutex::new(child.stdin.take()));
    let stdout = child.stdout.take().expect("piped stdout");
    let cwd = l.cwd.display().to_string();
    let (sandbox, approval) = policy(l.permissions);
    let (sandbox, approval) = (sandbox.to_string(), approval.to_string());
    // `all`: nothing is asked to the user, every request is accepted
    let accept_all = l.permissions == "all";
    let (prompt, model, effort, resume, images) = (l.prompt, l.model, l.effort, l.resume, l.images);
    let ctl = Control {
        stdin: stdin.clone(),
        ids: Arc::new(Mutex::new((String::new(), String::new()))),
        next: Arc::new(std::sync::atomic::AtomicU64::new(100)),
    };
    let ids = ctl.ids.clone();
    std::thread::spawn(move || {
        let out = |line: String| {
            let _ = tx.send(Msg::Out(gen, line));
        };
        let send = |v: Value| write_line(&stdin, &v);
        send(
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"clientInfo": {"name": "miso", "version": env!("CARGO_PKG_VERSION")}}}),
        );
        let mut usage_base: Option<(u64, u64)> = None;
        let mut usage_now: Option<(u64, u64)> = None;
        let mut changes: HashMap<String, Vec<String>> = HashMap::new();
        let mut rd = BufReader::new(stdout);
        let mut buf = String::new();
        loop {
            buf.clear();
            match rd.read_line(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(m) = serde_json::from_str::<Value>(buf.trim_end()) else { continue };
            let method = m["method"].as_str().unwrap_or("");
            // answers to our requests
            if method.is_empty() {
                if let Some(e) = m.get("error") {
                    let msg = e["message"].as_str().unwrap_or("codex app-server error");
                    if m["id"].as_u64().is_some_and(|i| i >= 100) {
                        // a steer or an interrupt that came too late: not fatal
                        out(json!({"sr": "warning", "message": msg}).to_string());
                    } else {
                        out(json!({"sr": "error", "message": msg}).to_string());
                        close(&stdin);
                    }
                    continue;
                }
                match m["id"].as_u64() {
                    Some(0) => {
                        send(json!({"jsonrpc": "2.0", "method": "initialized"}));
                        let mut p = json!({"cwd": cwd, "sandbox": sandbox, "approvalPolicy": approval});
                        if let Some(mo) = &model {
                            p["model"] = json!(mo);
                        }
                        let (meth, p) = match &resume {
                            Some(id) => {
                                p["threadId"] = json!(id);
                                ("thread/resume", p)
                            }
                            None => ("thread/start", p),
                        };
                        send(json!({"jsonrpc": "2.0", "id": 1, "method": meth, "params": p}));
                    }
                    Some(2) => {
                        if let (Some(t), Ok(mut g)) = (m["result"]["turn"]["id"].as_str(), ids.lock()) {
                            g.1 = t.to_string();
                        }
                    }
                    Some(1) => {
                        let r = &m["result"];
                        let thread = r["thread"]["id"].as_str().unwrap_or("").to_string();
                        out(json!({"sr": "session", "id": thread}).to_string());
                        if let Some(mo) = r["model"].as_str() {
                            out(json!({"sr": "model", "model": mo}).to_string());
                        }
                        if let Ok(mut g) = ids.lock() {
                            g.0 = thread.clone();
                        }
                        let mut p = json!({"threadId": thread, "input": input_items(&prompt, &images)});
                        if let Some(e) = &effort {
                            p["effort"] = json!(e);
                        }
                        send(json!({"jsonrpc": "2.0", "id": 2, "method": "turn/start", "params": p}));
                    }
                    _ => {}
                }
                continue;
            }
            // requests from the server: approvals go to the user
            if let Some(id) = m.get("id").cloned() {
                let p = &m["params"];
                let (tool, input) = match method {
                    "item/commandExecution/requestApproval" => (
                        "Bash",
                        json!({"command": unwrap_shell(p["command"].as_str().unwrap_or("")), "description": p["reason"].as_str().unwrap_or("")}),
                    ),
                    "item/fileChange/requestApproval" => {
                        let files = changes.get(p["itemId"].as_str().unwrap_or("")).cloned().unwrap_or_default();
                        ("Edit", json!({"file_path": files.join(", "), "description": p["reason"].as_str().unwrap_or("")}))
                    }
                    _ => {
                        // not supported here (user input, elicitation…): refuse politely
                        send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "not supported by miso"}}));
                        continue;
                    }
                };
                if accept_all {
                    send(json!({"jsonrpc": "2.0", "id": id, "result": {"decision": "accept"}}));
                    continue;
                }
                let (rtx, rrx) = channel::<Value>();
                let _ = tx.send(Msg::Approval(Request { tool: tool.into(), input, reply: rtx, asker: Asker::Codex }));
                let stdin = stdin.clone();
                std::thread::spawn(move || {
                    let decision = rrx.recv().unwrap_or_else(|_| json!({"decision": "decline"}));
                    write_line(&stdin, &json!({"jsonrpc": "2.0", "id": id, "result": decision}));
                });
                continue;
            }
            match method {
                "item/started" if m["params"]["item"]["type"] == "fileChange" => {
                    let it = &m["params"]["item"];
                    let files =
                        it["changes"].as_array().into_iter().flatten().filter_map(|c| c["path"].as_str().map(String::from)).collect();
                    changes.insert(it["id"].as_str().unwrap_or("").to_string(), files);
                }
                "thread/tokenUsage/updated" => {
                    let u = &m["params"]["tokenUsage"];
                    let pair = |x: &Value| (x["inputTokens"].as_u64().unwrap_or(0), x["outputTokens"].as_u64().unwrap_or(0));
                    let (total, last) = (pair(&u["total"]), pair(&u["last"]));
                    // the totals cover the whole thread: this turn starts where the first update's
                    // own call began
                    usage_base.get_or_insert((total.0.saturating_sub(last.0), total.1.saturating_sub(last.1)));
                    usage_now = Some(total);
                    out(json!({"sr": "context", "used": u["last"]["totalTokens"], "window": u["modelContextWindow"]}).to_string());
                }
                "turn/completed" => {
                    if let (Some(b), Some(n)) = (usage_base, usage_now) {
                        out(json!({"sr": "usage", "input": n.0.saturating_sub(b.0), "output": n.1.saturating_sub(b.1)}).to_string());
                    }
                }
                _ => {}
            }
            out(buf.trim_end().to_string());
            if method == "turn/completed" {
                // the turn is over: closing stdin ends the server
                close(&stdin);
            }
        }
        let _ = tx.send(Msg::Eof(gen));
    });
    Ok((child, ctl))
}

/// Compact a codex thread (`thread/compact/start`), outside any turn. Blocks until codex says
/// it is done (`thread/compacted`), at most 10 minutes.
pub fn compact(exe: &str, cwd: &std::path::Path, thread: &str, config: &[String]) -> Result<(), String> {
    let mut cmd = Command::new(exe);
    cmd.arg("app-server");
    for c in config {
        cmd.args(["-c", c]);
    }
    let mut child = cmd
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    let stdin = Mutex::new(child.stdin.take());
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = channel::<Result<(), String>>();
    let thread = thread.to_string();
    let cwd = cwd.display().to_string();
    std::thread::spawn(move || {
        let send = |v: Value| write_line(&stdin, &v);
        send(
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"clientInfo": {"name": "miso", "version": env!("CARGO_PKG_VERSION")}}}),
        );
        let mut rd = BufReader::new(stdout);
        let mut buf = String::new();
        let r = loop {
            buf.clear();
            if matches!(rd.read_line(&mut buf), Ok(0) | Err(_)) {
                break Err("codex app-server stopped".to_string());
            }
            let Ok(m) = serde_json::from_str::<Value>(buf.trim_end()) else { continue };
            if let Some(e) = m.get("error") {
                break Err(e["message"].as_str().unwrap_or("error").to_string());
            }
            match (m["id"].as_u64(), m["method"].as_str()) {
                (Some(0), None) => {
                    send(json!({"jsonrpc": "2.0", "method": "initialized"}));
                    send(json!({"jsonrpc": "2.0", "id": 1, "method": "thread/resume", "params": {"threadId": thread, "cwd": cwd}}));
                }
                (Some(1), None) => {
                    send(json!({"jsonrpc": "2.0", "id": 2, "method": "thread/compact/start", "params": {"threadId": thread}}))
                }
                (_, Some("thread/compacted")) => break Ok(()),
                (_, Some("turn/completed")) if m["params"]["turn"]["status"] != "completed" => break Err("compaction failed".into()),
                (_, Some("turn/completed")) => break Ok(()),
                _ => {}
            }
        };
        close(&stdin);
        let _ = tx.send(r);
    });
    let r = rx.recv_timeout(std::time::Duration::from_secs(600)).unwrap_or_else(|_| Err("no answer from codex after 10 minutes".into()));
    let _ = child.kill();
    let _ = child.wait();
    r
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

/// Events of one line from the driver.
pub fn parse_line(line: &str) -> Vec<Event> {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![] };
    let mut ev = vec![];
    match v["sr"].as_str() {
        Some("session") => return vec![Event::Session(v["id"].as_str().unwrap_or("").into())],
        Some("model") => return vec![Event::Model(v["model"].as_str().unwrap_or("").into())],
        Some("usage") => {
            return vec![Event::Usage { input_tokens: v["input"].as_u64(), output_tokens: v["output"].as_u64(), cost_usd: None }]
        }
        Some("error") => {
            return vec![Event::Result { ok: false, detail: Some(short(v["message"].as_str().unwrap_or("error"), 300)), final_text: None }]
        }
        Some("warning") => return vec![Event::Warning(short(v["message"].as_str().unwrap_or("warning"), 200))],
        Some("context") => return vec![Event::Context { used: v["used"].as_u64(), window: v["window"].as_u64() }],
        _ => {}
    }
    let p = &v["params"];
    let it = &p["item"];
    let id = it["id"].as_str().unwrap_or("").to_string();
    match v["method"].as_str().unwrap_or("") {
        "item/started" => match it["type"].as_str() {
            Some("commandExecution") => ev.push(Event::ToolCall {
                id,
                title: format!("Shell {}", short(&unwrap_shell(it["command"].as_str().unwrap_or("")), 140)),
                input: Value::Null,
            }),
            Some("fileChange") => {
                let files: Vec<&str> = it["changes"].as_array().into_iter().flatten().filter_map(|c| c["path"].as_str()).collect();
                ev.push(Event::ToolCall { id, title: format!("Edit {}", short(&files.join(", "), 140)), input: json!({"paths": files}) });
            }
            Some("mcpToolCall") => ev.push(Event::ToolCall {
                id,
                title: format!("MCP {}.{}", it["server"].as_str().unwrap_or("?"), it["tool"].as_str().unwrap_or("?")),
                input: Value::Null,
            }),
            Some("webSearch") => ev.push(Event::ToolCall {
                id,
                title: format!("Search {}", short(it["query"].as_str().unwrap_or(""), 120)),
                input: Value::Null,
            }),
            _ => {}
        },
        "item/completed" => match it["type"].as_str() {
            Some("agentMessage") => {
                if let Some(t) = it["text"].as_str().filter(|t| !t.is_empty()) {
                    ev.push(Event::Text(t.into()));
                }
            }
            Some("commandExecution") => {
                let ok = it["status"] == "completed" && it["exitCode"].as_i64().is_none_or(|c| c == 0);
                let mut output = it["aggregatedOutput"].as_str().unwrap_or("").to_string();
                if !ok && output.trim().is_empty() {
                    output = match it["status"].as_str() {
                        Some("declined") => "declined by you".into(),
                        s => format!(
                            "{} (exit code {})",
                            s.unwrap_or("failed"),
                            it["exitCode"].as_i64().map(|c| c.to_string()).unwrap_or("?".into())
                        ),
                    };
                }
                ev.push(Event::ToolResult { id, ok, output });
            }
            Some("fileChange") => {
                let ok = it["status"] == "completed";
                let diffs: Vec<&str> = it["changes"].as_array().into_iter().flatten().filter_map(|c| c["diff"].as_str()).collect();
                let output = if ok { diffs.join("\n") } else { it["status"].as_str().unwrap_or("failed").to_string() };
                ev.push(Event::ToolResult { id, ok, output });
            }
            Some("mcpToolCall") | Some("webSearch") => {
                ev.push(Event::ToolResult { id, ok: it["status"] != "failed", output: String::new() })
            }
            _ => {}
        },
        "turn/plan/updated" => ev.push(Event::Plan(
            p["plan"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|x| {
                    let st = match x["status"].as_str() {
                        Some("inProgress") => "in_progress",
                        Some("completed") => "completed",
                        _ => "pending",
                    };
                    (st.to_string(), x["step"].as_str().unwrap_or("").to_string())
                })
                .collect(),
        )),
        "item/agentMessage/delta" => {
            if let Some(d) = p["delta"].as_str() {
                ev.push(Event::TextDelta(d.into()));
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies() {
        assert_eq!(policy("all"), ("danger-full-access", "on-request"));
        assert_eq!(policy("read"), ("read-only", "never"));
        assert_eq!(policy("edits"), ("workspace-write", "on-request"));
    }

    #[test]
    fn parses_real_notifications() {
        // shapes captured from codex-cli 0.172.0
        let started = r#"{"method":"item/started","params":{"item":{"type":"commandExecution","id":"exec-1","command":"/bin/zsh -lc 'go version'","status":"inProgress"},"threadId":"t","turnId":"u"}}"#;
        assert_eq!(
            parse_line(started),
            vec![Event::ToolCall { id: "exec-1".into(), title: "Shell go version".into(), input: Value::Null }]
        );
        let done = r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","id":"exec-1","status":"completed","aggregatedOutput":"go version go1.27.3\n","exitCode":0}}}"#;
        assert_eq!(parse_line(done), vec![Event::ToolResult { id: "exec-1".into(), ok: true, output: "go version go1.27.3\n".into() }]);
        let msg = r#"{"method":"item/completed","params":{"item":{"type":"agentMessage","id":"m","text":"Installed Go version is `go1.27.3`.","phase":"final_answer"}}}"#;
        assert_eq!(parse_line(msg), vec![Event::Text("Installed Go version is `go1.27.3`.".into())]);
        let fc = r#"{"method":"item/completed","params":{"item":{"type":"fileChange","id":"f","status":"completed","changes":[{"path":"a.txt","kind":{"type":"update"},"diff":"@@ -1 +1 @@\n-a\n+b\n"}]}}}"#;
        assert!(matches!(&parse_line(fc)[0], Event::ToolResult { ok: true, output, .. } if output.contains("@@")));
        let end = r#"{"method":"turn/completed","params":{"turn":{"id":"u","status":"completed","error":null}}}"#;
        assert_eq!(parse_line(end), vec![Event::Result { ok: true, detail: None, final_text: None }]);
        assert_eq!(
            parse_line(r#"{"sr":"usage","input":21216,"output":21}"#),
            vec![Event::Usage { input_tokens: Some(21216), output_tokens: Some(21), cost_usd: None }]
        );
        assert_eq!(policy("read"), ("read-only", "never"));
        let plan = r#"{"method":"turn/plan/updated","params":{"threadId":"t","turnId":"u","plan":[{"step":"read","status":"completed"},{"step":"fix","status":"inProgress"}]}}"#;
        assert_eq!(parse_line(plan), vec![Event::Plan(vec![("completed".into(), "read".into()), ("in_progress".into(), "fix".into())])]);
        assert_eq!(
            parse_line(r#"{"sr":"context","used":30000,"window":272000}"#),
            vec![Event::Context { used: Some(30000), window: Some(272000) }]
        );
        let items = input_items("hi", &["/tmp/a.png".into()]);
        assert_eq!(items[1], json!({"type": "localImage", "path": "/tmp/a.png"}));
        assert_eq!(config_pairs(&["-c".into(), "x=1".into(), "--json".into()]), ["x=1"]);
    }
}
