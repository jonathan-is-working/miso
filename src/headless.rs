//! `miso run` at the fusion tiers (high, max), without a terminal: the same passes as the chat
//! (judge or critics, then escalation or revision), driven one after the other, the critics at
//! once when `routing.parallel_critics` is on.
//!
//! `drive` is the whole orchestration and holds no I/O: what runs a pass, puts a draft back or
//! records a task is a `Runner`, so the accept, escalate, reject and critique paths are tested
//! with a fake one. `CliRunner` is the real one (the supervisor, the read-only guard, `tasks.json`).
//!
//! The read-only guard (`guard`, `written_paths`, `tool_paths`) is a small copy of the chat's
//! (`chat::review`), which is not reachable from here: a reviewer's write tool calls name the
//! files to put back, anything else that changed meanwhile is left as it is and reported.

use crate::adapters;
use crate::chat::snapshot;
use crate::fusion::orchestrator::{Launch, Limits, Orchestrator, PassOutcome, Roster, Step};
use crate::fusion::policy::{self, ChangeStats};
use crate::fusion::verdict::{self, Issue, Parsed};
use crate::fusion::{prompts, roles, signals, Pattern, Role, Tier};
use crate::registry::{AgentKind, Config, Profile};
use crate::selector::{Decision, Source};
use crate::sessions::{self, DecisionRecord, RunRecord, Status, Store, Usage};
use crate::supervisor::{self, Show};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

// ───── what a run reports

/// One pass of the run, as `--output-format json` shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PassJson {
    pub role: String,
    pub profile: String,
    pub status: String,
    /// accept, revise, reject or unknown: reviewers that ended only.
    pub verdict: Option<String>,
    pub issues: Vec<Issue>,
    pub usage: Usage,
    pub duration_ms: u64,
}

/// Who took which role.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PlanJson {
    pub main: String,
    pub judge: Option<String>,
    pub escalate: Option<String>,
    pub critics: Vec<String>,
}

/// A rejected draft that was put back: the snapshots around it, so it can be recovered.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DraftSnapshot {
    pub start: String,
    pub end: String,
    /// The files the draft wrote that still exist in `end`.
    pub files: Vec<String>,
}

impl DraftSnapshot {
    /// The command that brings the draft back.
    pub fn recovery_command(&self) -> String {
        let quote = |f: &String| {
            if f.chars().all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c)) {
                f.clone()
            } else {
                format!("'{}'", f.replace('\'', "'\\''"))
            }
        };
        format!("git restore --source {} -- {}", self.end, self.files.iter().map(quote).collect::<Vec<_>>().join(" "))
    }

    pub fn recovery_text(&self) -> String {
        format!("draft snapshot {} (tree before it: {}); to get it back: {}", self.end, self.start, self.recovery_command())
    }
}

/// The object `--output-format json` prints on stdout once the run is over.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunReport {
    pub tier: String,
    pub pattern: String,
    pub plan: PlanJson,
    pub passes: Vec<PassJson>,
    pub final_text: String,
    pub changed_files: Vec<String>,
    pub notes: Vec<String>,
    /// Set when a rejected draft was put back.
    pub draft_snapshot: Option<DraftSnapshot>,
}

/// What `--usage-output-file` receives: the totals, then each pass.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageReport {
    pub total: Usage,
    pub passes: Vec<PassUsage>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PassUsage {
    pub role: String,
    pub profile: String,
    pub usage: Usage,
    pub duration_ms: u64,
}

impl RunReport {
    pub fn usage_report(&self) -> UsageReport {
        let sum = |f: &dyn Fn(&Usage) -> Option<u64>| {
            self.passes.iter().fold(None, |acc: Option<u64>, p| match (acc, f(&p.usage)) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
            })
        };
        let cost = self.passes.iter().fold(None, |acc: Option<f64>, p| match (acc, p.usage.cost_usd) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
        });
        UsageReport {
            total: Usage { input_tokens: sum(&|u| u.input_tokens), output_tokens: sum(&|u| u.output_tokens), cost_usd: cost },
            passes: self
                .passes
                .iter()
                .map(|p| PassUsage { role: p.role.clone(), profile: p.profile.clone(), usage: p.usage.clone(), duration_ms: p.duration_ms })
                .collect(),
        }
    }
}

/// The exit code of `miso run`: 130 interrupted, 1 the main run failed, 3 actionable issues are
/// still there after the review, 0 otherwise (accepted, or nothing to review).
pub fn exit_code(main: Status, interrupted: bool, unresolved: bool) -> u8 {
    if interrupted || main == Status::Interrupted {
        130
    } else if main == Status::Failed || main == Status::Starting || main == Status::Running {
        1
    } else if unresolved {
        3
    } else {
        0
    }
}

// ───── the driver

/// The profiles that take the roles of the run.
#[derive(Debug, Clone, Default)]
pub struct Team {
    pub judge: Option<Profile>,
    pub escalate: Option<Profile>,
    pub critics: Vec<Profile>,
}

/// A pass to run.
#[derive(Debug, Clone)]
pub struct PassSpec {
    pub role: Role,
    pub profile: Profile,
    pub prompt: String,
    /// The native session to resume (an agent that continues its own work).
    pub resume: Option<String>,
    /// A reviewer: verified read-only, its text is a verdict, it is never shown.
    pub read_only: bool,
}

/// How a pass ended, as the runner saw it.
#[derive(Debug, Clone)]
pub struct PassResult {
    pub status: Status,
    /// The agent's last message, whole.
    pub text: String,
    pub usage: Usage,
    pub duration_ms: u64,
    pub session: Option<String>,
    pub error: Option<String>,
    pub exit_code: Option<i32>,
    pub model: Option<String>,
    pub blockers: Vec<String>,
    /// Warnings of the read-only guard.
    pub notes: Vec<String>,
    /// The guard could not check the tree: a reviewer's verdict cannot be trusted.
    pub unchecked: bool,
    /// A reviewer wrote files anyway (they were put back).
    pub wrote_in_review: bool,
}

