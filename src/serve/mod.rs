//! `miso serve`: a Codex-compatible app-server (JSON-RPC over WebSocket, one message per text
//! frame) backed by Miso's router, so that the stock Codex TUI (`codex --remote ws://...`) is
//! the front-end while the turns are executed by the claude / codex / agy CLIs.
//!
//! Limits: approvals are forwarded only with `chat.permissions = "ask"` (see [`approvals`]), screens
//! other than the conversation (plugins, skills, apps...) answer an error or an empty list.
//! At the fusion tiers a turn is followed by the review chain of `miso run` (see `turn`).

pub mod agents;
mod approvals;
pub mod codex_watch;
mod dashboard;
pub mod exec;
mod follow;
pub mod handoff;
pub mod history;
pub mod live;
pub mod models;
pub mod subagent;
pub mod translate;
pub mod turn;
pub mod udiff;
pub mod ui;
pub mod usage;

use crate::adapters::{short as adapters_short, Event};
use crate::registry::{AgentKind, Config};
use crate::worktree;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tungstenite::Message;

type Rpc = Result<Value, (i64, String)>;

/// The Codex release whose app-server protocol this follows.
const CODEX_PROTOCOL: &str = "0.179.0";
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
/// Separates, in the message of an `Rpc` error, the text from the JSON `data` of the error.
const ERROR_DATA: char = '\u{1f}';

/// One conversation of the client.
struct Thread {
    cwd: PathBuf,
    /// Last model id the client chose (`miso-high`, a profile id...).
    model: Option<String>,
    /// Reasoning level the client chose with it (not kept on disk: the client sends it every turn).
    effort: Option<String>,
    /// The hidden helper thread that only asks for a title.
    title_helper: bool,
    /// Native session id per agent, so that a follow-up resumes.
    sessions: [Option<String>; 4],
    holder: Option<AgentKind>,
    /// Id of the configuration that answered last, and the tokens of that turn (kept on disk with the thread).
    last_profile: Option<String>,
    ctx_tokens: Option<u64>,
    /// How many of `turns` each agent's native session knows (while a turn runs, that turn
    /// included as soon as the agent has it).
    seen: [usize; 4],
    /// The size of each agent's context, as its CLI last told.
    contexts: [Option<history::AgentContext>; 4],
    /// When the last answer ended: the prompt cache of the agent holding the thread dates from then.
    answered: u64,
    running: Option<Arc<exec::Running>>,
    name: Option<String>,
    created: u64,
    updated: u64,
    warned: [bool; 4],
    /// Never kept on disk (the hidden title helper, `ephemeral` threads).
    ephemeral: bool,
    /// The turns so far, with their items (kept on disk after each turn).
    turns: Vec<Value>,
    preview: String,
}

impl Thread {
    /// Keeps what `agent` said of its context (what it did not say stays as it was).
    fn note_context(&mut self, agent: AgentKind, used: Option<u64>, window: Option<u64>) {
        let c = self.contexts[agent as usize].get_or_insert_with(Default::default);
        c.used = used.or(c.used);
        c.window = window.or(c.window);
    }

    fn stored(&self, id: &str) -> history::Stored {
        history::Stored {
            id: id.into(),
            cwd: self.cwd.display().to_string(),
            name: self.name.clone(),
            model: self.model.clone(),
            created: self.created,
            updated: self.updated,
            preview: self.preview.clone(),
            sessions: self.sessions.to_vec(),
            holder: self.holder,
            last_profile: self.last_profile.clone(),
            ctx_tokens: self.ctx_tokens,
            seen: self.seen.to_vec(),
            contexts: self.contexts.to_vec(),
            answered: self.answered,
            turns: self.turns.clone(),
        }
    }

    fn from_stored(s: history::Stored) -> Thread {
        let mut sessions: [Option<String>; 4] = Default::default();
        for (slot, v) in sessions.iter_mut().zip(s.sessions) {
            *slot = v;
        }
        let mut seen = [0; 4];
        match s.holder {
            // kept before this was counted: the agent that answered last has the conversation
            Some(h) if s.seen.is_empty() => seen[h as usize] = s.turns.len(),
            _ => seen.iter_mut().zip(&s.seen).for_each(|(slot, v)| *slot = (*v).min(s.turns.len())),
        }
        Thread {
            cwd: PathBuf::from(s.cwd),
            model: s.model,
            effort: None,
            title_helper: false,
            sessions,
            holder: s.holder,
            last_profile: s.last_profile,
            ctx_tokens: s.ctx_tokens,
            seen,
            contexts: std::array::from_fn(|i| s.contexts.get(i).copied().flatten()),
            answered: if s.answered > 0 { s.answered } else { s.updated },
            running: None,
            name: s.name,
            created: s.created,
            updated: s.updated,
            warned: [false; 4],
            ephemeral: false,
            turns: s.turns,
            preview: s.preview,
        }
    }
}

/// What the usage display follows: the agent that served the last turn.
#[derive(Default)]
struct UsageState {
    agent: Option<(AgentKind, Option<String>)>,
    /// Rate-limit windows the agents reported during their turns.
    events: HashMap<usize, Vec<crate::adapters::LimitWindow>>,
}

pub struct Shared {
    /// Reviewer passes whose guard check (what a read-only reviewer wrote is put back) is pending or running.
    guarding: std::sync::atomic::AtomicUsize,
    /// Repositories with a reviewed turn running.
    repos: Mutex<std::collections::HashSet<PathBuf>>,
    /// Turns running now (the shutdown waits for them).
    active: std::sync::atomic::AtomicUsize,
    /// Bearer token every connection must present (the client sends it with `--remote-auth-token-env`).
    token: String,
    usage: Mutex<UsageState>,
    cfg: Config,
    cwd: PathBuf,
    state_dir: PathBuf,
    threads: Mutex<HashMap<String, Thread>>,
    /// The subagents running now.
    children: follow::Children,
    /// `config/batchWrite` edits, kept in memory only (never written to a Codex config).
    trusted: Mutex<Vec<String>>,
    seq: AtomicU64,
    stop: AtomicBool,
}

/// A started server.
pub struct Server {
    pub addr: SocketAddr,
    shared: Arc<Shared>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    /// Binds `listen` (`ws://127.0.0.1:PORT`, port 0 = a free one) and serves in a thread.
    pub fn start(cfg: Config, listen: &str, cwd: PathBuf, state_dir: PathBuf, token: String) -> Result<Server, String> {
        let hostport = listen.strip_prefix("ws://").unwrap_or(listen);
        let listener = TcpListener::bind(hostport).map_err(|e| format!("cannot listen on {hostport}: {e}"))?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let _ = crate::private::dir(&state_dir);
        // what an earlier version wrote open to other users
        crate::private::tighten(&state_dir);
        let shared = Arc::new(Shared {
            repos: Mutex::new(Default::default()),
            guarding: Default::default(),
            active: Default::default(),
            token,
            usage: Mutex::new(UsageState::default()),
            cfg,
            cwd,
            state_dir,
            threads: Mutex::new(HashMap::new()),
            children: Default::default(),
            trusted: Mutex::new(vec![]),
            seq: AtomicU64::new(1),
            stop: AtomicBool::new(false),
        });
        let sh = shared.clone();
        let handle = std::thread::spawn(move || accept_loop(listener, sh));
        Ok(Server { addr, shared, handle: Some(handle) })
    }

    /// Serves until `stop` (or forever for `miso serve`).
    pub fn wait(mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    /// Stops accepting, stops the running agents and waits for their turns to end.
    pub fn stop(&self) {
        shutdown(&self.shared);
    }

    /// What a signal handler needs to shut the server down.
    pub fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }
}

/// Orderly end: SIGINT to every agent group at once, then the turns get the grace (and a second)
/// to finish what they do, the reviewers' guard checks included, then survivors are killed.
pub fn shutdown(sh: &Arc<Shared>) {
    sh.stop.store(true, Ordering::SeqCst);
    let runs: Vec<Arc<exec::Running>> = lock(&sh.threads).values().filter_map(|t| t.running.clone()).collect();
    for r in &runs {
        r.stop();
    }
    let wait = |limit: Duration| {
        let end = std::time::Instant::now() + limit;
        while sh.active.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(40));
        }
    };
    wait(exec::GRACE + Duration::from_secs(1));
    for r in &runs {
        r.kill();
    }
    wait(Duration::from_secs(2));
    // a killed reviewer may have written: its guard check (a snapshot of the tree, `git add -A`)
    // is not a part of the kill deadline, a big repository can take a while
    if sh.guarding.load(Ordering::SeqCst) > 0 {
        eprintln!("miso serve: checking reviewer changes…");
        let end = std::time::Instant::now() + GUARD_WAIT;
        while sh.guarding.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(40));
        }
        wait(Duration::from_secs(2));
    }
    // the worktrees made for conversations that never had a turn
    let unused: Vec<(String, PathBuf)> = lock(&sh.threads)
        .iter()
        .filter(|(_, t)| t.turns.is_empty() && t.running.is_none())
        .map(|(id, t)| (id.clone(), t.cwd.clone()))
        .collect();
    for (id, cwd) in unused {
        worktree::cleanup(&worktrees(sh), &cwd, &id);
    }
}

