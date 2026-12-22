//! Reviewed turns (fusion·high and fusion·max) on the chain machinery of `review`.
//!
//! When a turn that wrote has finished, a worker thread waits for its end snapshot, counts the
//! change, asks `choose_pattern` and picks the reviewers. Unless the pattern is Single, a `Chain`
//! with `Follow::Fusion` drives the passes: the pure `Orchestrator` says what comes next, this
//! file turns each `Launch` into a `PassPlan` (reviewers are guarded read-only aside passes, the
//! escalation and the revision are normal writing passes) and carries out `Restore`.

use super::notify;
use super::review::{verdict_text_as, Chain, Follow, PassPlan};
use super::turn::mark_verdict;
use super::*;
use crate::fusion::orchestrator::{Launch, Limits, Orchestrator, Outcome, PassOutcome, Roster, Step};
use crate::fusion::policy::{self, ChangeStats};
use crate::fusion::verdict::{self, Parsed};
use crate::fusion::{prompts, signals, Pattern, Role, Tier};
use std::path::Path;

/// The profiles that will take the roles of this turn.
#[derive(Default)]
pub(super) struct FusionRoster {
    pub judge: Option<Profile>,
    pub escalate: Option<Profile>,
    pub critics: Vec<Profile>,
}

/// What the worker found out about a finished turn.
pub(super) struct FusionPlan {
    pub pattern: Pattern,
    pub reason: String,
    /// The table rule that chose the pattern (None: not decided by the table).
    pub rule: Option<String>,
    /// The multi-agent plan could not be staffed: why the turn is a single pass instead.
    pub fallback: Option<String>,
    /// Reviewers left out ("agent: why").
    pub skipped_reviewers: Vec<String>,
    pub diff: String,
    pub stat: String,
    /// Snapshot at the end of the main pass (the draft is `start..end`).
    pub end: String,
    pub roster: FusionRoster,
    /// The turn wrote nothing and its text answer is the thing criticised (tier Max).
    pub answer: Option<String>,
    /// The plan was Single only because the judge nearly always accepted this kind of turn.
    pub skipped: bool,
}

/// A finished turn that may be reviewed.
pub(super) struct Candidate {
    pub user: String,
    pub decision: Decision,
    pub start: String,
    pub slot: Option<snapshot::EndSlot>,
    /// What the agent answered (text), for the critique of an answer.
    pub answer: String,
}

/// State of a reviewed turn while its passes run.
pub(super) struct FusionRun {
    orch: Orchestrator,
    roster: FusionRoster,
    task: String,
    main: Decision,
    draft_start: String,
    draft_end: String,
    /// The diff the reviewers read (capped), and whether it was cut.
    shown: String,
    truncated: bool,
    stat: String,
    /// The role of the pass in flight.
    role: Role,
    /// Pattern chosen for the turn (recorded on each pass).
    pub(super) pattern: Pattern,
    /// The end check of a reviewer failed: its verdict cannot be trusted.
    pub check_failed: bool,
    /// The entry of the main pass (the draft).
    main_entry: usize,
    /// A critique of the text answer (nothing was written): the critics read it, the main
    /// corrects it in text, read-only.
    answer: Option<String>,
    /// The rejected draft was put back (`/redo` restores it).
    pub(super) draft_put_back: bool,
    /// Critics of a fan-out whose outcome the orchestrator has yet to be told (0: none running
    /// together). It answers each outcome with the launch of the next critic, which a fan-out
    /// already did: those answers are dropped (see `swallow_fan_step`).
    pub(super) fan_left: usize,
}

/// A fan-out ran every critic at once: the orchestrator, told the outcomes one after the other,
/// answers each but the last with "launch the next critic", already done. True for those answers.
pub(super) fn swallow_fan_step(fan_left: &mut usize, step: &Step) -> bool {
    if *fan_left == 0 {
        return false;
    }
    *fan_left -= 1;
    if *fan_left > 0 && matches!(step, Step::Launch(Launch::Critic(_))) {
        return true;
    }
    // anything else (the review ended early) or the last critic: the answer stands
    *fan_left = 0;
    false
}

/// What the restore worker did, with the snapshots `/redo` needs to undo it.
pub(super) struct RestoreDone {
    pub undone: snapshot::Undone,
    /// The tree just before and just after the restore.
    pub redo: Option<(String, String)>,
}

/// Added and removed lines of a unified diff (not the file headers).
pub fn count_lines(diff: &str) -> usize {
    diff.lines().filter(|l| (l.starts_with('+') && !l.starts_with("+++")) || (l.starts_with('-') && !l.starts_with("---"))).count()
}

/// "◇ judge claude-sonnet · revise (2 issues) · 4 s · $0.012": one line for a pass of a reviewed
/// turn, what a folded reviewer shows (and `/why` lists).
pub(super) fn pass_line(r: &Reply) -> String {
    let role = r.role.unwrap_or(Role::Main);
    let who = r.decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default();
    let mark = if matches!(role, Role::Judge | Role::Critic) { "◇" } else { "◆" };
    let what = match (r.state, &r.verdict) {
        (State::Done, Some((v, n))) if v == "unknown" => {
            let _ = n;
            "no structured verdict".to_string()
        }
        (State::Done, Some((v, 0))) => format!("{v} · no issues"),
        (State::Done, Some((v, n))) => format!("{v} · {}", issues_word(*n)),
        (State::Done, None) => "done".to_string(),
        (State::Interrupted, _) => "stopped".to_string(),
        (State::Routing | State::Running, _) => "running".to_string(),
        (_, _) => format!("failed{}", r.error.as_deref().map(|e| format!(" — {}", adapters::short(e, 80))).unwrap_or_default()),
    };
    let time = r.elapsed.map(|d| format!(" · {}", secs(d))).unwrap_or_default();
    let cost = r.usage.cost_usd.map(|c| format!(" · ${c:.3}")).unwrap_or_default();
    format!("{mark} {role} {who} · {what}{time}{cost}")
}

