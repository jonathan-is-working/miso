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
use std::path::{Path, PathBuf};

/// What the guard found after a review pass.
///
/// Blind spots, by design: the guard sees what a snapshot sees (tracked and untracked files of
/// the repository, `.gitignore` respected), so a write to an ignored path (build output,
/// `node_modules`, `.env`) or outside the repository (`--add-dir` folders, `~`) is neither
/// detected nor reverted; the read-only modes of the agents are the only protection there. And a
/// change is reverted only when the reviewer's own write tools name the file: anything else that
/// changed while the pass ran (the user's editor, a formatter) is left as it is and reported.
#[derive(Debug, Default, PartialEq)]
pub struct GuardReport {
    /// The snapshot taken when the pass ended: whatever the guard did, this is the tree as it was.
    pub after: String,
    /// Files the reviewer's write tools named and that were put back (A: created, so removed).
    pub reverted: Vec<(char, String)>,
    /// Files the reviewer wrote that were edited again since the pass ended (by the user): left alone.
    pub kept: Vec<String>,
    /// Files that changed during the pass without a write tool of the reviewer naming them: left
    /// as they are (`/review revert` puts them back).
    pub left: Vec<String>,
}

impl GuardReport {
    /// The reviewer's write tools touched the working tree.
    pub fn wrote(&self) -> bool {
        !self.reverted.is_empty() || !self.kept.is_empty()
    }

    /// Anything to tell the user.
    pub fn noteworthy(&self) -> bool {
        self.wrote() || !self.left.is_empty()
    }

    /// The warnings shown to the user (each carries the snapshot id, to recover from).
    pub fn warnings(&self, agent: &str) -> Vec<String> {
        let id: String = self.after.chars().take(12).collect();
        let mut out = vec![];
        if self.wrote() {
            let reverted = if self.reverted.is_empty() {
                "none".to_string()
            } else {
                self.reverted.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>().join(", ")
            };
            let mut s = format!("⚠ {agent} modified files during a review; changes reverted: {reverted}");
            if !self.kept.is_empty() {
                s.push_str(&format!(" (left as they are, edited since: {})", self.kept.join(", ")));
            }
            s.push_str(&format!(" · tree after the review: snapshot {id}"));
            out.push(s);
        }
        if !self.left.is_empty() {
            out.push(format!(
                "⚠ changed during the review, not by {agent}'s write tools: left as is: {} · /review revert puts them back · tree after the review: snapshot {id}",
                self.left.join(", ")
            ));
        }
        out
    }
}

/// After a review pass: compare the working tree with `before` (taken when the pass started) and
/// put back what the reviewer wrote, which is only the paths in `named` (from its own write
/// tool calls). A named file edited again since the pass ended is kept; anything else that
/// changed meanwhile is left as it is and reported in `left`.
pub fn enforce_read_only(cwd: &Path, before: &str, named: &[String]) -> Result<GuardReport, String> {
    let after = snapshot::take(cwd)?;
    enforce_between(cwd, before, &after, named)
}

/// The guard given both snapshots (the orchestrator takes the end snapshot itself).
pub fn enforce_between(cwd: &Path, before: &str, after: &str, named: &[String]) -> Result<GuardReport, String> {
    let named: std::collections::HashSet<String> = named.iter().cloned().collect();
    let changed = snapshot::files_between(cwd, before, after)?;
    let mut left: Vec<String> = changed.iter().filter(|(_, p)| !named.contains(p)).map(|(_, p)| p.clone()).collect();
    left.sort();
    let u = snapshot::restore_turn_only(cwd, before, after, false, Some(&named))?;
    Ok(GuardReport { after: after.to_string(), reverted: u.files, kept: u.kept, left })
}

/// `/review revert`: put back, from `before`, the files `report` left as they were changed.
pub fn revert_left(cwd: &Path, before: &str, report: &GuardReport) -> Result<snapshot::Undone, String> {
    let only: std::collections::HashSet<String> = report.left.iter().cloned().collect();
    snapshot::restore_turn_only(cwd, before, &report.after, false, Some(&only))
}