impl PassResult {
    pub fn new(status: Status, text: &str) -> PassResult {
        PassResult {
            status,
            text: text.to_string(),
            usage: Usage::default(),
            duration_ms: 0,
            session: None,
            error: None,
            exit_code: None,
            model: None,
            blockers: vec![],
            notes: vec![],
            unchecked: false,
            wrote_in_review: false,
        }
    }
}

/// What the driver asks of the world.
pub trait Runner: Sync {
    /// Run a pass to its end (never panics: a failure is a `Failed` status).
    fn run(&self, spec: &PassSpec) -> PassResult;
    /// Put the draft back (`restore_turn(draft_start, draft_end, all=false)`): files restored.
    fn restore(&self) -> Result<usize, String>;
    /// Ctrl-C was pressed: no new pass starts.
    fn interrupted(&self) -> bool {
        false
    }
    /// A pass ended (called in order, never concurrently): record it.
    fn recorded(&self, _spec: &PassSpec, _res: &PassResult, _pass: &PassJson) {}
    /// A progress line.
    fn progress(&self, _line: &str) {}
}

/// What the driver needs to know about the change.
pub struct Ctx<'a> {
    pub task: &'a str,
    pub diff: &'a str,
    pub stat: &'a str,
    /// The diff the reviewers read is cut to this many characters.
    pub diff_chars: usize,
    pub limits: Limits,
    pub parallel_critics: bool,
    /// The main run's native session (a revision, or an escalation on the same agent, resumes it).
    pub main_session: Option<String>,
}

#[derive(Debug, Default)]
pub struct Driven {
    /// The passes after the main one.
    pub passes: Vec<PassJson>,
    pub notes: Vec<String>,
    /// The text of the last writing pass that finished (escalation or revision).
    pub final_text: Option<String>,
    /// Actionable issues were found and no fixing pass finished.
    pub unresolved: bool,
    pub interrupted: bool,
    /// The rejected draft was put back.
    pub restored: bool,
}

fn word(role: Role) -> &'static str {
    match role {
        Role::Main => "main",
        Role::Judge => "judge",
        Role::Escalate => "escalate",
        Role::Critic => "critic",
        Role::Revise => "revise",
    }
}

fn remark_note(m: &verdict::MergedIssue) -> String {
    let at = match (&m.issue.file, m.issue.line) {
        (Some(f), Some(l)) => format!(" {f}:{l}"),
        (Some(f), None) => format!(" {f}"),
        _ => String::new(),
    };
    format!("remark, not acted upon: [{}]{at} {} (reported by {})", m.issue.severity, m.issue.message, m.reported_by.join(", "))
}

/// Run the passes that follow a main run that wrote, as far as the orchestrator goes.
pub fn drive(pattern: Pattern, team: &Team, main: &Profile, ctx: &Ctx, rn: &dyn Runner) -> Driven {
    let (shown, truncated) = prompts::cap_diff(ctx.diff, ctx.diff_chars);
    let roster = Roster { judge: team.judge.is_some(), escalate: team.escalate.is_some(), critics: team.critics.len() };
    let mut orch = Orchestrator::new(pattern, ctx.limits, roster);
    let mut d = Driven::default();
    let (mut actionable, mut fix_launched, mut fixed) = (false, false, false);
    // critics that ran together, waiting for the orchestrator to ask for them in turn
    let mut batch: Vec<Option<PassResult>> = vec![];
    let mut step = orch.on_main_done();
    let critic_spec = |i: usize| PassSpec {
        role: Role::Critic,
        profile: team.critics[i].clone(),
        prompt: prompts::critic(ctx.task, &shown, truncated, ctx.stat),
        resume: None,
        read_only: true,
    };
    loop {
        match step {
            Step::Done(o) => {
                // the orchestrator speaks of the chat's /redo; there is none here
                d.notes.extend(
                    o.notes.into_iter().map(|n| n.replace(", /redo restores it", ", the snapshot of the draft is printed to recover it")),
                );
                d.notes.extend(o.remarks.iter().map(remark_note));
                break;
            }
            Step::Restore => match rn.restore() {
                Ok(n) => {
                    d.restored = true;
                    d.notes.push(format!("rejected draft put back ({n} file(s))"));
                    step = orch.restored();
                }
                Err(e) => {
                    d.notes.push(format!("the rejected draft could not be put back ({e}): review stopped, files left as they are"));
                    actionable = true;
                    break;
                }
            },
            Step::Launch(l) => {
                if rn.interrupted() {
                    d.interrupted = true;
                    break;
                }
                let (spec, ready) = match l {
                    Launch::Judge => {
                        let Some(p) = team.judge.clone() else { break };
                        (
                            PassSpec {
                                role: Role::Judge,
                                profile: p,
                                prompt: prompts::judge(ctx.task, &shown, truncated, ctx.stat),
                                resume: None,
                                read_only: true,
                            },
                            None,
                        )
                    }
                    Launch::Critic(i) => {
                        if i >= team.critics.len() {
                            break;
                        }
                        if i == 0 && ctx.parallel_critics && team.critics.len() > 1 {
                            // the orchestrator asks for them one by one; they all run now, within the pass limit
                            let n = team.critics.len().min(ctx.limits.max_passes.saturating_sub(1)).max(1);
                            let specs: Vec<PassSpec> = (0..n).map(critic_spec).collect();
                            batch = std::thread::scope(|s| {
                                let hs: Vec<_> = specs.iter().map(|sp| s.spawn(move || rn.run(sp))).collect();
                                hs.into_iter().map(|h| h.join().ok()).collect()
                            });
                        }
                        (critic_spec(i), batch.get_mut(i).and_then(|r| r.take()))
                    }
                    Launch::Revise { issues } => {
                        fix_launched = true;
                        // the main's own session continues; without one, the draft is handed over
                        let (prompt, resume) = match &ctx.main_session {
                            Some(s) => (prompts::revise(ctx.task, &issues), Some(s.clone())),
                            None => (prompts::escalate(ctx.task, &shown, &issues, false), None),
                        };
                        (PassSpec { role: Role::Revise, profile: main.clone(), prompt, resume, read_only: false }, None)
                    }
                    Launch::Escalate { issues, rejected } => {
                        fix_launched = true;
                        let Some(p) = team.escalate.clone() else { break };
                        let same = roles::family(&p) == roles::family(main);
                        (
                            PassSpec {
                                role: Role::Escalate,
                                resume: if same { ctx.main_session.clone() } else { None },
                                prompt: prompts::escalate(ctx.task, &shown, &issues, rejected),
                                profile: p,
                                read_only: false,
                            },
                            None,
                        )
                    }
                };
                let res = ready.unwrap_or_else(|| rn.run(&spec));
                let role = spec.role;
                let id = spec.profile.id.clone();
                let failed = matches!(res.status, Status::Failed | Status::Interrupted) || res.unchecked;
                let reviewer = spec.read_only;
                let parsed =
                    if reviewer && !failed { verdict::parse_verdict_in(&res.text, &shown) } else { Parsed::Unknown(String::new()) };
                let (verdict_word, issues) = match (&parsed, reviewer && !failed) {
                    (Parsed::Ok(v), true) => (Some(v.verdict.to_string()), v.issues.clone()),
                    (Parsed::Unknown(_), true) => (Some("unknown".to_string()), vec![]),
                    _ => (None, vec![]),
                };
                if let Parsed::Ok(v) = &parsed {
                    actionable |= v.actionable();
                }
                let line = match (&verdict_word, failed) {
                    (_, true) => format!("◆ {} {id}: failed", word(role)),
                    (Some(v), _) if v == "unknown" => format!("◆ {} {id}: no structured verdict", word(role)),
                    (Some(v), _) => {
                        format!("◆ {} {id}: {v} · {} issue{}", word(role), issues.len(), if issues.len() == 1 { "" } else { "s" })
                    }
                    (None, _) => format!("◆ {} {id}: {}", word(role), res.status),
                };
                rn.progress(&line);
                d.notes.extend(res.notes.iter().cloned());
                if res.unchecked {
                    d.notes
                        .push(format!("{} {id}: the working tree could not be checked after the pass, its verdict is ignored", word(role)));
                }
                let pj = PassJson {
                    role: word(role).into(),
                    profile: id.clone(),
                    status: res.status.to_string(),
                    verdict: verdict_word,
                    issues,
                    usage: res.usage.clone(),
                    duration_ms: res.duration_ms,
                };
                rn.recorded(&spec, &res, &pj);
                d.passes.push(pj);
                if !reviewer && !failed {
                    fixed = true;
                    d.final_text = Some(res.text.clone());
                }
                if res.status == Status::Interrupted {
                    d.interrupted = true;
                    break;
                }
                let out = PassOutcome { who: id, verdict: parsed, wrote: !reviewer && !failed, failed };
                step = orch.on_pass_end(role, out);
            }
        }
    }
    d.unresolved = (actionable || fix_launched) && !fixed;
    d
}

