//! Execution of one turn: route the request with Miso, run the chosen agent headless in its own
//! process group and hand every `Event` to a callback (the translator).

use crate::adapters::{self, Adapter, Event, Launch};
use crate::registry::{AgentKind, Config, Profile};
use crate::selector::{Decision, ManualChoice, Source};
use crate::snapshot;
use crate::{fusion, serve::translate};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A message of the user sent while the turn runs (`turn/steer`).
#[derive(Debug, Clone)]
pub struct SteerInput {
    /// `clientUserMessageId` of the client: the userMessage item carries it back.
    pub client_id: Option<String>,
    /// The `input` items of the request.
    pub items: Vec<serde_json::Value>,
}

/// Why a message cannot reach the agent now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotLive {
    /// A review pass runs: a reviewer must never be influenced by it.
    Review,
    /// The agent takes no message while it works, or the pass is ending.
    Agent,
}

/// The stdin of an agent that takes messages while it works.
#[derive(Default)]
struct Live {
    /// The agent the lines are written for (they are shaped by its adapter).
    kind: Option<AgentKind>,
    /// Where the lines go; `None` when no live agent runs or the stdin is being closed.
    tx: Option<mpsc::Sender<String>>,
    /// Messages written (the prompt counts) and messages the agent echoed back.
    sent: usize,
    acked: usize,
    /// Steers written and not yet echoed, oldest first, with the text sent.
    pending: std::collections::VecDeque<(SteerInput, String)>,
    /// The prompt's echo was seen (the first echo that is no steer).
    prompt_seen: bool,
    /// A server that takes the message as a request and answers it (`codex app-server`).
    rpc: Option<crate::adapters::codex_app::SteerFn>,
}

/// A running agent, shared with `turn/interrupt` and `turn/steer`.
#[derive(Default)]
pub struct Running {
    pub interrupt: AtomicBool,
    /// Process group leaders of the agents of the turn that run now (the critics run together).
    pids: std::sync::Mutex<Vec<i32>>,
    /// Id of the turn this belongs to (`expectedTurnId` of a steer).
    pub turn_id: std::sync::Mutex<String>,
    live: std::sync::Mutex<Live>,
    /// A review pass is running (or about to).
    review: AtomicBool,
}

impl Running {
    /// Stops the agents: SIGINT to every group now (their loops then wait the grace and kill).
    pub fn stop(&self) {
        self.interrupt.store(true, Ordering::SeqCst);
        for &p in self.pids.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            signal_group(p, libc::SIGINT);
        }
    }

    /// SIGKILL to every group still running.
    pub fn kill(&self) {
        for &p in self.pids.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            signal_group(p, libc::SIGKILL);
        }
    }

    /// A review pass starts: nothing the user says reaches it.
    pub fn set_review(&self, on: bool) {
        self.review.store(on, Ordering::SeqCst);
    }

    /// Sends the message to the agent now, if it takes messages while it works. The message is
    /// shown (as a userMessage item) when the agent echoes it back.
    pub fn steer(&self, input: SteerInput, text: &str) -> Result<(), NotLive> {
        if self.review.load(Ordering::SeqCst) {
            return Err(NotLive::Review);
        }
        let (tx, rpc, kind) = {
            let l = self.live.lock().unwrap_or_else(|e| e.into_inner());
            (l.tx.clone(), l.rpc.clone(), l.kind)
        };
        if let Some(rpc) = rpc {
            // the server answers: a message it refuses (the turn is ending) is the client's to queue
            self.live.lock().unwrap_or_else(|e| e.into_inner()).pending.push_back((input, text.to_string()));
            return match rpc(text) {
                Ok(()) => Ok(()),
                // sent, no answer yet: it may still be taken in, so it stays pending (its echo shows it)
                Err(adapters::codex_app::SteerErr::Unknown) => Ok(()),
                Err(adapters::codex_app::SteerErr::Refused(_)) => {
                    self.live.lock().unwrap_or_else(|e| e.into_inner()).pending.pop_back();
                    Err(NotLive::Agent)
                }
            };
        }
        let Some(tx) = tx else { return Err(NotLive::Agent) };
        let line = adapters::for_agent(kind.unwrap_or(AgentKind::Claude)).input_line(text);
        let mut l = self.live.lock().unwrap_or_else(|e| e.into_inner());
        if tx.send(line).is_err() {
            return Err(NotLive::Agent);
        }
        l.sent += 1;
        l.pending.push_back((input, text.to_string()));
        Ok(())
    }

    /// The agent echoed a message: the steer it answers, matched to the text that was sent (a
    /// message the agent adds itself, a skill loading, is none). On a stream that echoes every
    /// message of the stdin the first echo that is no steer is the prompt.
    fn echoed(&self, text: &str) -> Option<SteerInput> {
        let mut l = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let ours = l.pending.front().is_some_and(|(_, t)| t.trim() == text.trim());
        if l.rpc.is_none() {
            if ours {
                l.acked += 1;
            } else if !l.prompt_seen {
                l.prompt_seen = true;
                l.acked += 1;
            }
        }
        if ours {
            l.pending.pop_front().map(|p| p.0)
        } else {
            None
        }
    }

    /// The steers written and not echoed by the time the agent stopped (an interrupt, a crash).
    pub fn unanswered(&self) -> Vec<SteerInput> {
        self.live.lock().unwrap_or_else(|e| e.into_inner()).pending.drain(..).map(|p| p.0).collect()
    }

    /// Closes the stdin when every message was answered; false when one is still unanswered.
    fn close_if_answered(&self) -> bool {
        let mut l = self.live.lock().unwrap_or_else(|e| e.into_inner());
        if l.acked >= l.sent {
            l.tx = None;
            true
        } else {
            false
        }
    }

    fn close_live(&self) {
        let mut l = self.live.lock().unwrap_or_else(|e| e.into_inner());
        l.tx = None;
        l.rpc = None;
    }

    fn add(&self, pid: i32) {
        self.pids.lock().unwrap_or_else(|e| e.into_inner()).push(pid);
    }

    fn remove(&self, pid: i32) {
        self.pids.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| *p != pid);
    }
}

