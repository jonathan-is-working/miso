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

use super::{short, Approval, Asked, Event, Launch};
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
/// `chat.permissions = "ask"`: the server asks (`on-request`) and its requests go to the client.
/// Like [`APP_FLAG`], `codex exec` never sees it: it keeps `approval_policy = "never"`.
pub const ASK_FLAG: &str = "--miso-ask";

/// Answers the server's request `id` with `result`.
pub type AnswerFn = Arc<dyn Fn(&Value, Value) + Send + Sync>;

/// How long the server has to start and answer `initialize` and `thread/start`.
fn handshake() -> Duration {
    let ms = std::env::var("MISO_APP_HANDSHAKE_MS").ok().and_then(|v| v.parse().ok());
    ms.map_or(Duration::from_secs(20), Duration::from_millis)
}
/// How long a steer waits for the server's answer.
fn steer_wait() -> Duration {
    let ms = std::env::var("MISO_STEER_WAIT_MS").ok().and_then(|v| v.parse().ok());
    ms.map_or(Duration::from_secs(5), Duration::from_millis)
}

/// Whether the launch asks for the app-server and it can run it as strictly as `codex exec`: it
/// takes `-c key=value` pairs only (any other argument, `--sandbox`, `--profile`, `--add-dir`,
/// `--disable`..., has no equivalent there), and not a login by `CODEX_API_KEY` alone (`exec`
/// enables it, the app-server does not).
pub fn wanted(l: &Launch) -> bool {
    l.profile.agent == AgentKind::Codex
        && l.profile.extra_args.iter().any(|a| a == APP_FLAG)
        && only_config_args(&l.profile.extra_args)
        && !api_key_only()
}

/// The `-c` keys known to mean the same to `codex exec` and the app-server. Any other key may
/// touch permissions, the sandbox, approvals or profiles (`default_permissions`, `profile`,
/// `permissions.*`, `sandbox_workspace_write.*`...) in a way only `exec` is known to honour.
const CARRIED_KEYS: &[&str] =
    &["sandbox_mode", "approval_policy", "model_reasoning_effort", "model_reasoning_summary", "model_verbosity", "model", "service_tier"];

/// Every argument but the app-server flag is a `-c`/`--config` pair of a carried key.
fn only_config_args(extra: &[String]) -> bool {
    let carried = |pair: &str| pair.split_once('=').is_some_and(|(k, _)| CARRIED_KEYS.contains(&k.trim()));
    let mut it = extra.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            APP_FLAG | ASK_FLAG => {}
            "-c" | "--config" => {
                if !it.next().is_some_and(|p| carried(p)) {
                    return false;
                }
            }
            a if a.starts_with("--config=") => {
                if !carried(&a["--config=".len()..]) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// The only credential is the `CODEX_API_KEY` variable (no saved login in the codex home).
fn api_key_only() -> bool {
    key_without_login(std::env::var_os("CODEX_API_KEY").is_some_and(|v| !v.is_empty()), &crate::quotas::codex_home())
}

fn key_without_login(key: bool, home: &std::path::Path) -> bool {
    key && !home.join("auth.json").exists()
}

/// What the app-server needs to run one turn.
pub struct Params<'a> {
    pub exe: &'a str,
    pub cwd: &'a std::path::Path,
    pub prompt: &'a str,
    pub images: &'a [super::image::Image],
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub resume: Option<&'a str>,
    /// Arguments of the profile (`-c key=value` pairs are the ones the server takes).
    pub extra_args: &'a [String],
}

/// Why a message did not reach the turn for sure.
#[derive(Debug, Clone, PartialEq)]
pub enum SteerErr {
    /// The server refused it (or is gone): nothing was delivered.
    Refused(String),
    /// Sent, no answer yet: it may still be taken in (its echo tells).
    Unknown,
}

/// Why the app-server did not run the turn.
#[derive(Debug)]
pub enum StartErr {
    /// The turn was interrupted while the server started: nothing must run.
    Interrupted,
    Failed(String),
}

/// Sends a message (text, then its own id, echoed as the `clientId` of the user message item) to
/// the running turn (`turn/steer`) and waits for the server's answer.
pub type SteerFn = Arc<dyn Fn(&str, &str, &[super::image::Image]) -> Result<(), SteerErr> + Send + Sync>;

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

/// The value of `key` in the `-c` pairs, unquoted: the last one wins, as in codex.
fn pair<'a>(pairs: &'a [String], key: &str) -> Option<&'a str> {
    pairs.iter().rev().find_map(|p| p.strip_prefix(key)?.strip_prefix('=')).map(|v| v.trim_matches('"'))
}

