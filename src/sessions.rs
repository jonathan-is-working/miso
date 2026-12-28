//! Local persistence of tasks and runs in a single JSON file.

use crate::registry::Profile;
use crate::selector::{LlmUsage, Source};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Starting,
    Running,
    Finished,
    /// Exit code 0 but no end event: the process ended cleanly, nothing proves the work was done.
    Suspect,
    Failed,
    Interrupted,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Status::Starting => "starting",
            Status::Running => "running",
            Status::Finished => "finished",
            Status::Suspect => "suspect",
            Status::Failed => "failed",
            Status::Interrupted => "interrupted",
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    /// The part of `input_tokens` read from the prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
}

impl Usage {
    pub fn describe(&self) -> String {
        let tok = match (self.input_tokens, self.output_tokens) {
            (None, None) => "tokens unknown".to_string(),
            (i, o) => format!(
                "{} tokens in / {} out",
                i.map(|v| v.to_string()).unwrap_or("?".into()),
                o.map(|v| v.to_string()).unwrap_or("?".into())
            ),
        };
        let cost = self.cost_usd.map(|c| format!("{c:.4} USD")).unwrap_or("cost unknown".into());
        format!("{tok}, {cost}")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub source: Source,
    pub reason: String,
    pub selector_usage: Option<LlmUsage>,
    #[serde(default)]
    pub selector_called: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    /// "run" or "continue"
    pub kind: String,
    pub started_at: u64,
    pub duration_ms: u64,
    pub status: Status,
    pub exit_code: Option<i32>,
    pub usage: Usage,
    /// Last agent message (truncated) — informative, not a validation.
    pub summary: Option<String>,
    /// Blocking issues needing user intervention (permission denials, errors).
    #[serde(default)]
    pub blockers: Vec<String>,
    pub error: Option<String>,
    /// Model actually used as reported by the CLI (e.g. alias resolved).
    #[serde(default)]
    pub model: Option<String>,
    /// Part played in a reviewed turn: main, judge, critic, escalate or revise.
    #[serde(default)]
    pub role: Option<String>,
    /// What a reviewer concluded: accept, revise, reject or unknown.
    #[serde(default)]
    pub verdict: Option<String>,
    /// Issues the reviewer listed.
    #[serde(default)]
    pub issues: Option<u32>,
    /// A read-only review pass wrote files anyway (they were put back).
    #[serde(default)]
    pub wrote_during_review: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub project: String,
    pub created_at: u64,
    pub updated_at: u64,
    /// Snapshot of the configuration: kept for every continuation.
    pub profile: Profile,
    pub decision: DecisionRecord,
    pub native_session_id: Option<String>,
    pub status: Status,
    #[serde(default)]
    pub runs: Vec<RunRecord>,
    /// Fusion tier in force when the task was routed (eco, standard, high, max).
    #[serde(default)]
    pub tier: Option<String>,
    /// How the turn was handled: single, cascade or critique.
    #[serde(default)]
    pub pattern: Option<String>,
    /// Kind of request read from the prompt (bugfix, feature...); main passes only.
    #[serde(default)]
    pub kind: Option<String>,
    /// Passes of one reviewed turn share this id.
    #[serde(default)]
    pub chain_id: Option<String>,
    /// The user put the turn's files back with /undo within the next 2 user turns.
    #[serde(default)]
    pub undone: bool,
    /// The user switched agent or model by hand right after this turn.
    #[serde(default)]
    pub overridden: bool,
    /// The fusion table rule that set the class this turn required.
    #[serde(default)]
    pub class_rule: Option<String>,
    /// What the continuity step decided (keep or switch, which rule, what a switch would cost).
    #[serde(default)]
    pub continuity: Option<crate::fusion::continuity::Record>,
    /// The fusion table rule that chose the pattern (high and max turns).
    #[serde(default)]
    pub pattern_rule: Option<String>,
    /// Why a multi-agent plan fell back to one agent (no judge, no other family...).
    #[serde(default)]
    pub fallback: Option<String>,
    /// Reviewers left out of this turn ("agent: why").
    #[serde(default)]
    pub skipped_reviewers: Vec<String>,
    /// What the agent was told of the conversation it had missed.
    #[serde(default)]
    pub handoff: Option<HandoffRecord>,
    /// The agent that failed on the same message just before (automatic failover).
    #[serde(default)]
    pub took_over_from: Option<crate::registry::AgentKind>,
}

/// The size of one context handoff.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HandoffRecord {
    pub chars: usize,
    /// What it could have taken.
    pub budget_chars: usize,
    /// Turns the agent had missed, and those of them that did not fit.
    pub turns: usize,
    pub omitted: usize,
    /// Only the turns since its last one (else the whole conversation).
    pub delta: bool,
}

