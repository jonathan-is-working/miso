//! Review passes: the read-only guard, the sequencing of several passes for one command, and
//! `/review` built on them.
//!
//! Sequencing: a `Chain` holds the `PassPlan`s still to run and a `Follow` saying what to do
//! when each pass ends. `Chat::finish` calls `pass_ended` at the end of every pass; the chain
//! launches the next queued plan (a pass is a new entry of the conversation, run through
//! `launch_pass`), and when the queue is empty the `Follow` may queue more or stop. Esc, or a
//! failed pass that the follow cannot do without, drops the chain. The fusion orchestrator adds
//! its own `Follow` variant and reuses everything else.

use super::*;
use crate::fusion::verdict::{self, Decision as Dec, MergedIssue, Parsed, Verdict};
use crate::fusion::{prompts, roles, Role};
use std::path::Path;

/// What the guard found after a review pass.
#[derive(Debug, Default, PartialEq)]
pub struct GuardReport {
    /// Files the reviewer changed and that were put back (A: created, so removed).
    pub reverted: Vec<(char, String)>,
    /// Files the reviewer changed but that were edited again since (by the user): left alone.
    pub kept: Vec<String>,
}

impl GuardReport {
    /// The pass wrote to the working tree.
    pub fn wrote(&self) -> bool {
        !self.reverted.is_empty() || !self.kept.is_empty()
    }

    /// The warning shown to the user, when the pass wrote.
    pub fn warning(&self, agent: &str) -> Option<String> {
        if !self.wrote() {
            return None;
        }
        let names = |v: Vec<&str>| v.join(", ");
        let mut s = format!(
            "⚠ {agent} modified files during a review; changes reverted: {}",
            if self.reverted.is_empty() { "none".to_string() } else { names(self.reverted.iter().map(|(_, p)| p.as_str()).collect()) }
        );
        if !self.kept.is_empty() {
            s.push_str(&format!(" (left as they are, edited since: {})", names(self.kept.iter().map(String::as_str).collect())));
        }
        Some(s)
    }
}

/// After a review pass: compare the working tree with `before` (taken when the pass started) and
/// put back whatever the reviewer wrote. Only what the pass changed is reverted
/// (`restore_turn`, not `all`): a file edited by the user since the pass ended is kept.
pub fn enforce_read_only(cwd: &Path, before: &str) -> Result<GuardReport, String> {
    let after = snapshot::take(cwd)?;
    enforce_between(cwd, before, &after)
}

/// The guard given both snapshots (the orchestrator takes the end snapshot itself).
pub fn enforce_between(cwd: &Path, before: &str, after: &str) -> Result<GuardReport, String> {
    let u = snapshot::restore_turn(cwd, before, after, false)?;
    Ok(GuardReport { reverted: u.files, kept: u.kept })
}

/// One pass still to run: a `PassSpec` without its entry, decided when it is launched.
pub(super) struct PassPlan {
    /// What the entry shows as the message of the pass.
    pub label: String,
    #[allow(dead_code)] // read by the orchestrator (lot F)
    pub role: Role,
    pub decision: Decision,
    pub prompt: String,
    pub read_only: bool,
    pub permissions: String,
    pub aside: bool,
    /// Verified read-only (see `enforce_read_only`).
    pub guard: bool,
    /// Resume the agent's own session (a revision of its own work).
    pub resume_session: bool,
    /// Snapshot before the pass, as a normal turn (`/undo`).
    pub snap: bool,
}

/// The passes of one command and what follows them.
pub(super) struct Chain {
    pub pending: VecDeque<PassPlan>,
    pub follow: Follow,
    /// The entry of the pass running now.
    pub current: Option<usize>,
}

pub(super) enum Follow {
    Review(ReviewRun),
}

/// State of a `/review`.
pub(super) struct ReviewRun {
    task: String,
    /// The diff the critics were shown: a verdict-shaped object quoted from it is not theirs.
    context: String,
    /// The decision of the agent that wrote the change (the Revise pass runs on it).
    writer: Option<Decision>,
    fix: bool,
    /// Finished critics: (profile id, what they answered).
    results: Vec<(String, Parsed)>,
    /// The Revise pass is the one running.
    revising: bool,
}