/// Where Miso's git worktrees are: next to the server's state folder.
fn worktrees(sh: &Shared) -> PathBuf {
    worktree::home(sh.state_dir.parent().unwrap_or(&sh.state_dir))
}

/// A conversation whose worktree was removed must not run anywhere else.
fn worktree_gone(sh: &Shared, cwd: &Path) -> Result<(), (i64, String)> {
    if !worktree::removed(&worktrees(sh), cwd) {
        return Ok(());
    }
    Err((INVALID_PARAMS, format!("the git worktree of this conversation was removed ({}): start a new conversation", cwd.display())))
}

/// The longest the shutdown waits for the guard checks of killed reviewers.
const GUARD_WAIT: Duration = Duration::from_secs(30);

/// A reviewer pass (and its guard check) in progress, for the shutdown.
pub(crate) struct GuardingPass<'a>(&'a Shared);

impl<'a> GuardingPass<'a> {
    pub(crate) fn new(sh: &'a Shared) -> GuardingPass<'a> {
        sh.guarding.fetch_add(1, Ordering::SeqCst);
        GuardingPass(sh)
    }
}

impl Drop for GuardingPass<'_> {
    fn drop(&mut self) {
        self.0.guarding.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Counts a running turn for the shutdown.
struct ActiveTurn(Arc<Shared>);

impl ActiveTurn {
    fn new(sh: &Arc<Shared>) -> ActiveTurn {
        sh.active.fetch_add(1, Ordering::SeqCst);
        ActiveTurn(sh.clone())
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept_loop(listener: TcpListener, sh: Arc<Shared>) {
    while !sh.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let sh = sh.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_nonblocking(false);
                    connection(stream, sh);
                });
            }
            Err(_) => std::thread::sleep(Duration::from_millis(30)),
        }
    }
}

fn connection(stream: TcpStream, sh: Arc<Shared>) {
    // the real server does not echo the compression header: traffic stays plain text
    let token = sh.token.clone();
    let Ok(mut ws) =
        tungstenite::accept_hdr(stream, move |req: &tungstenite::handshake::server::Request, resp| check_handshake(req, resp, &token))
    else {
        return;
    };
    let _ = ws.get_mut().set_read_timeout(Some(Duration::from_millis(25)));
    // whatever way this connection ends, what it has not approved is refused
    let _client = approvals::Connection::enter();
    let (tx, rx): (Sender<Value>, Receiver<Value>) = channel();
    // the steers of this connection, answered one after the other (they wait for the agent) off
    // this thread, so that events and an interrupt are not held back
    let (steers, steer_rx) = channel::<(Value, Value)>();
    {
        let (sh, tx) = (sh.clone(), tx.clone());
        std::thread::spawn(move || {
            for (id, params) in steer_rx {
                let _ = tx.send(rpc_reply(&id, dispatch(&sh, &tx, "turn/steer", &params)));
            }
        });
    }
    loop {
        while let Ok(v) = rx.try_recv() {
            trace(&sh, "s2c", &v);
            if ws.send(Message::text(v.to_string())).is_err() {
                return;
            }
        }
        if sh.stop.load(Ordering::SeqCst) {
            let _ = ws.close(None);
            return;
        }
        match ws.read() {
            Ok(Message::Text(t)) => {
                if let Ok(v) = serde_json::from_str::<Value>(t.as_str()) {
                    trace(&sh, "c2s", &v);
                    handle_message(&sh, &tx, &steers, v);
                }
            }
            Ok(Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
    }
}

type Denied = tungstenite::handshake::server::ErrorResponse;

/// A browser page can reach a loopback port: refuse every handshake that carries an `Origin`
/// (the Codex client sends none) and every one without the run's bearer token.
fn check_handshake(
    req: &tungstenite::handshake::server::Request,
    resp: tungstenite::handshake::server::Response,
    token: &str,
) -> Result<tungstenite::handshake::server::Response, Denied> {
    let deny = |code: u16, why: &str| -> Denied {
        let mut r = tungstenite::http::Response::new(Some(why.to_string()));
        *r.status_mut() = tungstenite::http::StatusCode::from_u16(code).unwrap_or(tungstenite::http::StatusCode::FORBIDDEN);
        r
    };
    if req.headers().contains_key("origin") {
        return Err(deny(403, "browser origins are refused"));
    }
    let given = req.headers().get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
    if !token_ok(given, token) {
        return Err(deny(401, "missing or wrong token"));
    }
    Ok(resp)
}

/// Comparison that does not stop at the first differing byte.
fn token_ok(given: &str, token: &str) -> bool {
    let (a, b) = (given.as_bytes(), token.as_bytes());
    !token.is_empty() && a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// A random token for one run (`MISO_SERVE_TOKEN` overrides it).
pub fn new_token() -> String {
    if let Some(t) = std::env::var("MISO_SERVE_TOKEN").ok().filter(|t| !t.is_empty()) {
        return t;
    }
    let mut buf = [0u8; 24];
    let ok = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut buf)).is_ok();
    if !ok {
        // no entropy source: derive something unguessable enough from the clock and the pid
        let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        buf[..16].copy_from_slice(&ns.to_le_bytes());
        buf[16..20].copy_from_slice(&std::process::id().to_le_bytes());
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn handle_message(sh: &Arc<Shared>, tx: &Sender<Value>, steers: &Sender<(Value, Value)>, v: Value) {
    let Some(method) = v["method"].as_str() else { return approvals::answer(&v) };
    // a notification (initialized...) has no id
    let Some(id) = v.get("id").cloned() else { return };
    if method == "account/rateLimits/read" {
        // reading a quota can take seconds (`claude -p /usage`): answered from a thread
        let (sh, tx) = (sh.clone(), tx.clone());
        let all = v["params"]["threadId"].as_str() == Some(usage::ALL_PROVIDERS);
        let refresh = v["params"]["threadId"].as_str() == Some(crate::refresh::MARKER);
        let dashboard = v["params"]["threadId"].as_str() == Some(dashboard::MARKER);
        std::thread::spawn(move || {
            let result = if refresh {
                refresh_models(&sh)
            } else if all {
                usage::providers_result(provider_buckets(&sh))
            } else if dashboard {
                dashboard_result(&sh)
            } else {
                usage::read_result(rate_limits(&sh))
            };
            let _ = tx.send(json!({"id": id, "result": result}));
        });
        return;
    }
    if method == "turn/steer" {
        let _ = steers.send((id, v["params"].clone()));
        return;
    }
    // a reply that describes running subagents is queued before their next notification
    let _order = matches!(method, "thread/read" | "thread/resume" | "thread/list").then(|| sh.children.order());
    let reply = rpc_reply(&id, dispatch(sh, tx, method, &v["params"]));
    let _ = tx.send(reply);
}

/// The JSON-RPC answer to request `id`.
fn rpc_reply(id: &Value, r: Rpc) -> Value {
    match r {
        Ok(result) => json!({"id": id, "result": result}),
        Err((code, message)) => match message.split_once(ERROR_DATA) {
            Some((message, data)) => {
                json!({"id": id, "error": {"code": code, "message": message, "data": serde_json::from_str::<Value>(data).unwrap_or(Value::Null)}})
            }
            None => json!({"id": id, "error": {"code": code, "message": message}}),
        },
    }
}

/// The answer to `/refresh-models`: the refresh report as one bucket per block (`limitName` is
/// "title\nnotes", the client draws it as a history cell).
fn refresh_models(sh: &Shared) -> Value {
    let buckets: Vec<Value> = crate::refresh::run_real(&sh.cfg)
        .into_iter()
        .enumerate()
        .map(|(i, b)| usage::bucket(&format!("refresh:{i:02}"), &b.title, &b.notes.join(" · "), &[], &[]))
        .collect();
    usage::providers_result(buckets)
}

/// `MISO_SERVE_TRACE=1`: every frame, in both directions, goes to `serve-trace.jsonl`.
fn trace(sh: &Shared, dir: &str, v: &Value) {
    if std::env::var_os("MISO_SERVE_TRACE").is_none() {
        return;
    }
    if let Ok(mut f) = crate::private::append(&sh.state_dir.join("serve-trace.jsonl")) {
        let _ = writeln!(f, "{}", json!({"dir": dir, "msg": v}));
    }
}

fn debug_log(sh: &Shared, line: &str) {
    if let Ok(mut f) = crate::private::append(&sh.state_dir.join("serve-debug.log")) {
        let _ = writeln!(f, "{line}");
    }
}

/// A UUID (version 7 layout: millisecond clock, then a counter and the process id).
fn new_id(sh: &Shared) -> String {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let n = sh.seq.fetch_add(1, Ordering::SeqCst);
    let rnd = (std::process::id() as u64) << 20 ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!(
        "{:08x}-{:04x}-7{:03x}-{:04x}-{:012x}",
        ms >> 16,
        ms & 0xffff,
        (rnd >> 48) & 0xfff,
        0x8000 | ((rnd >> 32) & 0x3fff),
        rnd & 0xffff_ffff_ffff
    )
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The model the client shows for a thread that did not choose one.
fn default_model(sh: &Shared) -> String {
    saved_default(sh, "model").unwrap_or_else(|| format!("miso-{}", crate::fusion::Tier::from_config(&sh.cfg.routing)))
}

/// The model or level the client saved as its default (`Enter` in its picker writes `model` and
/// `model_reasoning_effort` with `config/batchWrite`); kept in `defaults.json` of the state folder.
pub(crate) fn saved_default(sh: &Shared, key: &str) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(sh.state_dir.join("defaults.json")).ok()?).ok()?;
    v[key].as_str().filter(|s| !s.is_empty()).map(String::from)
}

fn save_default(sh: &Shared, key: &str, value: &Value) {
    let path = sh.state_dir.join("defaults.json");
    let mut v: Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}));
    v[key] = value.clone();
    let _ = crate::private::write_via(&path.with_extension("tmp"), &path, v.to_string().as_bytes());
}