// ───── choosing the passes

/// What the main run changed and who reviews it.
pub struct ReviewPlan {
    pub pattern: Pattern,
    pub reason: String,
    pub diff: String,
    pub stat: String,
    pub team: Team,
}

/// Added and removed lines of a unified diff (not the file headers).
fn count_lines(diff: &str) -> usize {
    diff.lines().filter(|l| (l.starts_with('+') && !l.starts_with("+++")) || (l.starts_with('-') && !l.starts_with("---"))).count()
}

/// Count the change between the snapshots, choose the pattern and the reviewers.
#[allow(clippy::too_many_arguments)]
pub fn plan_review(
    cfg: &Config,
    cwd: &Path,
    tier: Tier,
    prompt: &str,
    decision: &Decision,
    start: &str,
    end: &str,
    learned: Option<&crate::fusion::learn::Learned>,
) -> Result<ReviewPlan, String> {
    let (diff, stat) = snapshot::diff(cwd, start, end)?;
    let files = snapshot::files_between(cwd, start, end)?;
    let changed = ChangeStats { files: files.len(), lines: count_lines(&diff) };
    let sig = signals::signals(prompt, 0);
    let main = &decision.profile;
    let (mut pattern, mut reason) =
        policy::choose_pattern(tier, &sig, main.class, changed, decision.review_worth, cfg.routing.review_min_lines);
    // the judge nearly always accepted this kind of turn: no review
    if let (true, Some(why)) = (pattern != Pattern::Single, learned.and_then(|l| l.skip_review(&sig.kind.to_string(), main.class))) {
        (pattern, reason) = (Pattern::Single, why);
    }
    let mut team = Team::default();
    if pattern != Pattern::Single {
        let mut agents: Vec<AgentKind> = cfg.profiles.iter().filter(|p| p.enabled).map(|p| p.agent).collect();
        agents.sort_by_key(|a| *a as u8);
        agents.dedup();
        let quotas = crate::limits::gather_cached(cfg, &agents);
        let left = |p: &Profile| crate::limits::for_profile(p, &quotas).map(|q| q.min_remaining);
        let (health, now, avoid) = (crate::fusion::health::Health::load_default(), sessions::now(), cfg.avoid_below_pct / 100.0);
        let capable = |p: &Profile| adapters::review_capable(cfg, p);
        match pattern {
            Pattern::Cascade => {
                team.judge = roles::pick_judge(main, &cfg.profiles, &health, &left, avoid, now, capable).cloned();
                team.escalate = roles::pick_escalate(main, &cfg.profiles, &health, &left, avoid, now).cloned();
            }
            _ => {
                let n = cfg.routing.critics.max(1);
                team.critics = roles::pick_critics_with_quota(&cfg.profiles, Some(main), &health, now, n, &left, avoid, capable)
                    .into_iter()
                    .cloned()
                    .collect();
            }
        }
    }
    Ok(ReviewPlan { pattern, reason, diff, stat, team })
}