/// A reviewer pass in a transcript or the history view: one line, or its whole verdict when the
/// passes are unfolded. Colour as when it was written.
pub(super) fn render_reviewer(r: &Reply, open: bool) -> Vec<Line<'static>> {
    let color = pass_color(r);
    let mut out = vec![Line::raw("")];
    if open && !r.verdict_lines.is_empty() {
        for (i, l) in r.verdict_lines.iter().enumerate() {
            out.push(Line::styled(l.clone(), if i == 0 { Style::default().fg(color).add_modifier(Modifier::BOLD) } else { dim() }));
        }
    } else {
        out.push(Line::styled(format!("  {}", pass_line(r)), Style::default().fg(color)));
    }
    out
}

/// `/why`: how the last message was routed (tier, signals, class, notes, switch cost) and, when
/// a fusion tier read it, the plan, each pass with its verdict, time and cost, and the outcome.
/// What the routing recorded is shown as it was; nothing is recomputed.
pub(super) fn why_lines(main: &Reply, tier_now: Tier, passes: &[&Reply], w: usize) -> Vec<Line<'static>> {
    let Some(d) = main.decision.as_ref() else { return vec![] };
    let row = |k: &str, v: &str| prefixed(v, &format!("  {k:<12} "), w, dim());
    let mut l = vec![kv("profile", &format!("{} ({})", d.profile.id, d.profile.label())), kv("origin", &d.source.describe())];
    l.extend(row("reason", &d.reason));
    // the tier the turn was routed under is in the plan note ("fusion·high · ..."); else today's
    let tier = main
        .fusion_note
        .as_deref()
        .and_then(|n| n.strip_prefix("fusion·"))
        .and_then(|n| n.split([' ', '·']).next())
        .map(|t| t.to_string())
        .unwrap_or_else(|| format!("{tier_now} (now)"));
    l.extend(row("tier", &tier));
    // what the routing recorded, by kind
    let mut other = vec![];
    for n in &main.notes {
        match n {
            n if n.starts_with("signals: ") => l.extend(row("signals", &n["signals: ".len()..])),
            n if n.starts_with("required class: ") => l.extend(row("needs class", &n["required class: ".len()..])),
            n if n.starts_with("learned: ") => l.extend(row("learned", &n["learned: ".len()..])),
            n if n.starts_with("switch cost: ") => l.extend(row("switch cost", &n["switch cost: ".len()..])),
            n if n.contains("cooling down") => l.extend(row("cooldown", n)),
            n => other.push(n.clone()),
        }
    }
    for n in other {
        l.extend(row("routing", &n));
    }
    if main.handed > 0 {
        l.push(kv("context", &format!("{} exchange(s) handed over", main.handed)));
    }
    if let Some(plan) = &main.fusion_note {
        l.extend(row("plan", plan));
    }
    for p in passes {
        l.extend(row("pass", &pass_line(p)));
        // the issues of a verdict, as they were shown
        for extra in p.verdict_lines.iter().skip(1) {
            l.extend(prefixed(extra.trim_start(), "               ", w, dim()));
        }
    }
    if let Some(s) = &main.fusion_summary {
        l.extend(row("outcome", s.trim_start_matches("◆ ")));
    }
    if !passes.is_empty() {
        let cost: Vec<f64> = passes.iter().filter_map(|p| p.usage.cost_usd).collect();
        let time: Duration = passes.iter().filter_map(|p| p.elapsed).sum();
        let extra = if cost.is_empty() { String::new() } else { format!(" · ${:.3}", cost.iter().sum::<f64>()) };
        l.push(kv("extra", &format!("{} pass{} · {}{extra}", passes.len(), if passes.len() == 1 { "" } else { "es" }, secs(time))));
    }
    l
}

fn pass_color(r: &Reply) -> ratatui::style::Color {
    match (r.state, r.verdict.as_ref().map(|v| v.0.as_str())) {
        (State::Done, Some("accept")) => th::ok(),
        (State::Done, Some("reject")) => th::due(),
        (State::Done, Some(_)) => th::warn(),
        (State::Done, None) => th::muted(),
        _ => th::due(),
    }
}

/// How a pass of a reviewed turn went, for the one-line summary.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PassBrief {
    pub role: Role,
    pub who: String,
    /// accept, revise, reject or unknown (reviewers only).
    pub verdict: Option<String>,
    pub issues: usize,
    /// The pass ended normally.
    pub ok: bool,
}

/// Verdict word and number of issues of a parsed verdict (`unknown`: no structured verdict).
pub(super) fn verdict_brief(p: &Parsed) -> (String, usize) {
    match p {
        Parsed::Ok(v) => (v.verdict.to_string(), v.issues.len()),
        Parsed::Unknown(_) => ("unknown".to_string(), 0),
    }
}

fn issues_word(n: usize) -> String {
    format!("{n} issue{}", if n == 1 { "" } else { "s" })
}

/// A reviewer's outcome as short text: "✓ accept", "revise (2 issues)", "no verdict", "failed".
fn verdict_short(p: &PassBrief) -> String {
    if !p.ok {
        return "failed".into();
    }
    match p.verdict.as_deref() {
        Some("accept") => "✓ accept".into(),
        Some(v @ ("revise" | "reject")) => format!("{v} ({})", issues_word(p.issues)),
        _ => "no verdict".into(),
    }
}

