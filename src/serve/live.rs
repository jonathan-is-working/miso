//! What `miso attach` follows: a small index of the agents of each served thread
//! (`<state>/agents/<thread>.json`) and, for what Miso runs itself (the main pass and the review
//! passes), a live log of the adapter events (`<state>/agents/<thread>/<id>.jsonl`).
//!
//! The subagents the CLIs spawn themselves keep their own transcript: the index only points at
//! it (`transcript`), found read-only by the id the stream gave (Claude: the `toolUseId` of the
//! `subagents/*.meta.json` files; Codex: the rollout named after the thread id). Antigravity keeps
//! its conversations in a database: no transcript, the row falls back to Miso's own log.

use crate::adapters::{codex_rollout, Event, ALL_SUBAGENTS, OLDEST_SUBAGENT};
use crate::registry::AgentKind;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The largest output kept in a log line (the viewer shows a few lines of it anyway).
const MAX_OUTPUT: usize = 4000;

/// One agent of a thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    /// The id the agents panel shows (`main` for the main pass, which it does not list).
    pub id: String,
    pub name: String,
    /// `native`: a subagent the CLI spawned itself; `fusion`: a pass Miso runs (main, judge, critic...).
    pub kind: String,
    /// `claude` | `codex` | `agy`.
    pub agent: String,
    /// Unix milliseconds.
    pub started: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<u64>,
    /// Whether it ended well (absent while it runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// The CLI's own transcript of a native subagent, once it exists.
    pub transcript: Option<String>,
    /// Miso's log of the pass this row ran in (the whole pass for a native subagent).
    pub miso_log: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task: String,
    /// The native session of the pass that spawned a native subagent (where its transcript lives).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The serving process that runs this row (set while it runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Unix milliseconds of the serving process's last sign of life while the row runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat: Option<u64>,
}

/// A running row whose heartbeat is older than this has lost its server.
pub const HEARTBEAT_STALE_MS: u64 = 10_000;
/// How often the serving process refreshes the heartbeat of its running rows.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(2);

fn pid_alive(pid: u32) -> bool {
    pid == std::process::id() || Path::new(&format!("/proc/{pid}")).exists() || !Path::new("/proc/self").exists()
}

impl Row {
    /// Running, but its server is gone (dead pid or silent heartbeat). Rows without a heartbeat
    /// (written by an older Miso) are never lost.
    pub fn lost(&self, now: u64) -> bool {
        self.ended.is_none()
            && self.heartbeat.is_some_and(|h| now.saturating_sub(h) > HEARTBEAT_STALE_MS || self.pid.is_some_and(|p| !pid_alive(p)))
    }

    /// `state()`, with `lost` for a running row whose server is gone.
    pub fn state_at(&self, now: u64) -> &'static str {
        if self.lost(now) {
            "lost"
        } else {
            self.state()
        }
    }

    pub fn state(&self) -> &'static str {
        match (self.ended, self.ok) {
            (None, _) => "running",
            (Some(_), Some(false)) => "failed",
            _ => "done",
        }
    }
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// A row id as a file name: ids come from the CLIs' streams, so nothing but safe characters.
fn file_id(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect()
}

pub fn index_path(state: &Path, thread: &str) -> PathBuf {
    state.join("agents").join(format!("{thread}.json"))
}

pub fn log_path(state: &Path, thread: &str, id: &str) -> PathBuf {
    state.join("agents").join(thread).join(format!("{}.jsonl", file_id(id)))
}