/// Everything `/review` shows about a verdict, as plain strings (the first is the header).
pub(super) fn verdict_text(who: &str, p: &Parsed) -> Vec<String> {
    match p {
        Parsed::Ok(v) => {
            let n = v.issues.len();
            let mut out = vec![match v.max_severity() {
                Some(m) => format!("◇ review by {who}: {} · {n} issue{} ({m})", v.verdict, if n == 1 { "" } else { "s" }),
                None => format!("◇ review by {who}: {} · no issues", v.verdict),
            }];
            for i in &v.issues {
                out.push(format!("  {:<8} {}", i.severity.to_string(), issue_text(&i.file, i.line, &i.message)));
            }
            if !v.summary.is_empty() {
                out.push(format!("  {}", v.summary));
            }
            out
        }
        Parsed::Unknown(t) => {
            let mut out = vec![format!("◇ review by {who}: no structured verdict (its text follows, nothing is acted upon)")];
            out.extend(t.trim().lines().map(|l| format!("  {l}")));
            out
        }
    }
}

fn issue_text(file: &Option<String>, line: Option<u32>, message: &str) -> String {
    match (file, line) {
        (Some(f), Some(l)) => format!("{f}:{l} — {message}"),
        (Some(f), None) => format!("{f} — {message}"),
        _ => message.to_string(),
    }
}

/// The merged list of several critics, with who reported what.
pub(super) fn merged_text(m: &[MergedIssue]) -> Vec<String> {
    let mut out = vec![format!("◇ merged: {} issue{}", m.len(), if m.len() == 1 { "" } else { "s" })];
    for i in m {
        out.push(format!(
            "  {:<8} {}  (reported by {})",
            i.issue.severity.to_string(),
            issue_text(&i.issue.file, i.issue.line, &i.issue.message),
            i.reported_by.join(", ")
        ));
    }
    out
}

/// The line later agents are handed instead of a review.
pub(super) fn note_text(who: &str, p: &Parsed) -> String {
    match p {
        Parsed::Ok(v) => format!("review by {who}: {}, {} issue(s)", v.verdict, v.issues.len()),
        Parsed::Unknown(_) => format!("review by {who}: no structured verdict"),
    }
}

/// What `pick_writer` needs to know of one conversation entry.
#[derive(Debug, Clone, Copy)]
pub(super) struct WriterFacts {
    pub read_only: bool,
    pub aside: bool,
    pub superseded: bool,
    pub undone: bool,
    pub done: bool,
    pub has_decision: bool,
}

/// The writer of the change to review: the LAST turn that was allowed to write (not a side or
/// read-only pass, not superseded by a retry). `(index, valid)`: valid when it finished and was
/// not undone; otherwise its snapshots say nothing about the tree (the working tree is reviewed
/// and `/review fix` is refused). Entries that are not turns are `None`.
pub(super) fn pick_writer(entries: &[Option<WriterFacts>]) -> Option<(usize, bool)> {
    entries.iter().enumerate().rev().find_map(|(i, f)| {
        let f = (*f)?;
        (!f.read_only && !f.aside && !f.superseded && f.has_decision).then_some((i, f.done && !f.undone))
    })
}

/// The diff to review: (diff, stat, where it comes from). The turn's own diff when its
/// snapshots are known (`turn`: start and, when taken, end), else the working tree against HEAD.
pub fn collect_diff(cwd: &Path, turn: Option<(&str, Option<&str>)>, who: &str) -> Result<(String, String, String), String> {
    if let Some((start, end)) = turn {
        let to = match end {
            Some(e) => e.to_string(),
            None => snapshot::take(cwd)?,
        };
        let (d, st) = snapshot::diff(cwd, start, &to)?;
        if !d.trim().is_empty() {
            return Ok((d, st, format!("the last turn of {who}")));
        }
    }
    let (d, st) = snapshot::diff_worktree(cwd)?;
    if d.trim().is_empty() {
        return Err("nothing to review: the working tree has no change".into());
    }
    Ok((d, st, "the working tree against HEAD".into()))
}