pub(super) enum Tone {
    Good,
    Warn,
}

/// Green when every reviewer accepted and nothing had to be redone, else amber.
pub(super) fn summary_tone(passes: &[PassBrief]) -> Tone {
    let all_ok = passes.iter().all(|p| match p.role {
        Role::Judge | Role::Critic => p.ok && p.verdict.as_deref() == Some("accept"),
        _ => false,
    });
    if all_ok {
        Tone::Good
    } else {
        Tone::Warn
    }
}

/// One line for a reviewed turn: "◆ fusion·high · cascade · codex-mini → judge claude-sonnet ✓ accept".
/// Escalations and revisions follow the verdict that called for them.
pub(super) fn chain_summary(tier: Tier, pattern: Pattern, main: &str, passes: &[PassBrief], put_back: bool) -> String {
    let mut out = format!("◆ fusion·{tier} · {pattern} · {main}");
    let critics: Vec<String> =
        passes.iter().filter(|p| p.role == Role::Critic).map(|p| format!("{} {}", p.who, verdict_short(p))).collect();
    let mut critics_done = false;
    for p in passes {
        match p.role {
            Role::Judge => out.push_str(&format!(" → judge {} {}", p.who, verdict_short(p))),
            Role::Critic if !critics_done => {
                critics_done = true;
                out.push_str(&format!(" → critic{} {}", if critics.len() == 1 { "" } else { "s" }, critics.join(", ")));
            }
            Role::Critic | Role::Main => {}
            Role::Escalate => {
                if put_back {
                    out.push_str(" → draft put back");
                }
                out.push_str(&format!(" → escalated to {}{}", p.who, if p.ok { "" } else { " (failed)" }));
            }
            Role::Revise => out.push_str(&format!(" → revised by {}{}", p.who, if p.ok { "" } else { " (failed)" })),
        }
    }
    if passes.is_empty() {
        out.push_str(" → review skipped");
    } else if put_back && !passes.iter().any(|p| p.role == Role::Escalate) {
        out.push_str(" → draft put back");
    }
    out
}

/// The worker's job: wait for the end snapshot, read the change, choose the pattern and the
/// reviewers. Pure of the chat: everything comes in as arguments.
#[allow(clippy::too_many_arguments)]
pub fn plan_turn(
    cfg: &Config,
    cwd: &Path,
    tier: Tier,
    user: &str,
    answer: &str,
    decision: &Decision,
    start: &str,
    slot: Option<snapshot::EndSlot>,
    learned: Option<&crate::fusion::learn::Learned>,
) -> Result<FusionPlan, String> {
    // never a fresh snapshot here: it would hold what the user edited since the turn ended, and
    // a reject would put that back
    let end = slot.and_then(|s| s.wait(Duration::from_secs(30))).flatten().ok_or("no end-of-turn snapshot")?;
    let (diff, stat) = snapshot::diff(cwd, start, &end)?;
    let files = snapshot::files_between(cwd, start, &end)?.len();
    let changed = ChangeStats { files, lines: count_lines(&diff) };
    let sig = signals::signals(user, 0);
    let main = &decision.profile;
    // a turn that wrote nothing is a text answer: criticised only at tier Max, when it is risky
    let text_answer = changed.lines == 0 && changed.files == 0;
    let table_pattern = |answer: Option<usize>| {
        let h =
            policy::pattern_in(&cfg.table, tier, &sig, main.class, changed, decision.review_worth, cfg.routing.review_min_lines, answer);
        (h.pattern, format!("{} [rule {}]", h.reason, h.rule), Some(h.rule))
    };
    let (mut pattern, mut reason, rule) = if text_answer && !adapters::review_capable(cfg, main) {
        // the correction runs read-only: an agent that cannot be held to it is not asked to
        (Pattern::Single, "text answer: the main agent cannot run read-only, no review".to_string(), None)
    } else if text_answer {
        table_pattern(Some(answer.trim().chars().count()))
    } else {
        table_pattern(None)
    };
    // the judge nearly always accepted this kind of turn: no review (the samples age out, so it comes back)
    let mut skipped = false;
    if let (true, Some(why)) = (pattern != Pattern::Single, learned.and_then(|l| l.skip_review(&sig.kind.to_string(), main.class))) {
        (pattern, reason) = (Pattern::Single, why);
        skipped = true;
    }
    let mut roster = FusionRoster::default();
    let mut fallback = None;
    let mut skipped_reviewers = vec![];
    if pattern != Pattern::Single {
        let staff = crate::fusion::staffing::staff_for(cfg, main, pattern, tier, learned);
        (skipped_reviewers, fallback) = (staff.skipped.clone(), staff.fallback.clone());
        (pattern, reason) = staff.resolve(pattern, reason);
        roster = FusionRoster { judge: staff.judge, escalate: staff.escalate, critics: staff.critics };
    }
    let answer = (text_answer && pattern != Pattern::Single).then(|| answer.trim().to_string());
    Ok(FusionPlan { pattern, reason, rule, fallback, skipped_reviewers, diff, stat, end, roster, answer, skipped })
}

fn remarks_text(r: &[verdict::MergedIssue]) -> Vec<String> {
    let mut out = vec![format!("◆ remarks, not acted upon: {} issue{}", r.len(), if r.len() == 1 { "" } else { "s" })];
    for m in r {
        let at = match (&m.issue.file, m.issue.line) {
            (Some(f), Some(l)) => format!("{f}:{l} — "),
            (Some(f), None) => format!("{f} — "),
            _ => String::new(),
        };
        out.push(format!("  {:<8} {at}{}  (reported by {})", m.issue.severity.to_string(), m.issue.message, m.reported_by.join(", ")));
    }
    out
}