/// The rows of a thread (empty when there is no index or it cannot be read).
pub fn read_index(state: &Path, thread: &str) -> Vec<Row> {
    if !valid_id(thread) {
        return vec![];
    }
    std::fs::read_to_string(index_path(state, thread)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn write_index(state: &Path, thread: &str, rows: &mut [Row]) {
    // rows of another (dead) server keep their own pid and old heartbeat
    let (me, now) = (std::process::id(), now_ms());
    for r in rows.iter_mut().filter(|r| r.ended.is_none() && r.pid.is_none_or(|p| p == me)) {
        (r.pid, r.heartbeat) = (Some(me), Some(now));
    }
    let path = index_path(state, thread);
    let Some(dir) = path.parent() else { return };
    // one temp file per write: servers of the same thread (and the heartbeat) can write at once
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = dir.join(format!("{thread}.json.{me}-{}.tmp", SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let _ = crate::private::dir(dir);
    if let Ok(body) = serde_json::to_string(rows) {
        let _ = crate::private::write_via(&tmp, &path, body.as_bytes());
    }
}

/// The rows of every thread served by this process, by index path: a turn reads the file once.
static ROWS: Mutex<Option<HashMap<PathBuf, Vec<Row>>>> = Mutex::new(None);

fn with_rows<R>(state: &Path, thread: &str, f: impl FnOnce(&mut Vec<Row>) -> R) -> R {
    let mut g = ROWS.lock().unwrap_or_else(|e| e.into_inner());
    let rows = g.get_or_insert_with(HashMap::new).entry(index_path(state, thread)).or_insert_with(|| read_index(state, thread));
    let r = f(rows);
    write_index(state, thread, rows);
    r
}

/// Refreshes the heartbeat of the running rows of this process every couple of seconds.
fn ensure_heartbeat() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("miso-heartbeat".into()).spawn(|| loop {
            std::thread::sleep(HEARTBEAT_EVERY);
            let mut g = ROWS.lock().unwrap_or_else(|e| e.into_inner());
            for (path, rows) in g.get_or_insert_with(HashMap::new).iter_mut() {
                if rows.iter().any(|r| r.ended.is_none() && r.pid == Some(std::process::id())) {
                    if let (Some(dir), Some(name)) = (path.parent(), path.file_stem().and_then(|n| n.to_str())) {
                        let state = dir.parent().unwrap_or(dir);
                        write_index(state, name, rows);
                    }
                }
            }
        });
    });
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn agent_name(a: AgentKind) -> &'static str {
    match a {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Antigravity => "agy",
        AgentKind::Acp => "acp",
    }
}

/// An adapter event as one log line (`None`: nothing worth following).
pub fn event_json(ev: &Event) -> Option<Value> {
    let cut = |s: &str| s.chars().take(MAX_OUTPUT).collect::<String>();
    Some(match ev {
        Event::Session(s) => json!({"k": "session", "id": s}),
        Event::Model(m) => json!({"k": "model", "model": m}),
        Event::Text(t) => json!({"k": "text", "text": cut(t)}),
        Event::TextDelta(t) => json!({"k": "delta", "text": t}),
        Event::Tool(t) => json!({"k": "tool", "title": t}),
        Event::ToolCall { id, title, .. } => json!({"k": "tool", "id": id, "title": title}),
        Event::ToolResult { id, ok, output } => json!({"k": "result", "id": id, "ok": ok, "output": cut(output)}),
        Event::Warning(w) => json!({"k": "warn", "text": w}),
        Event::Blocked(b) => json!({"k": "blocked", "text": b}),
        Event::Usage { input_tokens, output_tokens, cost_usd } => {
            json!({"k": "usage", "input": input_tokens, "output": output_tokens, "cost": cost_usd})
        }
        Event::SubagentStart { id, name, task } => json!({"k": "sub_start", "id": id, "name": name, "task": task}),
        Event::SubagentProgress { id, activity, tokens_add, tokens } => {
            json!({"k": "sub_progress", "id": id, "activity": activity, "add": tokens_add, "tokens": tokens})
        }
        Event::SubagentEnd { id, ok } => json!({"k": "sub_end", "id": id, "ok": ok}),
        Event::Result { ok, detail, .. } => json!({"k": "end", "ok": ok, "detail": detail}),
        _ => return None,
    })
}

/// Records one pass (the main one or a review pass) of a thread: its log, its own row and the rows
/// of the native subagents it spawns.
pub struct Recorder {
    state: PathBuf,
    thread: String,
    id: String,
    agent: &'static str,
    log: Option<std::fs::File>,
    log_path: PathBuf,
    /// The native session id of the pass (Claude's subagent folders are named after it).
    session: Option<String>,
    /// Native rows of this pass that run now.
    live: Vec<String>,
    last_resolve: Option<Instant>,
    enabled: bool,
}

impl Recorder {
    /// `kept`: the thread is on disk; nothing is written for one that is not.
    pub fn start(state: &Path, thread: &str, kept: bool, id: &str, name: &str, agent: AgentKind, model: Option<&str>) -> Recorder {
        let enabled = kept && valid_id(thread);
        let path = log_path(state, thread, id);
        let log = enabled
            .then(|| {
                let folder = path.parent()?;
                let _ = crate::private::dir(folder.parent()?);
                let _ = crate::private::dir(folder);
                // a pass id comes back in a later turn of the thread (`main`): its log starts afresh
                crate::private::create(&path).ok()
            })
            .flatten();
        let rec = Recorder {
            state: state.into(),
            thread: thread.into(),
            id: id.into(),
            agent: agent_name(agent),
            log,
            log_path: path.clone(),
            session: None,
            live: vec![],
            last_resolve: None,
            enabled,
        };
        if enabled {
            ensure_heartbeat();
            let row = Row {
                id: id.into(),
                name: name.into(),
                kind: "fusion".into(),
                agent: rec.agent.into(),
                started: now_ms(),
                ended: None,
                ok: None,
                transcript: None,
                miso_log: path.display().to_string(),
                model: model.map(String::from),
                task: String::new(),
                session: None,
                pid: None,
                heartbeat: None,
            };
            with_rows(state, thread, |rows| {
                rows.retain(|r| r.id != id);
                rows.push(row);
            });
        }
        rec
    }

    fn append(&mut self, v: &Value) {
        if let Some(f) = self.log.as_mut() {
            let mut v = v.clone();
            v["ms"] = json!(now_ms());
            let _ = writeln!(f, "{v}");
        }
    }

    /// Follows an adapter event: log line, new or ended native rows, transcript lookups.
    pub fn on_event(&mut self, ev: &Event) {
        if !self.enabled {
            return;
        }
        if let Some(v) = event_json(ev) {
            self.append(&v);
        }
        match ev {
            Event::Session(s) => self.session = self.session.take().or(Some(s.clone())),
            Event::Model(m) => {
                let (m, id) = (m.clone(), self.id.clone());
                self.edit(|rows| rows.iter_mut().filter(|r| r.id == id).for_each(|r| r.model = Some(m.clone())));
            }
            Event::SubagentStart { id, name, task } => {
                let row = Row {
                    id: id.clone(),
                    name: name.clone(),
                    kind: "native".into(),
                    agent: self.agent.into(),
                    started: now_ms(),
                    ended: None,
                    ok: None,
                    transcript: self.find_transcript(id).map(|p| p.display().to_string()),
                    miso_log: self.log_path.display().to_string(),
                    model: None,
                    task: task.clone(),
                    session: self.session.clone(),
                    pid: None,
                    heartbeat: None,
                };
                if !self.live.contains(id) {
                    self.live.push(id.clone());
                }
                self.edit(|rows| {
                    if !rows.iter().any(|r| r.id == row.id) {
                        rows.push(row);
                    }
                });
            }
            Event::SubagentProgress { id, .. } | Event::ToolResult { id, .. } if self.live.contains(id) => {
                // a call that only launched a background agent does not end it
                if let Event::ToolResult { ok, output, .. } = ev {
                    if !output.starts_with("Async agent launched") {
                        self.end_native(id, *ok);
                    }
                    return;
                }
                self.resolve_missing();
            }
            Event::SubagentEnd { id, ok } => self.end_native(id, *ok),
            _ => {}
        }
    }

    fn edit(&self, f: impl FnOnce(&mut Vec<Row>)) {
        with_rows(&self.state, &self.thread, f);
    }

    fn end_native(&mut self, id: &str, ok: bool) {
        let target: Vec<String> = match id {
            ALL_SUBAGENTS => self.live.clone(),
            OLDEST_SUBAGENT => self.live.first().cloned().into_iter().collect(),
            id => self.live.iter().filter(|l| *l == id).cloned().collect(),
        };
        if target.is_empty() {
            return;
        }
        self.live.retain(|l| !target.contains(l));
        let transcripts: Vec<Option<String>> = target.iter().map(|t| self.find_transcript(t).map(|p| p.display().to_string())).collect();
        let now = now_ms();
        self.edit(|rows| {
            for (t, tr) in target.iter().zip(transcripts) {
                if let Some(r) = rows.iter_mut().find(|r| &r.id == t) {
                    r.ended = Some(now);
                    r.ok = Some(ok);
                    r.transcript = r.transcript.take().or(tr);
                }
            }
        });
    }

    /// The transcript of a subagent shows up a little after its start: look again now and then.
    fn resolve_missing(&mut self) {
        if self.last_resolve.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return;
        }
        self.last_resolve = Some(Instant::now());
        let found: Vec<(String, String)> = self
            .live
            .iter()
            .filter(|id| read_index(&self.state, &self.thread).iter().any(|r| &r.id == *id && r.transcript.is_none()))
            .filter_map(|id| Some((id.clone(), self.find_transcript(id)?.display().to_string())))
            .collect();
        if !found.is_empty() {
            self.edit(|rows| {
                for (id, p) in &found {
                    rows.iter_mut().filter(|r| &r.id == id).for_each(|r| r.transcript = Some(p.clone()));
                }
            });
        }
    }

    fn find_transcript(&self, id: &str) -> Option<PathBuf> {
        match self.agent {
            "claude" => claude_transcript(&claude_home()?, self.session.as_deref()?, id),
            "codex" => {
                let dir = codex_rollout::sessions_dir()?;
                codex_rollout::find(&dir, id)
            }
            _ => None,
        }
    }

    /// The pass is over: its row and the native rows still running end with it.
    pub fn finish(&mut self, ok: bool) {
        if !self.enabled {
            return;
        }
        self.append(&json!({"k": "finish", "ok": ok}));
        let (id, live, now) = (self.id.clone(), std::mem::take(&mut self.live), now_ms());
        self.edit(|rows| {
            for r in rows.iter_mut().filter(|r| r.ended.is_none() && (r.id == id || live.contains(&r.id))) {
                r.ended = Some(now);
                r.ok = Some(ok);
            }
        });
    }
}