fn signal_group(pid: i32, sig: libc::c_int) {
    if pid > 0 {
        // SAFETY: kill(2) on the process group of a child we spawned.
        unsafe { libc::kill(-pid, sig) };
    }
}

/// How the run ended.
#[derive(Debug, Default)]
pub struct RunEnd {
    pub exited_ok: bool,
    pub result: Option<(bool, Option<String>)>,
    pub interrupted: bool,
    pub stderr_tail: Vec<String>,
    pub spawn_error: Option<String>,
}

pub const GRACE: Duration = Duration::from_secs(3);

/// How long a live agent that reported its result while a message or a background subagent was
/// unanswered is waited for before its stdin is closed anyway (the turn must never hang).
fn live_patience(subagents: bool) -> Duration {
    if let Some(ms) = std::env::var("MISO_LIVE_PATIENCE_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(if subagents { 120 } else { 20 })
}

/// The subagents started and not ended: a background one outlives the call that launched it.
#[derive(Default)]
struct OpenSubagents(Vec<String>);

impl OpenSubagents {
    fn see(&mut self, ev: &Event) {
        match ev {
            Event::SubagentStart { id, .. } if !self.0.contains(id) => self.0.push(id.clone()),
            Event::SubagentEnd { id, .. } => self.0.retain(|i| i != id),
            // the call that launched it returns at once for a background one
            Event::ToolResult { id, output, .. } if !output.starts_with("Async agent launched") => self.0.retain(|i| i != id),
            _ => {}
        }
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

enum Line {
    Out(String),
    Err(String),
}

fn pipe(r: impl std::io::Read + Send + 'static, tx: mpsc::Sender<Line>, err: bool) {
    std::thread::spawn(move || {
        for l in BufReader::new(r).lines().map_while(Result::ok) {
            if tx.send(if err { Line::Err(l) } else { Line::Out(l) }).is_err() {
                break;
            }
        }
    });
}

/// Spawns the agent and feeds `on_event` until it ends. `session` receives the native session id.
pub fn run_agent(adapter: &dyn Adapter, launch: &Launch, cwd: &Path, run: &Running, on_event: &mut dyn FnMut(Event)) -> RunEnd {
    let mut end = RunEnd::default();
    let (tx, rx) = mpsc::channel();
    // codex: the app-server takes messages while the turn runs; when it cannot start, `codex exec` runs the turn
    let mut app = None;
    if adapters::codex_app::wanted(launch) {
        let otx = tx.clone();
        let params = adapters::codex_app::Params {
            exe: launch.exe,
            cwd,
            prompt: launch.prompt,
            model: launch.profile.model.as_deref(),
            effort: launch.profile.effort.as_deref(),
            resume: launch.resume,
            extra_args: &launch.profile.extra_args,
        };
        // stopped while it starts: nothing runs, not even `codex exec`
        if run.interrupt.load(Ordering::SeqCst) {
            end.interrupted = true;
            return end;
        }
        match adapters::codex_app::start(
            params,
            Box::new(move |l| {
                let _ = otx.send(Line::Out(l));
            }),
            &run.interrupt,
            &|pid, up| if up { run.add(pid) } else { run.remove(pid) },
        ) {
            Ok(a) => app = Some(a),
            Err(adapters::codex_app::StartErr::Interrupted) => {
                end.interrupted = true;
                return end;
            }
            Err(adapters::codex_app::StartErr::Failed(e)) => {
                end.stderr_tail.push(format!("codex app-server unavailable ({e}): running codex exec"))
            }
        }
        if run.interrupt.load(Ordering::SeqCst) {
            end.interrupted = true;
            return end;
        }
    }
    let live = app.is_none() && adapter.prompt_on_stdin() && adapter.live_input(launch);
    let mut steer_rpc = None;
    let mut child = match app {
        Some((child, steer)) => {
            steer_rpc = Some(steer);
            child
        }
        None => {
            let mut cmd = adapter.command(launch);
            cmd.current_dir(cwd).stdout(Stdio::piped()).stderr(Stdio::piped());
            cmd.stdin(if adapter.prompt_on_stdin() { Stdio::piped() } else { Stdio::null() });
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    end.spawn_error = Some(if e.kind() == std::io::ErrorKind::NotFound {
                        format!("CLI not found: \"{}\" (check [cli] in the configuration and PATH)", launch.exe)
                    } else {
                        format!("cannot start \"{}\": {e}", launch.exe)
                    });
                    return end;
                }
            }
        }
    };
    run.add(child.id() as i32);
    if let Some(steer) = steer_rpc {
        let mut l = run.live.lock().unwrap_or_else(|e| e.into_inner());
        *l = Live { rpc: Some(steer), kind: Some(launch.profile.agent), ..Live::default() };
    }
    if let Some(mut stdin) = child.stdin.take() {
        if live {
            // the stdin stays open: a writer thread sends the lines and closes it when the last sender goes
            let (wtx, wrx) = mpsc::channel::<String>();
            let _ = wtx.send(adapter.input_line(launch.prompt));
            {
                let mut l = run.live.lock().unwrap_or_else(|e| e.into_inner());
                *l = Live { tx: Some(wtx), sent: 1, kind: Some(launch.profile.agent), ..Live::default() };
            }
            std::thread::spawn(move || {
                for line in wrx {
                    if writeln!(stdin, "{line}").and_then(|_| stdin.flush()).is_err() {
                        break;
                    }
                }
            });
        } else {
            let p = launch.prompt.to_string();
            std::thread::spawn(move || {
                let _ = stdin.write_all(p.as_bytes());
            });
        }
    }
    if let Some(o) = child.stdout.take() {
        pipe(o, tx.clone(), false);
    }
    if let Some(e) = child.stderr.take() {
        pipe(e, tx.clone(), true);
    }
    drop(tx);
    let echoing = live || run.live.lock().unwrap_or_else(|e| e.into_inner()).rpc.is_some();
    let (mut interrupt_at, mut exited_at, mut status) = (None::<Instant>, None::<Instant>, None);
    // a result that came while a message or a background subagent was unanswered: when the stdin
    // is closed anyway if nothing more arrives
    let mut waiting: Option<Instant> = None;
    let mut open = OpenSubagents::default();
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Line::Out(l)) => {
                for ev in adapter.parse_line(&l) {
                    if live {
                        waiting = waiting.map(|_| Instant::now());
                        open.see(&ev);
                    }
                    let ev = match ev {
                        Event::UserText(t) if echoing => match run.echoed(&t) {
                            Some(s) => Event::Steered { client_id: s.client_id, items: s.items },
                            None => continue,
                        },
                        Event::UserText(_) => continue,
                        ev => ev,
                    };
                    if let Event::Result { ok, detail, .. } = &ev {
                        end.result = Some((*ok, detail.clone()));
                        // the turn is over once every message was answered and no background subagent works
                        if live {
                            if open.is_empty() && run.close_if_answered() {
                                waiting = None;
                            } else {
                                waiting = Some(Instant::now());
                            }
                        }
                    }
                    on_event(ev);
                }
            }
            Ok(Line::Err(l)) => {
                end.stderr_tail.push(l);
                if end.stderr_tail.len() > 20 {
                    end.stderr_tail.remove(0);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => on_event(Event::Tick),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if let Some(t) = waiting {
            let patience = live_patience(!open.is_empty());
            if t.elapsed() > patience {
                run.close_live();
                waiting = None;
            }
        }
        if run.interrupt.load(Ordering::SeqCst) && interrupt_at.is_none() {
            run.close_live();
            interrupt_at = Some(Instant::now());
            end.interrupted = true;
            signal_group(child.id() as i32, libc::SIGINT);
        }
        if interrupt_at.is_some_and(|t| t.elapsed() > GRACE) {
            signal_group(child.id() as i32, libc::SIGKILL);
        }
        if status.is_none() {
            if let Ok(Some(s)) = child.try_wait() {
                status = Some(s);
                exited_at = Some(Instant::now());
            }
        }
        // a grandchild may keep the pipes open after the CLI exited
        if exited_at.is_some_and(|t| t.elapsed() > Duration::from_secs(2)) {
            break;
        }
    }
    if echoing {
        run.close_live();
    }
    let st = status.or_else(|| child.wait().ok());
    end.exited_ok = st.is_some_and(|s| s.success());
    run.remove(child.id() as i32);
    end
}

/// The unified diff of the turn from git snapshots; the files of the turn are read from it.
pub struct GitDiffer {
    cwd: std::path::PathBuf,
    /// The snapshot the turn started from; none outside a git repository.
    base: Option<String>,
    last: String,
    /// The latest snapshot taken, the one the shell changes were last read at (`mark`), and what
    /// changed since it: kept until `shell_changes` reads it, whoever took snapshots meanwhile.
    prev: Option<String>,
    mark: Option<String>,
    incr: String,
    /// Files a write tool already reported (`changes`): their change is no shell change.
    reported: std::collections::HashSet<String>,
    /// Other repositories the turn works in (the thread's folder may be `~`), least recent first.
    watched: Vec<Watched>,
}

/// Most repositories snapshotted besides the thread's own.
const WATCH_MAX: usize = 8;

struct Watched {
    root: std::path::PathBuf,
    base: String,
    prev: String,
}

impl Watched {
    /// The unified diffs since the turn's first look and since the shell changes were last read;
    /// `consume` moves that mark on (only the reader of the shell changes does).
    fn refresh(&mut self, consume: bool) -> (String, String) {
        let Ok(now) = snapshot::take(&self.root) else { return Default::default() };
        let since_base = snapshot::diff(&self.root, &self.base, &now).map(|(d, _)| d).unwrap_or_default();
        let incr = if now == self.prev { String::new() } else { snapshot::diff_renames(&self.root, &self.prev, &now).unwrap_or_default() };
        if consume {
            self.prev = now;
        }
        (since_base, incr)
    }
}

fn git_changes(root: &Path, diff: &str) -> Vec<translate::Change> {
    translate::split_git_diff_full(diff)
        .into_iter()
        .map(|(f, from, kind, diff)| match from {
            Some(old) => translate::Change {
                path: root.join(old).display().to_string(),
                kind,
                diff,
                moved_to: Some(root.join(f).display().to_string()),
            },
            None => translate::Change { path: root.join(f).display().to_string(), kind, diff, moved_to: None },
        })
        .collect()
}

impl GitDiffer {
    /// Outside a git repository there are no snapshots: the files are read against the HEAD of
    /// the repository that holds each of them (the folder of the thread may be `~`).
    pub fn start(cwd: &Path) -> Option<GitDiffer> {
        Some({
            let base = snapshot::take(cwd).ok();
            GitDiffer {
                cwd: cwd.to_path_buf(),
                prev: base.clone(),
                mark: base.clone(),
                base,
                last: String::new(),
                incr: String::new(),
                reported: Default::default(),
                watched: vec![],
            }
        })
    }

    /// Looks at the tree again: what changed since the turn began, and since the shell changes
    /// were last read (that one is kept until they are). A tree that cannot be read leaves no stale diff.
    fn refresh(&mut self) {
        let Some(base) = &self.base else { return };
        match snapshot::take(&self.cwd) {
            Ok(now) => {
                if let Ok((d, _)) = snapshot::diff(&self.cwd, base, &now) {
                    self.last = d;
                }
                self.incr = match &self.mark {
                    Some(m) if *m != now => snapshot::diff_renames(&self.cwd, m, &now).unwrap_or_default(),
                    _ => String::new(),
                };
                self.prev = Some(now);
            }
            Err(_) => self.incr.clear(),
        }
    }
}

impl translate::Differ for GitDiffer {
    fn changes(&mut self, paths: &[String]) -> Vec<translate::Change> {
        self.refresh();
        let files = translate::split_git_diff(&self.last);
        let root = snapshot::root(&self.cwd);
        let out: Vec<translate::Change> = paths
            .iter()
            .map(|p| {
                let rel = root.as_ref().and_then(|r| crate::guard::repo_relative(r, &self.cwd, p));
                let hit = rel.as_ref().and_then(|rel| files.iter().find(|(f, _, _)| f == rel));
                match (hit, &root) {
                    (Some((f, kind, body)), Some(r)) => {
                        translate::Change { path: r.join(f).display().to_string(), kind, diff: body.clone(), moved_to: None }
                    }
                    // in the thread's repository and unchanged
                    _ if rel.is_some() => translate::Change { path: p.clone(), kind: "update", diff: String::new(), moved_to: None },
                    // a repository watched since the turn started: its snapshots know
                    _ if self.watched.iter().any(|w| Path::new(p).starts_with(&w.root)) => {
                        let w = self.watched.iter_mut().find(|w| Path::new(p).starts_with(&w.root)).unwrap();
                        let (since_base, _) = w.refresh(false);
                        let rel = Path::new(p).strip_prefix(&w.root).unwrap().to_string_lossy().into_owned();
                        translate::split_git_diff(&since_base)
                            .into_iter()
                            .find(|(f, _, _)| *f == rel)
                            .map(|(_, kind, diff)| translate::Change { path: p.clone(), kind, diff, moved_to: None })
                            .unwrap_or_else(|| translate::vs_head(p))
                    }
                    // out of it: HEAD of its own repository is the baseline
                    _ => translate::vs_head(p),
                }
            })
            .collect();
        self.reported.extend(out.iter().map(|c| c.path.clone()));
        out
    }

    fn turn_diff(&mut self) -> String {
        self.refresh();
        self.last.clone()
    }

    fn shell_changes(&mut self) -> Vec<translate::Change> {
        self.refresh();
        let mut out = match snapshot::root(&self.cwd) {
            Some(root) => git_changes(&root, &self.incr),
            None => vec![],
        };
        // read: the next reading starts from here
        self.mark = self.prev.clone();
        self.incr.clear();
        for w in &mut self.watched {
            let (_, incr) = w.refresh(true);
            out.extend(git_changes(&w.root, &incr));
        }
        // a file a write tool reported is not reported again as the shell's
        out.retain(|c| !self.reported.contains(&c.path) && !c.moved_to.as_ref().is_some_and(|m| self.reported.contains(m)));
        self.reported.clear();
        out
    }

    fn watch(&mut self, dirs: &[String]) {
        let own = snapshot::root(&self.cwd).and_then(|r| std::fs::canonicalize(r).ok());
        for d in dirs {
            let mut dir = Path::new(d);
            while !dir.is_dir() {
                match dir.parent() {
                    Some(p) => dir = p,
                    None => break,
                }
            }
            let Some(root) = snapshot::root(dir).and_then(|r| std::fs::canonicalize(r).ok()) else { continue };
            if own.as_ref() == Some(&root) {
                continue;
            }
            if let Some(i) = self.watched.iter().position(|w| w.root == root) {
                // most recent last
                let w = self.watched.remove(i);
                self.watched.push(w);
            } else if let Ok(base) = snapshot::take(&root) {
                self.watched.push(Watched { root, prev: base.clone(), base });
                if self.watched.len() > WATCH_MAX {
                    self.watched.remove(0);
                }
            }
        }
    }
}

/// `standard` | `high` | `max` | `eco`, or a profile id: what the client's model picker chose.
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    Tier(fusion::Tier),
    Profile(String),
    /// A model of the native catalogue (`codex:gpt-6.3-astra`): agent and model.
    Native(String, String),
}