impl Chat {
    /// A main turn just ended: is it one to review? (tier, wrote, finished, not a pass of a chain)
    pub(super) fn fusion_candidate(&self, entry: usize) -> Option<Candidate> {
        if !matches!(self.tier, Tier::High | Tier::Max) || self.chain.is_some() {
            return None;
        }
        let Some(Entry::Turn { user, reply, .. }) = self.entries.get(entry) else { return None };
        if reply.state != State::Done || reply.read_only || reply.aside || reply.chain_id.is_some() || reply.superseded {
            return None;
        }
        Some(Candidate {
            user: user.clone(),
            decision: reply.decision.clone()?,
            start: reply.snap.clone()?,
            slot: reply.end_slot.clone(),
            answer: reply.text(),
        })
    }

    /// Count the change and choose the reviewers off the UI thread; `Msg::FusionPlanned` answers.
    pub(super) fn start_fusion_plan(&mut self, entry: usize, job: Candidate, env: &Env) {
        let Candidate { user, decision, start, slot, answer } = job;
        self.gen += 1;
        let gen = self.gen;
        self.phase = Phase::Guard { gen };
        self.fusion_wait = Some((gen, entry));
        let learned = self.learned_now(env);
        let (cfg, cwd, tier, tx) = (env.cfg.clone(), self.cwd(env), self.tier, self.tx.clone());
        std::thread::spawn(move || {
            let r = plan_turn(&cfg, &cwd, tier, &user, &answer, &decision, &start, slot, learned.as_ref());
            let _ = tx.send(Msg::FusionPlanned(gen, entry, Box::new(r)));
        });
    }

    /// The worker's answer: start the reviewed turn, or note why not.
    pub(super) fn fusion_planned(&mut self, entry: usize, r: Result<FusionPlan, String>, env: &Env) {
        let dim_ = dim();
        let plan = match r {
            Ok(p) => p,
            Err(e) => {
                self.info(vec![Line::styled(format!("  ◆ review skipped: {}", adapters::short(&e, 200)), dim_)]);
                return;
            }
        };
        let tier = self.tier;
        let who = |p: &Option<Profile>| p.as_ref().map(|p| p.id.clone()).unwrap_or_else(|| "none".into());
        let roles_text = match plan.pattern {
            Pattern::Cascade => format!("judge {}, escalate {}", who(&plan.roster.judge), who(&plan.roster.escalate)),
            Pattern::Critique => format!("critics {}", plan.roster.critics.iter().map(|p| p.id.clone()).collect::<Vec<_>>().join(", ")),
            Pattern::Single => String::new(),
        };
        let note = format!(
            "fusion·{tier} · {} — {}{}",
            plan.pattern,
            plan.reason,
            if roles_text.is_empty() { String::new() } else { format!(" · {roles_text}") }
        );
        let Some(Entry::Turn { user, reply, .. }) = self.entries.get_mut(entry) else { return };
        reply.fusion_note = Some(note.clone());
        if let Some(tid) = reply.task_id.clone() {
            let (rule, fallback, skipped) = (plan.rule.clone(), plan.fallback.clone(), plan.skipped_reviewers.clone());
            sessions::Store::annotate(&sessions::default_dir(), &tid, |t| {
                t.pattern_rule = rule;
                t.fallback = fallback;
                t.skipped_reviewers = skipped;
            });
        }
        if plan.pattern == Pattern::Single {
            if plan.fallback.is_some() {
                let main = reply.decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default();
                let text = format!("◆ fusion·{tier} · single · {main} → {}", plan.reason);
                reply.fusion_summary = Some(text.clone());
                self.info(vec![Line::styled(format!("  {text}"), dim())]);
            } else if plan.skipped {
                let main = reply.decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default();
                let text = format!("◆ fusion·{tier} · single · {main} → review skipped: {}", plan.reason);
                reply.fusion_summary = Some(text.clone());
                self.info(vec![Line::styled(format!("  {text}"), dim())]);
            }
            return;
        }
        let (task, Some(main), Some(start)) = (user.clone(), reply.decision.clone(), reply.snap.clone()) else { return };
        let id = store::new_id();
        reply.chain_id = Some(id.clone());
        if let Some(tid) = reply.task_id.clone() {
            let (pattern, cid) = (plan.pattern.to_string(), id.clone());
            sessions::Store::annotate(&sessions::default_dir(), &tid, |t| {
                t.pattern = Some(pattern);
                t.chain_id = Some(cid);
            });
        }
        let (shown, truncated) = prompts::cap_diff(&plan.diff, env.cfg.routing.review_diff_chars);
        let roster =
            Roster { judge: plan.roster.judge.is_some(), escalate: plan.roster.escalate.is_some(), critics: plan.roster.critics.len() };
        let limits = Limits { max_passes: env.cfg.routing.max_passes_for(tier), review_rounds: env.cfg.routing.review_rounds };
        let run = FusionRun {
            orch: Orchestrator::new(plan.pattern, limits, roster),
            roster: plan.roster,
            task,
            main,
            draft_start: start,
            draft_end: plan.end,
            shown,
            truncated,
            stat: plan.stat,
            role: Role::Main,
            pattern: plan.pattern,
            check_failed: false,
            main_entry: entry,
            draft_put_back: false,
            fan_left: 0,
            answer: plan.answer,
        };
        self.info(vec![Line::styled(format!("  ◆ {note}"), dim_)]);
        self.chain = Some(Chain { id: Some(id), pending: VecDeque::new(), follow: Follow::Fusion(Box::new(run)), current: None });
        let step = match self.chain.as_mut() {
            Some(Chain { follow: Follow::Fusion(run), .. }) => run.orch.on_main_done(),
            _ => return,
        };
        if self.fusion_apply(step, env) {
            self.launch_next(env);
        }
    }

