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

/// A running agent, shared with `turn/interrupt`.
#[derive(Default)]
pub struct Running {
    pub interrupt: AtomicBool,
    /// Process group leaders of the agents of the turn that run now (the critics run together).
    pids: std::sync::Mutex<Vec<i32>>,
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
    let mut cmd = adapter.command(launch);
    cmd.current_dir(cwd).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if adapter.prompt_on_stdin() { Stdio::piped() } else { Stdio::null() });
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            end.spawn_error = Some(if e.kind() == std::io::ErrorKind::NotFound {
                format!("CLI not found: \"{}\" (check [cli] in the configuration and PATH)", launch.exe)
            } else {
                format!("cannot start \"{}\": {e}", launch.exe)
            });
            return end;
        }
    };
    run.add(child.id() as i32);
    if let Some(mut stdin) = child.stdin.take() {
        let p = launch.prompt.to_string();
        std::thread::spawn(move || {
            let _ = stdin.write_all(p.as_bytes());
        });
    }
    let (tx, rx) = mpsc::channel();
    if let Some(o) = child.stdout.take() {
        pipe(o, tx.clone(), false);
    }
    if let Some(e) = child.stderr.take() {
        pipe(e, tx.clone(), true);
    }
    drop(tx);
    let (mut interrupt_at, mut exited_at, mut status) = (None::<Instant>, None::<Instant>, None);
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Line::Out(l)) => {
                for ev in adapter.parse_line(&l) {
                    if let Event::Result { ok, detail, .. } = &ev {
                        end.result = Some((*ok, detail.clone()));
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
        if run.interrupt.load(Ordering::SeqCst) && interrupt_at.is_none() {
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
    /// The snapshot of the previous check, and what changed since the one before.
    prev: Option<String>,
    incr: String,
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
    /// The unified diffs since the turn's first look and since the previous check; moves the check on.
    fn refresh(&mut self) -> (String, String) {
        let Ok(now) = snapshot::take(&self.root) else { return Default::default() };
        let since_base = snapshot::diff(&self.root, &self.base, &now).map(|(d, _)| d).unwrap_or_default();
        let incr = if now == self.prev { String::new() } else { snapshot::diff_renames(&self.root, &self.prev, &now).unwrap_or_default() };
        self.prev = now;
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
            GitDiffer { cwd: cwd.to_path_buf(), prev: base.clone(), base, last: String::new(), incr: String::new(), watched: vec![] }
        })
    }

    fn refresh(&mut self) {
        let Some(base) = &self.base else { return };
        if let Ok(now) = snapshot::take(&self.cwd) {
            if let Ok((d, _)) = snapshot::diff(&self.cwd, base, &now) {
                self.last = d;
            }
            self.incr = match &self.prev {
                Some(p) if *p != now => snapshot::diff_renames(&self.cwd, p, &now).unwrap_or_default(),
                _ => String::new(),
            };
            self.prev = Some(now);
        }
    }
}

impl translate::Differ for GitDiffer {
    fn changes(&mut self, paths: &[String]) -> Vec<translate::Change> {
        self.refresh();
        let files = translate::split_git_diff(&self.last);
        let root = snapshot::root(&self.cwd);
        paths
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
                        let (since_base, _) = w.refresh();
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
            .collect()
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
        for w in &mut self.watched {
            let (_, incr) = w.refresh();
            out.extend(git_changes(&w.root, &incr));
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
    }
    profile
}