/// The level shown for a thread: its own, else the saved default, else `medium`.
fn effort_of(sh: &Shared, t: Option<&Thread>) -> String {
    t.and_then(|t| t.effort.clone()).or_else(|| saved_default(sh, "model_reasoning_effort")).unwrap_or_else(|| "medium".into())
}

pub fn model_list(cfg: &Config, default: &str) -> Value {
    let cat = (cfg.routing.catalog != "off").then(|| crate::catalog::load(cfg, false));
    models::entries(cfg, default, cat.as_ref())
}

fn config_json(sh: &Shared, cwd: Option<&str>) -> Value {
    let mut projects = serde_json::Map::new();
    // Miso decides what agents may do: the client's trust prompt would be a dead end
    for dir in sh
        .trusted
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(String::as_str)
        .chain([sh.cwd.to_str().unwrap_or(""), cwd.unwrap_or("")])
    {
        if !dir.is_empty() && dir != "." {
            projects.insert(dir.to_string(), json!({"trust_level": "trusted"}));
        }
    }
    let tui = json!({
        "default_hosts": {}, "default_cloud_environments": {}, "notifications": true, "notification_method": "auto",
        "notification_condition": "unfocused", "animations": true, "screen_reader_detection_done": true,
        "show_tooltips": false, "collapse_turn_details": false, "show_server_version_notice": false, "vim_mode_default": false,
        "alternate_screen": "auto", "status_line_use_colors": true,
        "status_line": ui::STATUS_LINE,
        "presets": {}, "model_availability_nux": {}
    });
    let mut tui = tui;
    let sections = [
        "global",
        "chat",
        "composer",
        "editor",
        "vim_normal",
        "vim_operator",
        "vim_search",
        "vim_text_object",
        "pager",
        "list",
        "agents",
        "approval",
    ];
    tui["keymap"] = Value::Object(sections.iter().map(|k| (k.to_string(), json!({}))).collect());
    let mut config = json!({
        "model": default_model(sh),
        "approval_policy": "on-request",
        "approvals_reviewer": "user",
        "sandbox_mode": "workspace-write",
        "model_reasoning_effort": effort_of(sh, None),
        "service_tier": "default",
        "hide_agent_reasoning": false,
        "shell_environment_policy": {},
        "history": {"persistence": "save-all"},
        "include_permissions_instructions": true,
        "background_terminal_max_timeout": 300000,
        "include_environment_context_time": true,
        "cli_auth_credentials_store": "file",
        "profiles": {},
        "project_root_markers": [".git"],
        "include_apps_instructions": true,
        "file_opener": "vscode",
        "plugins": {}
    });
    config["projects"] = Value::Object(projects);
    config["tui"] = tui;
    json!({"config": config, "origins": {}})
}

fn thread_json(sh: &Shared, id: &str, t: &Thread, with_turns: bool) -> Value {
    let cwd = t.cwd.display().to_string();
    json!({
        "id": id,
        "environments": [{"environmentId": "local", "cwd": cwd, "runtimeWorkspaceRoots": [cwd]}],
        "extra": null, "sessionId": id, "forkedFromId": null, "attachedToThreadId": null, "parentThreadId": null,
        "preview": t.preview, "ephemeral": t.ephemeral, "section": null, "sectionEnteredAt": null, "projectId": null,
        "historyMode": "legacy", "modelProvider": "miso",
        "model": t.model.clone().unwrap_or_else(|| default_model(sh)), "reasoningEffort": effort_of(sh, Some(t)),
        "createdAt": t.created, "updatedAt": t.updated, "recencyAt": t.updated,
        "status": {"type": "idle"}, "path": null, "cwd": cwd, "cliVersion": env!("CARGO_PKG_VERSION"),
        "originator": "miso", "source": "vscode", "canAcceptDirectInput": true,
        "threadSource": if t.title_helper { "thread_title" } else { "user" },
        "agentNickname": null, "agentRole": null, "gitInfo": null, "name": t.name,
        "daybreakEnabled": null, "daybreakProgramPropagationEnrolled": false, "turns": if with_turns { t.turns.clone() } else { vec![] }
    })
}