/// The tier slug of a model id (`miso-high`), if it is one.
pub fn tier_of_model(model: &str) -> Option<fusion::Tier> {
    model.strip_prefix("miso-").and_then(|t| t.parse().ok())
}

pub fn pick_of_model(cfg: &Config, model: Option<&str>) -> Option<Pick> {
    let m = model?;
    if let Some(t) = tier_of_model(m) {
        return Some(Pick::Tier(t));
    }
    if let Some(p) = cfg.profiles.iter().find(|p| p.id == m && p.enabled) {
        return Some(Pick::Profile(p.id.clone()));
    }
    let (agent, model) = m.split_once(':')?;
    AgentKind::parse(agent)?;
    Some(Pick::Native(agent.to_string(), model.to_string()))
}

pub fn source_label(s: &Source) -> String {
    match s {
        Source::Manual => "manual".into(),
        Source::SingleCandidate => "single candidate".into(),
        Source::Rule => "rule".into(),
        Source::Quota => "quota".into(),
        Source::Llm => "selector".into(),
        Source::Fallback(_) => "fallback".into(),
        other => format!("{other:?}").to_lowercase(),
    }
}

/// The route with its reason, for the debug log (the client only shows `models::route_label`).
pub fn route_line(d: &Decision) -> String {
    format!("◆ {} · {}: {}", d.profile.label().replace(" / ", " · "), source_label(&d.source), adapters::short(&d.reason, 100))
}