impl Chat {
    /// `/review [fix] [focus]`.
    pub(super) fn review_cmd(&mut self, arg: &str, env: &Env) {
        let warn = Style::default().fg(th::due());
        let cwd = self.cwd(env);
        if snapshot::root(&cwd).is_none() {
            self.info(vec![Line::styled("  /review needs a git repository", warn)]);
            return;
        }
        let (fix, focus) = match arg.split_once(char::is_whitespace) {
            Some(("fix", rest)) => (true, rest.trim()),
            _ if arg == "fix" => (true, ""),
            _ => (false, arg),
        };
        if fix && (self.permissions == "read" || !self.trusted) {
            self.info(vec![Line::styled(
                "  /review fix writes files: leave plan mode (/plan) and trust the folder (/trust) first, or run /review alone",
                warn,
            )]);
            return;
        }
        // the writer: the last turn that was allowed to write; stale when it did not finish or was undone
        let facts: Vec<Option<WriterFacts>> = self
            .entries
            .iter()
            .map(|e| match e {
                Entry::Turn { reply, .. } => Some(WriterFacts {
                    read_only: reply.read_only,
                    aside: reply.aside,
                    superseded: reply.superseded,
                    undone: reply.undone,
                    done: reply.state == State::Done,
                    has_decision: reply.decision.is_some(),
                }),
                _ => None,
            })
            .collect();
        let pick = pick_writer(&facts);
        let writer = pick.and_then(|(i, _)| match &self.entries[i] {
            Entry::Turn { user, reply, .. } => {
                reply.decision.as_ref().map(|d| (i, user.clone(), d.clone(), reply.snap.clone(), reply.snap_end.clone()))
            }
            _ => None,
        });
        let writer_valid = pick.is_some_and(|(_, v)| v);
        if fix && !writer_valid {
            self.info(vec![Line::styled(
                "  /review fix: the last writing turn did not finish or was undone, so there is no change to hand the issues back to; run /review alone",
                warn,
            )]);
            return;
        }
        let writer_profile = writer.as_ref().map(|w| &w.2.profile);
        let n = env.cfg.routing.critics.max(1);
        let critics: Vec<Profile> = roles::pick_critics(
            &env.cfg.profiles,
            writer_profile,
            &crate::fusion::health::Health::load_default(),
            sessions::now(),
            n,
            |p| adapters::review_capable(&env.cfg, p),
        )
        .into_iter()
        .cloned()
        .collect();
        if critics.is_empty() {
            let by = writer_profile.map(|p| format!(" than {}", p.agent_name())).unwrap_or_default();
            self.info(vec![
                Line::styled("  /review: no other agent available for an independent review", warn),
                Line::styled(
                    format!("    needs a healthy, enabled profile of another agent{by} that can run read-only (an ACP agent needs a `read` mode); `miso doctor` shows cooldowns"),
                    dim(),
                ),
            ]);
            return;
        }
        let who = writer_profile.map(|p| p.agent_name()).unwrap_or_else(|| "the agent".into());
        let turn = writer.as_ref().filter(|_| writer_valid).and_then(|w| w.3.as_deref().map(|s| (s, w.4.as_deref())));
        let (diff, stat, mut source) = match collect_diff(&cwd, turn, &who) {
            Ok(x) => x,
            Err(e) => {
                self.info(vec![Line::styled(format!("  /review: {e}"), warn)]);
                return;
            }
        };
        if writer.is_some() && !writer_valid {
            source.push_str(" (the last writing turn did not finish or was undone)");
        }
        let (shown, truncated) = prompts::cap_diff(&diff, env.cfg.routing.review_diff_chars);
        let task = writer.as_ref().map(|w| w.1.clone()).unwrap_or_else(|| "(unknown: review the uncommitted changes)".into());
        let asked = if focus.is_empty() { task.clone() } else { format!("{task}\n\nReview focus: {focus}") };
        let prompt = prompts::critic(&asked, &shown, truncated, &stat);
        let mut head = format!(
            "  ◇ review of {source} · {} chars of diff{} · by {}",
            diff.chars().count(),
            if truncated { " (cut: the critics read the files)" } else { "" },
            critics.iter().map(|p| p.id.clone()).collect::<Vec<_>>().join(", ")
        );
        if fix {
            head.push_str(" · then fix");
        }
        self.info(vec![Line::styled(head, dim())]);
        let pending = critics
            .into_iter()
            .map(|p| PassPlan {
                label: format!("/review · {}", p.id),
                role: Role::Critic,
                decision: review_decision(p, "independent review by another agent"),
                prompt: prompt.clone(),
                read_only: true,
                permissions: adapters::REVIEW.to_string(),
                aside: true,
                guard: true,
                resume_session: false,
                snap: false,
            })
            .collect();
        let run = ReviewRun { task, context: shown.clone(), writer: writer.map(|w| w.2), fix, results: vec![], revising: false };
        self.start_chain(Chain { pending, follow: Follow::Review(run), current: None }, env);
    }