/// `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
pub fn claude_home() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))
}

/// The transcript of the Claude subagent launched by the tool call `tool_use_id`:
/// `projects/<encoded cwd>/<session>/subagents/agent-<id>.jsonl`, named by the `toolUseId` of its
/// `.meta.json` neighbour. Read-only; the session id is the one the stream gave.
pub fn claude_transcript(home: &Path, session: &str, tool_use_id: &str) -> Option<PathBuf> {
    if !valid_id(session) || tool_use_id.is_empty() {
        return None;
    }
    for proj in std::fs::read_dir(home.join("projects")).ok()?.flatten() {
        let dir = proj.path().join(session).join("subagents");
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if !p.to_string_lossy().ends_with(".meta.json") {
                continue;
            }
            let meta: Value = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
            if meta["toolUseId"] == tool_use_id {
                let jsonl = PathBuf::from(p.to_string_lossy().trim_end_matches(".meta.json").to_string() + ".jsonl");
                return jsonl.is_file().then_some(jsonl);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("miso-live-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn row(id: &str) -> Row {
        Row {
            id: id.into(),
            name: id.into(),
            kind: "fusion".into(),
            agent: "claude".into(),
            started: 1,
            ended: Some(2),
            ok: Some(true),
            transcript: None,
            miso_log: "x".into(),
            model: None,
            task: "t".repeat(2000),
            session: None,
            pid: None,
            heartbeat: None,
        }
    }

    /// Several servers can write the index of one thread: a reader must never see half a file.
    #[test]
    fn concurrent_writers_never_leave_a_torn_index() {
        let d = tmp("race");
        write_index(&d, "t-r", &mut [row("seed")]);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let reader = {
            let (d, stop) = (d.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut torn = 0;
                while !stop.load(Ordering::SeqCst) {
                    let body = std::fs::read_to_string(index_path(&d, "t-r")).unwrap_or_default();
                    if serde_json::from_str::<Vec<Row>>(&body).is_err() {
                        torn += 1;
                    }
                }
                torn
            })
        };
        let writers: Vec<_> = (0..6)
            .map(|w| {
                let d = d.clone();
                std::thread::spawn(move || {
                    for i in 0..150 {
                        write_index(&d, "t-r", &mut [row(&format!("w{w}-{i}")), row("b")]);
                    }
                })
            })
            .collect();
        writers.into_iter().for_each(|w| w.join().unwrap());
        stop.store(true, Ordering::SeqCst);
        assert_eq!(reader.join().unwrap(), 0, "a reader saw a torn or missing index");
        let left: Vec<_> = std::fs::read_dir(d.join("agents")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, [std::ffi::OsString::from("t-r.json")], "no temp file is left behind");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_index_follows_a_pass_and_its_subagents_and_is_written_atomically() {
        let d = tmp("index");
        let mut r = Recorder::start(&d, "t-1", true, "main", "main", AgentKind::Claude, Some("m"));
        let rows = read_index(&d, "t-1");
        assert_eq!((rows.len(), rows[0].id.as_str(), rows[0].kind.as_str(), rows[0].state()), (1, "main", "fusion", "running"));
        r.on_event(&Event::SubagentStart { id: "toolu_A".into(), name: "Explore".into(), task: "list".into() });
        r.on_event(&Event::SubagentStart { id: "toolu_A".into(), name: "Explore".into(), task: "again".into() });
        let rows = read_index(&d, "t-1");
        assert_eq!(rows.len(), 2, "one row per id");
        assert_eq!((rows[1].kind.as_str(), rows[1].agent.as_str(), rows[1].transcript.clone()), ("native", "claude", None));
        assert!(rows[1].miso_log.ends_with("agents/t-1/main.jsonl"));
        r.on_event(&Event::SubagentEnd { id: "toolu_A".into(), ok: false });
        assert_eq!(read_index(&d, "t-1")[1].state(), "failed");
        r.finish(true);
        let rows = read_index(&d, "t-1");
        assert!(rows.iter().all(|r| r.ended.is_some()));
        assert_eq!(rows[0].state(), "done");
        assert!(std::fs::read_dir(d.join("agents")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".tmp")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_running_row_carries_the_pid_and_heartbeat_of_its_server_and_a_dead_server_keeps_its_own() {
        let d = tmp("heartbeat");
        let mut rec = Recorder::start(&d, "t-hb", true, "main", "main", AgentKind::Claude, None);
        let r = read_index(&d, "t-hb").remove(0);
        assert_eq!(r.pid, Some(std::process::id()));
        assert!(r.heartbeat.is_some_and(|h| now_ms().saturating_sub(h) < 5_000));
        assert!(!r.lost(now_ms()));
        rec.finish(true);
        // an index left by a dead server is not refreshed by this one
        let mut stale = read_index(&d, "t-hb");
        stale[0].ended = None;
        (stale[0].pid, stale[0].heartbeat) = (Some(u32::MAX - 1), Some(1));
        write_index(&d, "t-hb2", &mut stale);
        let again = read_index(&d, "t-hb2");
        assert_eq!((again[0].pid, again[0].heartbeat), (Some(u32::MAX - 1), Some(1)));
        assert!(again[0].lost(now_ms()));
    }

    #[test]
    fn the_log_gets_one_json_line_per_event() {
        let d = tmp("log");
        let mut r = Recorder::start(&d, "t-2", true, "pass-judge-0", "judge", AgentKind::Codex, None);
        r.on_event(&Event::TextDelta("hi".into()));
        r.on_event(&Event::ToolCall { id: "c1".into(), title: "Bash ls".into(), input: Value::Null });
        r.on_event(&Event::ToolResult { id: "c1".into(), ok: true, output: "a b".into() });
        r.on_event(&Event::Usage { input_tokens: Some(3), output_tokens: Some(4), cost_usd: None });
        r.on_event(&Event::Tick);
        let log = std::fs::read_to_string(log_path(&d, "t-2", "pass-judge-0")).unwrap();
        let kinds: Vec<String> =
            log.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["k"].as_str().unwrap().to_string()).collect();
        assert_eq!(kinds, ["delta", "tool", "result", "usage"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_background_launch_does_not_end_the_row_but_its_notification_does() {
        let d = tmp("bg");
        let mut r = Recorder::start(&d, "t-3", true, "main", "main", AgentKind::Claude, None);
        r.on_event(&Event::SubagentStart { id: "a".into(), name: "w".into(), task: "t".into() });
        r.on_event(&Event::ToolResult { id: "a".into(), ok: true, output: "Async agent launched".into() });
        assert_eq!(read_index(&d, "t-3")[1].state(), "running");
        r.on_event(&Event::SubagentEnd { id: OLDEST_SUBAGENT.into(), ok: true });
        assert_eq!(read_index(&d, "t-3")[1].state(), "done");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_claude_transcript_is_found_by_the_tool_call_that_launched_it() {
        let d = tmp("tr");
        let sub = d.join("projects/-tmp-work/sess-1/subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("agent-abc.meta.json"), r#"{"toolUseId":"toolu_X"}"#).unwrap();
        assert_eq!(claude_transcript(&d, "sess-1", "toolu_X"), None, "no transcript yet");
        std::fs::write(sub.join("agent-abc.jsonl"), "{}\n").unwrap();
        assert_eq!(claude_transcript(&d, "sess-1", "toolu_X"), Some(sub.join("agent-abc.jsonl")));
        assert_eq!(claude_transcript(&d, "sess-1", "toolu_Y"), None);
        assert_eq!(claude_transcript(&d, "../x", "toolu_X"), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_invalid_thread_id_records_nothing() {
        let d = tmp("bad");
        let mut r = Recorder::start(&d, "../x", true, "main", "main", AgentKind::Claude, None);
        r.on_event(&Event::TextDelta("x".into()));
        r.finish(true);
        assert!(!d.join("agents").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