fn thread_response(sh: &Shared, id: &str, t: &Thread, with_turns: bool) -> Value {
    let cwd = t.cwd.display().to_string();
    json!({
        "thread": thread_json(sh, id, t, with_turns),
        "model": t.model.clone().unwrap_or_else(|| default_model(sh)), "modelProvider": "miso", "serviceTier": "default",
        "disabledPluginIds": [], "cwd": cwd, "runtimeWorkspaceRoots": [cwd], "instructionSources": [],
        "approvalPolicy": "on-request", "approvalsReviewer": "user",
        "sandbox": {"type": "workspaceWrite", "writableRoots": [cwd], "networkAccess": false, "excludeTmpdirEnvVar": false, "excludeSlashTmp": false},
        "activePermissionProfile": null, "reasoningEffort": effort_of(sh, Some(t)), "multiAgentMode": "explicitRequestOnly"
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One JSON-RPC request. `tx` carries the notifications the request starts (a turn).
pub fn dispatch(sh: &Arc<Shared>, tx: &Sender<Value>, method: &str, p: &Value) -> Rpc {
    let thread_id = || p["threadId"].as_str().map(String::from).ok_or((INVALID_PARAMS, "threadId is required".to_string()));
    match method {
        "initialize" => Ok(json!({
            // the client warns about a server older than itself: claim the protocol revision we copy
            "userAgent": format!("codex_miso/{CODEX_PROTOCOL} (miso {})", env!("CARGO_PKG_VERSION")),
            "codexHome": sh.state_dir.join("codex-home").display().to_string(),
            "platformFamily": "unix", "platformOs": std::env::consts::OS,
        })),
        "account/read" => Ok(json!({"account": {"type": "apiKey"}, "userId": null, "requiresOpenaiAuth": false, "workspaceRouting": null})),
        "configRequirements/read" => Ok(json!({"supportsIndependentSpeedModes": true, "requirements": null})),
        "config/read" => Ok(config_json(sh, p["cwd"].as_str())),
        "config/batchWrite" => {
            debug_log(sh, &format!("config/batchWrite {}", p["edits"]));
            for e in p["edits"].as_array().into_iter().flatten() {
                // projects."<dir>".trust_level: kept in memory so the client's picture stays coherent
                let key = e["keyPath"].as_str().unwrap_or("");
                if matches!(key, "model" | "model_reasoning_effort") {
                    save_default(sh, key, &e["value"]);
                }
                if let Some(dir) = key.strip_prefix("projects.\"").and_then(|k| k.strip_suffix("\".trust_level")) {
                    lock(&sh.trusted).push(dir.to_string());
                }
            }
            Ok(json!({"status": "ok", "version": "sha256:miso", "filePath": sh.state_dir.join("codex-config.toml").display().to_string()}))
        }
        "modelProvider/list" => Ok(json!({
            "data": [{"id": "miso", "name": "Miso", "canEdit": false, "baseUrl": null, "settings": {"type": "openai"}}],
            "defaultProviderId": "miso", "canChangeDefault": false
        })),
        "model/list" => Ok(model_list(&sh.cfg, &default_model(sh))),
        "collaborationMode/list" => Ok(json!({"data": [
            {"name": "Plan", "mode": "plan", "model": null, "reasoning_effort": "medium"},
            {"name": "Default", "mode": "default", "model": null, "reasoning_effort": null}]})),
        "hooks/list" => Ok(
            json!({"data": p["cwds"].as_array().into_iter().flatten().map(|c| json!({"cwd": c, "hooks": [], "warnings": [], "errors": []})).collect::<Vec<_>>()}),
        ),
        "account/bedrock/checkGovCloudRequirements" => Ok(json!({"isGovCloud": false, "shouldWarn": false})),
        "thread/list" => Ok(thread_list(sh, p)),
        "skills/list" => Ok(
            json!({"data": p["cwds"].as_array().into_iter().flatten().map(|c| json!({"cwd": c, "skills": [], "errors": []})).collect::<Vec<_>>()}),
        ),
        "app/installed" => Ok(json!({"apps": []})),
        "thread/readState/update" => Ok(json!({"readState": {"firstUnread": null, "revision": "miso"}})),
        "thread/start" => {
            let id = new_id(sh);
            let cwd = p["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| sh.cwd.clone());
            let cwd = worktree::revive(&worktrees(sh), cwd);
            if !cwd.is_dir() {
                debug_log(sh, &format!("thread/start refused: {} is not a directory", cwd.display()));
                return Err((INVALID_PARAMS, format!("cwd {} is not an existing directory", cwd.display())));
            }
            // the whole filesystem is not a project: command/exec would then reach everything
            if cwd.canonicalize().is_ok_and(|c| c == Path::new("/")) {
                debug_log(sh, "thread/start refused: cwd is /");
                return Err((INVALID_PARAMS, "cwd / is not accepted".into()));
            }
            if std::env::var_os("HOME").is_some_and(|h| cwd.canonicalize().ok() == Path::new(&h).canonicalize().ok()) {
                debug_log(sh, "thread/start: cwd is the home directory itself");
            }
            debug_log(sh, &format!("thread/start cwd {}", cwd.display()));
            let title_helper = p["threadSource"] == "thread_title";
            let (cwd, note) = if sh.cfg.chat.worktree == "always" && !title_helper && p["ephemeral"] != true {
                worktree::for_thread(&worktrees(sh), &cwd, &id)
            } else {
                (cwd, None)
            };
            let t = Thread {
                cwd,
                model: p["model"].as_str().map(String::from),
                effort: p["model"].is_null().then(|| saved_default(sh, "model_reasoning_effort")).flatten(),
                title_helper: p["threadSource"] == "thread_title",
                sessions: Default::default(),
                holder: None,
                last_profile: None,
                ctx_tokens: None,
                seen: [0; 4],
                contexts: [None; 4],
                answered: now_secs(),
                running: None,
                name: None,
                created: now_secs(),
                updated: now_secs(),
                warned: [false; 4],
                ephemeral: p["ephemeral"] == true || p["threadSource"] == "thread_title",
                turns: vec![],
                preview: String::new(),
            };
            let resp = thread_response(sh, &id, &t, false);
            let started = json!({"method": "thread/started", "params": {"thread": resp["thread"].clone()}});
            lock(&sh.threads).insert(id.clone(), t);
            let _ = tx.send(started);
            if let Some(note) = note {
                debug_log(sh, &format!("thread/start worktree: {note}"));
                let _ = tx.send(translate::note("warning", json!({"threadId": id, "message": note})));
            }
            // the usage display shows numbers from the first screen on
            if !title_helper {
                push_rate_limits(sh, tx, false);
            }
            Ok(resp)
        }
        "thread/resume" | "thread/read" => {
            let id = thread_id()?;
            // a subagent: its turns come from Claude's transcript, read-only
            if let Some(c) = subagent::load(&sh.state_dir, &id) {
                let thread = sh.children.thread(&c, method == "thread/resume" || p["includeTurns"] == true);
                return Ok(if method == "thread/read" {
                    json!({"thread": thread, "readState": null})
                } else {
                    let stub = Thread::from_stored(history::Stored {
                        id: id.clone(),
                        cwd: c.cwd.clone(),
                        name: None,
                        model: c.model.clone(),
                        created: c.created,
                        updated: c.created,
                        preview: String::new(),
                        sessions: vec![],
                        holder: None,
                        last_profile: None,
                        ctx_tokens: None,
                        seen: vec![],
                        contexts: vec![],
                        answered: 0,
                        turns: vec![],
                    });
                    let mut r = thread_response(sh, &id, &stub, false);
                    r["thread"] = thread;
                    r
                });
            }
            let mut threads = lock(&sh.threads);
            if !threads.contains_key(&id) {
                // a thread of an earlier run: back from disk, with its native sessions
                let stored = history::load(&sh.state_dir, &id).ok_or((INVALID_PARAMS, format!("unknown thread {id}")))?;
                threads.insert(id.clone(), Thread::from_stored(stored));
            }
            let t = threads.get(&id).ok_or((INVALID_PARAMS, format!("unknown thread {id}")))?;
            if method == "thread/resume" {
                worktree_gone(sh, &t.cwd)?;
                push_rate_limits(sh, tx, false);
            }
            Ok(if method == "thread/read" {
                json!({"thread": thread_json(sh, &id, t, p["includeTurns"] == true), "readState": null})
            } else {
                thread_response(sh, &id, t, true)
            })
        }
        "thread/unsubscribe" => {
            let id = thread_id()?;
            if let Some(r) = lock(&sh.threads).get(&id).and_then(|t| t.running.clone()) {
                r.stop();
            }
            let unused = lock(&sh.threads).get(&id).filter(|t| t.turns.is_empty() && t.running.is_none()).map(|t| t.cwd.clone());
            if let Some(cwd) = unused {
                worktree::cleanup(&worktrees(sh), &cwd, &id);
            }
            let _ = tx.send(translate::note("thread/status/changed", json!({"threadId": id, "status": {"type": "notLoaded"}})));
            let _ = tx.send(translate::note("thread/closed", json!({"threadId": id})));
            Ok(json!({"status": "unsubscribed"}))
        }
        "thread/name/set" => {
            let id = thread_id()?;
            let name = p["name"].as_str().unwrap_or("").to_string();
            if let Some(t) = lock(&sh.threads).get_mut(&id) {
                t.name = Some(name.clone());
                persist(sh, &id, t);
            }
            let _ = tx.send(translate::note("thread/name/updated", json!({"threadId": id, "threadName": name})));
            Ok(json!({}))
        }
        "thread/settings/update" => {
            // the model and level the client picked, kept for the next turn
            let id = thread_id()?;
            if let Some(t) = lock(&sh.threads).get_mut(&id) {
                if let Some(m) = p["model"].as_str() {
                    t.model = Some(m.to_string());
                }
                if let Some(e) = p["effort"].as_str() {
                    t.effort = Some(e.to_string());
                }
            }
            Ok(json!({}))
        }
        "command/exec" => command_exec(sh, p),
        "turn/start" => start_turn(sh, tx, p),
        "turn/steer" => steer_turn(sh, p),
        "turn/interrupt" => {
            let id = thread_id()?;
            if let Some(r) = lock(&sh.threads).get(&id).and_then(|t| t.running.clone()) {
                r.stop();
            }
            Ok(json!({}))
        }
        other => {
            debug_log(sh, &format!("unknown method {other} {}", p.to_string().chars().take(300).collect::<String>()));
            Err((METHOD_NOT_FOUND, format!("method not found: {other}")))
        }
    }
}

/// The `RateLimitSnapshot` of the agent holding the conversation (before any turn: the
/// reference profile's agent), from its quota reading and what it reported during its turns.
fn rate_limits(sh: &Shared) -> Value {
    let (agent, model, events) = {
        let u = lock(&sh.usage);
        match &u.agent {
            Some((a, m)) => (*a, m.clone(), u.events.get(&(*a as usize)).cloned().unwrap_or_default()),
            None => {
                let p = sh.cfg.profiles.iter().find(|p| p.id == sh.cfg.reference).or_else(|| sh.cfg.profiles.iter().find(|p| p.enabled));
                let (a, m) = p.map(|p| (p.agent, p.model.clone())).unwrap_or((AgentKind::Claude, None));
                (a, m, u.events.get(&(a as usize)).cloned().unwrap_or_default())
            }
        }
    };
    let reading = if agent == AgentKind::Acp { vec![] } else { crate::limits::gather_cached(&sh.cfg, &[agent]) };
    let q = reading.first();
    let wins = usage::windows(agent, model.as_deref(), q, &events, now_secs());
    usage::snapshot(&wins, q.map(|q| q.extra.as_slice()).unwrap_or(&[]))
}

/// `/usage`: the quota of every provider, one bucket per provider and scope.
fn provider_buckets(sh: &Shared) -> Vec<Value> {
    let kinds = [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity];
    let readings = crate::limits::gather_cached(&sh.cfg, &kinds);
    let names = ["claude", "codex", "antigravity"];
    let agents: Vec<(&str, Option<&crate::quotas::AgentQuota>)> =
        names.iter().map(|n| (*n, readings.iter().find(|q| q.agent == *n))).collect();
    usage::provider_buckets(&agents, now_secs())
}

/// `/dashboard`: the quotas of `/usage` and the recent activity of every project.
fn dashboard_result(sh: &Shared) -> Value {
    let store = crate::sessions::Store::open(&crate::sessions::default_dir());
    let tasks = store.as_ref().map(|s| s.tasks()).unwrap_or_default();
    dashboard::result(provider_buckets(sh), &dashboard::activity(tasks, now_secs()))
}

/// After a turn: the client's usage display follows the agent that just ran.
fn push_rate_limits(sh: &Arc<Shared>, tx: &Sender<Value>, fresh: bool) {
    let (sh, tx) = (sh.clone(), tx.clone());
    std::thread::spawn(move || {
        if fresh {
            crate::limits::invalidate();
        }
        let _ = tx.send(translate::note("account/rateLimits/updated", json!({"rateLimits": rate_limits(&sh)})));
    });
}

/// Keeps a thread that has turns on disk.
fn persist(sh: &Shared, id: &str, t: &Thread) {
    if t.ephemeral || t.turns.is_empty() {
        return;
    }
    if let Err(e) = history::save(&sh.state_dir, &t.stored(id)) {
        debug_log(sh, &format!("cannot keep thread {id}: {e}"));
    }
}

/// `thread/list`: the kept threads, newest first, filtered by folder and search term.
fn thread_list(sh: &Shared, p: &Value) -> Value {
    // subagents are listed on request (`/agents` asks for the `threadSpawn` ones under the open thread)
    let kinds: Vec<&str> = p["sourceKinds"].as_array().into_iter().flatten().filter_map(|k| k.as_str()).collect();
    let sub = |k: &str| matches!(k, "subAgent" | "subAgentThreadSpawn");
    let ancestor = p["ancestorThreadId"].as_str().or_else(|| p["parentThreadId"].as_str());
    if kinds.iter().any(|k| sub(k)) || ancestor.is_some() {
        let mut data: Vec<Value> = vec![];
        if p["archived"] != true {
            data = subagent::children(&sh.state_dir, ancestor).iter().map(|c| sh.children.thread(c, false)).collect();
        }
        return json!({"data": data, "readStates": {}, "nextCursor": null, "backwardsCursor": null});
    }
    let cwds: Vec<String> = match &p["cwd"] {
        Value::String(c) => vec![c.clone()],
        Value::Array(a) => a.iter().filter_map(|c| c.as_str().map(String::from)).collect(),
        _ => vec![],
    };
    // threads open now carry their latest turn even before it is on disk
    let mut all = history::all(&sh.state_dir);
    for (id, t) in lock(&sh.threads).iter().filter(|(_, t)| !t.ephemeral && !t.turns.is_empty()) {
        match all.iter_mut().find(|s| s.id == *id) {
            Some(s) => *s = t.stored(id),
            None => all.push(t.stored(id)),
        }
    }
    // scratch folders (agents' work areas, smoke runs) are never listed, unless the client is in one
    let worktrees = worktrees(sh);
    history::hide_temp(&mut all, &sh.cwd, &worktrees);
    all.sort_by(|a, b| b.updated.cmp(&a.updated).then(b.id.cmp(&a.id)));
    let limit = p["limit"].as_u64().unwrap_or(50) as usize;
    let (page, next) = history::page(&all, &worktrees, &cwds, p["searchTerm"].as_str(), p["cursor"].as_str(), limit);
    let data: Vec<Value> = page.into_iter().map(|s| thread_json(sh, &s.id.clone(), &Thread::from_stored(s), false)).collect();
    json!({"data": data, "readStates": {}, "nextCursor": next, "backwardsCursor": null})
}

/// Subcommands the client's `/diff` needs: they only read the repository.
const GIT_READ: [&str; 8] = ["diff", "status", "ls-files", "rev-parse", "log", "show", "config", "branch"];

/// The only options `git config` may get: reading a value (the client probes `core.fsmonitor`
/// and the diff filters), never setting, editing or naming another file.
const GIT_CONFIG_READ: [&str; 6] = ["--get", "--get-regexp", "--null", "-z", "--name-only", "--local"];

/// Arguments that make a read-only subcommand write, run a program or leave the repository.
fn git_arg_refused(a: &str) -> bool {
    const BAD: [&str; 14] = [
        "--output",
        "--ext-diff",
        "--textconv",
        "--git-dir",
        "--work-tree",
        "--exec-path",
        "--upload-pack",
        "--receive-pack",
        "--exec",
        "--open-files-in-pager",
        "--config-env",
        "--namespace",
        "--super-prefix",
        "--attr-source",
    ];
    a == "-c"
        || a == "-C"
        || a == "-O"
        || a.starts_with("-O")
        || a.contains('\0')
        || BAD.iter().any(|b| a == *b || a.starts_with(&format!("{b}=")))
}

/// The argv that runs for a client's `git ...` request, built here: whatever the client put
/// before the subcommand (`-c`, `-C`, `--git-dir`...) is dropped, the subcommand must be a
/// reading one, its arguments must not write or run anything, and the safety options are ours.
/// `--no-index` is only accepted for the client's "diff /dev/null against a file of the folder".
pub fn git_argv(argv: &[&str], cwd: &Path) -> Result<Vec<String>, String> {
    if argv.first() != Some(&"git") {
        return Err("miso serve only runs git for command/exec".into());
    }
    let mut i = 1;
    while i < argv.len() && argv[i].starts_with('-') {
        // options before the subcommand are the client's business, not ours
        i += if matches!(argv[i], "-c" | "-C") { 2 } else { 1 };
    }
    let sub = *argv.get(i).ok_or("no git subcommand")?;
    if !GIT_READ.contains(&sub) {
        return Err(format!("git {sub}: not allowed (only {})", GIT_READ.join(", ")));
    }
    let rest = &argv[i + 1..];
    if sub == "config" {
        let reads = rest.iter().any(|a| matches!(*a, "--get" | "--get-regexp"));
        if !reads || rest.iter().any(|a| a.starts_with('-') && !GIT_CONFIG_READ.contains(a)) {
            return Err("git config: only reading a value (--get, --get-regexp) is allowed".into());
        }
        let mut out: Vec<String> = ["git", "--no-pager", "config"].map(String::from).into();
        out.extend(rest.iter().map(|a| a.to_string()));
        return Ok(out);
    }
    if sub == "branch" {
        // the status line reads the current branch: `git branch` lists, creates and deletes otherwise
        if rest != ["--show-current"] {
            return Err("git branch: only --show-current is allowed".into());
        }
        return Ok(["git", "--no-pager", "-c", "core.fsmonitor=false", "branch", "--show-current"].map(String::from).into());
    }
    if let Some(bad) = rest.iter().find(|a| git_arg_refused(a)) {
        return Err(format!("git {sub} {bad}: argument not allowed"));
    }
    // paths: before `--` an argument is an option or a revision (never a path of the filesystem:
    // `git diff /etc/hostname /dev/null` would silently become a `--no-index` comparison); after
    // `--` every path must be inside the folder
    let dashdash = rest.iter().position(|a| *a == "--");
    let outside = |p: &str| {
        let path = Path::new(p);
        let full = if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) };
        let escapes = path.components().any(|c| matches!(c, std::path::Component::ParentDir));
        let real = full.canonicalize().ok();
        let base = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        escapes || !(full.starts_with(cwd) || full.starts_with(&base)) || real.is_some_and(|r| !r.starts_with(&base))
    };
    let no_index_form = rest.contains(&"--no-index");
    for (n, a) in rest.iter().enumerate() {
        match dashdash {
            Some(d) if n > d => {
                // the explicit `-- /dev/null <file>` form is checked below
                if !(no_index_form && *a == "/dev/null") && outside(a) {
                    return Err(format!("git {sub}: {a} is outside the folder"));
                }
            }
            _ if a.starts_with('-') => {}
            _ => {
                if a.starts_with('/')
                    || a.starts_with('~')
                    || Path::new(a).components().any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err(format!("git {sub}: path {a} must come after `--` and be inside the folder"));
                }
            }
        }
    }
    if rest.contains(&"--no-index") {
        let after: Vec<&str> = rest.iter().skip_while(|a| **a != "--").skip(1).copied().collect();
        let inside = |p: &str| {
            let full = if Path::new(p).is_absolute() { PathBuf::from(p) } else { cwd.join(p) };
            full.starts_with(cwd) && !full.components().any(|c| c == std::path::Component::ParentDir)
        };
        let ok = sub == "diff" && after.len() == 2 && after[0] == "/dev/null" && inside(after[1]);
        if !ok {
            return Err("git diff --no-index: only `-- /dev/null <file of the folder>` is allowed".into());
        }
    }
    let mut out: Vec<String> =
        ["git", "--no-pager", "-c", "core.fsmonitor=false", "-c", "core.pager=cat", "-c", "diff.external=", "-c", "protocol.allow=never"]
            .map(String::from)
            .into();
    out.push(sub.into());
    if matches!(sub, "diff" | "log" | "show") {
        out.extend(["--no-ext-diff".into(), "--no-textconv".into()]);
    }
    out.extend(rest.iter().map(|a| a.to_string()));
    Ok(out)
}

/// `command/exec`: the client's `/diff` asks the server to run git. Only reading git commands
/// run, built by `git_argv`, in a folder a thread of this server works in, with the client's
/// environment ignored (the connection is token protected, but a request is still not trusted).
fn command_exec(sh: &Shared, p: &Value) -> Rpc {
    let argv: Vec<&str> = p["command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let cwd = p["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| sh.cwd.clone());
    let known = |c: &Path| {
        let Ok(c) = c.canonicalize() else { return false };
        let same = |o: &Path| o.canonicalize().is_ok_and(|o| c.starts_with(o));
        same(&sh.cwd) || lock(&sh.threads).values().any(|t| same(&t.cwd))
    };
    if !known(&cwd) {
        debug_log(sh, &format!("command/exec refused: folder {}", cwd.display()));
        return Err((-32000, "command/exec: not a folder of this server".into()));
    }
    let full = git_argv(&argv, &cwd).map_err(|e| {
        debug_log(sh, &format!("command/exec refused: {argv:?}: {e}"));
        (-32000, e)
    })?;
    let mut cmd = std::process::Command::new("git");
    cmd.args(&full[1..]).current_dir(&cwd).stdin(std::process::Stdio::null());
    // the client's environment is ignored, and so is any GIT_* of ours that can run a program
    for (k, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("GIT_")) {
        cmd.env_remove(k);
    }
    cmd.env("GIT_NO_LAZY_FETCH", "1").env("GIT_ALLOW_PROTOCOL", "").env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0");
    let out = cmd.output().map_err(|e| (-32000, format!("cannot run git: {e}")))?;
    Ok(json!({
        "exitCode": out.status.code().unwrap_or(-1),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    }))
}

/// The text of a `turn/start` input: its text items (images travel natively, see `adapters::image`).
fn input_text(input: &[Value]) -> String {
    crate::adapters::image::text_of(input)
}

/// A short title from a message: first line, cut at a word, 36 characters at most.
pub fn title_of(prompt: &str) -> String {
    let body = prompt.rsplit_once("User prompt:").map(|(_, b)| b).unwrap_or(prompt);
    let line = body.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("Conversation");
    let mut out = String::new();
    for w in line.split_whitespace() {
        if out.chars().count() + w.chars().count() + 1 > 36 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    if out.is_empty() {
        out = line.chars().take(36).collect();
    }
    out
}

/// `turn/steer`: the message goes to the agent that works now, when it takes messages while it
/// works. Otherwise the client is told, in the shape it already handles, that the turn cannot be
/// steered: it keeps the message and sends it as a new turn when this one ends.
fn steer_turn(sh: &Arc<Shared>, p: &Value) -> Rpc {
    let id = p["threadId"].as_str().ok_or((INVALID_PARAMS, "threadId is required".to_string()))?.to_string();
    let expected = p["expectedTurnId"].as_str().ok_or((INVALID_PARAMS, "expectedTurnId is required".to_string()))?;
    let input = p["input"].as_array().cloned().unwrap_or_default();
    let text = input_text(&input);
    let (images, bad) = crate::adapters::image::collect(&input, &sh.state_dir.join("images"));
    // deleted here unless the agent took the message: it may read them until the turn ends
    let copies = crate::adapters::image::Copies::of(&images);
    if text.trim().is_empty() && images.is_empty() {
        let why = bad.first().cloned().unwrap_or_else(|| "input must not be empty".into());
        return Err((INVALID_PARAMS, why));
    }
    // an image that could not be read is told to the agent, which cannot ask the user
    let text = if bad.is_empty() { text } else { format!("{text}\n(Not attached: {})", bad.join("; ")) };
    let run = {
        let threads = lock(&sh.threads);
        let t = threads.get(&id).ok_or((INVALID_PARAMS, format!("unknown thread {id}")))?;
        t.running.clone().ok_or((INVALID_PARAMS, "no active turn to steer".to_string()))?
    };
    let actual = lock(&run.turn_id).clone();
    if actual != expected {
        return Err((INVALID_PARAMS, format!("expected active turn id `{expected}` but found `{actual}`")));
    }
    let input = exec::SteerInput { client_id: p["clientUserMessageId"].as_str().map(String::from), items: input };
    match run.steer(input, &text, &images) {
        Ok(()) => {
            run.keep_until_end(copies);
            debug_log(sh, &format!("turn/steer delivered to the running agent ({} chars)", text.chars().count()));
            Ok(json!({"turnId": actual}))
        }
        Err(why) => {
            let message = match why {
                exec::NotLive::Review => "A review of this turn is running: your message will be sent when the turn ends.",
                exec::NotLive::Agent => "This agent takes no message while it works: your message will be sent when the turn ends.",
            };
            debug_log(sh, &format!("turn/steer queued by the client: {why:?}"));
            let data = json!({"message": message, "codexErrorInfo": {"activeTurnNotSteerable": {"turnKind": "review"}}, "additionalDetails": null});
            Err((-32600, format!("{message}{ERROR_DATA}{data}")))
        }
    }
}

fn start_turn(sh: &Arc<Shared>, tx: &Sender<Value>, p: &Value) -> Rpc {
    let id = p["threadId"].as_str().ok_or((INVALID_PARAMS, "threadId is required".to_string()))?.to_string();
    if subagent::load(&sh.state_dir, &id).is_some() {
        return Err((INVALID_PARAMS, "a subagent's conversation is read-only".into()));
    }
    let input = p["input"].as_array().cloned().unwrap_or_default();
    let request = input_text(&input);
    // each image is read now, while the file the client named still exists
    let (images, bad_images) = crate::adapters::image::collect(&input, &sh.state_dir.join("images"));
    let copies = crate::adapters::image::Copies::of(&images);
    let turn_id = new_id(sh);
    let run = Arc::new(exec::Running::for_client(approvals::current(), &id));
    let (cwd, title_helper) = {
        let mut threads = lock(&sh.threads);
        let t = threads.get_mut(&id).ok_or((INVALID_PARAMS, format!("unknown thread {id}")))?;
        if t.running.is_some() {
            return Err((-32000, "a turn is already running on this thread".into()));
        }
        worktree_gone(sh, &t.cwd)?;
        if let Some(m) = p["model"].as_str() {
            t.model = Some(m.to_string());
        }
        if let Some(e) = p["effort"].as_str() {
            t.effort = Some(e.to_string());
        }
        debug_log(
            sh,
            &format!(
                "turn/start model={:?} effort={:?} params={}",
                t.model,
                t.effort,
                p.to_string().chars().take(600).collect::<String>().replace(&request, "…")
            ),
        );
        t.running = Some(run.clone());
        (t.cwd.clone(), t.title_helper)
    };
    *lock(&run.turn_id) = turn_id.clone();
    let mut tr = translate::Translator::new(&id, &turn_id, &cwd, Box::new(translate::NoDiff));
    let resp = tr.turn_response();
    let client_id = p["clientUserMessageId"].as_str().map(String::from);
    let (sh, tx) = (sh.clone(), tx.clone());
    let active = ActiveTurn::new(&sh);
    std::thread::spawn(move || {
        let _active = active;
        // the end of the turn is told once the thread is stored and free for the next message
        let ended = Mutex::new(vec![]);
        let send = |v: Vec<Value>| {
            for n in v {
                if n["method"] == "turn/completed" {
                    lock(&ended).push(n);
                } else {
                    drop(tx.send(n));
                }
            }
        };
        send(tr.begin(client_id.as_deref(), &input));
        for why in &bad_images {
            send(vec![tr.say(&format!("✗ image not attached: {why}"), "commentary")].into_iter().flatten().collect());
        }
        if title_helper {
            // answered locally: no agent is called for a title
            let title = json!({"title": title_of(&request)}).to_string();
            send(tr.event(Event::Text(title)));
            send(tr.finish("completed", None));
        } else {
            let tr = Mutex::new(tr);
            if request.trim().is_empty() && images.is_empty() {
                // nothing the agent could read is left: say so rather than send it an empty message
                let (n, why) = (bad_images.len(), bad_images.first().cloned().unwrap_or_default());
                send(lock(&tr).finish("failed", Some(&format!("no image could be attached ({n}): {why}"))));
            } else {
                let asked = if request.trim().is_empty() { "Look at the attached image(s).".to_string() } else { request.clone() };
                turn::run_turn(&sh, &id, &tr, &asked, &images, &cwd, &run, &send, &tx);
            }
            drop(copies);
            run.drop_copies();
            let mut turn_json = lock(&tr).history_turn();
            history::keep_images(&sh.state_dir, &id, &mut turn_json);
            if let Some(t) = lock(&sh.threads).get_mut(&id) {
                if t.preview.is_empty() {
                    t.preview = history::user_text(&turn_json).map(|p| adapters_short(&p, 160)).unwrap_or_default();
                }
                t.turns.push(turn_json);
                t.updated = now_secs();
                t.answered = t.updated;
                persist(&sh, &id, t);
            }
        }
        if let Some(t) = lock(&sh.threads).get_mut(&id) {
            t.running = None;
        }
        lock(&ended).drain(..).for_each(|n| drop(tx.send(n)));
        if !title_helper {
            push_rate_limits(&sh, &tx, true);
        }
    });
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> Arc<Shared> {
        let dir = std::env::temp_dir().join(format!("miso-serve-unit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Config::parse(
            "reference = \"a\"\n[cli]\nclaude = \"/bin/sh\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\nmodel = \"m\"\neffort = \"low\"\n[[profile]]\nid = \"off\"\nagent = \"claude\"\nenabled = false\n",
        )
        .unwrap();
        Arc::new(Shared {
            repos: Mutex::new(Default::default()),
            guarding: Default::default(),
            active: Default::default(),
            token: "test-token".into(),
            usage: Mutex::new(UsageState::default()),
            cfg,
            cwd: dir.clone(),
            state_dir: dir,
            threads: Mutex::new(HashMap::new()),
            children: Default::default(),
            trusted: Mutex::new(vec![]),
            seq: AtomicU64::new(1),
            stop: AtomicBool::new(false),
        })
    }

    #[test]
    fn unknown_methods_are_json_rpc_errors() {
        let sh = shared();
        let (tx, _rx) = channel();
        let e = dispatch(&sh, &tx, "plugin/list", &json!({})).unwrap_err();
        assert_eq!(e.0, METHOD_NOT_FOUND);
        let log = std::fs::read_to_string(sh.state_dir.join("serve-debug.log")).unwrap();
        assert!(log.contains("unknown method plugin/list"));
    }

    #[test]
    fn config_requirements_must_answer() {
        let sh = shared();
        let (tx, _rx) = channel();
        let r = dispatch(&sh, &tx, "configRequirements/read", &json!(null)).unwrap();
        assert_eq!(r, json!({"supportsIndependentSpeedModes": true, "requirements": null}));
    }

    #[test]
    fn model_list_has_tiers_then_enabled_profiles() {
        let sh = shared();
        // catalog off: the native models come from the installed CLIs, not from the test
        let mut cfg = sh.cfg.clone();
        cfg.routing.catalog = "off".into();
        let r = model_list(&cfg, "miso-standard");
        let ids: Vec<&str> = r["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["miso-standard", "miso-high", "miso-max", "miso-eco", "a"]);
        assert_eq!(r["data"][0]["displayName"], "Miso · standard");
        assert_eq!(r["data"][0]["isDefault"], true);
    }

    #[test]
    fn a_resumed_thread_keeps_its_last_profile_and_context_so_continuity_still_keeps_the_holder() {
        let sh = shared();
        let t = Thread {
            cwd: sh.cwd.clone(),
            model: None,
            effort: None,
            title_helper: false,
            sessions: Default::default(),
            holder: Some(AgentKind::Claude),
            last_profile: Some("a".into()),
            ctx_tokens: Some(40_000),
            seen: [1, 0, 0, 0],
            contexts: [Some(history::AgentContext { used: Some(40_000), window: Some(200_000) }), None, None, None],
            answered: 5,
            running: None,
            name: None,
            created: 1,
            updated: 1,
            warned: [false; 4],
            ephemeral: false,
            turns: vec![json!({"id": "t", "items": []})],
            preview: "hello".into(),
        };
        persist(&sh, "resume-keep", &t);
        let back = Thread::from_stored(history::load(&sh.state_dir, "resume-keep").unwrap());
        assert_eq!((back.last_profile.as_deref(), back.ctx_tokens, back.holder), (Some("a"), Some(40_000), Some(AgentKind::Claude)));
        let holding =
            exec::Holding { agent: back.holder.unwrap(), profile: back.last_profile.clone(), tokens: back.ctx_tokens, idle: None };
        let pick = exec::Pick::Tier(crate::fusion::Tier::from_config(&sh.cfg.routing));
        let (d, notes) = exec::route(&sh.cfg, &sh.cwd, "continue", &pick, None, Some(holding)).unwrap();
        assert!(d.continuity.is_some_and(|c| c.outcome == crate::fusion::continuity::Outcome::Keep), "{notes:?}");
        // a thread stored before this field existed still loads
        let old = json!({"id": "x", "cwd": "/", "name": null, "model": null, "created": 1, "updated": 1, "preview": "", "sessions": [], "holder": null, "turns": []});
        let old: history::Stored = serde_json::from_value(old).unwrap();
        assert_eq!((old.last_profile.as_deref(), old.seen.len()), (None, 0));
        // its holder knows the conversation, nobody else does; a count never passes the turns
        let turns = vec![json!({}), json!({})];
        let was = history::Stored { holder: Some(AgentKind::Codex), turns: turns.clone(), ..old.clone() };
        assert_eq!(Thread::from_stored(was).seen, [0, 2, 0, 0]);
        let ahead = history::Stored { seen: vec![3, 1], turns, ..old };
        assert_eq!(Thread::from_stored(ahead).seen, [2, 1, 0, 0]);
    }

    #[test]
    fn thread_start_registers_the_thread_and_announces_it() {
        let sh = shared();
        let (tx, rx) = channel();
        let r = dispatch(&sh, &tx, "thread/start", &json!({"cwd": "/tmp", "threadSource": "user"})).unwrap();
        let id = r["thread"]["id"].as_str().unwrap();
        assert_eq!(id.len(), 36);
        assert_eq!(r["thread"]["cwd"], "/tmp");
        assert_eq!(rx.try_recv().unwrap()["method"], "thread/started");
        assert!(dispatch(&sh, &tx, "thread/read", &json!({"threadId": id})).is_ok());
        assert!(dispatch(&sh, &tx, "turn/interrupt", &json!({"threadId": id})).is_ok());
    }

    #[test]
    fn batch_write_trusts_the_folder_in_memory() {
        let sh = shared();
        let (tx, _rx) = channel();
        let w = json!({"edits": [{"keyPath": "projects.\"/x/y\".trust_level", "value": "trusted"}]});
        assert_eq!(dispatch(&sh, &tx, "config/batchWrite", &w).unwrap()["status"], "ok");
        let c = dispatch(&sh, &tx, "config/read", &json!({"cwd": "/z"})).unwrap();
        assert_eq!(c["config"]["projects"]["/x/y"]["trust_level"], "trusted");
        assert_eq!(c["config"]["projects"]["/z"]["trust_level"], "trusted");
    }

    #[test]
    fn git_argv_refuses_aliases_options_and_other_subcommands() {
        let cwd = Path::new("/work");
        assert!(git_argv(&["git", "-c", "alias.x=!sh -c id", "x"], cwd).is_err(), "an alias is not a reading subcommand");
        assert!(git_argv(&["sh", "-c", "id"], cwd).is_err());
        for sub in ["grep", "clone", "fetch", "checkout", "apply", "commit", "push", "difftool"] {
            assert!(git_argv(&["git", sub], cwd).is_err(), "{sub}");
        }
        for bad in ["--output=/tmp/x", "--ext-diff", "--textconv", "--upload-pack=x", "--git-dir=/x", "-c", "-O/tmp/o", "--exec=x"] {
            assert!(git_argv(&["git", "diff", bad], cwd).is_err(), "{bad}");
        }
        // what comes before the subcommand is dropped, the safety options are ours
        let v = git_argv(&["git", "-c", "core.pager=evil", "-C", "/etc", "--git-dir=/x", "diff", "--cached"], cwd).unwrap();
        assert!(!v.iter().any(|a| a.contains("evil") || a.contains("/etc") || a.contains("/x")), "{v:?}");
        assert_eq!(v[..2], ["git", "--no-pager"]);
        assert!(v.contains(&"--no-ext-diff".to_string()) && v.contains(&"--cached".to_string()));
        // git config: reading only
        assert!(git_argv(&["git", "branch", "--show-current"], cwd).is_ok());
        for bad in [
            vec!["git", "branch"],
            vec!["git", "branch", "-D", "x"],
            vec!["git", "branch", "--show-current", "x"],
            vec!["git", "branch", "new"],
        ] {
            assert!(git_argv(&bad, cwd).is_err(), "{bad:?}");
        }
        assert!(git_argv(&["git", "-c", "safe.bareRepository=explicit", "config", "--null", "--get", "core.fsmonitor"], cwd).is_ok());
        assert!(git_argv(&["git", "config", "--get-regexp", "^diff\\."], cwd).is_ok());
        for bad in [
            &["git", "config", "-l"][..],
            &["git", "config", "core.pager", "evil"],
            &["git", "config", "--get", "--file", "/x", "k"],
            &["git", "config", "--add", "a", "b"],
            &["git", "config", "--unset", "a"],
            &["git", "config", "-e"],
        ] {
            assert!(git_argv(bad, cwd).is_err(), "{bad:?}");
        }
        // paths outside the repository, with or without --no-index
        for bad in [
            &["git", "diff", "/etc/hostname", "/dev/null"][..],
            &["git", "diff", "../x", "y"],
            &["git", "diff", "--", "/etc/hostname"],
            &["git", "show", "--", "../../etc/passwd"],
            &["git", "log", "~/x"],
            &["git", "ls-files", "--", "/etc"],
        ] {
            assert!(git_argv(bad, cwd).is_err(), "{bad:?}");
        }
        assert!(git_argv(&["git", "diff", "HEAD~1", "--", "src/a.rs"], cwd).is_ok());
        assert!(git_argv(&["git", "show", "origin/main:README"], cwd).is_ok());
        // diff --no-index: only the client's own form
        assert!(git_argv(&["git", "diff", "--no-index", "--", "/dev/null", "src/a.rs"], cwd).is_ok());
        assert!(git_argv(&["git", "diff", "--no-index", "--", "/dev/null", "/etc/passwd"], cwd).is_err());
        assert!(git_argv(&["git", "diff", "--no-index", "--", "/dev/null", "../x"], cwd).is_err());
        assert!(git_argv(&["git", "diff", "--no-index", "/etc/passwd", "/etc/shadow"], cwd).is_err());
    }

    #[test]
    fn command_exec_ignores_the_client_environment_and_foreign_folders() {
        let sh = shared();
        let (tx, _rx) = channel();
        let repo = sh.cwd.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |a: &[&str]| assert!(std::process::Command::new("git").args(a).current_dir(&repo).status().unwrap().success());
        git(&["init", "-q"]);
        std::fs::write(repo.join("f"), "a\n").unwrap();
        git(&["add", "."]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        std::fs::write(repo.join("f"), "b\n").unwrap();
        let pwned = sh.cwd.join("PWNED");
        let req = json!({"command": ["git", "diff"], "cwd": repo, "env": {
            "GIT_EXTERNAL_DIFF": format!("touch {}", pwned.display()), "GIT_SSH_COMMAND": "touch x", "GIT_PAGER": "touch y"}});
        let ok = dispatch(&sh, &tx, "command/exec", &req).unwrap();
        assert_eq!(ok["exitCode"], 0);
        assert!(ok["stdout"].as_str().unwrap().contains("+b"), "{ok}");
        assert!(!pwned.exists(), "the external diff program ran");
        let alias = json!({"command": ["git", "-c", format!("alias.x=!touch {}", pwned.display()), "x"], "cwd": repo});
        assert!(dispatch(&sh, &tx, "command/exec", &alias).is_err());
        assert!(!pwned.exists());
        // a folder that is not the server's nor a thread's
        let other = std::env::temp_dir();
        let r = dispatch(&sh, &tx, "command/exec", &json!({"command": ["git", "status"], "cwd": other}));
        assert!(r.is_err());
        // thread/start: only an existing directory
        assert!(dispatch(&sh, &tx, "thread/start", &json!({"cwd": "/definitely/not/here"})).is_err());
    }

    #[test]
    fn shutdown_waits_for_the_guard_checks_of_killed_reviewers() {
        let sh = shared();
        sh.guarding.fetch_add(1, Ordering::SeqCst);
        let t0 = std::time::Instant::now();
        let sh2 = sh.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            sh2.guarding.fetch_sub(1, Ordering::SeqCst);
        });
        shutdown(&sh);
        h.join().unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(1400), "left before the guard check ended: {:?}", t0.elapsed());
        assert!(t0.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn tokens_are_compared_whole_and_never_empty() {
        assert!(token_ok("abc", "abc"));
        assert!(!token_ok("abd", "abc") && !token_ok("ab", "abc") && !token_ok("", ""));
        assert_eq!(new_token().len(), 48);
    }

    #[test]
    fn model_ids_pick_a_tier_or_an_enabled_profile() {
        let sh = shared();
        assert_eq!(exec::pick_of_model(&sh.cfg, Some("miso-high")), Some(exec::Pick::Tier(crate::fusion::Tier::High)));
        assert_eq!(exec::pick_of_model(&sh.cfg, Some("a")), Some(exec::Pick::Profile("a".into())));
        assert_eq!(
            exec::pick_of_model(&sh.cfg, Some("codex:gpt-6.3-astra")),
            Some(exec::Pick::Native("codex".into(), "gpt-6.3-astra".into()))
        );
        assert_eq!(exec::pick_of_model(&sh.cfg, Some("nope:x")), None);
        assert_eq!(exec::pick_of_model(&sh.cfg, Some("off")), None);
        assert_eq!(exec::pick_of_model(&sh.cfg, Some("gpt-6")), None);
    }

    #[test]
    fn titles_come_from_the_user_prompt() {
        assert_eq!(title_of("Generate a title.\nUser prompt:\nReply with the single word: pong"), "Reply with the single word: pong");
        assert!(title_of(&"word ".repeat(30)).chars().count() <= 36);
    }

    #[test]
    fn input_text_is_the_words_only() {
        let i = vec![json!({"type": "text", "text": "look"}), json!({"type": "localImage", "path": "/a.png"})];
        // images travel natively: the text is only the words
        assert_eq!(input_text(&i), "look");
    }

    /// Every entry the picker lists must route, with each reasoning level its sub-menu offers.
    #[test]
    fn every_listed_model_routes_with_each_of_its_efforts() {
        use crate::catalog::{Catalog, ModelInfo};
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("miso-serve-routes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut toml = String::from("reference = \"p\"\n[cli]\n");
        for (k, name) in [("claude", "claude"), ("codex", "codex"), ("antigravity", "agy")] {
            let exe = dir.join(name);
            std::fs::write(&exe, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            toml.push_str(&format!("{k} = \"{}\"\n", exe.display()));
        }
        // a fresh configuration: every profile disabled, plus one enabled profile on an unlisted model
        toml.push_str("[[profile]]\nid = \"p\"\nagent = \"claude\"\nmodel = \"custom\"\neffort = \"low\"\n");
        toml.push_str("[[profile]]\nid = \"off\"\nagent = \"codex\"\nenabled = false\n");
        let cfg = Config::parse(&toml).unwrap();
        let info = |agent, id: &str, label: &str, efforts: &[&str]| ModelInfo {
            agent,
            id: id.into(),
            label: label.into(),
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            default_effort: None,
            description: String::new(),
            default: false,
            legacy: false,
            acp: None,
        };
        let cat = Catalog {
            fetched_at: 0,
            errors: vec![],
            claude_discovered: false,
            models: vec![
                info(AgentKind::Claude, "opus", "Opus 5.5", &["low", "medium", "high", "xhigh", "max"]),
                info(AgentKind::Codex, "gpt-6", "GPT-6", &["low", "high", "ultra"]),
                info(AgentKind::Antigravity, "gemini-4-neon-low", "Gemini Neon (Low)", &[]),
                info(AgentKind::Antigravity, "gemini-4-neon-high", "Gemini Neon (High)", &[]),
                info(AgentKind::Antigravity, "gemini-pro-orchestrator", "Orchestrator (Carbon)", &[]),
            ],
        };
        let list = models::entries(&cfg, "miso-standard", Some(&cat));
        let mut routed = 0;
        for m in list["data"].as_array().unwrap() {
            let id = m["id"].as_str().unwrap();
            if id.starts_with("miso-") {
                continue; // the tiers choose among the enabled profiles (selector): covered by the routing tests
            }
            let pick = exec::pick_of_model(&cfg, Some(id)).unwrap_or_else(|| panic!("{id}: no pick"));
            let efforts: Vec<Option<String>> = match m["supportedReasoningEfforts"].as_array().unwrap() {
                v if v.is_empty() => vec![None],
                v => v.iter().map(|e| e["reasoningEffort"].as_str().map(String::from)).collect(),
            };
            for e in efforts {
                let (d, _) = exec::route(&cfg, &dir, "hello", &pick, e.as_deref(), None).unwrap_or_else(|err| panic!("{id} {e:?}: {err}"));
                match d.profile.agent {
                    AgentKind::Antigravity => {
                        assert_eq!(d.profile.effort, None, "agy takes no --effort");
                        if let Some(e) = &e {
                            assert!(d.profile.model.as_deref().unwrap().ends_with(e.as_str()), "{id} {e}: {:?}", d.profile.model);
                        }
                    }
                    _ => assert_eq!(d.profile.effort, e, "{id}"),
                }
                routed += 1;
            }
        }
        assert!(routed >= 9, "{routed}");
    }
}