    /// Carry out what the orchestrator asked. True: a pass was queued, launch it.
    pub(super) fn fusion_apply(&mut self, step: Step, env: &Env) -> bool {
        match step {
            // several critics read at once (routing.parallel_critics): all are queued as one group
            Step::Launch(Launch::Critic(0)) if env.cfg.routing.parallel_critics && self.fusion_critics() > 1 => {
                let n = self.fusion_critics();
                let plans: Vec<PassPlan> = (0..n).filter_map(|i| self.fusion_plan_pass(Launch::Critic(i), env)).collect();
                if plans.len() != n {
                    self.chain = None;
                    self.info(vec![Line::styled("  ◆ review stopped: no profile for a critic", dim())]);
                    return false;
                }
                if let Some(Chain { follow: Follow::Fusion(run), pending, .. }) = self.chain.as_mut() {
                    run.fan_left = n;
                    pending.extend(plans.into_iter().map(|p| PassPlan { parallel: true, ..p }));
                }
                true
            }
            Step::Launch(l) => match self.fusion_plan_pass(l, env) {
                Some(plan) => {
                    if let Some(c) = self.chain.as_mut() {
                        c.pending.push_back(plan);
                    }
                    true
                }
                None => {
                    self.chain = None;
                    self.info(vec![Line::styled("  ◆ review stopped: no profile for the next pass", dim())]);
                    false
                }
            },
            Step::Restore => {
                let Some(Chain { follow: Follow::Fusion(run), .. }) = self.chain.as_ref() else { return false };
                let (start, end, main_entry) = (run.draft_start.clone(), run.draft_end.clone(), run.main_entry);
                self.gen += 1;
                let gen = self.gen;
                self.phase = Phase::Guard { gen };
                let (cwd, tx) = (self.cwd(env), self.tx.clone());
                std::thread::spawn(move || {
                    // the tree before and after, so that /redo can bring the draft back
                    let before = snapshot::take(&cwd).ok();
                    snapshot::keep_draft(&cwd, &start, &end);
                    let r = snapshot::restore_turn(&cwd, &start, &end, false).map(|undone| {
                        let after = snapshot::take(&cwd).ok();
                        RestoreDone { undone, redo: before.zip(after) }
                    });
                    let _ = tx.send(Msg::Restored(gen, main_entry, r));
                });
                false
            }
            Step::Done(out) => {
                let ended = match self.chain.as_ref() {
                    Some(Chain { id, follow: Follow::Fusion(run), .. }) => {
                        Some((id.clone(), run.main_entry, run.pattern, run.draft_put_back))
                    }
                    _ => None,
                };
                self.chain = None;
                self.fusion_done(out, ended);
                if env.cfg.chat.notify {
                    let text = self.fusion_notice();
                    notify::send(&text);
                }
                false
            }
        }
    }

    fn fusion_critics(&self) -> usize {
        match self.chain.as_ref() {
            Some(Chain { follow: Follow::Fusion(run), .. }) => run.roster.critics.len(),
            _ => 0,
        }
    }

    fn fusion_done(&mut self, out: Outcome, ended: Option<(Option<String>, usize, Pattern, bool)>) {
        let mut lines: Vec<Line<'static>> = out.notes.iter().map(|n| Line::styled(format!("  ◆ {n}"), dim())).collect();
        if !out.remarks.is_empty() {
            for (i, l) in remarks_text(&out.remarks).into_iter().enumerate() {
                lines.push(Line::styled(if i == 0 { format!("  {l}") } else { l }, dim()));
            }
        }
        if let Some((Some(id), main_entry, pattern, put_back)) = ended {
            let passes = self.chain_briefs(&id);
            let main = match self.entries.get(main_entry) {
                Some(Entry::Turn { reply, .. }) => reply.decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default(),
                _ => String::new(),
            };
            let text = chain_summary(self.tier, pattern, &main, &passes, put_back);
            let color = match summary_tone(&passes) {
                Tone::Good => th::ok(),
                Tone::Warn => th::warn(),
            };
            lines.push(Line::styled(format!("  {text}"), Style::default().fg(color).add_modifier(Modifier::BOLD)));
            if let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(main_entry) {
                reply.fusion_summary = Some(text);
            }
        }
        if !lines.is_empty() {
            self.info(lines);
        }
    }

    /// What to tell the user when a review ends: its one-line outcome, without the mark.
    fn fusion_notice(&self) -> String {
        self.entries
            .iter()
            .rev()
            .find_map(|e| match e {
                Entry::Turn { reply, .. } => reply.fusion_summary.clone(),
                _ => None,
            })
            .map(|s| s.trim_start_matches("◆ ").to_string())
            .unwrap_or_else(|| "review finished".to_string())
    }

    /// The passes of the reviewed turn `id` (all but the main one), in the order they ran.
    fn chain_briefs(&self, id: &str) -> Vec<PassBrief> {
        self.entries
            .iter()
            .filter_map(|e| match e {
                Entry::Turn { reply, .. } if reply.chain_id.as_deref() == Some(id) => {
                    let role = reply.role.filter(|r| *r != Role::Main)?;
                    Some(PassBrief {
                        role,
                        who: reply.decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default(),
                        verdict: reply.verdict.as_ref().map(|v| v.0.clone()),
                        issues: reply.verdict.as_ref().map_or(0, |v| v.1),
                        ok: reply.state == State::Done,
                    })
                }
                _ => None,
            })
            .collect()
    }