/// A pass that wrote, with the snapshots around it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainPass {
    pub start: String,
    pub end: String,
}

/// `/undo` of a reviewed turn: the writing passes (oldest first) are put back one by one, newest
/// first, each with `restore_turn` on its own snapshots. What changed outside them (a file the
/// user edited while a reviewer read) is in none of their ranges, so it is never touched, and a
/// file edited after a pass ended is kept (unless `all`).
pub fn undo_passes(cwd: &Path, passes: &[ChainPass], all: bool) -> Result<snapshot::Undone, String> {
    let mut files: Vec<(char, String)> = vec![];
    let mut kept: Vec<String> = vec![];
    for p in passes.iter().rev() {
        let u = snapshot::restore_turn(cwd, &p.start, &p.end, all)?;
        for f in u.files {
            if !files.iter().any(|(_, x)| *x == f.1) {
                files.push(f);
            }
        }
        for k in u.kept {
            if !kept.contains(&k) {
                kept.push(k);
            }
        }
    }
    // a file kept by a later pass's undo may be exactly as the first pass found it by now (an
    // earlier pass had already put it back): not an edit worth reporting
    if let Some(first) = passes.first() {
        let differs: std::collections::HashSet<String> = snapshot::changed(cwd, &first.start)?.into_iter().map(|(_, p)| p).collect();
        kept.retain(|k| differs.contains(k));
    }
    Ok(snapshot::Undone { files, kept })
}

/// A path as the repository knows it: relative to the repository root, `.` and `..` resolved.
/// Relative paths are taken from `cwd`. None for a path outside the repository.
pub fn repo_relative(root: &Path, cwd: &Path, p: &str) -> Option<String> {
    let canon = |x: &Path| std::fs::canonicalize(x).unwrap_or_else(|_| x.to_path_buf());
    let (root_c, cwd_c) = (canon(root), canon(cwd));
    let raw = Path::new(p.trim());
    let abs = if raw.is_absolute() { raw.to_path_buf() } else { cwd_c.join(raw) };
    let mut parts: Vec<std::ffi::OsString> = vec![];
    for c in abs.components() {
        match c {
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::CurDir => {}
            other => parts.push(other.as_os_str().to_os_string()),
        }
    }
    let norm: PathBuf = parts.iter().collect();
    let rel = norm.strip_prefix(&root_c).or_else(|_| norm.strip_prefix(root)).ok()?;
    let s = rel.to_string_lossy().to_string();
    (!s.is_empty()).then_some(s)
}

