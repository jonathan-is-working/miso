//! Parallel critics: several read-only review passes running at once.
//!
//! Every process of the fan-out gets its own pass id (its `gen`): the stream messages
//! (`Msg::Out`, `Err`, `Eof`) carry it, and `Book::entry_of` routes them to the entry of that
//! critic. One guard snapshot is taken before the fan-out and one end check runs once all the
//! critics are over: the paths put back are the union of what each critic's own write tools
//! named, everything else that changed is reported as before (`review::enforce_between`).
//!
//! Rendering: the critics' entries are separate, but their tool lines are not streamed into the
//! scrollback while they run (interleaved, they would be unreadable): the live area shows one
//! progress line per critic, and when all are over each entry is written out in full, in order.

use super::review::{Chain, Follow};
use super::*;
use std::path::Path;

/// One critic of a fan-out.
#[derive(Debug)]
pub(super) struct Member {
    /// The pass id: the generation its stream messages carry.
    pub pass: u64,
    pub entry: usize,
    pub ended: bool,
    /// The calls it made (title, input), kept to know which files its write tools named.
    pub tools: Vec<(String, serde_json::Value)>,
    /// Its place in the order the critics exited (the end checks run in that order).
    pub seq: usize,
    /// The tree when it exited: taken off the UI thread, so still awaited right after the exit.
    pub awaiting: bool,
    pub end: Option<Result<String, String>>,
}

/// The bookkeeping of a fan-out, without any process in it.
#[derive(Debug, Default)]
pub(super) struct Book {
    pub members: Vec<Member>,
}

impl Book {
    pub fn add(&mut self, pass: u64, entry: usize, ended: bool) {
        self.members.push(Member { pass, entry, ended, tools: vec![], seq: 0, awaiting: false, end: None });
    }

    /// The entry a stream message with this pass id belongs to (None: not of this fan-out).
    pub fn entry_of(&self, pass: u64) -> Option<usize> {
        self.members.iter().find(|m| m.pass == pass && !m.ended).map(|m| m.entry)
    }

    /// A critic is over. False when the pass id is unknown or was already over.
    pub fn end(&mut self, pass: u64, tools: Vec<(String, serde_json::Value)>) -> bool {
        let n = self.members.iter().filter(|m| m.ended).count();
        match self.members.iter_mut().find(|m| m.pass == pass && !m.ended) {
            Some(m) => {
                m.ended = true;
                m.tools = tools;
                m.awaiting = true;
                m.seq = n;
                true
            }
            None => false,
        }
    }

    /// The snapshot taken when critic `pass` exited arrived.
    pub fn set_end(&mut self, pass: u64, end: Result<String, String>) {
        if let Some(m) = self.members.iter_mut().find(|m| m.pass == pass && m.awaiting) {
            m.awaiting = false;
            m.end = Some(end);
        }
    }

    /// Every critic is over and every exit snapshot is in: the end check can run.
    pub fn settled(&self) -> bool {
        self.all_ended() && self.members.iter().all(|m| !m.awaiting)
    }

    pub fn all_ended(&self) -> bool {
        self.members.iter().all(|m| m.ended)
    }

    pub fn entries(&self) -> Vec<usize> {
        self.members.iter().map(|m| m.entry).collect()
    }
}

/// The fan-out running: its processes and its bookkeeping.
pub(super) struct Fan {
    /// The tree before any critic started (None: nothing could be checked, nothing was launched).
    pub before: Option<String>,
    pub book: Book,
    pub jobs: Vec<Job>,
    pub started: Instant,
}

/// What the end check says about each critic: whether the paths named by its own write tools
/// were put back (or kept), given what the check reverted and kept.
pub(super) fn wrote_by(named: &[Vec<String>], report: &review::GuardReport) -> Vec<bool> {
    named
        .iter()
        .map(|paths| paths.iter().any(|p| report.reverted.iter().any(|(_, r)| r == p) || report.kept.iter().any(|k| k == p)))
        .collect()
}