pub fn plan_json(main: &Profile, team: &Team) -> PlanJson {
    PlanJson {
        main: main.id.clone(),
        judge: team.judge.as_ref().map(|p| p.id.clone()),
        escalate: team.escalate.as_ref().map(|p| p.id.clone()),
        critics: team.critics.iter().map(|p| p.id.clone()).collect(),
    }
}

// ───── the read-only guard

/// Repository-relative form of a path a tool call names.
fn repo_relative(root: &Path, cwd: &Path, p: &str) -> Option<String> {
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

/// Raw paths a tool call says it writes (claude and codex: in the input; codex exec: `files:
/// <path> (<kind>), ...`; agy: the first argument of the tool; ACP: `locations`).
fn tool_paths(title: &str, input: &serde_json::Value) -> Vec<String> {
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
    let locations = |input: &serde_json::Value| -> Vec<String> {
        input["locations"].as_array().into_iter().flatten().filter_map(|l| l["path"].as_str().map(String::from)).collect()
    };
    match name {
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let mut v = from_input(&["file_path", "notebook_path", "path", "paths"]);
            if input["kind"].as_str().is_some_and(|k| matches!(k, "edit" | "delete" | "move")) {
                v.extend(locations(input));
            }
            v
        }
        "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "write_file"
        | "edit_file"
        | "create_file"
        | "delete_file" => title.split_once(' ').map(|(_, a)| vec![a.trim().to_string()]).unwrap_or_default(),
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
            let by_kind = input["kind"].as_str().is_some_and(|k| matches!(k, "edit" | "delete" | "move"));
            let low = title.to_ascii_lowercase();
            let by_title = ["write", "edit", "delete", "move", "create", "patch", "rename"].iter().any(|w| low.contains(w));
            if by_kind {
                locations(input)
            } else if by_title && input.is_object() {
                let mut v = from_input(&["file_path", "path"]);
                v.extend(locations(input));
                v
            } else {
                vec![]
            }
        }
    }
}

fn written_paths(tools: &[(String, serde_json::Value)], root: &Path, cwd: &Path) -> Vec<String> {
    let mut out: Vec<String> = tools.iter().flat_map(|(t, i)| tool_paths(t, i)).filter_map(|p| repo_relative(root, cwd, &p)).collect();
    out.sort();
    out.dedup();
    out
}

/// What the guard found after a review pass.
#[derive(Debug, Default, PartialEq)]
pub struct Guarded {
    /// The snapshot taken when the pass ended: the tree as it was.
    pub after: String,
    pub reverted: Vec<String>,
    pub kept: Vec<String>,
    pub left: Vec<String>,
}

/// After a read-only pass: put back, from `before`, the files the pass's own write tools named;
/// whatever else changed meanwhile is left as it is and reported.
pub fn guard(cwd: &Path, before: &str, tools: &[(String, serde_json::Value)]) -> Result<Guarded, String> {
    let root = snapshot::root(cwd).ok_or("not a git repository")?;
    let named: std::collections::HashSet<String> = written_paths(tools, &root, cwd).into_iter().collect();
    let after = snapshot::take(cwd)?;
    let mut left: Vec<String> =
        snapshot::files_between(cwd, before, &after)?.into_iter().map(|(_, p)| p).filter(|p| !named.contains(p)).collect();
    left.sort();
    let u = snapshot::restore_turn_only(cwd, before, &after, false, Some(&named))?;
    Ok(Guarded { after, reverted: u.files.into_iter().map(|(_, p)| p).collect(), kept: u.kept, left })
}

fn guard_notes(who: &str, g: &Guarded) -> Vec<String> {
    let mut out = vec![];
    let id: String = g.after.chars().take(12).collect();
    if !g.reverted.is_empty() || !g.kept.is_empty() {
        let mut s = format!(
            "⚠ {who} modified files during a review; changes reverted: {}",
            if g.reverted.is_empty() { "none".to_string() } else { g.reverted.join(", ") }
        );
        if !g.kept.is_empty() {
            s.push_str(&format!(" (left as they are, edited since: {})", g.kept.join(", ")));
        }
        s.push_str(&format!(" · tree after the review: snapshot {id}"));
        out.push(s);
    }
    if !g.left.is_empty() {
        out.push(format!(
            "⚠ changed during the review, not by {who}'s write tools: left as is: {} · tree after the review: snapshot {id}",
            g.left.join(", ")
        ));
    }
    out
}

// ───── the real runner

/// Runs the passes through the supervisor and records each one in `tasks.json`.
pub struct CliRunner<'a> {
    pub cfg: &'a Config,
    pub cwd: &'a Path,
    pub project: &'a str,
    pub tier: Tier,
    pub pattern: Pattern,
    pub chain_id: String,
    pub kind: String,
    pub draft_start: String,
    pub draft_end: String,
    /// Where a writing pass shows its stream.
    pub show: Show,
    pub verbose: bool,
    pub interrupted: Arc<AtomicBool>,
}