/// Raw paths a tool call says it writes, by what each agent's stream exposes: claude and codex
/// (app-server) pass them in the call's input (`file_path`, `notebook_path`, `path`, `paths`);
/// codex exec only prints `files: <path> (<kind>), ...`; agy names a tool and its first argument;
/// ACP gives `locations` for edit, delete and move calls.
pub fn tool_paths(title: &str, input: &serde_json::Value) -> Vec<String> {
    let name = title.split(' ').next().unwrap_or("");
    let strings = |v: &serde_json::Value| -> Vec<String> {
        match v {
            serde_json::Value::String(s) => vec![s.clone()],
            serde_json::Value::Array(a) => {
                a.iter().filter_map(|x| x.as_str().map(String::from).or_else(|| x["path"].as_str().map(String::from))).collect()
            }
            _ => vec![],
        }
    };
    let from_input = |keys: &[&str]| keys.iter().flat_map(|k| strings(&input[*k])).collect::<Vec<_>>();
    match name {
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let mut v = from_input(&["file_path", "notebook_path", "path", "paths"]);
            // an ACP agent's tool can carry the same name: its files are its `locations`
            if input["kind"].as_str().is_some_and(|k| matches!(k, "edit" | "delete" | "move")) {
                v.extend(input["locations"].as_array().into_iter().flatten().filter_map(|l| l["path"].as_str().map(String::from)));
            }
            v
        }
        // agy
        "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "write_file"
        | "edit_file"
        | "create_file"
        | "delete_file" => title.split_once(' ').map(|(_, a)| vec![a.trim().to_string()]).unwrap_or_default(),
        // codex exec
        "files:" => {
            let body = title.trim_start_matches("files:").trim();
            let mut items: Vec<&str> = body.split(", ").collect();
            // a title cut by `short` ends in an ellipsis: its last item may be partial
            if body.ends_with('…') {
                items.pop();
            }
            items.iter().map(|i| i.rsplit_once(" (").map_or(*i, |(p, _)| p).trim().to_string()).filter(|p| !p.is_empty()).collect()
        }
        _ => {
            // ACP: the locations of an edit, delete or move
            let kind = input["kind"].as_str().unwrap_or("");
            let by_kind = matches!(kind, "edit" | "delete" | "move");
            let low = title.to_ascii_lowercase();
            let by_title = ["write", "edit", "delete", "move", "create", "patch", "rename"].iter().any(|w| low.contains(w));
            if by_kind {
                input["locations"].as_array().into_iter().flatten().filter_map(|l| l["path"].as_str().map(String::from)).collect()
            } else if by_title && input.is_object() {
                let mut v = from_input(&["file_path", "path"]);
                v.extend(input["locations"].as_array().into_iter().flatten().filter_map(|l| l["path"].as_str().map(String::from)));
                v
            } else {
                vec![]
            }
        }
    }
}

/// The repository paths a pass's tool calls say they wrote (`(title, input)` of each call).
pub fn written_paths(tools: &[(String, serde_json::Value)], root: &Path, cwd: &Path) -> Vec<String> {
    let mut out: Vec<String> =
        tools.iter().flat_map(|(title, input)| tool_paths(title, input)).filter_map(|p| repo_relative(root, cwd, &p)).collect();
    out.sort();
    out.dedup();
    out
}

/// What the guard worker does at the end of a pass: the paths the reviewer wrote, then the check.
pub fn guard_check(cwd: &Path, before: &str, tools: &[(String, serde_json::Value)]) -> Result<GuardReport, String> {
    let root = snapshot::root(cwd).ok_or("not a git repository")?;
    enforce_read_only(cwd, before, &written_paths(tools, &root, cwd))
}

/// What a review pass's end check found, kept for `/review revert`.
pub(super) struct GuardRecord {
    /// The snapshot from before the pass.
    pub before: String,
    pub report: GuardReport,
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
    /// Exchanges of the conversation handed to the agent in the prompt.
    pub handed: usize,
    /// Runs together with the neighbouring plans that are also `parallel` (several critics at once).
    pub parallel: bool,
}

/// The passes of one command and what follows them.
pub(super) struct Chain {
    /// Shared by the entries of the turn (`Reply.chain_id`), when the chain is one reviewed turn.
    pub id: Option<String>,
    pub pending: VecDeque<PassPlan>,
    pub follow: Follow,
    /// The entry of the pass running now.
    pub current: Option<usize>,
}

pub(super) enum Follow {
    Review(Box<ReviewRun>),
    /// A reviewed turn (fusion·high, fusion·max).
    Fusion(Box<super::fusionrun::FusionRun>),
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
    /// An end check of a critic failed: the tree is of unknown state, `fix` is blocked.
    pub(super) check_failed: bool,
}

/// Everything `/review` shows about a verdict, as plain strings (the first is the header).
pub(super) fn verdict_text(who: &str, p: &Parsed) -> Vec<String> {
    verdict_text_as("◇ review by ", who, p)
}

