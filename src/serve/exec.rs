//! Execution of one turn: route the request with Miso, run the chosen agent headless in its own
//! process group and hand every `Event` to a callback (the translator).

use crate::adapters::{self, Adapter, Answer, Approval, Event, Launch};
use crate::registry::{AgentKind, Config, Profile};
use crate::selector::{Decision, ManualChoice, Source};
use crate::snapshot;
use crate::{
    fusion,
    serve::{approvals, translate},
};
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

/// A steer written to the agent and not yet echoed back.
#[derive(Debug, Clone)]
struct Pending {
    input: SteerInput,
    /// The text sent.
    text: String,
    /// Its own id: the `uuid` of the stdin line, the `clientUserMessageId` of the request. An echo
    /// that carries it back is matched by it, whatever the agent made of the text.
    id: String,
    /// Sent, the server did not answer in time: it may or may not have been taken in.
    unknown: bool,
}

/// A steer the agent stopped before taking in.
#[derive(Debug, Clone)]
pub struct Lost {
    pub input: SteerInput,
    /// Whether it may have been delivered after all (no answer, no echo).
    pub unknown: bool,
}

/// A fresh id for a message (a UUID: claude requires one).
fn message_id() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let rnd = ((std::process::id() as u64) << 20) ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        ms >> 16,
        ms & 0xffff,
        (rnd >> 48) & 0xfff,
        0x8000 | ((rnd >> 32) & 0x3fff),
        rnd & 0xffff_ffff_ffff
    )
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
    /// Steers written and not yet echoed, oldest first.
    pending: std::collections::VecDeque<Pending>,
    /// The id of the prompt's line, and whether its echo was seen.
    prompt_id: String,
    prompt_seen: bool,
    /// A server that takes the message as a request and answers it (`codex app-server`).
    rpc: Option<crate::adapters::codex_app::SteerFn>,
}

enum Copies {
    Kept(adapters::image::Copies),
    Over,
}

impl Default for Copies {
    fn default() -> Self {
        Copies::Kept(Default::default())
    }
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
    /// The images of the messages sent while the turn runs.
    copies: std::sync::Mutex<Copies>,
    /// Who is asked for the permissions of the agents, and the thread it is asked for.
    client: Option<std::sync::Arc<approvals::Client>>,
    thread: String,
}

impl Running {
    /// A turn of `thread` whose approval requests go to `client`.
    pub fn for_client(client: Option<std::sync::Arc<approvals::Client>>, thread: &str) -> Running {
        Running { client, thread: thread.to_string(), ..Running::default() }
    }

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

    /// Images the agent may read until the turn ends (deleted now when it just did).
    pub fn keep_until_end(&self, copies: adapters::image::Copies) {
        if let Copies::Kept(c) = &mut *self.copies.lock().unwrap_or_else(|e| e.into_inner()) {
            c.add(copies);
        }
    }

    /// The turn is over: its images are deleted.
    pub fn drop_copies(&self) {
        *self.copies.lock().unwrap_or_else(|e| e.into_inner()) = Copies::Over;
    }

    /// A review pass starts: nothing the user says reaches it.
    pub fn set_review(&self, on: bool) {
        self.review.store(on, Ordering::SeqCst);
    }

    fn live(&self) -> std::sync::MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sends the message to the agent now, if it takes messages while it works. The message is
    /// shown (as a userMessage item) when the agent echoes it back.
    pub fn steer(&self, input: SteerInput, text: &str, images: &[adapters::image::Image]) -> Result<(), NotLive> {
        if self.review.load(Ordering::SeqCst) {
            return Err(NotLive::Review);
        }
        let (tx, rpc, kind) = {
            let l = self.live();
            (l.tx.clone(), l.rpc.clone(), l.kind)
        };
        let id = message_id();
        let entry = Pending { input, text: text.to_string(), id: id.clone(), unknown: false };
        if let Some(rpc) = rpc {
            // the server answers: a message it refuses (the turn is ending) is the client's to queue
            self.live().pending.push_back(entry);
            return match rpc(text, &id, images) {
                Ok(()) => Ok(()),
                // sent, no answer yet: it may still be taken in, so it stays pending (its echo shows it)
                Err(adapters::codex_app::SteerErr::Unknown) => {
                    if let Some(p) = self.live().pending.iter_mut().find(|p| p.id == id) {
                        p.unknown = true;
                    }
                    Ok(())
                }
                // removed by its own id: an earlier one may have been refused meanwhile
                Err(adapters::codex_app::SteerErr::Refused(_)) => {
                    self.live().pending.retain(|p| p.id != id);
                    Err(NotLive::Agent)
                }
            };
        }
        let Some(tx) = tx else { return Err(NotLive::Agent) };
        let line = adapters::for_agent(kind.unwrap_or(AgentKind::Claude)).input_line_with_images(text, &id, images);
        let mut l = self.live();
        if tx.send(line).is_err() {
            return Err(NotLive::Agent);
        }
        l.sent += 1;
        l.pending.push_back(entry);
        Ok(())
    }