/// The `input` of a turn or a steer: the words (when there are any), then the images as native
/// `localImage` items naming Miso's own copy of each.
fn input_items(text: &str, images: &[super::image::Image]) -> Value {
    let mut items = vec![];
    if !text.trim().is_empty() || images.is_empty() {
        items.push(json!({"type": "text", "text": text, "text_elements": []}));
    }
    items.extend(images.iter().map(|i| i.local_item()));
    Value::Array(items)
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

    fn steer(&self, text: &str, client_id: &str, images: &[super::image::Image]) -> Result<(), SteerErr> {
        let (thread, turn) = self.ids().ok_or_else(|| SteerErr::Refused("the turn has not started".into()))?;
        if lock(&self.stdin).is_none() {
            return Err(SteerErr::Refused("the turn is ending".into()));
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        lock(&self.waiters).insert(id, tx);
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": "turn/steer", "params": {
            "threadId": thread, "expectedTurnId": turn, "clientUserMessageId": client_id,
            "input": input_items(text, images)}}));
        let r = match rx.recv_timeout(steer_wait()) {
            Ok(r) => r.map_err(SteerErr::Refused),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(SteerErr::Unknown),
            // the server ended: the waiters were released
            Err(_) => Err(SteerErr::Refused("codex app-server stopped".into())),
        };
        lock(&self.waiters).remove(&id);
        r
    }
}

/// Starts `codex app-server`, runs the handshake and begins the turn. `out` receives the driver's
/// lines. An error (the server did not start, did not answer, refused the thread) means nothing was
/// sent to the model: the caller can run `codex exec` instead. The child's stderr is left to the caller.
pub fn start(
    p: Params,
    out: Box<dyn Fn(String) + Send>,
    interrupted: &std::sync::atomic::AtomicBool,
    registered: &dyn Fn(i32, bool),
) -> Result<(Child, SteerFn, AnswerFn), StartErr> {
    // like `codex exec`: the effort first, so that a pair of the arguments overrides it
    let mut pairs: Vec<String> = p.effort.map(|e| format!("model_reasoning_effort=\"{e}\"")).into_iter().collect();
    pairs.extend(config_pairs(p.extra_args));
    let ask = p.extra_args.iter().any(|a| a == ASK_FLAG);
    if ask {
        pairs.push("approval_policy=\"on-request\"".into());
    }
    let mut cmd = Command::new(p.exe);
    cmd.arg("app-server");
    for c in &pairs {
        cmd.args(["-c", c]);
    }
    cmd.current_dir(p.cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = cmd.spawn().map_err(|e| StartErr::Failed(e.to_string()))?;
    // known from now on: an interrupt reaches the server while it starts
    registered(child.id() as i32, true);
    let link = Arc::new(Link {
        stdin: Mutex::new(child.stdin.take()),
        ids: Mutex::new((String::new(), String::new())),
        next: AtomicU64::new(100),
        waiters: Mutex::new(HashMap::new()),
    });
    let stdout = child.stdout.take().ok_or_else(|| StartErr::Failed("no stdout".into()))?;
    let (ready_tx, ready_rx) = channel::<Result<(), String>>();
    // the sandbox and approvals of the arguments
    let setup = Setup {
        ask,
        sandbox: pair(&pairs, "sandbox_mode").map(String::from),
        approval: pair(&pairs, "approval_policy").map(String::from),
        prompt: p.prompt.to_string(),
        images: p.images.to_vec(),
        model: p.model.map(String::from),
        // the one that wins in the arguments, as for `exec`; none sent when there is none
        effort: pair(&pairs, "model_reasoning_effort").map(String::from),
        resume: p.resume.map(String::from),
    };
    let l = link.clone();
    std::thread::spawn(move || drive(l, stdout, out, ready_tx, setup));
    let deadline = std::time::Instant::now() + handshake();
    let outcome = loop {
        match ready_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(r) => break Some(r),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break Some(Err("codex app-server stopped".into())),
            Err(_) => {}
        }
        if interrupted.load(Ordering::SeqCst) || std::time::Instant::now() > deadline {
            break None;
        }
    };
    match outcome {
        Some(Ok(())) => {
            let (l, a) = (link.clone(), link.clone());
            let steer: SteerFn = Arc::new(move |t: &str, id: &str, im: &[super::image::Image]| l.steer(t, id, im));
            let answer: AnswerFn =
                Arc::new(move |id: &Value, result: Value| a.write(&json!({"jsonrpc": "2.0", "id": id, "result": result})));
            Ok((child, steer, answer))
        }
        other => {
            let stopped = interrupted.load(Ordering::SeqCst);
            let why = match other {
                Some(Err(e)) => e,
                _ => format!("no answer from codex app-server within {} ms", handshake().as_millis()),
            };
            // SAFETY: kill(2) on the process group of the child we spawned.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.wait();
            registered(child.id() as i32, false);
            link.close();
            Err(if stopped { StartErr::Interrupted } else { StartErr::Failed(why) })
        }
    }
}