/// `verdict_text` with the words that open the header ("◇ review by ", "◆ judge ").
pub(super) fn verdict_text_as(head: &str, who: &str, p: &Parsed) -> Vec<String> {
    match p {
        Parsed::Ok(v) => {
            let n = v.issues.len();
            let mut out = vec![match v.max_severity() {
                Some(m) => format!("{head}{who}: {} · {n} issue{} ({m})", v.verdict, if n == 1 { "" } else { "s" }),
                None => format!("{head}{who}: {} · no issues", v.verdict),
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
            let mut out = vec![format!("{head}{who}: no structured verdict (its text follows, nothing is acted upon)")];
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
        if arg == "revert" {
            self.review_revert(env);
            return;
        }
        self.last_guards.clear();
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
                handed: 0,
                parallel: env.cfg.routing.parallel_critics,
            })
            .collect();
        let run = ReviewRun {
            task,
            context: shown.clone(),
            writer: writer.map(|w| w.2),
            fix,
            results: vec![],
            revising: false,
            check_failed: false,
        };
        self.start_chain(Chain { id: None, pending, follow: Follow::Review(Box::new(run)), current: None }, env);
    }

    pub(super) fn start_chain(&mut self, chain: Chain, env: &Env) {
        self.chain = Some(chain);
        self.launch_next(env);
    }

    /// Start the next queued pass; when the queue is empty let the follow queue more or stop.
    /// The pass itself starts once its snapshots are taken (`Msg::PassReady`).
    pub(super) fn launch_next(&mut self, env: &Env) {
        loop {
            let Some(plan) = self.chain.as_mut().and_then(|c| c.pending.pop_front()) else {
                if self.chain_exhausted(env) {
                    continue;
                }
                return;
            };
            // neighbouring parallel plans (the critics) run at once
            let mut group = vec![];
            if plan.parallel {
                while self.chain.as_ref().is_some_and(|c| c.pending.front().is_some_and(|p| p.parallel)) {
                    if let Some(p) = self.chain.as_mut().and_then(|c| c.pending.pop_front()) {
                        group.push(p);
                    }
                }
            }
            if !group.is_empty() {
                group.insert(0, plan);
                let first = self.prepare_fanout(group, env);
                if let Some(c) = self.chain.as_mut() {
                    c.current = Some(first);
                }
                return;
            }
            let entry = self.prepare_plan(plan, env);
            if let Some(c) = self.chain.as_mut() {
                c.current = Some(entry);
            }
            return;
        }
    }

    /// Create the entry of a pass and take its snapshots off the UI thread.
    fn prepare_plan(&mut self, plan: PassPlan, env: &Env) -> usize {
        let (guard, snap) = (plan.guard, plan.snap);
        let (entry, spec) = self.pass_entry(plan, true);
        self.gen += 1;
        let gen = self.gen;
        self.prepared = Some((gen, spec));
        self.phase = Phase::Guard { gen };
        let (cwd, tx) = (self.cwd(env), self.tx.clone());
        std::thread::spawn(move || {
            let before = guard.then(|| snapshot::take(&cwd));
            let snap = snap.then(|| snapshot::take(&cwd).ok()).flatten();
            let _ = tx.send(Msg::PassReady(gen, entry, before, snap));
        });
        entry
    }

    /// Several critics at once: their entries are created now, one guard snapshot is taken for
    /// all of them (off the UI thread), and they start together (`Msg::FanReady`).
    fn prepare_fanout(&mut self, plans: Vec<PassPlan>, env: &Env) -> usize {
        let names: Vec<String> = plans.iter().map(|p| p.decision.profile.id.clone()).collect();
        self.info(vec![Line::styled(format!("  ◇ {} critics read in parallel: {}", plans.len(), names.join(", ")), dim())]);
        let mut entries = vec![];
        let mut specs = vec![];
        for plan in plans {
            let (entry, spec) = self.pass_entry(plan, false);
            entries.push(entry);
            specs.push(spec);
        }
        self.gen += 1;
        let gen = self.gen;
        self.prepared_fan = Some((gen, specs));
        self.phase = Phase::Guard { gen };
        let (cwd, tx, list) = (self.cwd(env), self.tx.clone(), entries.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::FanReady(gen, list, snapshot::take(&cwd)));
        });
        entries[0]
    }

    /// The entry of a pass and the spec to launch it with. `label_now`: the label goes to the
    /// scrollback at once (not for the critics of a fan-out, written out together at the end).
    fn pass_entry(&mut self, plan: PassPlan, label_now: bool) -> (usize, PassSpec) {
        let PassPlan { label, decision, prompt, read_only, permissions, aside, guard, resume_session, snap: _, handed, role, parallel: _ } =
            plan;
        let mut reply = Reply::new();
        reply.decision = Some(decision.clone());
        reply.aside = aside;
        reply.read_only = read_only;
        // a guarded revision (an answer corrected read-only) is the user's answer, not a verdict
        let reviewer_pass = guard && role != Role::Revise;
        reply.review = reviewer_pass;
        // a reviewer pass is one line unless the user asked for them in full (Ctrl-T)
        reply.collapsed = reviewer_pass && !self.passes_open && matches!(self.chain.as_ref().map(|c| &c.follow), Some(Follow::Fusion(_)));
        let collapsed = reply.collapsed;
        reply.chain_id = self.chain.as_ref().and_then(|c| c.id.clone());
        reply.role = Some(role);
        reply.pattern = match self.chain.as_ref().map(|c| &c.follow) {
            Some(Follow::Fusion(run)) => Some(run.pattern.to_string()),
            _ => None,
        };
        self.entries.push(Entry::Turn { user: label.clone(), skill: None, reply });
        let entry = self.entries.len() - 1;
        if !label_now || collapsed {
        } else if aside || label.starts_with('◆') || label.starts_with('◇') {
            self.emit(vec![Line::raw(""), Line::styled(format!("  {label}"), dim())]);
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
        let spec = PassSpec { entry, decision, prompt, images: vec![], read_only, permissions, resume, handed, aside, guard: None };
        (entry, spec)
    }

    /// The end check of review pass `entry` came back: tell the user what it found.
    pub(super) fn guard_done(&mut self, entry: usize, before: String, r: Result<GuardReport, String>, env: &Env) {
        let warn = Style::default().fg(th::due());
        let who = match self.entries.get(entry) {
            Some(Entry::Turn { reply, .. }) => {
                reply.decision.as_ref().map(|d| companion::short(d.profile.agent).to_string()).unwrap_or_default()
            }
            _ => String::new(),
        };
        let mut warnings = vec![];
        match r {
            Ok(report) => {
                warnings = report.warnings(&who);
                if let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(entry) {
                    reply.wrote = report.wrote();
                    if reply.wrote {
                        if let Some(id) = reply.task_id.as_deref() {
                            sessions::Store::annotate(&sessions::default_dir(), id, |t| {
                                if let Some(r) = t.runs.last_mut() {
                                    r.wrote_during_review = true;
                                }
                            });
                        }
                    }
                }
                if report.noteworthy() {
                    self.last_guards.push(GuardRecord { before, report });
                }
            }
            Err(e) => {
                warnings.push(format!(
                    "⚠ could not check that {who} left the files alone ({}): the working tree may have changed, /review fix is blocked for this review",
                    adapters::short(&e, 200)
                ));
                match self.chain.as_mut() {
                    Some(Chain { follow: Follow::Review(run), .. }) => run.check_failed = true,
                    Some(Chain { follow: Follow::Fusion(run), .. }) => run.check_failed = true,
                    _ => {}
                }
            }
        }
        if !warnings.is_empty() {
            if let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(entry) {
                reply.parts.extend(warnings.iter().cloned().map(Part::Warn));
            }
            self.info(warnings.into_iter().map(|w| Line::styled(format!("  {w}"), warn)).collect());
        }
        self.persist(env);
        self.pass_ended(entry, env);
    }

    /// `/review revert`: put back what changed during a review without a reviewer's write tool.
    pub(super) fn review_revert(&mut self, env: &Env) {
        let warn = Style::default().fg(th::due());
        let cwd = self.cwd(env);
        let records: Vec<GuardRecord> = std::mem::take(&mut self.last_guards).into_iter().filter(|g| !g.report.left.is_empty()).collect();
        if records.is_empty() {
            self.info(vec![Line::styled("  /review revert: the last review left nothing to put back", dim())]);
            return;
        }
        let mut lines = vec![];
        for g in records.iter().rev() {
            match revert_left(&cwd, &g.before, &g.report) {
                Ok(u) => {
                    lines.push(Line::styled(
                        format!("  ↶ {} file(s) put back to how they were before the review", u.files.len()),
                        Style::default().fg(th::ok()),
                    ));
                    lines.extend(files_lines(&u.files));
                    if !u.kept.is_empty() {
                        lines.push(Line::styled(format!("    kept (edited since): {}", adapters::short(&u.kept.join(", "), 200)), warn));
                    }
                }
                Err(e) => lines.push(Line::styled(format!("  /review revert: {e}"), warn)),
            }
        }
        self.info(lines);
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
    pub(super) fn record_result(&mut self, entry: usize, env: &Env) -> bool {
        let Some(Entry::Turn { reply, .. }) = self.entries.get(entry) else {
            self.chain = None;
            return false;
        };
        let (state, text, error) = (reply.state, reply.text(), reply.error.clone());
        let who = reply.decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default();
        if state == State::Interrupted {
            let put_back = matches!(self.chain.as_ref().map(|c| &c.follow), Some(Follow::Fusion(r)) if r.draft_put_back);
            self.chain = None;
            let mut l = vec![Line::styled("  ■ review stopped: the remaining passes were dropped", Style::default().fg(th::warn()))];
            if put_back {
                l.push(Line::styled(
                    "    the rejected draft was put back and nothing replaced it: /redo restores it",
                    Style::default().fg(th::due()),
                ));
            }
            self.info(l);
            return false;
        }
        if matches!(self.chain.as_ref().map(|c| &c.follow), Some(Follow::Fusion(_))) {
            return self.fusion_record(entry, state, text, who, env);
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
            super::turn::mark_verdict(reply.task_id.as_deref(), &parsed);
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
        let (fix, task, writer, check_failed) = (run.fix, run.task.clone(), run.writer.clone(), run.check_failed);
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
        if check_failed {
            self.chain = None;
            self.info(vec![Line::styled(
                "  /review fix blocked: a review pass could not be checked for writes",
                Style::default().fg(th::due()),
            )]);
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
            handed: 0,
            parallel: false,
        };
        if let Some(c) = self.chain.as_mut() {
            c.pending.push_back(plan);
            if let Follow::Review(r) = &mut c.follow {
                r.revising = true;
            }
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

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_clean_pass_reports_nothing() {
        let dir = temp_repo("clean");
        let before = snapshot::take(&dir).unwrap();
        let r = enforce_read_only(&dir, &before, &[]).unwrap();
        assert!(!r.noteworthy() && r.warnings("claude").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_files_the_reviewer_named_are_reverted() {
        let dir = temp_repo("named");
        let before = snapshot::take(&dir).unwrap();
        // during the pass: the reviewer writes a.txt and creates new.txt; the user (an editor,
        // a formatter) edits b.txt and creates mine.txt
        std::fs::write(dir.join("a.txt"), "reviewer\n").unwrap();
        std::fs::write(dir.join("new.txt"), "reviewer\n").unwrap();
        std::fs::write(dir.join("b.txt"), "user\n").unwrap();
        std::fs::write(dir.join("mine.txt"), "user\n").unwrap();
        let after = snapshot::take(&dir).unwrap();

        let r = enforce_between(&dir, &before, &after, &names(&["a.txt", "new.txt"])).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert!(!dir.join("new.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "user\n", "the user's edit survives");
        assert_eq!(std::fs::read_to_string(dir.join("mine.txt")).unwrap(), "user\n", "the user's new file survives");
        assert_eq!(r.left, vec!["b.txt".to_string(), "mine.txt".to_string()]);
        let mut rev: Vec<_> = r.reverted.iter().map(|(_, p)| p.clone()).collect();
        rev.sort();
        assert_eq!(rev, names(&["a.txt", "new.txt"]));
        assert!(r.kept.is_empty());
        let w = r.warnings("codex");
        assert_eq!(w.len(), 2);
        assert!(w[0].starts_with("⚠ codex modified files during a review; changes reverted: ") && w[0].contains(&r.after[..12]), "{w:?}");
        assert!(
            w[1].contains("not by codex's write tools") && w[1].contains("b.txt, mine.txt") && w[1].contains("/review revert"),
            "{w:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reviewer_file_edited_again_after_the_pass_is_kept() {
        let dir = temp_repo("kept");
        let before = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "reviewer\n").unwrap();
        std::fs::write(dir.join("b.txt"), "reviewer\n").unwrap();
        let after = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("b.txt"), "reviewer + human\n").unwrap();
        let r = enforce_between(&dir, &before, &after, &names(&["a.txt", "b.txt"])).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "reviewer + human\n");
        assert_eq!(r.kept, vec!["b.txt".to_string()]);
        assert!(r.wrote() && r.left.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_no_write_tool_nothing_is_reverted_and_the_changes_are_reported() {
        let dir = temp_repo("nonamed");
        let before = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "someone\n").unwrap();
        let r = enforce_read_only(&dir, &before, &[]).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "someone\n");
        assert!(!r.wrote() && r.noteworthy() && r.left == names(&["a.txt"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_revert_puts_back_what_was_left_unless_edited_since() {
        let dir = temp_repo("revert");
        let before = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "shell write\n").unwrap();
        std::fs::write(dir.join("b.txt"), "shell write\n").unwrap();
        let r = enforce_read_only(&dir, &before, &[]).unwrap();
        assert_eq!(r.left, names(&["a.txt", "b.txt"]));
        std::fs::write(dir.join("b.txt"), "then the user\n").unwrap();
        let u = revert_left(&dir, &before, &r).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "then the user\n");
        assert_eq!(u.kept, vec!["b.txt".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_guard_fails_outside_a_repository() {
        let dir = std::env::temp_dir().join(format!("miso-review-norepo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(enforce_read_only(&dir, "abc", &[]).is_err());
        assert!(guard_check(&dir, "abc", &[]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn call(title: &str, input: serde_json::Value) -> (String, serde_json::Value) {
        (title.to_string(), input)
    }

    #[test]
    fn written_paths_come_from_each_agents_write_calls() {
        let dir = temp_repo("paths");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let root = snapshot::root(&dir).unwrap();
        let abs = |p: &str| root.join(p).display().to_string();
        let tools = vec![
            // claude
            call("Write a.txt", serde_json::json!({"file_path": abs("a.txt")})),
            call("Edit sub/x.rs", serde_json::json!({"file_path": abs("sub/x.rs"), "old_string": "a"})),
            call("NotebookEdit n.ipynb", serde_json::json!({"notebook_path": abs("n.ipynb")})),
            call("Read b.txt", serde_json::json!({"file_path": abs("b.txt")})),
            call("Bash ls", serde_json::Value::Null),
            // codex app-server
            call("Edit c.txt, d.txt", serde_json::json!({"paths": ["c.txt", "./sub/../d.txt"]})),
            // codex exec
            call("files: e.txt (add), f.txt (update)", serde_json::Value::Null),
            // agy (the cwd prefix is already stripped from the title)
            call("write_to_file g.txt", serde_json::Value::Null),
            call("view_file h.txt", serde_json::Value::Null),
            // ACP
            call("Write i.txt", serde_json::json!({"kind": "edit", "locations": [{"path": abs("i.txt")}]})),
            call("read j.txt", serde_json::json!({"kind": "read", "locations": [{"path": abs("j.txt")}]})),
            // outside the repository
            call("Write /etc/passwd", serde_json::json!({"file_path": "/etc/passwd"})),
        ];
        let got = written_paths(&tools, &root, &dir);
        assert_eq!(got, names(&["a.txt", "c.txt", "d.txt", "e.txt", "f.txt", "g.txt", "i.txt", "n.ipynb", "sub/x.rs"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cut_codex_exec_title_drops_its_partial_last_item() {
        let p = tool_paths("files: a.txt (add), b.tx…", &serde_json::Value::Null);
        assert_eq!(p, names(&["a.txt"]));
    }

    #[test]
    fn relative_paths_are_taken_from_the_working_directory() {
        let dir = temp_repo("rel");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let root = snapshot::root(&dir).unwrap();
        assert_eq!(repo_relative(&root, &dir.join("sub"), "x.rs"), Some("sub/x.rs".into()));
        assert_eq!(repo_relative(&root, &dir.join("sub"), "../a.txt"), Some("a.txt".into()));
        assert_eq!(repo_relative(&root, &dir, "../../outside"), None);
        assert_eq!(repo_relative(&root, &dir, root.to_str().unwrap()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undoing_a_reviewed_turn_reverts_every_writing_pass_and_keeps_the_users_file() {
        let dir = temp_repo("chain");
        // main pass writes a.txt
        let s0 = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "main\n").unwrap();
        let s1 = snapshot::take(&dir).unwrap();
        // a judge reads; meanwhile the user edits c.txt
        std::fs::write(dir.join("c.txt"), "user\n").unwrap();
        // the escalation writes b.txt and touches a.txt again
        let s2 = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("b.txt"), "escalated\n").unwrap();
        std::fs::write(dir.join("a.txt"), "escalated too\n").unwrap();
        let s3 = snapshot::take(&dir).unwrap();
        let passes = vec![ChainPass { start: s0, end: s1 }, ChainPass { start: s2, end: s3 }];

        let u = undo_passes(&dir, &passes, false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("c.txt")).unwrap(), "user\n", "the user's file is in no pass's range");
        let mut f: Vec<_> = u.files.iter().map(|(_, p)| p.clone()).collect();
        f.sort();
        assert_eq!(f, names(&["a.txt", "b.txt"]));
        assert!(u.kept.is_empty(), "{:?}", u.kept);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_edit_after_a_pass_ended_is_kept_by_the_chain_undo() {
        let dir = temp_repo("chainkept");
        let s0 = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "main\n").unwrap();
        let s1 = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "main + user\n").unwrap();
        let u = undo_passes(&dir, &[ChainPass { start: s0, end: s1 }], false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "main + user\n");
        assert_eq!(u.kept, names(&["a.txt"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rejected_draft_put_back_then_an_escalation_undoes_cleanly() {
        let dir = temp_repo("reject");
        let s0 = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "draft\n").unwrap();
        std::fs::write(dir.join("d.txt"), "draft\n").unwrap();
        let s1 = snapshot::take(&dir).unwrap();
        // while the judge read, the user edited a draft file and an unrelated one
        std::fs::write(dir.join("d.txt"), "draft + user\n").unwrap();
        std::fs::write(dir.join("c.txt"), "user\n").unwrap();
        // reject: the draft is put back, keeping the human edit
        let r = snapshot::restore_turn(&dir, &s0, &s1, false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("d.txt")).unwrap(), "draft + user\n", "the human edit survives the restore");
        assert_eq!(std::fs::read_to_string(dir.join("c.txt")).unwrap(), "user\n");
        assert_eq!(r.kept, names(&["d.txt"]));
        // the escalation starts over and writes a.txt
        let s2 = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "fresh\n").unwrap();
        let s3 = snapshot::take(&dir).unwrap();
        let passes = vec![ChainPass { start: s0, end: s1 }, ChainPass { start: s2, end: s3 }];
        let u = undo_passes(&dir, &passes, false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("c.txt")).unwrap(), "user\n");
        // a.txt was already as the first pass found it: not reported as kept
        assert!(!u.kept.contains(&"a.txt".to_string()), "{:?}", u.kept);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