/// The result of the single end check of a fan-out.
#[derive(Debug)]
pub(super) struct FanReport {
    pub report: review::GuardReport,
    /// Per member, in order: its own write tools touched the tree.
    pub wrote: Vec<bool>,
}

/// What a critic left for the end check: its calls, the tree when it exited, its exit order.
#[derive(Debug, Clone)]
pub(super) struct Exit {
    pub tools: Vec<(String, serde_json::Value)>,
    /// The snapshot taken when it exited (None: take one now, which cannot tell later edits apart).
    pub end: Option<String>,
    pub seq: usize,
}

/// The end check, off the UI thread, critic by critic in exit order: what a critic's own write
/// tools named is put back only if it still is as the critic left it (`before..its exit`), so a
/// file the user edited after that exit is kept, exactly as if the critics had run one after
/// the other. What changed and nobody named is reported as `left`. `wrote` follows `exits`.
pub(super) fn fan_check(cwd: &Path, before: &str, exits: &[Exit]) -> Result<FanReport, String> {
    let root = snapshot::root(cwd).ok_or("not a git repository")?;
    let named: Vec<Vec<String>> = exits.iter().map(|e| review::written_paths(&e.tools, &root, cwd)).collect();
    let everyone: std::collections::HashSet<String> = named.iter().flatten().cloned().collect();
    let mut order: Vec<usize> = (0..exits.len()).collect();
    order.sort_by_key(|i| exits[*i].seq);
    let (mut reverted, mut kept, mut left): (Vec<(char, String)>, Vec<String>, Vec<String>) = (vec![], vec![], vec![]);
    let mut after = String::new();
    for i in order {
        let end = match &exits[i].end {
            Some(e) => e.clone(),
            None => snapshot::take(cwd)?,
        };
        // a path an earlier critic's check already put back is not an edit to keep
        let todo: std::collections::HashSet<String> = named[i].iter().filter(|p| !reverted.iter().any(|(_, r)| r == *p)).cloned().collect();
        for (_, p) in snapshot::files_between(cwd, before, &end)? {
            if !everyone.contains(&p) && !left.contains(&p) {
                left.push(p);
            }
        }
        let u = snapshot::restore_turn_only(cwd, before, &end, false, Some(&todo))?;
        for f in u.files {
            if !reverted.iter().any(|(_, x)| *x == f.1) {
                reverted.push(f);
            }
        }
        for k in u.kept {
            if !kept.contains(&k) {
                kept.push(k);
            }
        }
        after = end;
    }
    if after.is_empty() {
        after = snapshot::take(cwd)?;
    }
    left.sort();
    kept.retain(|k| !reverted.iter().any(|(_, r)| r == k));
    let report = review::GuardReport { after, reverted, kept, left };
    let wrote = wrote_by(&named, &report);
    Ok(FanReport { report, wrote })
}

impl Chat {
    /// The guard snapshot is taken: start every critic, each with its own pass id.
    pub(super) fn start_fan(&mut self, entries: Vec<usize>, specs: Vec<PassSpec>, guard: Result<String, String>, env: &Env) {
        let stopped = self.chain.is_none();
        let (before, why) = match (guard, stopped) {
            (_, true) => (None, Some(("stopped before they started".to_string(), State::Interrupted))),
            (Ok(b), false) => (Some(b), None),
            (Err(e), false) => {
                (None, Some((format!("review not started: cannot snapshot the files to check it stays read-only ({e})"), State::Failed)))
            }
        };
        let mut fan = Fan { before: before.clone(), book: Book::default(), jobs: vec![], started: Instant::now() };
        for spec in specs {
            let entry = spec.entry;
            if let Some((msg, state)) = &why {
                if let Some(rep) = self.reply_mut(entry) {
                    rep.error = Some(msg.clone());
                    rep.end(*state);
                }
                fan.book.add(0, entry, true);
                continue;
            }
            // its own pass id: the stream messages of this critic carry it
            self.gen += 1;
            let pass = self.gen;
            match self.spawn_pass(spec, env, pass) {
                Some(job) => {
                    fan.book.add(pass, entry, false);
                    fan.jobs.push(job);
                }
                // could not start: no verdict from it, the others go on
                None => fan.book.add(pass, entry, true),
            }
        }
        // nothing to supervise (all failed to start): no files can have changed
        if fan.jobs.is_empty() {
            fan.before = None;
            self.phase = Phase::Fan(Box::new(fan));
            self.fan_complete(env);
        } else {
            self.phase = Phase::Fan(Box::new(fan));
        }
        let _ = entries;
    }