impl CliRunner<'_> {
    fn exec(&self, spec: &PassSpec) -> PassResult {
        let mut profile = spec.profile.clone();
        let kind = profile.agent;
        if spec.read_only {
            profile.extra_args.extend(adapters::headless_permission_args(kind, adapters::REVIEW));
        }
        let adapter = adapters::for_profile(self.cfg, &profile);
        let exe = self.cfg.exe_for(&profile);
        let acp = (kind == AgentKind::Acp).then(|| {
            let level = if spec.read_only { "read".to_string() } else { self.cfg.chat.permissions.clone() };
            crate::acp_client::Params {
                name: profile.acp.clone().unwrap_or_default(),
                cwd: self.cwd.to_path_buf(),
                prompt: spec.prompt.clone(),
                images: vec![],
                model: profile.model.clone(),
                mode: profile.mode.clone(),
                level_mode: adapters::acp_level_mode(self.cfg, &profile, &level),
                resume: spec.resume.clone(),
                permissions: level,
            }
        });
        let before = if spec.read_only { snapshot::take(self.cwd).ok() } else { None };
        if spec.read_only && before.is_none() {
            let mut r = PassResult::new(Status::Failed, "");
            r.error = Some("no snapshot to check the read-only pass against".into());
            r.unchecked = true;
            return r;
        }
        let launch = adapters::Launch { exe: &exe, profile: &profile, prompt: &spec.prompt, resume: spec.resume.as_deref() };
        let show = if spec.read_only { Show::Silent } else { self.show };
        let out =
            supervisor::execute(adapter.as_ref(), &launch, self.cwd, self.verbose, &self.interrupted, &mut |_| {}, &mut || {}, acp, show);
        let mut r = PassResult::new(out.status, out.final_text.as_deref().unwrap_or(""));
        r.usage = out.usage.clone();
        r.duration_ms = out.duration_ms;
        r.session = out.session.clone();
        r.error = out.error.clone();
        r.exit_code = out.exit_code;
        r.model = out.model.clone();
        r.blockers = out.blockers.clone();
        if let Some(b) = before {
            match guard(self.cwd, &b, &out.tools) {
                Ok(g) => {
                    r.wrote_in_review = !g.reverted.is_empty() || !g.kept.is_empty();
                    r.notes = guard_notes(&spec.profile.id, &g);
                }
                Err(e) => {
                    r.unchecked = true;
                    r.notes = vec![format!("⚠ the tree could not be checked after {}'s review: {e}", spec.profile.id)];
                }
            }
        }
        r
    }
}