    pub(super) fn start_chain(&mut self, chain: Chain, env: &Env) {
        self.chain = Some(chain);
        self.launch_next(env);
    }

    /// Launch the next queued pass; when the queue is empty let the follow queue more or stop.
    fn launch_next(&mut self, env: &Env) {
        loop {
            let Some(plan) = self.chain.as_mut().and_then(|c| c.pending.pop_front()) else {
                if self.chain_exhausted(env) {
                    continue;
                }
                return;
            };
            let entry = self.launch_plan(plan, env);
            if let Some(c) = self.chain.as_mut() {
                c.current = Some(entry);
            }
            if matches!(self.phase, Phase::Running(_)) {
                return;
            }
            // the pass could not start: counts as ended
            if !self.record_result(entry, env) {
                return;
            }
        }
    }

    fn launch_plan(&mut self, plan: PassPlan, env: &Env) -> usize {
        let PassPlan { label, decision, prompt, read_only, permissions, aside, guard, resume_session, snap, .. } = plan;
        let mut reply = Reply::new();
        reply.decision = Some(decision.clone());
        reply.aside = aside;
        reply.read_only = read_only;
        reply.review = guard;
        if snap {
            reply.snap = snapshot::take(&self.cwd(env)).ok();
        }
        self.entries.push(Entry::Turn { user: label.clone(), skill: None, reply });
        let entry = self.entries.len() - 1;
        self.gen += 1;
        if aside {
            self.emit(vec![Line::raw(""), Line::styled(format!("  ◇ {label}"), dim())]);
        } else {
            let w = self.w();
            self.emit(render_user(&label, w));
        }
        let kind = decision.profile.agent;
        let resume = if resume_session {
            self.sessions[kind as usize].as_ref().filter(|s| s.profile.acp == decision.profile.acp).map(|s| s.id.clone())
        } else {
            None
        };
        let spec = PassSpec { entry, decision, prompt, images: vec![], read_only, permissions, resume, handed: 0, aside, guard };
        self.launch_pass(spec, env);
        self.sync(entry);
        entry
    }

    /// Called at the end of every pass (`finish`).
    pub(super) fn pass_ended(&mut self, entry: usize, env: &Env) {
        if self.chain.as_ref().is_none_or(|c| c.current != Some(entry)) {
            return;
        }
        if self.record_result(entry, env) {
            self.launch_next(env);
        }
    }

    /// The follow's bookkeeping for the pass `entry` that ended. False: the chain stops.
    fn record_result(&mut self, entry: usize, env: &Env) -> bool {
        let Some(Entry::Turn { reply, .. }) = self.entries.get(entry) else {
            self.chain = None;
            return false;
        };
        let (state, text, error) = (reply.state, reply.text(), reply.error.clone());
        let who = reply.decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default();
        if state == State::Interrupted {
            self.chain = None;
            self.info(vec![Line::styled("  ■ review stopped: the remaining passes were dropped", Style::default().fg(th::warn()))]);
            return false;
        }
        let Some(Chain { follow: Follow::Review(run), .. }) = self.chain.as_mut() else { return false };
        if run.revising {
            self.chain = None;
            return false;
        }
        let context = run.context.clone();
        let warn = Style::default().fg(th::due());
        if state != State::Done {
            let why = error.unwrap_or_else(|| "failed".into());
            self.info(vec![Line::styled(format!("◇ review by {who}: failed — {}", adapters::short(&why, 200)), warn)]);
            return true;
        }
        let parsed = verdict::parse_verdict_in(&text, &context);
        let note = note_text(&who, &parsed);
        let lines = self.verdict_lines(&who, &parsed);
        if let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(entry) {
            reply.review_note = Some(note);
        }
        if let Some(Chain { follow: Follow::Review(run), .. }) = self.chain.as_mut() {
            run.results.push((who, parsed));
        }
        self.info(lines);
        self.persist(env);
        true
    }