    /// The draft was put back (or could not be). Always reported, even when the chain was
    /// stopped meanwhile: the files changed, and `/redo` must be able to bring the draft back.
    pub(super) fn fusion_restored(&mut self, main_entry: usize, r: Result<RestoreDone, String>, env: &Env) {
        let warn = Style::default().fg(th::due());
        let live = self.chain.is_some();
        match r {
            Ok(RestoreDone { undone: snapshot::Undone { files, kept }, redo }) => {
                // the draft is no longer in the tree: its turn is undone, and /redo restores it
                if let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(main_entry) {
                    reply.undone = true;
                }
                let redo_ok = redo.is_some();
                if let Some((before, after)) = redo {
                    self.redo.push((before, after, main_entry));
                }
                let how = if redo_ok { "/redo restores it" } else { "/redo is not available (snapshot failed)" };
                let mut l = vec![Line::styled(
                    format!(
                        "  ↶ rejected draft put back ({} file(s)); {}",
                        files.len(),
                        if live {
                            format!("the stronger agent starts over · {how}")
                        } else {
                            format!("the review was stopped, nothing more runs · {how}")
                        }
                    ),
                    Style::default().fg(th::ok()),
                )];
                l.extend(files_lines(&files));
                if !kept.is_empty() {
                    l.push(Line::styled(
                        format!("    kept (edited since the draft ended): {}", adapters::short(&kept.join(", "), 200)),
                        warn,
                    ));
                }
                self.info(l);
                self.persist(env);
                let step = match self.chain.as_mut() {
                    Some(Chain { follow: Follow::Fusion(run), .. }) => {
                        run.draft_put_back = true;
                        run.orch.restored()
                    }
                    _ => return,
                };
                if self.fusion_apply(step, env) {
                    self.launch_next(env);
                }
            }
            Err(e) => {
                self.chain = None;
                self.info(vec![Line::styled(
                    format!("  ◆ the draft could not be put back ({}): review stopped, files left as they are", adapters::short(&e, 200)),
                    warn,
                )]);
            }
        }
    }

    /// The plan of the pass an orchestrator step asks for.
    fn fusion_plan_pass(&mut self, l: Launch, env: &Env) -> Option<PassPlan> {
        let Some(Chain { follow: Follow::Fusion(run), .. }) = self.chain.as_mut() else { return None };
        let reviewer = |p: &Profile, role: Role, word: &str, prompt: String| PassPlan {
            label: format!("◇ {word} {}", p.id),
            role,
            decision: super::review::review_decision(p.clone(), "fusion review"),
            prompt,
            read_only: true,
            permissions: adapters::REVIEW.to_string(),
            aside: true,
            guard: true,
            resume_session: false,
            snap: false,
            handed: 0,
            parallel: false,
        };
        match l {
            Launch::Judge => {
                run.role = Role::Judge;
                let p = run.roster.judge.clone()?;
                Some(reviewer(&p, Role::Judge, "judge", prompts::judge(&run.task, &run.shown, run.truncated, &run.stat)))
            }
            Launch::Critic(i) => {
                run.role = Role::Critic;
                let p = run.roster.critics.get(i)?.clone();
                let prompt = match &run.answer {
                    Some(a) => prompts::answer_critic(&run.task, a),
                    None => prompts::critic(&run.task, &run.shown, run.truncated, &run.stat),
                };
                Some(reviewer(&p, Role::Critic, "critic", prompt))
            }
            Launch::Revise { issues } => {
                run.role = Role::Revise;
                let decision = run.main.clone();
                // an answer is corrected in text: read-only, resumed, nothing to undo
                let text = run.answer.is_some();
                let main_profile = decision.profile.clone();
                Some(PassPlan {
                    label: format!("◆ revise {}", decision.profile.id),
                    role: Role::Revise,
                    prompt: if text { prompts::revise_answer(&run.task, &issues) } else { prompts::revise(&run.task, &issues) },
                    decision,
                    read_only: text,
                    permissions: if !text {
                        self.permissions.clone()
                    } else if adapters::review_capable(&env.cfg, &main_profile) {
                        // the strictest read-only mode of the agent ("read" only means its own settings)
                        adapters::REVIEW.to_string()
                    } else {
                        "read".to_string()
                    },
                    aside: false,
                    // an answer is corrected read-only: verified, and what it wrote is put back
                    guard: text,
                    resume_session: true,
                    snap: !text,
                    handed: 0,
                    parallel: false,
                })
            }
            Launch::Escalate { issues, rejected } => {
                run.role = Role::Escalate;
                let p = run.roster.escalate.clone()?;
                let same = super::super::fusion::roles::family(&p) == super::super::fusion::roles::family(&run.main.profile);
                let prompt = prompts::escalate(&run.task, &run.shown, &issues, rejected);
                let kind = p.agent;
                // the same agent resumes its own session; another one is handed the conversation
                let (prompt, handed) = if same {
                    (prompt, 0)
                } else {
                    let (excerpt, handed) = handoff(&self.entries, context_budget(env.cfg.chat.context_chars, None));
                    (build_prompt(&prompt, None, kind, &excerpt, handed, false), handed)
                };
                Some(PassPlan {
                    label: format!("◆ escalate {}", p.id),
                    role: Role::Escalate,
                    decision: super::review::review_decision(
                        p,
                        if rejected { "fusion: the draft was rejected, start over" } else { "fusion: takes the draft over" },
                    ),
                    prompt,
                    read_only: false,
                    permissions: self.permissions.clone(),
                    aside: false,
                    guard: false,
                    resume_session: same,
                    snap: true,
                    handed,
                    parallel: false,
                })
            }
        }
    }