struct Setup {
    ask: bool,
    sandbox: Option<String>,
    approval: Option<String>,
    prompt: String,
    images: Vec<super::image::Image>,
    model: Option<String>,
    effort: Option<String>,
    resume: Option<String>,
}

fn drive(link: Arc<Link>, stdout: std::process::ChildStdout, out: Box<dyn Fn(String) + Send>, ready: Sender<Result<(), String>>, s: Setup) {
    let mut ready = Some(ready);
    let mut finished = false;
    // the patches announced (by item id), for the approval request that only names the item
    let mut patches: HashMap<String, Value> = HashMap::new();
    // before the handshake is over an error is the caller's to handle (it falls back); later it is the turn's
    let fail = |msg: String, ready: &mut Option<Sender<Result<(), String>>>| match ready.take() {
        Some(r) => drop(r.send(Err(msg))),
        None => out(json!({"sr": "error", "message": msg}).to_string()),
    };
    link.write(&json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"clientInfo": {"name": "miso", "version": env!("CARGO_PKG_VERSION")}}}));
    let (mut usage_base, mut usage_now) = (None::<[u64; 3]>, None::<[u64; 3]>);
    let mut rd = BufReader::new(stdout);
    let mut buf = String::new();
    loop {
        buf.clear();
        match rd.read_line(&mut buf) {
            Ok(0) | Err(_) => {
                if !finished {
                    fail("codex app-server stopped".into(), &mut ready);
                }
                // whoever waits for an answer is released (their senders drop)
                lock(&link.waiters).clear();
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
                    // no `cwd`: the server runs in the folder already, and an explicit one makes codex
                    // trust it (written to the user's config) and load the project's own configuration
                    let mut p = json!({});
                    if let Some(a) = &s.approval {
                        p["approvalPolicy"] = json!(a);
                    }
                    if s.ask {
                        // the user's configuration may send approvals to an automatic reviewer
                        p["approvalsReviewer"] = json!("user");
                    }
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
                    let mut p = json!({"threadId": thread, "input": input_items(&s.prompt, &s.images)});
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
        // a request of the server: unless the user is asked, nothing is approved by anyone
        // (`codex exec` never asks either)
        if let Some(id) = m.get("id").cloned() {
            if s.ask && matches!(method, "item/commandExecution/requestApproval" | "item/fileChange/requestApproval") {
                let changes = m["params"]["itemId"].as_str().and_then(|i| patches.get(i)).cloned().unwrap_or_else(|| json!([]));
                out(json!({"sr": "approval", "id": id, "method": method, "params": m["params"], "changes": changes}).to_string());
                continue;
            }
            let mut r = json!({"jsonrpc": "2.0", "id": id});
            if matches!(method, "item/commandExecution/requestApproval" | "item/fileChange/requestApproval") {
                r["result"] = json!({"decision": "decline"});
            } else {
                r["error"] = json!({"code": -32601, "message": "not supported by miso"});
            }
            link.write(&r);
            continue;
        }
        // only the main thread's own notifications are the turn's: a subagent has threads of its own
        let (main, turn) = {
            let ids = lock(&link.ids);
            (ids.0.clone(), ids.1.clone())
        };
        let p = &m["params"];
        let patch = s.ask && p["item"]["type"] == "fileChange";
        if patch && method == "item/started" {
            if let Some(i) = p["item"]["id"].as_str() {
                patches.insert(i.to_string(), p["item"]["changes"].clone());
            }
        }
        if p["threadId"].as_str().is_some_and(|t| !main.is_empty() && t != main) {
            continue;
        }
        let other_turn = |id: &Value| id.as_str().is_some_and(|t| !turn.is_empty() && t != turn);
        match method {
            "turn/started" => {
                // the turn's id also comes from here, whichever of the two arrives first
                if let Some(t) = p["turn"]["id"].as_str() {
                    let mut ids = lock(&link.ids);
                    if ids.1.is_empty() {
                        ids.1 = t.to_string();
                    }
                }
            }
            "thread/tokenUsage/updated" => {
                // before the turn is known the usage may be the resumed thread's last turn
                if turn.is_empty() || other_turn(&p["turnId"]) {
                    continue;
                }
                let u = &m["params"]["tokenUsage"];
                let counts = |x: &Value| ["inputTokens", "outputTokens", "cachedInputTokens"].map(|k| x[k].as_u64().unwrap_or(0));
                let (total, last) = (counts(&u["total"]), counts(&u["last"]));
                // the totals cover the whole thread: this turn starts where its first call began
                usage_base.get_or_insert(std::array::from_fn(|i| total[i].saturating_sub(last[i])));
                usage_now = Some(total);
                // the last call alone is what the context holds
                out(json!({"sr": "context", "used": last[0] + last[1], "window": u["modelContextWindow"]}).to_string());
            }
            // asked about before it is applied: a call and its result rather than a report
            "item/started" | "item/completed" if patch => out(json!({"sr": "patch", "method": method, "item": p["item"]}).to_string()),
            "item/started" | "item/completed" | "error" | "warning" => out(buf.trim_end().to_string()),
            "serverRequest/resolved" if s.ask => out(buf.trim_end().to_string()),
            "turn/completed" => {
                if other_turn(&p["turn"]["id"]) {
                    continue;
                }
                if let (Some(b), Some(n)) = (usage_base, usage_now) {
                    let [input, output, cached] = std::array::from_fn(|i| n[i].saturating_sub(b[i]));
                    out(json!({"sr": "usage", "input": input, "output": output, "cached": cached}).to_string());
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
            let mut ev = vec![Event::Usage { input_tokens: v["input"].as_u64(), output_tokens: v["output"].as_u64(), cost_usd: None }];
            ev.extend(v["cached"].as_u64().map(Event::CachedInput));
            return ev;
        }
        Some("context") => return vec![Event::Context { used: v["used"].as_u64().filter(|n| *n > 0), window: v["window"].as_u64() }],
        Some("error") => {
            return vec![Event::Result { ok: false, detail: Some(short(v["message"].as_str().unwrap_or("error"), 300)), final_text: None }]
        }
        Some("approval") => {
            let params = v["params"].clone();
            let ask = if v["method"] == "item/fileChange/requestApproval" {
                Asked::Files { params, changes: v["changes"].as_array().cloned().unwrap_or_default() }
            } else {
                Asked::Command { params }
            };
            let call = v["params"]["itemId"].as_str().unwrap_or("").to_string();
            return vec![Event::Approval(Box::new(Approval { id: v["id"].clone(), call, ask, request: String::new() }))];
        }
        Some("patch") => return patch(v),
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
            } else if it["type"] == "imageView" {
                // the picture is previewed by the client; `codex exec` does not tell its path
                let path = it["path"].as_str().unwrap_or("");
                ev.push(Event::ToolCall { id, title: format!("view_image {path}"), input: json!({"path": path}) });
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
                ev.push(Event::UserText { text: text.join("\n"), id: it["clientId"].as_str().map(String::from) });
            }
            Some("imageView") => ev.push(Event::ToolResult { id, ok: true, output: String::new() }),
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
            Some("subAgentActivity") => ev.extend(sub_agent_activity(it)),
            _ => {}
        },
        "serverRequest/resolved" => ev.push(Event::ApprovalCancelled { id: p["requestId"].clone() }),
        "warning" => ev.push(Event::Warning(short(p["message"].as_str().unwrap_or("warning"), 200))),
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

/// A patch of a turn that asks: announced as a tool call naming its files, ended by its result.
fn patch(v: &Value) -> Vec<Event> {
    let it = &v["item"];
    let id = it["id"].as_str().unwrap_or("").to_string();
    let changes = it["changes"].clone();
    let paths: Vec<&str> = changes.as_array().into_iter().flatten().filter_map(|c| c["path"].as_str()).collect();
    if v["method"] == "item/started" {
        let title = short(&format!("apply_patch {}", paths.join(", ")), 140);
        vec![Event::ToolCall { id, title, input: json!({"paths": paths, "changes": changes}) }]
    } else {
        vec![Event::ToolResult { id, ok: it["status"] == "completed", output: String::new() }]
    }
}

/// How Codex 0.180 announces its subagents: one item when an agent starts, one when it ends.
/// The older `collabAgentToolCall` then only reports the wait, without naming any agent.
/// `interacted` (a message sent to an agent) changes nothing to its row.
fn sub_agent_activity(it: &Value) -> Option<Event> {
    let id = it["agentThreadId"].as_str()?.to_string();
    match it["kind"].as_str()? {
        "started" => {
            // `/root/read_file`: the name the main agent gave to the task
            let path = it["agentPath"].as_str().unwrap_or("");
            let task = path.rsplit('/').next().unwrap_or("").replace('_', " ");
            Some(Event::SubagentStart { id, name: "agent".into(), task: short(&task, 120) })
        }
        "completed" => Some(Event::SubagentEnd { id, ok: true }),
        "interrupted" => Some(Event::SubagentEnd { id, ok: false }),
        _ => None,
    }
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
    fn images_go_to_the_app_server_as_local_image_items() {
        let img = super::super::image::Image { mime: "image/png", bytes: Arc::new(vec![]), path: "/own/a.png".into() };
        let v = input_items("what word?", std::slice::from_ref(&img));
        assert_eq!(v[0]["text"], "what word?");
        assert_eq!(v[1], json!({"type": "localImage", "path": "/own/a.png"}));
        // no words: only the image, no empty text item
        assert_eq!(input_items("", &[img]).as_array().unwrap().len(), 1);
        assert_eq!(input_items("hi", &[]).as_array().unwrap().len(), 1);
    }

    #[test]
    fn the_effort_sent_with_the_turn_is_the_last_one_of_the_arguments() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // the profile's effort comes first, an argument after it wins
        let mut pairs = vec!["model_reasoning_effort=\"low\"".to_string()];
        pairs.extend(config_pairs(&a(&["-c", "model_reasoning_effort=\"high\"", APP_FLAG])));
        assert_eq!(pair(&pairs, "model_reasoning_effort"), Some("high"));
        assert_eq!(pair(&pairs[..1], "model_reasoning_effort"), Some("low"));
    }

    #[test]
    fn only_config_pairs_may_go_through_the_app_server() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(only_config_args(&a(&["-c", "model_reasoning_effort=\"low\"", "--config=model=\"x\"", APP_FLAG])));
        // a key not known to be carried identically goes to exec: permissions, profiles, sandbox details
        for bad in [
            &["--sandbox", "read-only"][..],
            &["--profile", "p"],
            &["--add-dir", "/x"],
            &["--disable", "f"],
            &["-c"],
            &["-c", "default_permissions=\":read-only\""],
            &["--config=profile=\"x\""],
            &["-c", "sandbox_workspace_write.network_access=true"],
        ] {
            assert!(!only_config_args(&a(bad)), "{bad:?}");
        }
    }

    #[test]
    fn the_last_pair_wins_as_in_codex() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let pairs = config_pairs(&a(&["-c", "sandbox_mode=\"read-only\"", "-c", "sandbox_mode=\"workspace-write\""]));
        assert_eq!(pair(&pairs, "sandbox_mode"), Some("workspace-write"));
    }

    #[test]
    fn an_api_key_alone_is_a_job_for_exec() {
        let dir = std::env::temp_dir().join(format!("miso-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(key_without_login(true, &dir));
        assert!(!key_without_login(false, &dir));
        std::fs::write(dir.join("auth.json"), "{}").unwrap();
        assert!(!key_without_login(true, &dir));
        let _ = std::fs::remove_dir_all(&dir);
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
        assert_eq!(events(user), vec![Event::UserText { text: "go left".into(), id: None }]);
        let end = r#"{"method":"turn/completed","params":{"turn":{"id":"u","status":"completed","error":null}}}"#;
        assert_eq!(events(end), vec![Event::Result { ok: true, detail: None, final_text: None }]);
        let cut = r#"{"method":"turn/completed","params":{"turn":{"id":"u","status":"interrupted","error":null}}}"#;
        assert_eq!(events(cut), vec![Event::Result { ok: false, detail: Some("interrupted".into()), final_text: None }]);
        assert_eq!(
            events(r#"{"sr":"usage","input":10,"output":2}"#),
            vec![Event::Usage { input_tokens: Some(10), output_tokens: Some(2), cost_usd: None }]
        );
        assert_eq!(
            events(r#"{"sr":"context","used":120,"window":272000}"#),
            vec![Event::Context { used: Some(120), window: Some(272_000) }]
        );
    }

    #[test]
    fn a_spawned_subagent_starts_a_row_and_a_final_state_ends_it() {
        let spawn = r#"{"method":"item/completed","params":{"item":{"type":"collabAgentToolCall","id":"x","tool":"spawnAgent","senderThreadId":"main","receiverThreadIds":["sub-1"],"prompt":"List the files","agentsStates":{"sub-1":{"status":"running","message":null}},"status":"completed"}}}"#;
        assert_eq!(events(spawn), vec![Event::SubagentStart { id: "sub-1".into(), name: "agent".into(), task: "List the files".into() }]);
        let wait = r#"{"method":"item/completed","params":{"item":{"type":"collabAgentToolCall","id":"y","tool":"wait","receiverThreadIds":["sub-1"],"agentsStates":{"sub-1":{"status":"completed","message":"3"}},"status":"completed"}}}"#;
        assert_eq!(events(wait), vec![Event::SubagentEnd { id: "sub-1".into(), ok: true }]);
    }

    /// Lines recorded from `codex app-server` 0.180.
    #[test]
    fn a_sub_agent_activity_starts_and_ends_the_row() {
        let id = "01a2aaa7-3672-7d63-880f-3a2a9643a330";
        let item = |method: &str, kind: &str| {
            events(&format!(
                r#"{{"method":"{method}","params":{{"item":{{"type":"subAgentActivity","model":null,"reasoningEffort":null,"id":"call_1","kind":"{kind}","agentThreadId":"{id}","agentPath":"/root/read_file","startedAtMs":1798159414920,"completedAtMs":1798159414920}}}}}}"#
            ))
        };
        assert_eq!(item("item/started", "started"), vec![], "the item comes twice: only its end counts");
        assert_eq!(
            item("item/completed", "started"),
            vec![Event::SubagentStart { id: id.into(), name: "agent".into(), task: "read file".into() }]
        );
        assert_eq!(item("item/completed", "interacted"), vec![]);
        assert_eq!(item("item/completed", "completed"), vec![Event::SubagentEnd { id: id.into(), ok: true }]);
        assert_eq!(item("item/completed", "interrupted"), vec![Event::SubagentEnd { id: id.into(), ok: false }]);
        let wait = r#"{"method":"item/completed","params":{"item":{"type":"collabAgentToolCall","id":"y","tool":"wait","status":"completed","receiverThreadIds":[],"prompt":null,"agentsStates":{}}}}"#;
        assert_eq!(events(wait), vec![]);
    }
}