impl Runner for CliRunner<'_> {
    fn run(&self, spec: &PassSpec) -> PassResult {
        self.exec(spec)
    }

    fn restore(&self) -> Result<usize, String> {
        snapshot::restore_turn(self.cwd, &self.draft_start, &self.draft_end, false).map(|u| u.files.len())
    }

    fn interrupted(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    fn progress(&self, line: &str) {
        eprintln!("{line}");
    }

    fn recorded(&self, spec: &PassSpec, res: &PassResult, pass: &PassJson) {
        let Ok(mut store) = Store::open(&sessions::default_dir()) else { return };
        let rec = DecisionRecord {
            source: Source::Manual,
            reason: format!("fusion {}", word(spec.role)),
            selector_usage: None,
            selector_called: false,
        };
        let id = store.create_task(self.project, spec.profile.clone(), rec);
        if let Some(t) = store.task_mut(&id) {
            t.tier = Some(self.tier.to_string());
            t.pattern = Some(self.pattern.to_string());
            t.kind = Some(self.kind.clone());
            t.chain_id = Some(self.chain_id.clone());
            t.native_session_id = res.session.clone();
            t.status = res.status;
            t.runs.push(RunRecord {
                kind: if spec.resume.is_some() { "continue" } else { "run" }.into(),
                started_at: sessions::now().saturating_sub(res.duration_ms / 1000),
                duration_ms: res.duration_ms,
                status: res.status,
                exit_code: res.exit_code,
                usage: res.usage.clone(),
                summary: Some(adapters::short(res.text.trim(), 300)).filter(|s| !s.is_empty()),
                blockers: res.blockers.clone(),
                error: res.error.clone(),
                model: res.model.clone(),
                role: Some(pass.role.clone()),
                verdict: pass.verdict.clone(),
                issues: pass.verdict.as_ref().map(|_| pass.issues.len() as u32),
                wrote_during_review: res.wrote_in_review,
            });
        }
        let _ = store.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fusion::verdict::Severity;
    use std::collections::VecDeque;
    use std::process::Command;
    use std::sync::Mutex;

    fn profiles() -> Vec<Profile> {
        let c = Config::parse(
            "reference = \"claude-top\"\n\
             [[profile]]\nid = \"claude-top\"\nagent = \"claude\"\nclass = \"frontier\"\n\
             [[profile]]\nid = \"claude-low\"\nagent = \"claude\"\nclass = \"fast\"\n\
             [[profile]]\nid = \"codex-mid\"\nagent = \"codex\"\nclass = \"balanced\"\n\
             [[profile]]\nid = \"agy-mid\"\nagent = \"antigravity\"\nclass = \"balanced\"\n",
        )
        .unwrap();
        c.profiles
    }
    fn prof(id: &str) -> Profile {
        profiles().into_iter().find(|p| p.id == id).unwrap()
    }

    /// Answers by profile id (the critics may run on any thread), records what was asked.
    #[derive(Default)]
    struct Fake {
        answers: Mutex<std::collections::HashMap<String, VecDeque<PassResult>>>,
        asked: Mutex<Vec<(Role, String, Option<String>)>>,
        restores: Mutex<Vec<()>>,
        restore_err: bool,
        recorded: Mutex<Vec<String>>,
    }
    impl Fake {
        fn say(self, id: &str, r: PassResult) -> Fake {
            self.answers.lock().unwrap().entry(id.into()).or_default().push_back(r);
            self
        }
        fn asked(&self) -> Vec<(Role, String)> {
            self.asked.lock().unwrap().iter().map(|(r, p, _)| (*r, p.clone())).collect()
        }
    }
    impl Runner for Fake {
        fn run(&self, spec: &PassSpec) -> PassResult {
            self.asked.lock().unwrap().push((spec.role, spec.profile.id.clone(), spec.resume.clone()));
            self.answers
                .lock()
                .unwrap()
                .get_mut(&spec.profile.id)
                .and_then(|q| q.pop_front())
                .unwrap_or_else(|| PassResult::new(Status::Failed, ""))
        }
        fn restore(&self) -> Result<usize, String> {
            self.restores.lock().unwrap().push(());
            if self.restore_err {
                Err("boom".into())
            } else {
                Ok(2)
            }
        }
        fn recorded(&self, spec: &PassSpec, _: &PassResult, _: &PassJson) {
            self.recorded.lock().unwrap().push(format!("{}:{}", word(spec.role), spec.profile.id));
        }
    }

    fn reply(verdict: &str, sev: &str, n: usize) -> PassResult {
        let issues: Vec<String> = (0..n)
            .map(|i| format!(r#"{{"severity":"{sev}","file":"a.rs","line":{},"message":"problem number {i} in the loop"}}"#, i + 1))
            .collect();
        let text = format!("looked.\n```json\n{{\"verdict\":\"{verdict}\",\"issues\":[{}],\"summary\":\"s\"}}\n```", issues.join(","));
        let mut r = PassResult::new(Status::Finished, &text);
        r.usage = Usage { input_tokens: Some(10), output_tokens: Some(5), cost_usd: Some(0.01) };
        r
    }
    fn done(text: &str) -> PassResult {
        PassResult::new(Status::Finished, text)
    }

    fn ctx(parallel: bool) -> Ctx<'static> {
        Ctx {
            task: "fix the bug",
            diff: "diff --git a/a.rs b/a.rs\n+x\n",
            stat: " a.rs | 1 +",
            diff_chars: 20000,
            limits: Limits { max_passes: 4, review_rounds: 1 },
            parallel_critics: parallel,
            main_session: Some("sess-main".into()),
        }
    }
    fn cascade_team() -> Team {
        Team { judge: Some(prof("codex-mid")), escalate: Some(prof("claude-top")), critics: vec![] }
    }

    #[test]
    fn the_judge_accepts_and_the_run_ends_at_exit_0() {
        let rn = Fake::default().say("codex-mid", reply("accept", "low", 0));
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert_eq!(rn.asked(), vec![(Role::Judge, "codex-mid".into())]);
        assert_eq!(d.passes.len(), 1);
        assert_eq!((d.passes[0].role.as_str(), d.passes[0].verdict.as_deref()), ("judge", Some("accept")));
        assert!(!d.unresolved && d.final_text.is_none() && !d.restored);
        assert_eq!(exit_code(Status::Finished, d.interrupted, d.unresolved), 0);
        assert_eq!(*rn.recorded.lock().unwrap(), vec!["judge:codex-mid".to_string()]);
    }

    #[test]
    fn a_revise_verdict_escalates_on_the_main_session_of_the_same_agent() {
        let rn = Fake::default().say("codex-mid", reply("revise", "high", 2)).say("claude-top", done("fixed it"));
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert_eq!(rn.asked(), vec![(Role::Judge, "codex-mid".into()), (Role::Escalate, "claude-top".into())]);
        // same family (claude) as the main: its session continues
        assert_eq!(rn.asked.lock().unwrap()[1].2.as_deref(), Some("sess-main"));
        assert_eq!(d.final_text.as_deref(), Some("fixed it"));
        assert!(!d.unresolved && !d.restored);
        assert_eq!(d.passes[0].issues.len(), 2);
        assert_eq!(d.passes[0].issues[0].severity, Severity::High);
        assert_eq!(exit_code(Status::Finished, false, d.unresolved), 0);
    }

    #[test]
    fn escalating_to_another_agent_starts_fresh_with_the_diff_and_the_issues() {
        let team = Team { judge: Some(prof("agy-mid")), escalate: Some(prof("codex-mid")), critics: vec![] };
        let rn = Fake::default().say("agy-mid", reply("revise", "critical", 1)).say("codex-mid", done("took over"));
        let d = drive(Pattern::Cascade, &team, &prof("claude-low"), &ctx(false), &rn);
        assert_eq!(rn.asked.lock().unwrap()[1].2, None);
        assert_eq!(d.final_text.as_deref(), Some("took over"));
    }

    #[test]
    fn a_reject_puts_the_draft_back_then_the_stronger_agent_starts_over() {
        let rn = Fake::default().say("codex-mid", reply("reject", "high", 1)).say("claude-top", done("redone"));
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert_eq!(rn.restores.lock().unwrap().len(), 1);
        assert!(d.restored);
        assert_eq!(rn.asked(), vec![(Role::Judge, "codex-mid".into()), (Role::Escalate, "claude-top".into())]);
        assert!(d.notes.iter().any(|n| n.contains("put back (2 file(s))")));
        assert!(!d.unresolved);
    }

    #[test]
    fn a_reject_whose_restore_fails_stops_and_leaves_the_issues_unresolved() {
        let rn = Fake { restore_err: true, ..Fake::default() }.say("codex-mid", reply("reject", "high", 1));
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert_eq!(rn.asked().len(), 1, "nothing runs after a failed restore");
        assert!(d.unresolved && !d.restored);
        assert_eq!(exit_code(Status::Finished, false, d.unresolved), 3);
    }

    #[test]
    fn issues_with_no_agent_to_fix_them_are_unresolved() {
        // no stronger agent: the main revises; the revision fails
        let team = Team { judge: Some(prof("codex-mid")), escalate: None, critics: vec![] };
        let rn = Fake::default().say("codex-mid", reply("revise", "high", 1)).say("claude-low", PassResult::new(Status::Failed, ""));
        let d = drive(Pattern::Cascade, &team, &prof("claude-low"), &ctx(false), &rn);
        assert_eq!(rn.asked()[1].0, Role::Revise);
        assert!(d.unresolved);
        // with no judge at all the review is skipped: nothing to be unresolved
        let none = Team::default();
        let d = drive(Pattern::Cascade, &none, &prof("claude-low"), &ctx(false), &Fake::default());
        assert!(!d.unresolved && d.notes.iter().any(|n| n.contains("no independent agent")));
    }

    #[test]
    fn small_remarks_are_reported_and_do_not_fail_the_run() {
        let rn = Fake::default().say("codex-mid", reply("accept", "nit", 1));
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert!(!d.unresolved);
        assert!(d.notes.iter().any(|n| n.starts_with("remark, not acted upon: [nit] a.rs:1")), "{:?}", d.notes);
    }

    #[test]
    fn a_judge_that_fails_or_rambles_never_fails_the_run() {
        let rn = Fake::default().say("codex-mid", PassResult::new(Status::Failed, ""));
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert!(!d.unresolved);
        assert_eq!(d.passes[0].verdict, None);
        let rn = Fake::default().say("codex-mid", done("looks fine to me"));
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert_eq!(d.passes[0].verdict.as_deref(), Some("unknown"));
        assert!(!d.unresolved);
        // an unchecked reviewer's verdict is dropped even if it parses
        let mut r = reply("reject", "critical", 1);
        r.unchecked = true;
        let rn = Fake::default().say("codex-mid", r);
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert!(!d.unresolved && rn.asked().len() == 1);
    }

    #[test]
    fn critics_are_merged_and_the_main_revises_on_its_session() {
        for parallel in [false, true] {
            let team = Team { judge: None, escalate: None, critics: vec![prof("codex-mid"), prof("agy-mid")] };
            let rn = Fake::default()
                .say("codex-mid", reply("revise", "high", 1))
                .say("agy-mid", reply("revise", "high", 1))
                .say("claude-top", done("revised"));
            let d = drive(Pattern::Critique, &team, &prof("claude-top"), &ctx(parallel), &rn);
            let asked = rn.asked();
            assert_eq!(asked.iter().filter(|(r, _)| *r == Role::Critic).count(), 2, "parallel={parallel}");
            assert_eq!(asked.last().unwrap(), &(Role::Revise, "claude-top".to_string()));
            assert_eq!(rn.asked.lock().unwrap().last().unwrap().2.as_deref(), Some("sess-main"));
            assert_eq!(d.final_text.as_deref(), Some("revised"));
            assert!(!d.unresolved);
            let roles: Vec<&str> = d.passes.iter().map(|p| p.role.as_str()).collect();
            assert_eq!(roles, ["critic", "critic", "revise"]);
            // recorded in order, whatever the threads did
            assert_eq!(rn.recorded.lock().unwrap()[..2], ["critic:codex-mid", "critic:agy-mid"]);
        }
    }

    #[test]
    fn the_pass_limit_bounds_the_parallel_critics() {
        let team = Team { judge: None, escalate: None, critics: vec![prof("codex-mid"), prof("agy-mid")] };
        let mut c = ctx(true);
        c.limits.max_passes = 2; // the main plus one pass
        let rn = Fake::default().say("codex-mid", reply("accept", "low", 0)).say("agy-mid", reply("accept", "low", 0));
        let d = drive(Pattern::Critique, &team, &prof("claude-top"), &c, &rn);
        assert_eq!(rn.asked().len(), 1);
        assert_eq!(d.passes.len(), 1);
    }

    #[test]
    fn an_interrupt_stops_before_the_next_pass() {
        struct Stop(Fake);
        impl Runner for Stop {
            fn run(&self, s: &PassSpec) -> PassResult {
                self.0.run(s)
            }
            fn restore(&self) -> Result<usize, String> {
                Ok(0)
            }
            fn interrupted(&self) -> bool {
                true
            }
        }
        let rn = Stop(Fake::default());
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert!(d.interrupted && rn.0.asked().is_empty());
        assert_eq!(exit_code(Status::Finished, d.interrupted, d.unresolved), 130);
        // a pass cut short by Ctrl-C ends the run too
        let rn = Fake::default().say("codex-mid", PassResult::new(Status::Interrupted, ""));
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert!(d.interrupted);
    }

    #[test]
    fn exit_codes() {
        assert_eq!(exit_code(Status::Finished, false, false), 0);
        assert_eq!(exit_code(Status::Suspect, false, false), 0);
        assert_eq!(exit_code(Status::Finished, false, true), 3);
        assert_eq!(exit_code(Status::Failed, false, true), 1, "a failed main wins over the review");
        assert_eq!(exit_code(Status::Interrupted, false, false), 130);
        assert_eq!(exit_code(Status::Finished, true, true), 130);
    }

    #[test]
    fn the_json_report_has_the_documented_shape() {
        let rn = Fake::default().say("codex-mid", reply("revise", "high", 1)).say("claude-top", done("fixed"));
        let d = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        let main = PassJson {
            role: "main".into(),
            profile: "claude-low".into(),
            status: "finished".into(),
            verdict: None,
            issues: vec![],
            usage: Usage { input_tokens: Some(100), output_tokens: Some(20), cost_usd: Some(0.5) },
            duration_ms: 1200,
        };
        let mut passes = vec![main];
        passes.extend(d.passes);
        let rep = RunReport {
            tier: "high".into(),
            pattern: "cascade".into(),
            plan: plan_json(&prof("claude-low"), &cascade_team()),
            passes,
            final_text: "fixed".into(),
            changed_files: vec!["a.rs".into()],
            notes: d.notes,
            draft_snapshot: None,
        };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        for k in ["tier", "pattern", "plan", "passes", "final_text", "changed_files", "notes"] {
            assert!(keys.contains(&k), "{k}");
        }
        assert_eq!(v["plan"], serde_json::json!({"main":"claude-low","judge":"codex-mid","escalate":"claude-top","critics":[]}));
        assert_eq!(v["passes"][0]["usage"], serde_json::json!({"input_tokens":100,"output_tokens":20,"cost_usd":0.5}));
        assert_eq!(v["passes"][0]["verdict"], serde_json::Value::Null);
        assert_eq!(v["passes"][1]["role"], "judge");
        assert_eq!(v["passes"][1]["verdict"], "revise");
        assert_eq!(v["passes"][1]["issues"][0]["severity"], "high");
        assert_eq!(v["passes"][1]["issues"][0]["file"], "a.rs");
        assert_eq!(v["passes"][2]["role"], "escalate");
        assert_eq!(v["passes"][2]["status"], "finished");
        assert!(v["passes"][2]["duration_ms"].is_number());
        // the usage file: totals then per pass
        let u = rep.usage_report();
        assert_eq!(u.total.input_tokens, Some(110));
        assert_eq!(u.total.output_tokens, Some(25));
        assert!((u.total.cost_usd.unwrap() - 0.51).abs() < 1e-9);
        assert_eq!(u.passes.len(), 3);
        assert_eq!(u.passes[1].role, "judge");
        let uv = serde_json::to_value(&u).unwrap();
        assert!(uv["total"]["cost_usd"].is_number() && uv["passes"][0]["profile"] == "claude-low");
    }

    #[test]
    fn the_draft_recovery_command_names_the_snapshot_and_quotes_odd_paths() {
        let d = DraftSnapshot { start: "aaa".into(), end: "bbb".into(), files: vec!["src/a.rs".into(), "my file.txt".into()] };
        assert_eq!(d.recovery_command(), "git restore --source bbb -- src/a.rs 'my file.txt'");
        assert!(d.recovery_text().contains("bbb") && d.recovery_text().contains("aaa"));
        // the orchestrator's /redo wording does not reach a headless run
        let rn = Fake { restore_err: false, ..Fake::default() }
            .say("codex-mid", reply("reject", "high", 1))
            .say("claude-top", PassResult::new(Status::Failed, ""));
        let dr = drive(Pattern::Cascade, &cascade_team(), &prof("claude-low"), &ctx(false), &rn);
        assert!(dr.restored && dr.unresolved);
        assert!(dr.notes.iter().all(|n| !n.contains("/redo")), "{:?}", dr.notes);
    }

    #[test]
    fn headless_review_is_off_by_default_and_a_config_field() {
        let c = Config::parse(crate::registry::tests::SAMPLE).unwrap();
        assert!(!c.routing.headless_review);
        let on = Config::parse(&format!("{}\n[routing]\nheadless_review = true\n", crate::registry::tests::SAMPLE)).unwrap();
        assert!(on.routing.headless_review);
    }

    #[test]
    fn unknown_usage_stays_unknown_in_the_totals() {
        let p = |u: Usage| PassJson {
            role: "main".into(),
            profile: "x".into(),
            status: "finished".into(),
            verdict: None,
            issues: vec![],
            usage: u,
            duration_ms: 0,
        };
        let rep = RunReport {
            tier: "standard".into(),
            pattern: "single".into(),
            plan: PlanJson::default(),
            passes: vec![p(Usage::default())],
            final_text: String::new(),
            changed_files: vec![],
            notes: vec![],
            draft_snapshot: None,
        };
        assert_eq!(rep.usage_report().total, Usage::default());
    }

    // ───── the guard, on a real repository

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
    fn temp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("miso-headless-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("b.txt"), "mine\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "init"]);
        dir
    }

    #[test]
    fn the_guard_puts_back_what_the_reviewer_wrote_and_reports_the_rest() {
        let dir = temp_repo("guard");
        let before = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "reviewer wrote\n").unwrap();
        std::fs::write(dir.join("new.txt"), "created\n").unwrap();
        std::fs::write(dir.join("b.txt"), "user edit\n").unwrap();
        let tools = vec![
            ("Edit".to_string(), serde_json::json!({"file_path": dir.join("a.txt").display().to_string()})),
            ("Write".to_string(), serde_json::json!({"file_path": "new.txt"})),
        ];
        let g = guard(&dir, &before, &tools).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert!(!dir.join("new.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "user edit\n", "not named: left as it is");
        assert_eq!(g.left, vec!["b.txt".to_string()]);
        let mut rev = g.reverted.clone();
        rev.sort();
        assert_eq!(rev, vec!["a.txt".to_string(), "new.txt".to_string()]);
        let notes = guard_notes("codex-mid", &g);
        assert_eq!(notes.len(), 2);
        assert!(notes[0].contains("changes reverted: ") && notes[1].contains("left as is: b.txt"));
        assert!(notes.iter().all(|n| n.contains("tree after the review: snapshot ")), "{notes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restoring_a_rejected_draft_puts_back_only_the_draft() {
        let dir = temp_repo("restore");
        let start = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "draft\n").unwrap();
        std::fs::write(dir.join("draft.txt"), "new\n").unwrap();
        let end = snapshot::take(&dir).unwrap();
        let cfg = Config::parse(crate::registry::tests::SAMPLE).unwrap();
        let rn = CliRunner {
            cfg: &cfg,
            cwd: &dir,
            project: "p",
            tier: Tier::High,
            pattern: Pattern::Cascade,
            chain_id: "c".into(),
            kind: "edit".into(),
            draft_start: start,
            draft_end: end,
            show: Show::Silent,
            verbose: false,
            interrupted: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(rn.restore().unwrap(), 2);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert!(!dir.join("draft.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "mine\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_review_counts_the_change_and_picks_no_review_for_a_tiny_one_at_high() {
        let dir = temp_repo("plan");
        let start = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        let end = snapshot::take(&dir).unwrap();
        let cfg = Config::parse(crate::registry::tests::SAMPLE).unwrap();
        let d = Decision {
            profile: cfg.profiles[0].clone(),
            source: Source::Manual,
            reason: "t".into(),
            selector_usage: None,
            selector_called: false,
            review_worth: false,
        };
        let p = plan_review(&cfg, &dir, Tier::High, "change the colour", &d, &start, &end, None).unwrap();
        assert_eq!(p.pattern, Pattern::Single);
        assert!(p.stat.contains("a.txt"));
        let m = plan_review(&cfg, &dir, Tier::Max, "change the colour", &d, &start, &end, None).unwrap();
        assert_ne!(m.pattern, Pattern::Single, "max reviews any written line");
        assert!(m.diff.contains("+two"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