    /// The agent echoed a message: the steer it answers. It is found by its id when the echo
    /// carries one (a custom command comes back as a command tag, a `/path` message after the
    /// others), else by its text among every pending steer. A message the agent adds itself, a
    /// skill loading, is none. On a stream that echoes every message of the stdin the first echo
    /// that is no steer is the prompt.
    fn echoed(&self, text: &str, id: Option<&str>) -> Option<SteerInput> {
        let mut l = self.live();
        let by_id = id.and_then(|i| l.pending.iter().position(|p| p.id == i));
        let pos = by_id.or_else(|| l.pending.iter().position(|p| p.text.trim() == text.trim()));
        if l.rpc.is_none() && pos.is_none() {
            let is_prompt = id.is_some_and(|i| i == l.prompt_id) || (id.is_none() && !l.prompt_seen);
            if is_prompt && !l.prompt_seen {
                l.prompt_seen = true;
                l.acked += 1;
            }
            return None;
        }
        let p = l.pending.remove(pos?)?;
        if l.rpc.is_none() {
            l.acked += 1;
        }
        Some(p.input)
    }

    /// A `/command` steer still unechoed when a result arrives: claude answers a built-in command
    /// without echoing it, and the result is its answer. They are taken as answered.
    fn settle_commands(&self) -> Vec<SteerInput> {
        let mut l = self.live();
        if l.rpc.is_some() {
            return vec![];
        }
        let mut out = vec![];
        let mut i = 0;
        while i < l.pending.len() {
            if l.pending[i].text.trim_start().starts_with('/') {
                if let Some(p) = l.pending.remove(i) {
                    l.acked += 1;
                    out.push(p.input);
                }
            } else {
                i += 1;
            }
        }
        out
    }

    /// Whether [`Running::unanswered`] would report something (nothing is taken).
    pub fn has_unanswered(&self) -> bool {
        let l = self.live();
        !l.pending.is_empty()
    }

    /// The steers written and not echoed by the time the agent stopped (an interrupt, a crash).
    pub fn unanswered(&self) -> Vec<Lost> {
        self.live().pending.drain(..).map(|p| Lost { input: p.input, unknown: p.unknown }).collect()
    }

    /// Closes the stdin when every message was answered; false when one is still unanswered.
    fn close_if_answered(&self) -> bool {
        let mut l = self.live();
        if l.acked >= l.sent {
            l.tx = None;
            true
        } else {
            false
        }
    }