    fn verdict_lines(&self, who: &str, p: &Parsed) -> Vec<Line<'static>> {
        let text = verdict_text(who, p);
        let color = match p {
            Parsed::Ok(v) => match v.verdict {
                Dec::Accept => th::ok(),
                Dec::Revise => th::warn(),
                Dec::Reject => th::due(),
            },
            Parsed::Unknown(_) => th::warn(),
        };
        let mut out = vec![];
        for (i, l) in text.into_iter().enumerate() {
            let st = if i == 0 { Style::default().fg(color).add_modifier(Modifier::BOLD) } else { dim() };
            out.push(Line::styled(l, st));
        }
        out
    }

    /// All passes of the queue ran. For a review: merge the verdicts and, with `fix`, queue the
    /// Revise pass. True when something was queued.
    fn chain_exhausted(&mut self, env: &Env) -> bool {
        let Some(Chain { follow: Follow::Review(run), .. }) = self.chain.as_mut() else {
            self.chain = None;
            return false;
        };
        let ok: Vec<(String, Verdict)> =
            run.results.iter().filter_map(|(w, p)| if let Parsed::Ok(v) = p { Some((w.clone(), v.clone())) } else { None }).collect();
        let (fix, task, writer) = (run.fix, run.task.clone(), run.writer.clone());
        let answered = run.results.len();
        let merged = verdict::merge(&ok);
        let actionable = verdict::merged_actionable(&merged) || ok.iter().any(|(_, v)| v.actionable());
        let dim_ = dim();
        if answered == 0 {
            self.chain = None;
            self.info(vec![Line::styled("  /review: no critic answered", Style::default().fg(th::due()))]);
            return false;
        }
        if ok.len() > 1 {
            let lines =
                merged_text(&merged).into_iter().enumerate().map(|(i, l)| Line::styled(l, if i == 0 { bold() } else { dim_ })).collect();
            self.info(lines);
        }
        if !actionable {
            self.chain = None;
            let what =
                if ok.is_empty() { "no structured verdict to act on" } else { "nothing actionable (no issue of severity high or more)" };
            self.info(vec![Line::styled(format!("  {what}"), dim_)]);
            return false;
        }
        if !fix {
            self.chain = None;
            self.info(vec![Line::styled("  run /review fix to apply", Style::default().fg(th::accent()))]);
            return false;
        }
        let Some(writer) = writer else {
            self.chain = None;
            self.info(vec![Line::styled("  /review fix: no earlier turn to hand the issues back to", Style::default().fg(th::due()))]);
            return false;
        };
        let mut issues: Vec<verdict::Issue> = merged.into_iter().map(|m| m.issue).collect();
        if issues.is_empty() {
            // a reject without a listed issue: the reviewers' summaries are the issue
            for (w, v) in &ok {
                issues.push(verdict::Issue {
                    severity: verdict::Severity::High,
                    file: None,
                    line: None,
                    message: format!("{w}: {}", if v.summary.is_empty() { "rejected the change" } else { v.summary.as_str() }),
                });
            }
        }
        let plan = PassPlan {
            label: "/review fix".into(),
            role: Role::Revise,
            decision: writer,
            prompt: prompts::revise(&task, &issues),
            read_only: false,
            permissions: self.permissions.clone(),
            aside: false,
            guard: false,
            resume_session: true,
            snap: true,
        };
        if let Some(c) = self.chain.as_mut() {
            c.pending.push_back(plan);
            let Follow::Review(r) = &mut c.follow;
            r.revising = true;
        }
        let _ = env;
        true
    }
}