    /// Esc during a fan-out: every critic is stopped (its own process group) and the chain dropped.
    pub(super) fn fan_interrupt(&mut self) {
        if let Phase::Fan(fan) = &mut self.phase {
            for job in &mut fan.jobs {
                if job.interrupt.is_none() {
                    job.interrupt = Some(Instant::now());
                    if !(job.ctl.as_ref().is_some_and(|c| c.interrupt()) || job.acp_ctl.as_ref().is_some_and(|c| c.interrupt())) {
                        signal_group(&job.child, libc::SIGINT);
                    }
                }
            }
        }
        if self.chain.take().is_some() {
            self.info(vec![Line::styled(
                "  ■ review stopped: the critics are being stopped, nothing follows",
                Style::default().fg(th::warn()),
            )]);
        }
    }

    /// Quitting: every critic's process group is killed, then the end check runs (bounded to
    /// 2 s: past that the snapshot to inspect is named instead).
    pub(super) fn fan_kill(&mut self, env: &Env) {
        let Phase::Fan(mut fan) = std::mem::replace(&mut self.phase, Phase::Idle) else { return };
        let mut exits = vec![];
        for (seq, mut job) in fan.jobs.drain(..).enumerate() {
            job.interrupt.get_or_insert_with(Instant::now);
            signal_group(&job.child, libc::SIGKILL);
            job.exit = job.child.wait().ok().map(|s| (s, Instant::now()));
            if let Some(ended) = self.end_job(job, true, env) {
                exits.push(Exit { tools: ended.tools, end: None, seq });
            }
        }
        for m in &fan.book.members {
            if m.ended && !m.tools.is_empty() {
                exits.push(Exit { tools: m.tools.clone(), end: m.end.clone().and_then(|r| r.ok()), seq: m.seq });
            }
        }
        let Some(before) = fan.before else { return };
        let (cwd, tx) = (self.cwd(env), channel());
        let b = before.clone();
        std::thread::spawn(move || {
            let _ = tx.0.send(fan_check(&cwd, &b, &exits));
        });
        let lines = match tx.1.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(r)) => r.report.warnings("a critic"),
            Ok(Err(e)) => vec![format!(
                "⚠ could not check the critics' writes on quit ({}): tree before they started: snapshot {}",
                adapters::short(&e, 120),
                before.chars().take(12).collect::<String>()
            )],
            Err(_) => vec![format!(
                "⚠ critics stopped on quit, end check not finished: tree before they started: snapshot {}",
                before.chars().take(12).collect::<String>()
            )],
        };
        if !lines.is_empty() {
            self.info(lines.into_iter().map(|w| Line::styled(format!("  {w}"), Style::default().fg(th::due()))).collect());
        }
    }

    /// Process supervision of the fan-out; true when something changed.
    pub(super) fn poll_fan(&mut self, env: &Env) -> bool {
        let mut ready: Vec<u64> = vec![];
        let mut changed = false;
        if let Phase::Fan(fan) = &mut self.phase {
            for job in &mut fan.jobs {
                if job.exit.is_none() {
                    if let Ok(Some(st)) = job.child.try_wait() {
                        job.exit = Some((st, Instant::now()));
                        changed = true;
                    }
                }
                if job.exit.is_none() && job.interrupt.is_some_and(|t| t.elapsed() > GRACE) {
                    signal_group(&job.child, libc::SIGKILL);
                }
                if job.exit.is_some_and(|(_, at)| job.open_streams == 0 || at.elapsed() > Duration::from_secs(2)) {
                    ready.push(job.gen);
                }
            }
        }
        for pass in &ready {
            let job = match &mut self.phase {
                Phase::Fan(fan) => fan.jobs.iter().position(|j| j.gen == *pass).map(|i| fan.jobs.remove(i)),
                _ => None,
            };
            if let Some(job) = job {
                let ended = self.end_job(job, true, env);
                if let (Phase::Fan(fan), Some(ended)) = (&mut self.phase, ended) {
                    fan.book.end(*pass, ended.tools);
                    // the tree as this critic left it, off the UI thread (`Msg::FanEnd`)
                    let (cwd, tx, pass) = (self.cwd(env), self.tx.clone(), *pass);
                    std::thread::spawn(move || {
                        let _ = tx.send(Msg::FanEnd(pass, snapshot::take(&cwd)));
                    });
                }
            }
        }
        changed || !ready.is_empty()
    }

    /// Every critic is over: one end check, then their results are recorded in order.
    pub(super) fn fan_complete(&mut self, env: &Env) {
        let Phase::Fan(fan) = std::mem::replace(&mut self.phase, Phase::Idle) else { return };
        let entries = fan.book.entries();
        let Some(before) = fan.before.clone() else {
            self.fan_checked(entries, None, env);
            return;
        };
        self.gen += 1;
        let gen = self.gen;
        self.phase = Phase::Guard { gen };
        let exits: Vec<Exit> =
            fan.book.members.iter().map(|m| Exit { tools: m.tools.clone(), end: m.end.clone().and_then(|r| r.ok()), seq: m.seq }).collect();
        let (cwd, tx) = (self.cwd(env), self.tx.clone());
        std::thread::spawn(move || {
            let r = fan_check(&cwd, &before, &exits);
            let _ = tx.send(Msg::FanGuarded(gen, entries, before, r));
        });
    }

    /// The end check came back (or there was nothing to check): show each critic in full, warn,
    /// then record each result in order and let the chain go on once.
    pub(super) fn fan_checked(&mut self, entries: Vec<usize>, checked: Option<(String, Result<FanReport, String>)>, env: &Env) {
        let warn = Style::default().fg(th::due());
        let mut check_failed = false;
        let mut warnings: Vec<String> = vec![];
        if let Some((before, r)) = checked {
            match r {
                Ok(FanReport { report, wrote }) => {
                    let names: Vec<String> = entries
                        .iter()
                        .zip(&wrote)
                        .filter(|(_, w)| **w)
                        .filter_map(|(e, _)| match self.entries.get(*e) {
                            Some(Entry::Turn { reply, .. }) => {
                                reply.decision.as_ref().map(|d| companion::short(d.profile.agent).to_string())
                            }
                            _ => None,
                        })
                        .collect();
                    let who = if names.is_empty() { "a critic".to_string() } else { names.join(" + ") };
                    warnings = report.warnings(&who);
                    for (e, w) in entries.iter().zip(&wrote) {
                        if let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(*e) {
                            reply.wrote = *w;
                        }
                    }
                    if report.noteworthy() {
                        self.last_guards.push(review::GuardRecord { before, report });
                    }
                }
                Err(e) => {
                    check_failed = true;
                    warnings.push(format!(
                        "⚠ could not check that the critics left the files alone ({}): the working tree may have changed, /review fix is blocked for this review",
                        adapters::short(&e, 200)
                    ));
                }
            }
        }
        // each critic's entry, whole and in order
        for e in &entries {
            let label = match self.entries.get(*e) {
                Some(Entry::Turn { user, .. }) => user.clone(),
                _ => continue,
            };
            if !self.reply_collapsed(*e) {
                self.emit(vec![Line::raw(""), Line::styled(format!("  {label}"), dim())]);
            }
            self.sync(*e);
        }
        if !warnings.is_empty() {
            if let Some(Entry::Turn { reply, .. }) = entries.first().and_then(|e| self.entries.get_mut(*e)) {
                reply.parts.extend(warnings.iter().cloned().map(Part::Warn));
            }
            self.info(warnings.into_iter().map(|w| Line::styled(format!("  {w}"), warn)).collect());
        }
        self.persist(env);
        // Esc dropped the chain: nothing is recorded
        if self.chain.is_none() {
            return;
        }
        let mut go = false;
        for e in entries {
            if check_failed {
                self.mark_check_failed();
            }
            go = self.record_result(e, env);
        }
        if go {
            self.launch_next(env);
        }
    }

    /// An end check failed: the verdict of the pass being recorded is not to be trusted.
    fn mark_check_failed(&mut self) {
        match self.chain.as_mut() {
            Some(Chain { follow: Follow::Review(run), .. }) => run.check_failed = true,
            Some(Chain { follow: Follow::Fusion(run), .. }) => run.check_failed = true,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(path: &str) -> (String, serde_json::Value) {
        ("Write".to_string(), json!({ "file_path": path }))
    }

    #[test]
    fn stream_messages_are_routed_by_pass_id_to_the_right_entry() {
        let mut b = Book::default();
        b.add(11, 4, false);
        b.add(12, 5, false);
        b.add(13, 6, true); // failed to launch: nothing streams for it
        assert_eq!(b.entry_of(11), Some(4));
        assert_eq!(b.entry_of(12), Some(5));
        assert_eq!(b.entry_of(13), None);
        assert_eq!(b.entry_of(99), None);
        // a pass that is over no longer takes messages
        assert!(b.end(11, vec![]));
        assert_eq!(b.entry_of(11), None);
        assert_eq!(b.entry_of(12), Some(5));
    }

    #[test]
    fn the_fan_out_completes_when_every_critic_is_over_and_only_once() {
        let mut b = Book::default();
        b.add(1, 10, false);
        b.add(2, 11, false);
        b.add(3, 12, true);
        assert!(!b.all_ended());
        assert!(b.end(2, vec![]));
        assert!(!b.all_ended());
        assert!(b.end(1, vec![]));
        assert!(b.all_ended());
        // a late or duplicate end is ignored
        assert!(!b.end(1, vec![]));
        assert!(!b.end(42, vec![]));
        assert_eq!(b.entries(), vec![10, 11, 12]);
    }

    #[test]
    fn a_critics_calls_are_kept_with_it_for_the_end_check() {
        let mut b = Book::default();
        b.add(1, 0, false);
        b.add(2, 1, false);
        b.end(1, vec![call("a.txt")]);
        b.end(2, vec![call("b.txt"), call("a.txt")]);
        assert_eq!(b.members[0].tools.len(), 1);
        assert_eq!(b.members[1].tools.len(), 2);
    }

    #[test]
    fn who_wrote_is_told_from_each_critics_own_paths() {
        let report = review::GuardReport {
            after: "x".into(),
            reverted: vec![('M', "a.txt".into())],
            kept: vec!["k.txt".into()],
            left: vec!["other.txt".into()],
        };
        let named = vec![vec!["a.txt".to_string()], vec![], vec!["k.txt".to_string(), "z.txt".to_string()], vec!["other.txt".to_string()]];
        // `other.txt` was only changed (left), never reverted or kept: not a write by that critic
        assert_eq!(wrote_by(&named, &report), vec![true, false, true, false]);
    }

    fn repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("miso-fan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |a: &[&str]| {
            let ok = std::process::Command::new("git").args(a).current_dir(&dir).output().unwrap().status.success();
            assert!(ok, "git {a:?}");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        for f in ["a.txt", "b.txt", "mine.txt"] {
            std::fs::write(dir.join(f), "one\n").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);
        dir
    }

    #[test]
    fn one_end_check_puts_back_what_two_critics_wrote_and_spares_the_rest() {
        let dir = repo("two");
        let before = snapshot::take(&dir).unwrap();
        // critic 1 edits a.txt, critic 2 creates c.txt, and the user edits mine.txt meanwhile
        std::fs::write(dir.join("a.txt"), "critic 1\n").unwrap();
        std::fs::write(dir.join("c.txt"), "critic 2\n").unwrap();
        std::fs::write(dir.join("mine.txt"), "the user\n").unwrap();
        let abs = |f: &str| dir.join(f).display().to_string();
        let exits =
            vec![Exit { tools: vec![call(&abs("a.txt"))], end: None, seq: 0 }, Exit { tools: vec![call("c.txt")], end: None, seq: 1 }];
        let r = fan_check(&dir, &before, &exits).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert!(!dir.join("c.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.join("mine.txt")).unwrap(), "the user\n");
        assert_eq!(r.wrote, vec![true, true]);
        assert_eq!(r.report.left, vec!["mine.txt".to_string()]);
        assert!(r.report.noteworthy());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_the_user_saves_after_an_early_critic_exited_is_kept() {
        let dir = repo("late");
        std::fs::write(dir.join("x.rs"), "fn x() {}\n").unwrap();
        let before = snapshot::take(&dir).unwrap();
        // critic A exits first: its write to x.rs was denied, the file is as it was
        let end_a = snapshot::take(&dir).unwrap();
        // the user saves x.rs while critic B still runs; B then writes c.txt and exits
        std::fs::write(dir.join("x.rs"), "fn x() { user() }\n").unwrap();
        std::fs::write(dir.join("c.txt"), "critic b\n").unwrap();
        let end_b = snapshot::take(&dir).unwrap();
        let exits = vec![
            Exit { tools: vec![call("x.rs")], end: Some(end_a), seq: 0 },
            Exit { tools: vec![call("c.txt")], end: Some(end_b), seq: 1 },
        ];
        let r = fan_check(&dir, &before, &exits).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("x.rs")).unwrap(), "fn x() { user() }\n", "the user's edit survives");
        assert!(!dir.join("c.txt").exists(), "what critic B wrote is put back");
        assert_eq!(r.wrote, vec![false, true]);
        assert!(r.report.kept.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_two_critics_named_is_put_back_once_and_not_reported_kept() {
        let dir = repo("both");
        let before = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "both\n").unwrap();
        let end_a = snapshot::take(&dir).unwrap();
        let end_b = snapshot::take(&dir).unwrap();
        let exits = vec![
            Exit { tools: vec![call("a.txt")], end: Some(end_a), seq: 0 },
            Exit { tools: vec![call("a.txt")], end: Some(end_b), seq: 1 },
        ];
        let r = fan_check(&dir, &before, &exits).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert!(r.report.kept.is_empty(), "{:?}", r.report);
        assert_eq!(r.wrote, vec![true, true]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_end_check_waits_for_every_exit_snapshot() {
        let mut b = Book::default();
        b.add(1, 0, false);
        b.add(2, 1, false);
        b.end(2, vec![]);
        b.end(1, vec![]);
        assert!(b.all_ended() && !b.settled());
        // exit order, not entry order
        assert_eq!((b.members[1].seq, b.members[0].seq), (0, 1));
        b.set_end(2, Ok("s2".into()));
        assert!(!b.settled());
        b.set_end(1, Ok("s1".into()));
        assert!(b.settled());
    }

    #[test]
    fn a_fan_out_of_readers_changes_nothing_and_reports_nothing() {
        let dir = repo("readers");
        let before = snapshot::take(&dir).unwrap();
        let exits = [
            Exit { tools: vec![("Read".into(), json!({ "file_path": "a.txt" }))], end: None, seq: 0 },
            Exit { tools: vec![], end: None, seq: 1 },
        ];
        let r = fan_check(&dir, &before, &exits).unwrap();
        assert!(!r.report.noteworthy());
        assert_eq!(r.wrote, vec![false, false]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