/// Last known state of a quota window, as reported by an agent CLI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitSnapshot {
    pub agent: String,
    #[serde(flatten)]
    pub window: crate::adapters::LimitWindow,
    pub observed_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Data {
    version: u32,
    tasks: Vec<Task>,
    #[serde(default)]
    limits: Vec<LimitSnapshot>,
}

/// Exclusive access to `tasks.json`: a mutex for the threads of this process and an advisory
/// `flock` on `tasks.json.lock` for the other processes. Released on drop.
struct FileLock {
    _guard: std::sync::MutexGuard<'static, ()>,
    file: Option<std::fs::File>,
}

impl FileLock {
    fn take(tasks: &Path) -> FileLock {
        static PROCESS: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = PROCESS.lock().unwrap_or_else(|e| e.into_inner());
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(tasks.with_extension("json.lock")).ok();
        if let Some(f) = &file {
            use std::os::fd::AsRawFd;
            // SAFETY: flock(2) on a descriptor we own.
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        }
        FileLock { _guard: guard, file }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Some(f) = &self.file {
            use std::os::fd::AsRawFd;
            // SAFETY: as above.
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

pub struct Store {
    path: PathBuf,
    data: Data,
    pub warning: Option<String>,
}

/// A fresh id for a chain of passes: `c` and the time in milliseconds, in hex.
pub fn new_id() -> String {
    let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    format!("c{millis:x}")
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// An environment variable under its `MISO_<name>` name, else under the former `SR_<name>`.
pub fn env_pref(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("MISO_{name}")).or_else(|| std::env::var_os(format!("SR_{name}")))
}

pub fn default_dir() -> PathBuf {
    if let Some(d) = env_pref("STATE_DIR") {
        return PathBuf::from(d);
    }
    state_base().join("miso")
}

fn state_base() -> PathBuf {
    if let Some(d) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(d);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/state")
}

fn config_base() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// The project was called Smart Router: its folders (`~/.config/smart-router`,
/// `~/.local/state/smart-router`) are moved to the `miso` ones once, when those do not exist yet.
/// Not when the folders are chosen with `MISO_STATE_DIR` / `MISO_CONFIG` (or the older `SR_*`) (tests, isolated runs).
pub fn migrate_old_dirs() {
    if env_pref("STATE_DIR").is_some() || env_pref("CONFIG").is_some() {
        return;
    }
    let mut pairs = vec![(state_base().join("smart-router"), state_base().join("miso"))];
    if let Some(b) = config_base() {
        pairs.push((b.join("smart-router"), b.join("miso")));
    }
    for (old, new) in pairs {
        // an empty new folder (created before the move) does not block it
        if new.is_dir() && std::fs::read_dir(&new).is_ok_and(|mut d| d.next().is_none()) {
            let _ = std::fs::remove_dir(&new);
        }
        if old.is_dir() && !new.exists() && std::fs::rename(&old, &new).is_ok() {
            eprintln!("moved {} to {}", old.display(), new.display());
        }
    }
}

impl Store {
    pub fn open(dir: &Path) -> Result<Store, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let path = dir.join("tasks.json");
        let mut warning = None;
        let data = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Data>(&text) {
                Ok(d) => d,
                Err(e) => {
                    // Do not crash on a corrupted file: keep a copy and start fresh.
                    let backup = dir.join(format!("tasks.json.corrupt-{}", now()));
                    let _ = std::fs::rename(&path, &backup);
                    warning = Some(format!("unreadable sessions file ({e}); backed up to {} and reset", backup.display()));
                    Data::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Data::default(),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        Ok(Store { path, data, warning })
    }

    /// Atomic write (temp file + rename), under the file lock.
    pub fn save(&mut self) -> Result<(), String> {
        let _lock = FileLock::take(&self.path);
        self.save_unlocked()
    }

    /// Open, change and save in one step under the file lock, so that concurrent writers (the
    /// passes of a reviewed turn, several threads, another `miso`) never lose each other's records.
    pub fn update<R>(dir: &Path, f: impl FnOnce(&mut Store) -> R) -> Result<R, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let _lock = FileLock::take(&dir.join("tasks.json"));
        let mut store = Store::open(dir)?;
        let r = f(&mut store);
        store.save_unlocked()?;
        Ok(r)
    }

    fn save_unlocked(&mut self) -> Result<(), String> {
        self.data.version = 1;
        // a temp name of its own: two writers never share (and truncate) one file
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp =
            self.path.with_extension(format!("json.tmp.{}.{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
        let text = serde_json::to_string_pretty(&self.data).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("cannot write {}: {e}", self.path.display())
        })
    }

    pub fn create_task(&mut self, project: &str, profile: Profile, decision: DecisionRecord) -> String {
        let millis = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        // the counter keeps two tasks created in the same millisecond apart
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = format!("t{millis:x}{:02x}", SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) % 256);
        let t = now();
        self.data.tasks.push(Task {
            id: id.clone(),
            project: project.to_string(),
            created_at: t,
            updated_at: t,
            profile,
            decision,
            native_session_id: None,
            status: Status::Starting,
            runs: vec![],
            tier: None,
            pattern: None,
            kind: None,
            chain_id: None,
            undone: false,
            overridden: false,
            class_rule: None,
            continuity: None,
            pattern_rule: None,
            fallback: None,
            skipped_reviewers: vec![],
            handoff: None,
            took_over_from: None,
        });
        id
    }

    /// Change one task in place and save (learning marks set after the run ended).
    pub fn annotate(dir: &Path, task_id: &str, f: impl FnOnce(&mut Task)) {
        let _ = Store::update(dir, |store| {
            if let Some(t) = store.task_mut(task_id) {
                f(t);
            }
        });
    }

    /// Copy `tasks.json` to `tasks.json.bak` (replacing an older copy). Nothing to copy: Ok(None).
    pub fn backup(&self) -> Result<Option<PathBuf>, String> {
        if !self.path.exists() {
            return Ok(None);
        }
        let bak = self.path.with_extension("json.bak");
        std::fs::copy(&self.path, &bak).map_err(|e| format!("cannot write {}: {e}", bak.display()))?;
        Ok(Some(bak))
    }

    /// Forget what the learning reads: every task goes, except the latest one of each project
    /// (kept so `miso continue` still resumes), which loses its learning marks. Quota snapshots
    /// stay. Returns (removed, kept). The caller backs up first and saves.
    pub fn reset_learning(&mut self) -> (usize, usize) {
        let before = self.data.tasks.len();
        let mut latest: std::collections::HashMap<String, (u64, String)> = std::collections::HashMap::new();
        for t in &self.data.tasks {
            let key = (t.created_at, t.id.clone());
            let e = latest.entry(t.project.clone()).or_insert_with(|| key.clone());
            if key > *e {
                *e = key;
            }
        }
        self.data.tasks.retain(|t| latest.get(&t.project).is_some_and(|(_, id)| *id == t.id));
        for t in &mut self.data.tasks {
            (t.tier, t.pattern, t.kind, t.chain_id, t.undone, t.overridden) = (None, None, None, None, false, false);
            for r in &mut t.runs {
                (r.role, r.verdict, r.issues, r.wrote_during_review) = (None, None, None, false);
            }
        }
        (before - self.data.tasks.len(), self.data.tasks.len())
    }

    pub fn task_mut(&mut self, id: &str) -> Option<&mut Task> {
        self.data.tasks.iter_mut().find(|t| t.id == id)
    }

    /// Current task of a project = most recently created one.
    pub fn latest_for(&self, project: &str) -> Option<&Task> {
        self.data.tasks.iter().filter(|t| t.project == project).max_by_key(|t| (t.created_at, t.id.clone()))
    }

    pub fn history(&self, project: &str, n: usize) -> Vec<&Task> {
        let mut v: Vec<&Task> = self.data.tasks.iter().filter(|t| t.project == project).collect();
        v.sort_by_key(|t| std::cmp::Reverse((t.created_at, t.id.clone())));
        v.truncate(n);
        v
    }

    pub fn tasks(&self) -> &[Task] {
        &self.data.tasks
    }

    pub fn limits(&self) -> &[LimitSnapshot] {
        &self.data.limits
    }

    /// Keep only the latest snapshot per (agent, window).
    pub fn record_limits(&mut self, agent: &str, windows: &[crate::adapters::LimitWindow]) {
        let t = now();
        for w in windows {
            self.data.limits.retain(|s| !(s.agent == agent && s.window.window == w.window));
            self.data.limits.push(LimitSnapshot { agent: agent.to_string(), window: w.clone(), observed_at: t });
        }
    }

    /// Local observations per profile id: (finished, failed, interrupted) technical ends.
    pub fn observations(&self, profile_id: &str) -> (usize, usize, usize) {
        let mut o = (0, 0, 0);
        for r in self.data.tasks.iter().filter(|t| t.profile.id == profile_id).flat_map(|t| &t.runs) {
            match r.status {
                Status::Finished | Status::Suspect => o.0 += 1,
                Status::Failed => o.1 += 1,
                Status::Interrupted => o.2 += 1,
                _ => {}
            }
        }
        o
    }
}

/// "YYYY-MM-DD HH:MM:SS UTC" without extra dependencies.
pub fn fmt_ts(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // civil_from_days (H. Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::SAMPLE;
    use crate::registry::Config;

    #[test]
    fn miso_env_names_win_over_the_former_sr_ones() {
        std::env::set_var("SR_ENVPREF_T", "old");
        assert_eq!(env_pref("ENVPREF_T").unwrap(), "old");
        std::env::set_var("MISO_ENVPREF_T", "new");
        assert_eq!(env_pref("ENVPREF_T").unwrap(), "new");
        std::env::remove_var("MISO_ENVPREF_T");
        std::env::remove_var("SR_ENVPREF_T");
        assert!(env_pref("ENVPREF_T").is_none());
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sr-store-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn concurrent_writers_lose_no_record_and_never_reset_the_history() {
        let dir = tmpdir("concurrent");
        let cfg = Config::parse(SAMPLE).unwrap();
        let profile = cfg.profiles[0].clone();
        let hs: Vec<_> = (0..8)
            .map(|i| {
                let (dir, profile) = (dir.clone(), profile.clone());
                std::thread::spawn(move || {
                    for j in 0..10 {
                        let (p, rec) = (
                            profile.clone(),
                            DecisionRecord {
                                source: crate::selector::Source::Manual,
                                reason: format!("{i}-{j}"),
                                selector_usage: None,
                                selector_called: false,
                            },
                        );
                        let id = Store::update(&dir, |s| s.create_task("proj", p, rec)).unwrap();
                        Store::annotate(&dir, &id, |t| t.tier = Some("high".into()));
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        let s = Store::open(&dir).unwrap();
        assert!(s.warning.is_none(), "{:?}", s.warning);
        assert_eq!(s.tasks().len(), 80);
        assert!(s.tasks().iter().all(|t| t.tier.as_deref() == Some("high")));
        let ids: std::collections::HashSet<&str> = s.tasks().iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids.len(), 80, "task ids are unique");
        // no temp file is left behind
        assert!(std::fs::read_dir(&dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().contains(".tmp")));
    }

    #[test]
    fn a_corrupt_file_is_kept_aside_not_lost() {
        let dir = tmpdir("corrupt-kept");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("tasks.json"), "{ not json").unwrap();
        let s = Store::open(&dir).unwrap();
        assert!(s.warning.is_some());
        assert!(std::fs::read_dir(&dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("tasks.json.corrupt-")));
    }

    #[test]
    fn task_survives_reopen() {
        let dir = tmpdir("persist");
        let cfg = Config::parse(SAMPLE).unwrap();
        let rec = DecisionRecord { source: Source::Llm, reason: "r".into(), selector_usage: None, selector_called: true };
        let id;
        {
            let mut s = Store::open(&dir).unwrap();
            id = s.create_task("/p", cfg.profiles[1].clone(), rec.clone());
            let t = s.task_mut(&id).unwrap();
            t.native_session_id = Some("sess-1".into());
            t.status = Status::Finished;
            s.save().unwrap();
        }
        let s = Store::open(&dir).unwrap();
        let t = s.latest_for("/p").unwrap();
        assert_eq!(t.id, id);
        assert_eq!(t.native_session_id.as_deref(), Some("sess-1"));
        assert_eq!(t.profile.id, "codex-fast");
        assert_eq!(t.decision, rec);
        assert!(s.latest_for("/other").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn old_tasks_json_without_learning_fields_still_loads() {
        let dir = tmpdir("old");
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Config::parse(SAMPLE).unwrap();
        let profile = serde_json::to_value(&cfg.profiles[0]).unwrap();
        let old = serde_json::json!({"version": 1, "tasks": [{
            "id": "t1", "project": "/p", "created_at": 1, "updated_at": 2,
            "profile": profile,
            "decision": {"source": {"kind": "llm"}, "reason": "r", "selector_usage": null},
            "native_session_id": null, "status": "finished",
            "runs": [{"kind": "run", "started_at": 1, "duration_ms": 5, "status": "finished", "exit_code": 0,
                      "usage": {"input_tokens": null, "output_tokens": null, "cost_usd": null},
                      "summary": null, "error": null}]
        }]});
        std::fs::write(dir.join("tasks.json"), old.to_string()).unwrap();
        let s = Store::open(&dir).unwrap();
        assert!(s.warning.is_none(), "{:?}", s.warning);
        let t = &s.tasks()[0];
        assert!(t.tier.is_none() && t.pattern.is_none() && t.kind.is_none() && t.chain_id.is_none());
        assert!(!t.undone && !t.overridden);
        let r = &t.runs[0];
        assert!(r.role.is_none() && r.verdict.is_none() && r.issues.is_none() && !r.wrote_during_review);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn annotate_changes_one_task() {
        let dir = tmpdir("annotate");
        let cfg = Config::parse(SAMPLE).unwrap();
        let rec = DecisionRecord { source: Source::Llm, reason: "r".into(), selector_usage: None, selector_called: true };
        let mut s = Store::open(&dir).unwrap();
        let id = s.create_task("/p", cfg.profiles[0].clone(), rec);
        s.save().unwrap();
        Store::annotate(&dir, &id, |t| t.undone = true);
        Store::annotate(&dir, "nope", |t| t.undone = true);
        assert!(Store::open(&dir).unwrap().tasks()[0].undone);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reset_keeps_the_latest_task_of_each_project_without_marks_and_backs_up() {
        let dir = tmpdir("reset");
        let cfg = Config::parse(SAMPLE).unwrap();
        let rec = DecisionRecord { source: Source::Llm, reason: "r".into(), selector_usage: None, selector_called: true };
        let mut s = Store::open(&dir).unwrap();
        assert_eq!(s.backup().unwrap(), None);
        for (p, at) in [("/a", 1u64), ("/a", 2), ("/a", 3), ("/b", 1)] {
            let id = s.create_task(p, cfg.profiles[0].clone(), rec.clone());
            let t = s.task_mut(&id).unwrap();
            t.id = format!("{p}{at}");
            t.created_at = at;
            t.undone = true;
            t.tier = Some("high".into());
        }
        s.save().unwrap();
        let bak = s.backup().unwrap().unwrap();
        assert!(bak.ends_with("tasks.json.bak"));
        assert_eq!(s.reset_learning(), (2, 2));
        s.save().unwrap();
        let s = Store::open(&dir).unwrap();
        let mut ids: Vec<&str> = s.tasks().iter().map(|t| t.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["/a3", "/b1"]);
        assert!(s.tasks().iter().all(|t| !t.undone && t.tier.is_none()));
        // the backup still holds everything
        let old: Data = serde_json::from_str(&std::fs::read_to_string(bak).unwrap()).unwrap();
        assert_eq!(old.tasks.len(), 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupted_file_is_backed_up_not_fatal() {
        let dir = tmpdir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("tasks.json"), "{not json").unwrap();
        let s = Store::open(&dir).unwrap();
        assert!(s.warning.is_some());
        assert!(s.latest_for("/p").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn formats_timestamps() {
        assert_eq!(fmt_ts(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(fmt_ts(1794840600), "2026-11-16 14:50:00 UTC");
    }
}