/// A decision for a pass the user did not route.
pub(super) fn review_decision(profile: Profile, reason: &str) -> Decision {
    Decision { profile, source: Source::Manual, reason: reason.into(), selector_usage: None, selector_called: false, review_worth: false }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    pub(super) fn temp_repo(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("miso-review-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("b.txt"), "one\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "init"]);
        dir
    }

    fn parsed(t: &str) -> Parsed {
        verdict::parse_verdict(t)
    }

    #[test]
    fn a_verdict_is_shown_as_a_header_then_its_issues() {
        let p = parsed(
            r#"{"verdict":"revise","issues":[{"severity":"high","file":"a.rs","line":3,"message":"bug"},{"severity":"nit","message":"meh"}],"summary":"two things"}"#,
        );
        let t = verdict_text("claude-opus", &p);
        assert_eq!(t[0], "◇ review by claude-opus: revise · 2 issues (high)");
        assert_eq!(t[1], "  high     a.rs:3 — bug");
        assert_eq!(t[2], "  nit      meh");
        assert_eq!(t[3], "  two things");
        assert_eq!(note_text("claude-opus", &p), "review by claude-opus: revise, 2 issue(s)");
    }

    #[test]
    fn accept_without_issues_and_one_issue_wording() {
        let t = verdict_text("x", &parsed(r#"{"verdict":"accept"}"#));
        assert_eq!(t, vec!["◇ review by x: accept · no issues".to_string()]);
        let t = verdict_text("x", &parsed(r#"{"verdict":"reject","issues":[{"severity":"critical","file":"f","message":"m"}]}"#));
        assert_eq!(t[0], "◇ review by x: reject · 1 issue (critical)");
        assert_eq!(t[1], "  critical f — m");
    }

    #[test]
    fn an_unknown_verdict_shows_the_text_and_says_nothing_is_acted_upon() {
        let p = parsed("Looks fine.\nBut check b.rs.");
        let t = verdict_text("x", &p);
        assert!(t[0].contains("no structured verdict") && t[0].contains("nothing is acted upon"));
        assert_eq!(t[1], "  Looks fine.");
        assert_eq!(t[2], "  But check b.rs.");
        assert_eq!(note_text("x", &p), "review by x: no structured verdict");
    }

    #[test]
    fn the_merged_list_names_who_reported() {
        let a = verdict::Verdict {
            verdict: Dec::Revise,
            issues: vec![verdict::Issue {
                severity: verdict::Severity::High,
                file: Some("a".into()),
                line: Some(1),
                message: "same problem here".into(),
            }],
            summary: String::new(),
        };
        let m = verdict::merge(&[("claude".into(), a.clone()), ("agy".into(), a)]);
        let t = merged_text(&m);
        assert_eq!(t[0], "◇ merged: 1 issue");
        assert_eq!(t[1], "  high     a:1 — same problem here  (reported by claude, agy)");
    }

    #[test]
    fn the_diff_is_the_turns_when_known_else_the_working_tree() {
        let dir = temp_repo("diff");
        let start = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "turn\n").unwrap();
        let end = snapshot::take(&dir).unwrap();
        // later, an unrelated edit and an untracked file
        std::fs::write(dir.join("b.txt"), "later\n").unwrap();
        std::fs::write(dir.join("new.txt"), "untracked\n").unwrap();
        let (d, st, src) = collect_diff(&dir, Some((&start, Some(&end))), "claude").unwrap();
        assert!(d.contains("+turn") && !d.contains("later") && !d.contains("untracked"), "{d}");
        assert!(st.contains("a.txt"));
        assert_eq!(src, "the last turn of claude");
        // without the end snapshot the tree as it is now is the end
        let (d, _, _) = collect_diff(&dir, Some((&start, None)), "claude").unwrap();
        assert!(d.contains("+turn") && d.contains("+later") && d.contains("+untracked"), "{d}");
        // no snapshots: the working tree against HEAD, untracked files included
        let (d, _, src) = collect_diff(&dir, None, "claude").unwrap();
        assert!(d.contains("+untracked") && d.contains("+turn"));
        assert_eq!(src, "the working tree against HEAD");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_turn_that_changed_nothing_falls_back_and_a_clean_tree_is_refused() {
        let dir = temp_repo("nodiff");
        let start = snapshot::take(&dir).unwrap();
        let end = snapshot::take(&dir).unwrap();
        let e = collect_diff(&dir, Some((&start, Some(&end))), "claude").unwrap_err();
        assert!(e.contains("nothing to review"), "{e}");
        std::fs::write(dir.join("a.txt"), "edit\n").unwrap();
        let (d, _, src) = collect_diff(&dir, Some((&start, Some(&end))), "claude").unwrap();
        assert!(d.contains("+edit") && src.contains("working tree"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn facts(done: bool, undone: bool) -> Option<WriterFacts> {
        Some(WriterFacts { read_only: false, aside: false, superseded: false, undone, done, has_decision: true })
    }

    #[test]
    fn the_writer_is_the_last_writing_turn_and_valid_only_when_done_and_not_undone() {
        assert_eq!(pick_writer(&[]), None);
        assert_eq!(pick_writer(&[facts(true, false)]), Some((0, true)));
        // the latest writing turn failed: stale, never the older Done one
        assert_eq!(pick_writer(&[facts(true, false), facts(false, false)]), Some((1, false)));
        // the latest was undone
        assert_eq!(pick_writer(&[facts(true, false), facts(true, true)]), Some((1, false)));
        // a later turn done again makes a valid writer
        assert_eq!(pick_writer(&[facts(false, false), facts(true, false)]), Some((1, true)));
    }

    #[test]
    fn side_read_only_superseded_and_non_turn_entries_are_not_writers() {
        let mut ro = facts(true, false);
        ro.as_mut().unwrap().read_only = true;
        let mut aside = facts(true, false);
        aside.as_mut().unwrap().aside = true;
        let mut sup = facts(true, false);
        sup.as_mut().unwrap().superseded = true;
        let mut nod = facts(true, false);
        nod.as_mut().unwrap().has_decision = false;
        assert_eq!(pick_writer(&[facts(true, false), ro, aside, sup, nod, None]), Some((0, true)));
        assert_eq!(pick_writer(&[ro, aside, None]), None);
    }

    #[test]
    fn a_clean_pass_reports_nothing() {
        let dir = temp_repo("clean");
        let before = snapshot::take(&dir).unwrap();
        let r = enforce_read_only(&dir, &before).unwrap();
        assert!(!r.wrote() && r.warning("claude").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reviewer_that_writes_is_reverted_and_the_human_edit_is_kept() {
        let dir = temp_repo("write");
        let before = snapshot::take(&dir).unwrap();
        // the reviewer ignores its read-only mode: edits two files and creates one
        std::fs::write(dir.join("a.txt"), "reviewer\n").unwrap();
        std::fs::write(dir.join("b.txt"), "reviewer\n").unwrap();
        std::fs::write(dir.join("new.txt"), "reviewer\n").unwrap();
        let after = snapshot::take(&dir).unwrap();
        // the user edits one of them once the pass is over
        std::fs::write(dir.join("b.txt"), "reviewer + human\n").unwrap();

        let r = enforce_between(&dir, &before, &after).unwrap();
        assert!(r.wrote());
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "reviewer + human\n");
        assert!(!dir.join("new.txt").exists());
        assert_eq!(r.kept, vec!["b.txt".to_string()]);
        let mut names: Vec<_> = r.reverted.iter().map(|(_, p)| p.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["a.txt".to_string(), "new.txt".to_string()]);
        let w = r.warning("codex").unwrap();
        assert!(w.starts_with("⚠ codex modified files during a review; changes reverted: "), "{w}");
        assert!(w.contains("a.txt") && w.contains("new.txt") && w.contains("b.txt"), "{w}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_one_call_guard_snapshots_after_the_pass_itself() {
        let dir = temp_repo("one");
        let before = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "reviewer\n").unwrap();
        let r = enforce_read_only(&dir, &before).unwrap();
        assert_eq!(r.reverted, vec![('M', "a.txt".to_string())]);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_guard_fails_outside_a_repository() {
        let dir = std::env::temp_dir().join(format!("miso-review-norepo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(enforce_read_only(&dir, "abc").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