/// The agent holding a conversation, and what continuity needs to know about it.
#[derive(Debug, Clone)]
pub struct Holding {
    pub agent: AgentKind,
    /// Id of the configuration that answered the previous message.
    pub profile: Option<String>,
    /// Tokens of the previous turn (what another agent would read again).
    pub tokens: Option<u64>,
}

/// Routes `request`: an explicit profile is a manual choice, otherwise the tier decides. The
/// agent holding the thread is preferred while it has quota (its native session has the memory).
pub fn route(
    cfg: &Config,
    cwd: &Path,
    request: &str,
    pick: &Pick,
    effort: Option<&str>,
    holder: Option<Holding>,
) -> Result<(Decision, Vec<String>), String> {
    let (manual, tier) = match pick {
        Pick::Profile(id) => (ManualChoice { profile: Some(id.clone()), ..Default::default() }, fusion::Tier::from_config(&cfg.routing)),
        Pick::Tier(t) => (ManualChoice::default(), *t),
        Pick::Native(agent, model) => {
            let effort = effort.filter(|e| !e.is_empty());
            // agy takes the level inside the model id and refuses `--effort` next to a model
            let (model, effort) = if AgentKind::parse(agent) == Some(AgentKind::Antigravity) {
                (super::models::agy_with_effort(model, effort), None)
            } else {
                (model.clone(), effort.map(String::from))
            };
            (
                ManualChoice { agent: Some(agent.clone()), model: Some(model), effort, ..Default::default() },
                fusion::Tier::from_config(&cfg.routing),
            )
        }
    };
    let holding = holder.filter(|_| cfg.chat.sticky && !manual.is_set());
    let input = fusion::Input {
        holder_profile: holding.as_ref().and_then(|h| h.profile.clone()),
        holder_ctx: (holding.as_ref().and_then(|h| h.tokens), None),
        ..fusion::Input::default()
    };
    let prefer =
        holding.map(|h| h.agent).map(|agent| crate::Prefer { agent, keep: None, min_left: cfg.chat.sticky_min_pct / 100.0, lock: None });
    crate::decide_with(cfg, cwd, request, &manual, false, prefer.as_ref(), tier, &input)
}