    /// A pass of a reviewed turn ended: tell the orchestrator and carry out its answer.
    pub(super) fn fusion_record(&mut self, entry: usize, state: State, text: String, who: String, env: &Env) -> bool {
        let (role, context, check_failed) = match self.chain.as_ref() {
            Some(Chain { follow: Follow::Fusion(run), .. }) => (run.role, run.shown.clone(), run.check_failed),
            _ => return false,
        };
        // per pass: one unchecked reviewer discards its own verdict, not the later ones
        if let Some(Chain { follow: Follow::Fusion(run), .. }) = self.chain.as_mut() {
            run.check_failed = false;
        }
        let failed = state != State::Done || check_failed;
        let reviewer = matches!(role, Role::Judge | Role::Critic);
        let (verdict, wrote) = match (failed, reviewer) {
            (false, true) => {
                let parsed = verdict::parse_verdict_in(&text, &context);
                let word = if role == Role::Judge { "judge" } else { "critic" };
                let lines = verdict_text_as(&format!("◆ {word} "), &who, &parsed);
                let lines_text = lines.clone();
                let color = match &parsed {
                    Parsed::Ok(v) => match v.verdict {
                        verdict::Decision::Accept => th::ok(),
                        verdict::Decision::Revise => th::warn(),
                        verdict::Decision::Reject => th::due(),
                    },
                    Parsed::Unknown(_) => th::warn(),
                };
                let mut lines: Vec<Line<'static>> = lines
                    .into_iter()
                    .enumerate()
                    .map(|(i, l)| Line::styled(l, if i == 0 { Style::default().fg(color).add_modifier(Modifier::BOLD) } else { dim() }))
                    .collect();
                if let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(entry) {
                    reply.review_note = Some(super::review::note_text(&who, &parsed));
                    reply.verdict = Some(verdict_brief(&parsed));
                    reply.verdict_lines = lines_text.clone();
                    mark_verdict(reply.task_id.as_deref(), &parsed);
                    if reply.collapsed {
                        lines = vec![Line::styled(format!("  {}", pass_line(reply)), Style::default().fg(color))];
                    }
                }
                self.info(lines);
                (parsed, false)
            }
            _ => {
                // a folded reviewer that failed has no foot to say so: its line does
                if let (true, Some(Entry::Turn { reply, .. })) = (reviewer && self.reply_collapsed(entry), self.entries.get(entry)) {
                    let line = Line::styled(format!("  {}", pass_line(reply)), Style::default().fg(pass_color(reply)));
                    self.info(vec![line]);
                }
                (Parsed::Unknown(String::new()), !reviewer && !failed)
            }
        };
        let out = PassOutcome { who, verdict, wrote, failed };
        let step = match self.chain.as_mut() {
            Some(Chain { follow: Follow::Fusion(run), .. }) => {
                let step = run.orch.on_pass_end(role, out);
                if swallow_fan_step(&mut run.fan_left, &step) {
                    // the critics all ran together: the next one is already done
                    self.persist(env);
                    return false;
                }
                step
            }
            _ => return false,
        };
        self.persist(env);
        self.fusion_apply(step, env)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_an_end_snapshot_the_turn_is_not_reviewed_and_no_fresh_snapshot_is_taken() {
        let cfg = Config::parse(crate::registry::tests::SAMPLE).unwrap();
        let decision = super::super::review::review_decision(cfg.profiles[0].clone(), "t");
        // a directory that is not a repository: a fresh snapshot could not be taken anyway, and
        // the error must be the missing end snapshot, not a git one
        let dir = std::env::temp_dir().join(format!("miso-fusion-noend-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let r = plan_turn(&cfg, &dir, Tier::High, "fix it", "", &decision, "abc", None, None);
        assert_eq!(r.err().as_deref(), Some("no end-of-turn snapshot"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fan_out_swallows_the_launches_it_already_did_and_keeps_the_last_answer() {
        let next = Step::Launch(Launch::Critic(1));
        let done = Step::Done(Outcome::default());
        let mut left = 3;
        assert!(swallow_fan_step(&mut left, &next));
        assert!(swallow_fan_step(&mut left, &Step::Launch(Launch::Critic(2))));
        // the third and last outcome: whatever the orchestrator answers stands
        assert!(!swallow_fan_step(&mut left, &done));
        assert_eq!(left, 0);
        // no fan-out running: nothing is swallowed
        assert!(!swallow_fan_step(&mut left, &next));
        // an early end in the middle of a fan-out is not swallowed either, and ends the fan-out
        let mut left = 3;
        assert!(!swallow_fan_step(&mut left, &done));
        assert_eq!(left, 0);
    }

    fn brief(role: Role, who: &str, verdict: Option<&str>, issues: usize) -> PassBrief {
        PassBrief { role, who: who.into(), verdict: verdict.map(String::from), issues, ok: true }
    }

    #[test]
    fn the_summary_names_the_pattern_the_main_and_how_the_review_ended() {
        let accept = [brief(Role::Judge, "claude-sonnet", Some("accept"), 0)];
        assert_eq!(
            chain_summary(Tier::High, Pattern::Cascade, "codex-mini", &accept, false),
            "◆ fusion·high · cascade · codex-mini → judge claude-sonnet ✓ accept"
        );
        let escalated = [brief(Role::Judge, "claude-sonnet", Some("reject"), 2), brief(Role::Escalate, "claude-opus", None, 0)];
        assert_eq!(
            chain_summary(Tier::High, Pattern::Cascade, "codex-mini", &escalated, true),
            "◆ fusion·high · cascade · codex-mini → judge claude-sonnet reject (2 issues) → draft put back → escalated to claude-opus"
        );
        let revised = [brief(Role::Judge, "j", Some("revise"), 1), brief(Role::Revise, "m", None, 0)];
        assert!(chain_summary(Tier::High, Pattern::Cascade, "m", &revised, false).ends_with("judge j revise (1 issue) → revised by m"));
    }

    #[test]
    fn critics_are_listed_together_and_a_missing_review_is_said() {
        let critics =
            [brief(Role::Critic, "a", Some("accept"), 0), brief(Role::Critic, "b", Some("revise"), 2), brief(Role::Revise, "m", None, 0)];
        assert_eq!(
            chain_summary(Tier::Max, Pattern::Critique, "m", &critics, false),
            "◆ fusion·max · critique · m → critics a ✓ accept, b revise (2 issues) → revised by m"
        );
        assert_eq!(chain_summary(Tier::High, Pattern::Cascade, "m", &[], false), "◆ fusion·high · cascade · m → review skipped");
        let failed = [PassBrief { ok: false, ..brief(Role::Judge, "j", None, 0) }];
        assert!(chain_summary(Tier::High, Pattern::Cascade, "m", &failed, false).ends_with("judge j failed"));
        assert!(matches!(summary_tone(&[brief(Role::Judge, "j", Some("accept"), 0)]), Tone::Good));
        assert!(matches!(summary_tone(&critics), Tone::Warn));
    }

    fn judged(verdict: &str, n: usize) -> Reply {
        let cfg = Config::parse(crate::registry::tests::SAMPLE).unwrap();
        let mut r = Reply::new();
        r.decision = Some(super::super::review::review_decision(cfg.profiles[0].clone(), "t"));
        r.role = Some(Role::Judge);
        r.state = State::Done;
        r.elapsed = Some(Duration::from_secs(4));
        r.usage.cost_usd = Some(0.0123);
        r.verdict = Some((verdict.into(), n));
        r.verdict_lines = vec![format!("◆ judge x: {verdict}"), "  high     a.rs:3 — bug".into()];
        r
    }

    #[test]
    fn why_lists_the_notes_by_kind_the_plan_and_each_pass() {
        let text = |ls: Vec<Line>| {
            ls.iter().map(|l| l.spans.iter().map(|s| s.content.to_string()).collect::<String>()).collect::<Vec<_>>().join("\n")
        };
        let mut main = judged("accept", 0);
        main.role = None;
        main.notes = vec![
            "signals: kind bugfix, scope multi".into(),
            "required class: balanced".into(),
            "agy cooling down for 4 min (crash)".into(),
            "learned: codex-mini failed in 40% of its last 10 runs; codex of the same class takes its place".into(),
            "switch cost: ~4200 characters handed over".into(),
            "excluded: x — not installed".into(),
        ];
        main.fusion_note = Some("fusion·high · cascade — 25 lines written · judge a, escalate b".into());
        main.fusion_summary = Some("◆ fusion·high · cascade · m → judge a ✓ accept".into());
        let pass = judged("revise", 1);
        let t = text(why_lines(&main, Tier::Standard, &[&pass], 100));
        for want in [
            "tier         high",
            "signals      kind bugfix",
            "needs class  balanced",
            "cooldown     agy cooling down",
            "learned      codex-mini failed",
            "switch cost  ~4200",
            "routing      excluded: x",
            "plan         fusion·high · cascade",
            "pass         ◇ judge",
            "revise · 1 issue · 4 s · $0.012",
            "high     a.rs:3 — bug",
            "outcome      fusion·high · cascade · m → judge a ✓ accept",
            "extra        1 pass · 4 s · $0.012",
        ] {
            assert!(t.contains(want), "missing {want:?} in:\n{t}");
        }
        // a turn nobody reviewed: today's tier, no pass
        let plain = judged("accept", 0);
        let t = text(why_lines(&Reply { role: None, ..plain }, Tier::Eco, &[], 100));
        assert!(t.contains("tier         eco (now)") && !t.contains("pass "), "{t}");
    }

    #[test]
    fn a_folded_pass_is_one_line_with_verdict_issues_time_and_cost() {
        let id = judged("revise", 2).decision.unwrap().profile.id;
        assert_eq!(pass_line(&judged("revise", 2)), format!("◇ judge {id} · revise · 2 issues · 4 s · $0.012"));
        assert!(pass_line(&judged("accept", 0)).contains("accept · no issues"));
        assert!(pass_line(&judged("unknown", 0)).contains("no structured verdict"));
        let mut failed = judged("accept", 0);
        (failed.state, failed.error, failed.verdict) = (State::Failed, Some("boom".into()), None);
        assert!(pass_line(&failed).contains("failed — boom"));
    }

    #[test]
    fn a_reviewer_in_the_transcript_is_folded_or_unfolded_by_the_toggle() {
        let text = |ls: Vec<Line>| ls.iter().map(|l| l.spans.iter().map(|s| s.content.to_string()).collect::<String>()).collect::<Vec<_>>();
        let r = judged("revise", 1);
        let folded = text(render_reviewer(&r, false));
        assert_eq!(folded.len(), 2, "a blank line and one line: {folded:?}");
        let open = text(render_reviewer(&r, true));
        assert_eq!(open.len(), 3);
        assert!(open[2].contains("a.rs:3"));
        // nothing recorded (an old conversation): one line even when unfolded
        let mut old = judged("revise", 1);
        old.verdict_lines.clear();
        assert_eq!(text(render_reviewer(&old, true)).len(), 2);
    }

    #[test]
    fn counts_added_and_removed_lines_not_headers() {
        let d = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n-old\n+new\n same\n";
        assert_eq!(count_lines(d), 2);
    }
}