    fn close_live(&self) {
        let mut l = self.live();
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
/// unanswered is waited for, in silence, before its stdin is closed anyway. With the stdin closed
/// claude stops its background work after 10 minutes (`CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS`) and
/// exits as if done, so a subagent is waited for much longer (the interrupt still ends it).
fn live_patience(subagents: bool) -> Duration {
    let var = if subagents { "MISO_LIVE_BG_PATIENCE_MS" } else { "MISO_LIVE_PATIENCE_MS" };
    if let Some(ms) = std::env::var(var).ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(if subagents { 30 * 60 } else { 20 })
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

/// Whether this launch puts its requests to the user. The last permission mode counts: a review
/// pass adds `plan` after it.
fn asks(launch: &Launch) -> bool {
    let extra = &launch.profile.extra_args;
    match launch.profile.agent {
        AgentKind::Claude => {
            extra.iter().any(|a| a == "--permission-prompt-tool")
                && extra.iter().rposition(|a| a == "--permission-mode").and_then(|i| extra.get(i + 1)).is_some_and(|m| m == "default")
        }
        AgentKind::Codex => extra.iter().any(|a| a == adapters::codex_app::ASK_FLAG),
        _ => false,
    }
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
            images: launch.images,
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
        // (a server that did start is stopped by the loop below, which also knows its pid)
        if app.is_none() && run.interrupt.load(Ordering::SeqCst) {
            end.interrupted = true;
            return end;
        }
    }
    let live = app.is_none() && adapter.prompt_on_stdin() && adapter.live_input(launch);
    let asking = asks(launch);
    if asking && launch.profile.agent == AgentKind::Codex && app.is_none() {
        // once per thread: `codex exec` runs the turn, in the workspace-write sandbox, asking nothing
        if run.client.as_ref().is_some_and(|c| c.once(&run.thread, "codex-exec-cannot-ask")) {
            on_event(Event::Warning(
                "codex exec cannot ask for approval: codex runs in its workspace-write sandbox, what needs more is refused".into(),
            ));
        }
    }
    let mut steer_rpc = None;
    let mut answer_rpc = None;
    let mut child = match app {
        Some((child, steer, answer)) => {
            steer_rpc = Some(steer);
            answer_rpc = Some(answer);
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
        let mut l = run.live();
        *l = Live { rpc: Some(steer), kind: Some(launch.profile.agent), ..Live::default() };
    }
    if let Some(mut stdin) = child.stdin.take() {
        if live {
            // the stdin stays open: a writer thread sends the lines and closes it when the last sender goes
            let (wtx, wrx) = mpsc::channel::<String>();
            let prompt_id = message_id();
            let _ = wtx.send(adapter.input_line_with_images(launch.prompt, &prompt_id, launch.images));
            {
                let mut l = run.live();
                *l = Live { tx: Some(wtx), sent: 1, kind: Some(launch.profile.agent), prompt_id, ..Live::default() };
            }
            std::thread::spawn(move || {
                for line in wrx {
                    if writeln!(stdin, "{line}").and_then(|_| stdin.flush()).is_err() {
                        break;
                    }
                }
            });
        } else {
            let p = adapter.stdin_text(launch);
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
    let echoing = live || run.live().rpc.is_some();
    let (mut interrupt_at, mut exited_at, mut status) = (None::<Instant>, None::<Instant>, None);
    // a result that came while a message or a background subagent was unanswered: when the stdin
    // is closed anyway if nothing more arrives
    let mut waiting: Option<Instant> = None;
    let mut open = OpenSubagents::default();
    let mut asks = approvals::Asks::new(asking, run.client.clone(), &run.thread);
    let reply = |a: &Approval, d: Answer, why: &str| match &answer_rpc {
        Some(answer) => {
            let word = match d {
                Answer::Accept | Answer::AcceptForSession => "accept",
                Answer::Decline => "decline",
                Answer::Cancel => "cancel",
            };
            answer(&a.id, serde_json::json!({"decision": word}));
        }
        None => {
            if let Some(tx) = run.live().tx.clone() {
                let _ = tx.send(adapters::claude::approval_reply(a, d, why));
            }
        }
    };
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Line::Out(l)) => {
                for ev in adapter.parse_line(&l) {
                    if live {
                        waiting = waiting.map(|_| Instant::now());
                        open.see(&ev);
                    }
                    let ev = match ev {
                        Event::UserText { text, id } if echoing => match run.echoed(&text, id.as_deref()) {
                            Some(s) => Event::Steered { client_id: s.client_id, items: s.items },
                            None => continue,
                        },
                        Event::UserText { .. } => continue,
                        // its stdin is closed already: no answer can reach it, claude refuses itself
                        Event::Approval(_) if answer_rpc.is_none() && run.live().tx.is_none() => continue,
                        Event::Approval(a) => {
                            asks.ask(*a, message_id(), &reply, on_event);
                            continue;
                        }
                        Event::ApprovalCancelled { id } => {
                            asks.cancelled(&id, on_event);
                            continue;
                        }
                        // the refusals the user just made are no news
                        Event::Denials(n) => match n.saturating_sub(asks.take_refused()) {
                            0 => continue,
                            n => Event::Denials(n),
                        },
                        ev => ev,
                    };
                    if let Event::Result { ok, detail, .. } = &ev {
                        // a built-in command (`/help me`) is answered without an echo: the
                        // result that follows is its answer
                        if echoing {
                            for s in run.settle_commands() {
                                on_event(Event::Steered { client_id: s.client_id, items: s.items });
                            }
                        }
                        end.result = Some((*ok, detail.clone()));
                        // the turn is over once every message was answered and no background subagent works
                        if live {
                            if open.is_empty() && asks.is_empty() && run.close_if_answered() {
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
        // "cancel": the whole turn stops
        if asks.poll(&reply, on_event) {
            run.stop();
        }
        // a user who has not answered yet is not an agent gone silent
        if !asks.is_empty() {
            waiting = waiting.map(|_| Instant::now());
        }
        if let Some(t) = waiting {
            let patience = live_patience(!open.is_empty());
            if t.elapsed() > patience {
                run.close_live();
                waiting = None;
            }
        }
        if run.interrupt.load(Ordering::SeqCst) && interrupt_at.is_none() {
            asks.deny_all(&reply, on_event);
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
    // whatever still waits has nobody to go to
    asks.deny_all(&reply, on_event);
    // the agent may have exited on the signal before the loop looked at the flag
    if run.interrupt.load(Ordering::SeqCst) {
        end.interrupted = true;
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
    /// Files a write tool already reported (`changes`), by normalised path, with the repository
    /// and the snapshot of it the report was made at: only what changed after is a shell change.
    reported: std::collections::HashMap<String, Reported>,
    /// Other repositories the turn works in (the thread's folder may be `~`), least recent first.
    watched: Vec<Watched>,
}

struct Reported {
    root: Option<std::path::PathBuf>,
    snap: Option<String>,
}

/// A path as the repository's own tools name it: its folder resolved, so that `~/x` and the
/// real path of a link compare equal, even when the file no longer exists.
fn norm(p: &str) -> String {
    let path = Path::new(p);
    match (path.parent().and_then(|d| std::fs::canonicalize(d).ok()), path.file_name()) {
        (Some(d), Some(f)) => d.join(f).display().to_string(),
        _ => p.to_string(),
    }
}

/// Most repositories snapshotted besides the thread's own.
const WATCH_MAX: usize = 8;

struct Watched {
    root: std::path::PathBuf,
    base: String,
    prev: String,
    /// The latest snapshot a look took.
    seen: String,
}

impl Watched {
    /// The unified diffs since the turn's first look and since the shell changes were last read;
    /// `consume` moves that mark on (only the reader of the shell changes does).
    fn refresh(&mut self, consume: bool) -> (String, String) {
        let Ok(now) = snapshot::take(&self.root) else { return Default::default() };
        self.seen = now.clone();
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
    fn refresh(&mut self) -> bool {
        let Some(base) = &self.base else { return false };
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
                true
            }
            Err(_) => {
                self.incr.clear();
                false
            }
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
        // remembered with the repository and the tree it was reported at: a later change of the
        // same file is another matter
        for c in &out {
            let (root, snap) = if let Some(r) = root.as_ref().filter(|r| crate::guard::repo_relative(r, &self.cwd, &c.path).is_some()) {
                (Some(r.clone()), self.prev.clone())
            } else if let Some(w) = self.watched.iter().find(|w| Path::new(&c.path).starts_with(&w.root)) {
                (Some(w.root.clone()), Some(w.seen.clone()))
            } else {
                // a repository the turn has not been watching: its tree as of this report
                let dir = Path::new(&c.path).parent().map(Path::to_path_buf).unwrap_or_default();
                let r = snapshot::root(&dir);
                let snap = r.as_ref().and_then(|r| snapshot::take(r).ok());
                (r, snap)
            };
            self.reported.insert(norm(&c.path), Reported { root, snap });
        }
        out
    }

    fn turn_diff(&mut self) -> String {
        self.refresh();
        self.last.clone()
    }

    fn shell_changes(&mut self) -> Vec<translate::Change> {
        // a tree that cannot be read now loses nothing: the mark stays where it was
        let looked = self.refresh();
        let root = snapshot::root(&self.cwd);
        let mut out = match &root {
            Some(root) if looked => git_changes(root, &self.incr),
            _ => vec![],
        };
        if looked {
            // read: the next reading starts from here
            self.mark = self.prev.clone();
        }
        self.incr.clear();
        for w in &mut self.watched {
            let (_, incr) = w.refresh(true);
            out.extend(git_changes(&w.root, &incr));
        }
        // a file a write tool reported is the shell's only for what changed after that report:
        // each is read from the tree of its own repository as it was then
        let own = root.as_ref().map(|r| norm(&r.display().to_string()));
        let mut reported = std::mem::take(&mut self.reported);
        let hidden = |c: &translate::Change, rep: &std::collections::HashMap<String, Reported>| {
            rep.contains_key(&norm(&c.path)) || c.moved_to.as_ref().is_some_and(|m| rep.contains_key(&norm(m)))
        };
        out.retain(|c| !hidden(c, &reported));
        let mut groups: Vec<(std::path::PathBuf, String, String, Vec<String>)> = vec![];
        let mut kept = std::collections::HashMap::new();
        for (path, rep) in reported.drain() {
            let (Some(r), Some(snap)) = (rep.root.clone(), rep.snap.clone()) else { continue };
            let now = if own.as_deref() == Some(norm(&r.display().to_string()).as_str()) {
                if !looked {
                    kept.insert(path, rep);
                    continue;
                }
                self.prev.clone()
            } else if let Some(w) = self.watched.iter().find(|w| w.root == r) {
                Some(w.prev.clone())
            } else {
                snapshot::take(&r).ok()
            };
            let Some(now) = now else { continue };
            match groups.iter_mut().find(|g| g.0 == r && g.1 == snap) {
                Some(g) => g.3.push(path),
                None => groups.push((r, snap, now, vec![path])),
            }
        }
        self.reported = kept;
        for (r, snap, now, paths) in groups {
            if snap == now {
                continue;
            }
            let Ok(d) = snapshot::diff_renames(&r, &snap, &now) else { continue };
            out.extend(
                git_changes(&r, &d)
                    .into_iter()
                    .filter(|c| paths.contains(&norm(&c.path)) || c.moved_to.as_ref().is_some_and(|m| paths.contains(&norm(m)))),
            );
        }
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
                self.watched.push(Watched { root, prev: base.clone(), seen: base.clone(), base });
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
    /// Seconds since its last answer.
    pub idle: Option<u64>,
}

/// Routes `request`: an explicit profile is a manual choice, otherwise the tier decides. The
/// agent holding the thread is preferred while it has quota (its native session has the memory).
#[cfg(test)]
pub fn route(
    cfg: &Config,
    cwd: &Path,
    request: &str,
    pick: &Pick,
    effort: Option<&str>,
    holder: Option<Holding>,
) -> Result<(Decision, Vec<String>), String> {
    route_with_images(cfg, cwd, request, pick, effort, holder, false, fusion::Input::default())
}

/// Whether an agent can see an attached image, natively or by opening Miso's copy (agy).
pub fn sees_images(kind: AgentKind) -> bool {
    takes_images(kind) || kind == AgentKind::Antigravity
}

/// Whether the image itself is part of the agent's input. Agy's has no known image part: it is
/// given the path of the copy, which its `read_file` tool opens as a picture.
pub fn takes_images(kind: AgentKind) -> bool {
    matches!(kind, AgentKind::Claude | AgentKind::Codex)
}

/// How `kind` is given images: as part of its input, or as paths added to its prompt.
pub fn with_images<'a>(kind: AgentKind, prompt: &str, images: &'a [adapters::image::Image]) -> (String, &'a [adapters::image::Image]) {
    if images.is_empty() || takes_images(kind) {
        return (prompt.to_string(), images);
    }
    let paths: Vec<String> = images.iter().map(|i| i.path.display().to_string()).collect();
    (format!("{prompt}\nAttached images (read these files): {}", paths.join(", ")), &[])
}

/// [`route`], for a message that carries images: unless the user picked an agent, those that do
/// not see images are left out of the choice (when another one is enabled), the one holding the
/// thread included. `convo`: what the router may know of the conversation (its last exchanges...).
#[allow(clippy::too_many_arguments)]
pub fn route_with_images(
    cfg: &Config,
    cwd: &Path,
    request: &str,
    pick: &Pick,
    effort: Option<&str>,
    holder: Option<Holding>,
    images: bool,
    convo: fusion::Input,
) -> Result<(Decision, Vec<String>), String> {
    let manual_pick = !matches!(pick, Pick::Tier(_));
    let mut narrowed;
    let (cfg, holder) = if images && !manual_pick && cfg.profiles.iter().any(|p| p.enabled && sees_images(p.agent)) {
        narrowed = cfg.clone();
        for p in narrowed.profiles.iter_mut().filter(|p| !sees_images(p.agent)) {
            p.enabled = false;
        }
        (&narrowed, holder.filter(|h| sees_images(h.agent)))
    } else {
        (cfg, holder)
    };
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
        holder_idle: holding.as_ref().and_then(|h| h.idle),
        ..convo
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
    if p.agent == AgentKind::Codex && cfg.chat.permissions == adapters::ASK {
        profile.extra_args.push(adapters::codex_app::ASK_FLAG.into());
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
        *r.live() = Live { tx: Some(tx), sent: 1, kind: Some(AgentKind::Claude), prompt_id: "prompt-id".into(), ..Live::default() };
        rx
    }

    #[test]
    fn a_message_with_an_image_is_not_routed_to_an_agent_that_cannot_see_it() {
        let cfg = Config::parse(
            "reference = \"a\"\n[cli]\nclaude = \"/bin/sh\"\n[[profile]]\nid = \"a\"\nagent = \"acp:x\"\nclass = \"frontier\"\n[[acp]]\nname = \"x\"\ncommand = [\"/bin/sh\"]\n[[profile]]\nid = \"b\"\nagent = \"claude\"\nmodel = \"m\"\neffort = \"low\"\nclass = \"fast\"\n",
        )
        .unwrap();
        let pick = Pick::Tier(fusion::Tier::Standard);
        let dir = std::env::temp_dir();
        for _ in 0..3 {
            let (d, _) = route_with_images(&cfg, &dir, "describe it", &pick, None, None, true, fusion::Input::default()).unwrap();
            assert_eq!(d.profile.agent, AgentKind::Claude);
        }
        // the user's own pick is kept
        let manual = Pick::Profile("a".into());
        let (d, _) = route_with_images(&cfg, &dir, "describe it", &manual, None, None, true, fusion::Input::default()).unwrap();
        assert_eq!(d.profile.agent, AgentKind::Acp);
        assert!(sees_images(AgentKind::Antigravity) && !takes_images(AgentKind::Antigravity));
    }

    #[test]
    fn a_steer_waits_for_its_echo_and_the_stdin_closes_only_when_all_are_answered() {
        let r = Running::default();
        let rx = live(&r);
        assert!(r.echoed("the prompt", None).is_none(), "the first echo that is no steer is the prompt");
        r.steer(input("a"), "one", &[]).unwrap();
        r.steer(input("b"), "two", &[]).unwrap();
        assert_eq!(rx.try_iter().count(), 2);
        assert!(!r.close_if_answered(), "two messages are not answered yet");
        assert_eq!(r.echoed("one", None).unwrap().client_id.as_deref(), Some("a"));
        assert!(!r.close_if_answered());
        assert_eq!(r.echoed("two", None).unwrap().client_id.as_deref(), Some("b"));
        assert!(r.close_if_answered());
        // closed: nothing reaches the agent any more
        assert_eq!(r.steer(input("c"), "late", &[]), Err(NotLive::Agent));
    }

    #[test]
    fn a_message_the_agent_adds_itself_is_not_the_echo_of_a_steer() {
        let r = Running::default();
        let _rx = live(&r);
        assert!(r.echoed("the prompt", None).is_none());
        r.steer(input("a"), "go left", &[]).unwrap();
        assert!(r.echoed("<skill loaded>", None).is_none(), "no steer matches it");
        assert!(!r.close_if_answered(), "the steer is still unanswered");
        assert_eq!(r.echoed("go left", None).unwrap().client_id.as_deref(), Some("a"));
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
    fn a_shell_command_changing_a_file_a_tool_wrote_is_shown_by_what_it_changed() {
        use translate::Differ;
        let dir = repo("fmt");
        let mut d = GitDiffer::start(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        let named = d.changes(&[dir.join("a.txt").display().to_string()]);
        assert_eq!(named.len(), 1);
        // a formatter rewrites it: the shell's change is the diff since the tool's write
        std::fs::write(dir.join("a.txt"), "FORMATTED\n").unwrap();
        let shell = d.shell_changes();
        assert_eq!(shell.len(), 1, "{shell:?}");
        assert!(shell[0].diff.contains("-a") && shell[0].diff.contains("+FORMATTED"), "{}", shell[0].diff);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tree_that_cannot_be_read_loses_no_change() {
        use translate::Differ;
        let dir = repo("failsnap");
        let mut d = GitDiffer::start(&dir).unwrap();
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        let _ = d.turn_diff();
        std::fs::rename(dir.join(".git"), dir.join("../gone.git")).unwrap();
        let during = d.shell_changes();
        std::fs::rename(dir.join("../gone.git"), dir.join(".git")).unwrap();
        assert!(during.is_empty());
        let after = d.shell_changes();
        assert_eq!(after.len(), 1, "b.txt after a failed look: {after:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn id_of_line(line: &str) -> String {
        serde_json::from_str::<serde_json::Value>(line).unwrap()["uuid"].as_str().unwrap().to_string()
    }

    #[test]
    fn an_echo_is_found_by_its_id_whatever_became_of_the_text_and_in_any_order() {
        let r = Running::default();
        let rx = live(&r);
        r.steer(input("a"), "/review the diff", &[]).unwrap();
        r.steer(input("b"), "second", &[]).unwrap();
        r.steer(input("c"), "/deploy now", &[]).unwrap();
        let ids: Vec<String> = rx.try_iter().map(|l| id_of_line(&l)).collect();
        // claude echoes the plain message first, then the commands, one of them as a command tag
        assert_eq!(r.echoed("second", Some(&ids[1])).unwrap().client_id.as_deref(), Some("b"));
        assert_eq!(r.echoed("<command-message>deploy</command-message>", Some(&ids[2])).unwrap().client_id.as_deref(), Some("c"));
        assert!(!r.close_if_answered(), "the first message is still unanswered");
        assert_eq!(r.echoed("/review the diff", None).unwrap().client_id.as_deref(), Some("a"), "no id back: by text");
        // the prompt's echo counts, by its id
        assert!(r.echoed("the prompt", Some("prompt-id")).is_none());
        assert!(r.close_if_answered());
    }

    #[test]
    fn a_refused_steer_removes_itself_and_not_another() {
        let r = std::sync::Arc::new(Running::default());
        let f: adapters::codex_app::SteerFn = std::sync::Arc::new(|t: &str, _id: &str, _i: &[adapters::image::Image]| {
            if t == "big" {
                std::thread::sleep(Duration::from_millis(200));
                Err(adapters::codex_app::SteerErr::Refused("too large".into()))
            } else {
                Ok(())
            }
        });
        r.live().rpc = Some(f);
        let r2 = r.clone();
        let h = std::thread::spawn(move || r2.steer(input("big"), "big", &[]));
        std::thread::sleep(Duration::from_millis(50));
        r.steer(input("ok"), "ok", &[]).unwrap();
        assert!(h.join().unwrap().is_err());
        let left = r.unanswered();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].input.client_id.as_deref(), Some("ok"));
    }

    #[test]
    fn a_steer_with_no_answer_is_reported_as_unknown_when_the_agent_stops() {
        let r = Running::default();
        r.live().rpc =
            Some(std::sync::Arc::new(|_: &str, _: &str, _: &[adapters::image::Image]| Err(adapters::codex_app::SteerErr::Unknown)));
        r.steer(input("slow"), "x", &[]).unwrap();
        assert!(r.unanswered()[0].unknown);
    }

    #[test]
    fn a_built_in_command_is_answered_by_the_result_not_lost() {
        let r = Running::default();
        let _rx = live(&r);
        r.steer(input("h"), "/help me", &[]).unwrap();
        r.steer(input("t"), "plain", &[]).unwrap();
        let done = r.settle_commands();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].client_id.as_deref(), Some("h"));
        // the plain message is still unanswered
        assert_eq!(r.unanswered().len(), 1);
    }

    #[test]
    fn a_codex_echo_is_found_among_all_the_pending_steers() {
        let r = Running::default();
        r.live().rpc = Some(std::sync::Arc::new(|_: &str, _: &str, _: &[adapters::image::Image]| Ok(())));
        for (c, t) in [("a", "one"), ("b", "two"), ("c", "three")] {
            r.steer(input(c), t, &[]).unwrap();
        }
        assert_eq!(r.echoed("three", None).unwrap().client_id.as_deref(), Some("c"));
        assert_eq!(r.echoed("one", None).unwrap().client_id.as_deref(), Some("a"));
        assert_eq!(r.unanswered().len(), 1);
    }

    fn reported_by_tool(d: &mut GitDiffer, f: &std::path::Path) -> Vec<translate::Change> {
        use translate::Differ;
        d.changes(&[f.display().to_string()])
    }

    #[test]
    fn a_format_that_changes_nothing_shows_nothing() {
        use translate::Differ;
        let dir = repo("zz1");
        let mut d = GitDiffer::start(&dir).unwrap();
        let f = dir.join("a.txt");
        std::fs::write(&f, "a\n").unwrap();
        reported_by_tool(&mut d, &f);
        assert!(d.shell_changes().is_empty());
    }
    #[test]
    fn an_edit_a_format_and_an_edit_are_each_shown_once() {
        use translate::Differ;
        let dir = repo("zz2");
        let mut d = GitDiffer::start(&dir).unwrap();
        let f = dir.join("README");
        std::fs::write(&f, "x\n1\n").unwrap();
        reported_by_tool(&mut d, &f);
        std::fs::write(&f, "x\n1\nfmt\n").unwrap();
        let s = d.shell_changes();
        assert_eq!(s.len(), 1);
        assert!(s[0].diff.contains("+fmt") && !s[0].diff.contains("\n+1\n"), "{s:?}");
        std::fs::write(&f, "x\n1\nfmt\n2\n").unwrap();
        let e = reported_by_tool(&mut d, &f);
        assert!(e[0].diff.contains("+2"), "{e:?}");
        assert!(d.shell_changes().is_empty());
        std::fs::write(&f, "x\n1\nfmt\n2\nagain\n").unwrap();
        let s = d.shell_changes();
        assert_eq!(s.len(), 1);
        assert!(s[0].diff.contains("+again") && !s[0].diff.contains("\n+2\n"), "{s:?}");
    }
    #[test]
    fn a_shell_revert_of_an_edit_of_the_same_turn_is_shown() {
        use translate::Differ;
        let dir = repo("zz3");
        let mut d = GitDiffer::start(&dir).unwrap();
        let f = dir.join("README");
        std::fs::write(&f, "x\n1\n").unwrap();
        reported_by_tool(&mut d, &f);
        std::fs::write(&f, "x\n").unwrap(); // git checkout README
        let s = d.shell_changes();
        assert_eq!(s.len(), 1, "the revert by the shell: {s:?}");
    }
    #[test]
    fn a_formatter_in_a_watched_repository_is_shown() {
        use translate::Differ;
        let home = std::env::temp_dir().join(format!("zzhome-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let dir = std::fs::canonicalize(repo("zz4")).unwrap();
        let f = dir.join("README");
        let mut d = GitDiffer::start(&home).unwrap();
        d.watch(&[f.display().to_string()]);
        std::fs::write(&f, "x\n1\n").unwrap();
        reported_by_tool(&mut d, &f);
        std::fs::write(&f, "x\n1\nfmt\n").unwrap();
        let s = d.shell_changes();
        assert_eq!(s.len(), 1, "the shell's change in the watched repo: {s:?}");
    }

    #[test]
    fn a_formatter_in_a_repository_the_thread_never_named_is_shown() {
        use translate::Differ;
        let home = std::env::temp_dir().join(format!("zzhome2-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let dir = std::fs::canonicalize(repo("other")).unwrap();
        let f = dir.join("README");
        let mut d = GitDiffer::start(&home).unwrap();
        std::fs::write(&f, "x\n1\n").unwrap();
        reported_by_tool(&mut d, &f);
        std::fs::write(&f, "x\n1\nfmt\n").unwrap();
        let s = d.shell_changes();
        assert_eq!(s.len(), 1, "{s:?}");
        assert!(s[0].diff.contains("+fmt"), "{}", s[0].diff);
    }

    #[test]
    fn a_review_takes_no_message_and_unanswered_ones_are_handed_back() {
        let r = Running::default();
        let _rx = live(&r);
        r.steer(input("a"), "one", &[]).unwrap();
        r.set_review(true);
        assert_eq!(r.steer(input("b"), "two", &[]), Err(NotLive::Review));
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