/// The profile with the arguments of the chat permission level and the streaming flags.
pub fn headless_profile(cfg: &Config, p: &Profile) -> Profile {
    let mut profile = p.clone();
    profile.extra_args.extend(adapters::headless_permission_args(p.agent, &cfg.chat.permissions));
    if p.agent == AgentKind::Claude {
        profile.extra_args.push("--include-partial-messages".into());
        // the stdin stays open for the messages the user sends while the turn runs
        profile.extra_args.push(adapters::CLAUDE_LIVE_FLAG.into());
    }
    if p.agent == AgentKind::Codex && cfg.chat.codex_app_server {
        // a turn the user can talk to while it works runs through `codex app-server`
        profile.extra_args.push(adapters::codex_app::APP_FLAG.into());
    }
    profile
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(id: &str) -> SteerInput {
        SteerInput { client_id: Some(id.into()), items: vec![] }
    }

    fn live(r: &Running) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        *r.live.lock().unwrap() = Live { tx: Some(tx), sent: 1, kind: Some(AgentKind::Claude), ..Live::default() };
        rx
    }

    #[test]
    fn a_steer_waits_for_its_echo_and_the_stdin_closes_only_when_all_are_answered() {
        let r = Running::default();
        let rx = live(&r);
        assert!(r.echoed("the prompt").is_none(), "the first echo that is no steer is the prompt");
        r.steer(input("a"), "one").unwrap();
        r.steer(input("b"), "two").unwrap();
        assert_eq!(rx.try_iter().count(), 2);
        assert!(!r.close_if_answered(), "two messages are not answered yet");
        assert_eq!(r.echoed("one").unwrap().client_id.as_deref(), Some("a"));
        assert!(!r.close_if_answered());
        assert_eq!(r.echoed("two").unwrap().client_id.as_deref(), Some("b"));
        assert!(r.close_if_answered());
        // closed: nothing reaches the agent any more
        assert_eq!(r.steer(input("c"), "late"), Err(NotLive::Agent));
    }

    #[test]
    fn a_message_the_agent_adds_itself_is_not_the_echo_of_a_steer() {
        let r = Running::default();
        let _rx = live(&r);
        assert!(r.echoed("the prompt").is_none());
        r.steer(input("a"), "go left").unwrap();
        assert!(r.echoed("<skill loaded>").is_none(), "no steer matches it");
        assert!(!r.close_if_answered(), "the steer is still unanswered");
        assert_eq!(r.echoed("go left").unwrap().client_id.as_deref(), Some("a"));
        assert!(r.close_if_answered());
    }

    fn repo(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("miso-differ-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |a: &[&str]| assert!(std::process::Command::new("git").args(a).current_dir(&dir).status().unwrap().success());
        git(&["init", "-q"]);
        std::fs::write(dir.join("README"), "x\n").unwrap();
        git(&["add", "."]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
        dir
    }

    #[test]
    fn a_file_written_between_two_looks_is_still_a_shell_change() {
        use translate::Differ;
        let dir = repo("between");
        let mut d = GitDiffer::start(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        let first = d.shell_changes();
        assert_eq!(first.len(), 1, "{first:?}");
        // a second file appears, then something else looks at the tree (the turn's diff) before the
        // shell changes are read: it must not swallow the file
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        let _ = d.turn_diff();
        let second = d.shell_changes();
        assert_eq!(second.iter().map(|c| c.path.rsplit('/').next().unwrap()).collect::<Vec<_>>(), ["b.txt"], "{second:?}");
        assert!(d.shell_changes().is_empty(), "read once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_a_write_tool_reported_is_not_reported_again_as_the_shells() {
        use translate::Differ;
        let dir = repo("reported");
        let mut d = GitDiffer::start(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        std::fs::write(dir.join("sh.txt"), "s\n").unwrap();
        let named = d.changes(&[dir.join("a.txt").display().to_string()]);
        assert_eq!(named.len(), 1);
        let shell = d.shell_changes();
        assert_eq!(shell.iter().map(|c| c.path.rsplit('/').next().unwrap()).collect::<Vec<_>>(), ["sh.txt"], "{shell:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_review_takes_no_message_and_unanswered_ones_are_handed_back() {
        let r = Running::default();
        let _rx = live(&r);
        r.steer(input("a"), "one").unwrap();
        r.set_review(true);
        assert_eq!(r.steer(input("b"), "two"), Err(NotLive::Review));
        assert_eq!(r.unanswered().len(), 1);
    }

    #[test]
    fn a_background_subagent_outlives_the_call_that_launched_it() {
        let mut o = OpenSubagents::default();
        let start = |id: &str| Event::SubagentStart { id: id.into(), name: "w".into(), task: "t".into() };
        o.see(&start("a"));
        o.see(&start("b"));
        o.see(&Event::ToolResult { id: "a".into(), ok: true, output: "done".into() });
        o.see(&Event::ToolResult { id: "b".into(), ok: true, output: "Async agent launched".into() });
        assert!(!o.is_empty());
        o.see(&Event::SubagentEnd { id: "b".into(), ok: true });
        assert!(o.is_empty());
    }
}
