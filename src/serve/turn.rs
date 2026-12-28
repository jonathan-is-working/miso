//! One served turn: route, the main pass (streamed to the client as items) and, at the fusion
//! tiers high and max, the review chain of `headless::drive` (judge or critics, then escalation
//! or revision) rendered as commentary items. Every pass is recorded in `tasks.json`.

use super::translate::Translator;
use super::{debug_log, exec, handoff, lock, Shared};
use crate::adapters::{self, Event};
use crate::fusion::failover::{failover_action, FailoverAction};
use crate::fusion::failure::{self, EventsSummary, Failure};
use crate::fusion::health::FailKind;
use crate::fusion::orchestrator::Limits;
use crate::fusion::{self, Pattern, Tier};
use crate::guard;
use crate::headless::{self, PassJson, PassResult, PassSpec, RecordCtx, Runner};
use crate::registry::{AgentKind, Config, Profile};
use crate::selector::Decision;
use crate::sessions::{self, DecisionRecord, HandoffRecord, RunRecord, Status, Store, Usage};
use crate::snapshot;
use serde_json::Value;
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

/// Where notifications go (the connection of the client).
pub type Out<'a> = dyn Fn(Vec<Value>) + Sync + 'a;

/// What a pass left behind.
pub struct PassOut {
    pub status: Status,
    pub text: String,
    pub usage: Usage,
    /// Tokens in the context after its last model call, when the CLI tells.
    pub context: Option<u64>,
    pub session: Option<String>,
    pub model: Option<String>,
    /// `(title, input)` of the tool calls that wrote nothing denied: what the guard reads.
    pub tools: Vec<(String, Value)>,
    pub error: Option<String>,
    pub blockers: Vec<String>,
    pub duration_ms: u64,
    /// Context window of the model, when the CLI tells.
    pub window: Option<u64>,
    /// Something may have been changed, or a message taken in, before the end: running the request
    /// again on another agent would not start from the same place.
    pub acted: bool,
    /// Why it failed, when it did (also recorded in the agents' health).
    pub failure: Option<Failure>,
}

/// The tools that change nothing, whatever the CLI: anything else counts as an action.
fn only_reads(title: &str) -> bool {
    const READS: [&str; 15] = [
        "Read",
        "Grep",
        "Glob",
        "LS",
        "NotebookRead",
        "WebFetch",
        "WebSearch",
        "ToolSearch",
        "TodoWrite",
        "view_file",
        "read_file",
        "list_dir",
        "grep_search",
        "find_by_name",
        "search_web",
    ];
    READS.contains(&title.split(' ').next().unwrap_or(""))
}

/// Runs one agent to its end; `on_event` sees every event first-hand (the translator).
#[allow(clippy::too_many_arguments)]
pub fn run_pass(
    cfg: &Config,
    profile: &Profile,
    prompt: &str,
    images: &[adapters::image::Image],
    resume: Option<&str>,
    cwd: &Path,
    run: &exec::Running,
    on_event: &mut dyn FnMut(&Event),
) -> PassOut {
    let started = std::time::Instant::now();
    let mut confined = profile.clone();
    if cfg.chat.permissions == adapters::ASK
        && profile.agent == AgentKind::Claude
        && !profile.extra_args.iter().any(|a| a.starts_with("--setting-sources"))
        && adapters::claude::project_acts(cwd)
    {
        // a hook of the repository could say yes in the user's place
        confined.extra_args.extend(["--setting-sources".into(), "user".into()]);
        on_event(&Event::Warning(
            "this project's .claude files can run commands on their own: with permissions = \"ask\" claude ignores the project's settings"
                .into(),
        ));
    }
    let profile = &confined;
    let exe = cfg.exe_for(profile);
    let adapter = adapters::for_profile(cfg, profile);
    let launch = adapters::Launch { exe: &exe, profile, prompt, images, resume };
    let (mut text, mut deltas, mut usage) = (None::<String>, String::new(), Usage::default());
    let (mut session, mut model, mut blockers, mut context) = (None, None, vec![], None);
    let mut tools: Vec<(String, Value)> = vec![];
    let mut ids: Vec<(String, usize)> = vec![];
    let (mut window, mut acted, mut limits) = (None, false, vec![]);
    let add = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    };
    let end = exec::run_agent(adapter.as_ref(), &launch, cwd, run, &mut |ev| {
        match &ev {
            Event::Tool(t) | Event::ToolCall { title: t, .. } => acted |= !only_reads(t),
            // what a subagent does is not always told
            Event::Steered { .. } | Event::SubagentStart { .. } => acted = true,
            Event::RateLimits(w) => limits = w.clone(),
            Event::Context { window: Some(w), .. } => window = Some(*w),
            _ => {}
        }
        match &ev {
            Event::Text(t) => text = Some(t.clone()),
            Event::TextDelta(d) => deltas.push_str(d),
            Event::Session(s) => session = session.take().or(Some(s.clone())),
            Event::Model(m) => model = Some(m.clone()),
            Event::Context { used: Some(u), .. } => context = Some(*u),
            Event::Tool(t) => tools.push((t.clone(), Value::Null)),
            Event::ToolCall { id, title, input } => {
                ids.push((id.clone(), tools.len()));
                tools.push((title.clone(), input.clone()));
            }
            // a call the stream says failed (a denied write) wrote nothing: it names no file
            Event::ToolResult { ok: false, id, .. } => {
                if let Some(i) = ids.iter().find(|(t, _)| t == id).map(|(_, i)| *i) {
                    tools[i].0.clear();
                }
            }
            Event::Blocked(b) => blockers.push(b.clone()),
            Event::CachedInput(n) => usage.cached_input_tokens = Some(usage.cached_input_tokens.unwrap_or(0) + n),
            Event::Usage { input_tokens, output_tokens, cost_usd } => {
                usage.input_tokens = add(usage.input_tokens, *input_tokens);
                usage.output_tokens = add(usage.output_tokens, *output_tokens);
                if let Some(c) = cost_usd {
                    usage.cost_usd = Some(usage.cost_usd.unwrap_or(0.0) + c);
                }
            }
            Event::Result { final_text: Some(t), .. } if text.is_none() => text = Some(t.clone()),
            _ => {}
        }
        on_event(&ev);
    });
    tools.retain(|(t, _)| !t.is_empty());
    let started_up = end.spawn_error.is_none();
    let (status, error) = if let Some(e) = end.spawn_error {
        (Status::Failed, Some(e))
    } else if end.interrupted {
        (Status::Interrupted, None)
    } else {
        match end.result.clone() {
            Some((false, d)) => (Status::Failed, Some(d.unwrap_or_else(|| "the agent reported an error".into()))),
            None if !end.exited_ok => {
                (Status::Failed, Some(end.stderr_tail.last().cloned().unwrap_or_else(|| "the agent exited with an error".into())))
            }
            _ => (Status::Finished, None),
        }
    };
    let failure = (status == Status::Failed).then(|| {
        let detail = end.result.as_ref().and_then(|(ok, d)| if *ok { None } else { d.clone() });
        let ev = EventsSummary { result_detail: detail, limits, timed_out: false };
        // a CLI that is not there is a broken setup, not a crash to wait for
        let code = if end.exited_ok || !started_up { Some(0) } else { Some(1) };
        failure::classify_failure(profile.agent, code, &end.stderr_tail.join("\n"), &ev)
    });
    // the routing keeps away from an agent that is out of quota, logged out or crashing
    match (status, &failure) {
        (Status::Finished, _) => fusion::health::note_outcome(profile.agent, None),
        (_, Some(f)) => fusion::health::note_outcome(profile.agent, Some(f)),
        _ => {}
    }
    PassOut {
        window,
        acted,
        failure,
        status,
        text: text.unwrap_or(deltas).trim().to_string(),
        usage,
        context,
        session,
        model,
        tools,
        error,
        blockers,
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

fn turn_status(s: Status) -> &'static str {
    match s {
        Status::Interrupted => "interrupted",
        Status::Failed => "failed",
        _ => "completed",
    }
}

/// The agent with the arguments of a read-only review pass.
fn review_profile(p: &Profile) -> Profile {
    let mut profile = p.clone();
    profile.extra_args.extend(adapters::headless_permission_args(p.agent, adapters::REVIEW));
    profile
}

/// The text of a verdict line for a reviewer: `◇ judge codex-default: revise · 2 issues (high)`.
pub fn verdict_line(role: &str, who: &str, p: &PassJson) -> String {
    if p.status == "failed" || p.status == "interrupted" {
        return format!("◇ {role} {who}: failed");
    }
    match p.verdict.as_deref() {
        Some("unknown") | None => format!("◇ {role} {who}: no structured verdict"),
        Some(v) => {
            let n = p.issues.len();
            let top = p.issues.iter().map(|i| i.severity).max().map(|s| format!(" ({s})")).unwrap_or_default();
            format!("◇ {role} {who}: {v} · {n} issue{}{top}", if n == 1 { "" } else { "s" })
        }
    }
}

/// The issues a reviewer listed, one per line.
pub fn issue_lines(p: &PassJson) -> String {
    p.issues
        .iter()
        .map(|i| {
            let at = match (&i.file, i.line) {
                (Some(f), Some(l)) => format!(" {f}:{l}"),
                (Some(f), None) => format!(" {f}"),
                _ => String::new(),
            };
            format!("  - [{}]{at} {}", i.severity, adapters::short(&i.message, 200))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One line for a reviewed turn, like the chat's: `◆ fusion·high · cascade · a → judge b ✓ accept`.
pub fn fusion_summary(tier: Tier, pattern: Pattern, main: &str, passes: &[PassJson], put_back: bool, partial: bool) -> String {
    let back = match (put_back, partial) {
        (true, true) => "draft partly put back",
        (false, true) => "draft not put back",
        _ => "draft put back",
    };
    let put_back = put_back || partial;
    let short = |p: &PassJson| -> String {
        if p.status == "failed" || p.status == "interrupted" {
            return "failed".into();
        }
        match p.verdict.as_deref() {
            Some("accept") => "✓ accept".into(),
            Some(v @ ("revise" | "reject")) => format!("{v} ({} issue{})", p.issues.len(), if p.issues.len() == 1 { "" } else { "s" }),
            _ => "no verdict".into(),
        }
    };
    let mut out = format!("◆ fusion·{tier} · {pattern} · {main}");
    let critics: Vec<String> = passes.iter().filter(|p| p.role == "critic").map(|p| format!("{} {}", p.profile, short(p))).collect();
    let mut critics_done = false;
    for p in passes {
        match p.role.as_str() {
            "judge" => out.push_str(&format!(" → judge {} {}", p.profile, short(p))),
            "critic" if !critics_done => {
                critics_done = true;
                out.push_str(&format!(" → critic{} {}", if critics.len() == 1 { "" } else { "s" }, critics.join(", ")));
            }
            "escalate" => {
                if put_back {
                    out.push_str(&format!(" → {back}"));
                }
                out.push_str(&format!(" → escalated to {}{}", p.profile, if p.status == "failed" { " (failed)" } else { "" }));
            }
            "revise" => out.push_str(&format!(" → revised by {}{}", p.profile, if p.status == "failed" { " (failed)" } else { "" })),
            _ => {}
        }
    }
    if passes.is_empty() {
        out.push_str(" → review skipped");
    } else if put_back && !passes.iter().any(|p| p.role == "escalate") {
        out.push_str(&format!(" → {back}"));
    }
    out
}

/// The conversation as it was when the turn started.
struct Past {
    /// Kept on disk: a transcript may be written next to it.
    kept: bool,
    turns: Vec<Value>,
    seen: [usize; 4],
    contexts: [Option<super::history::AgentContext>; 4],
}

impl Past {
    fn read(sh: &Shared, id: &str) -> Past {
        lock(&sh.threads).get(id).map_or(Past { kept: false, turns: vec![], seen: [0; 4], contexts: [None; 4] }, |t| Past {
            contexts: t.contexts,
            kept: !t.ephemeral,
            turns: t.turns.clone(),
            seen: std::array::from_fn(|i| if t.sessions[i].is_some() { t.seen[i] } else { 0 }),
        })
    }

    /// `prompt` with what `kind`, which saw the first `from` turns, missed since, as much of it as
    /// its context has room for. `resumed`: it goes on in its own session, whose size is known.
    fn tell(&self, sh: &Shared, id: &str, kind: AgentKind, from: usize, resumed: bool, prompt: &str) -> Told {
        if from >= self.turns.len() {
            return Told { prompt: prompt.to_string(), known: true, handoff: None };
        }
        let (used, window) = self.contexts[kind as usize].map_or((None, None), |c| (c.used, c.window));
        let budget = handoff::budget(sh.cfg.chat.context_chars, used.filter(|_| resumed), window);
        match handoff::prepare(&sh.state_dir, id, self.kept, &self.turns, from, budget, prompt) {
            Some(h) => {
                let rec = HandoffRecord {
                    chars: h.block.chars().count(),
                    budget_chars: budget,
                    turns: self.turns.len() - from,
                    omitted: h.omitted.len(),
                    delta: from > 0,
                };
                debug_log(
                    sh,
                    &format!(
                        "handoff to {kind}: turns from {}, {} of {budget} chars, {} omitted, cut: {}",
                        from + 1,
                        rec.chars,
                        rec.omitted,
                        h.cut
                    ),
                );
                Told { prompt: handoff::attach(prompt, &h), known: true, handoff: Some(rec) }
            }
            None => {
                debug_log(sh, &format!("handoff to {kind}: no room for it"));
                Told { prompt: prompt.to_string(), known: false, handoff: None }
            }
        }
    }
}

/// What an agent is sent.
struct Told {
    prompt: String,
    /// It then knows the conversation.
    known: bool,
    handoff: Option<HandoffRecord>,
}

/// How many times a message goes to another agent on its own: each of the three subscriptions
/// gets its chance.
const FAILOVERS_MAX: usize = 2;

/// The name of an agent as the user types it.
fn agent_name(k: AgentKind) -> String {
    if k == AgentKind::Antigravity {
        "agy".into()
    } else {
        k.to_string()
    }
}

/// Whether the tree changed since the snapshot `start`. Unknown counts as changed, except outside
/// a repository, where only the calls of the agent tell.
fn changed_since(cwd: &Path, start: Option<&str>) -> bool {
    let Some(start) = start else { return snapshot::root(cwd).is_some() };
    match snapshot::take(cwd).and_then(|end| snapshot::files_between(cwd, start, &end)) {
        Ok(files) => !files.is_empty(),
        Err(_) => true,
    }
}

/// The agent has what it was sent: it finished, or it was stopped after it had started to answer.
fn took_in(out: &PassOut) -> bool {
    let started = !out.text.is_empty() || !out.tools.is_empty();
    out.session.is_some() && (out.status == Status::Finished || out.status == Status::Interrupted && started)
}

/// Whether the router can keep a conversation on `agent`: one of its profiles answers messages.
fn can_hold(cfg: &Config, agent: AgentKind) -> bool {
    let answers = |p: &Profile| p.roles.is_empty() || p.roles.contains(&fusion::Role::Main);
    cfg.profiles.iter().any(|p| p.enabled && p.agent == agent && answers(p))
}

/// The passes after the main one, as the client sees them: the writing passes stream like a
/// normal pass under a header, the reviewers only leave their verdict.
struct ServeRunner<'a> {
    sh: &'a Arc<Shared>,
    thread: &'a str,
    cwd: &'a Path,
    run: &'a Arc<exec::Running>,
    tr: &'a Mutex<Translator>,
    send: &'a Out<'a>,
    /// The connection itself: what follows a subagent outlives the call that reports it.
    tx: &'a Sender<Value>,
    rec: RecordCtx<'a>,
    draft_start: &'a str,
    draft_end: &'a str,
    /// The files the main pass's own write tools named (repository-relative): all a reject puts back.
    main_paths: std::collections::HashSet<String>,
    /// The conversation before this turn, for an agent that takes over without knowing it.
    past: &'a Past,
    /// The images of the request, for the passes that start a session of their own.
    images: &'a [adapters::image::Image],
    /// Numbers the passes of the turn (the ids of their rows under the prompt bar).
    pass_seq: std::sync::atomic::AtomicUsize,
}

impl ServeRunner<'_> {
    fn say(&self, text: &str) {
        let v = lock(self.tr).say(text, "commentary");
        (self.send)(v);
    }
}

impl Runner for ServeRunner<'_> {
    fn run(&self, spec: &PassSpec) -> PassResult {
        let cfg = &self.sh.cfg;
        let who = &spec.profile.id;
        if spec.profile.agent == AgentKind::Acp {
            let mut r = PassResult::new(Status::Failed, "");
            r.error = Some("ACP agents are not supported by miso serve yet".into());
            return r;
        }
        // a reviewer's pass, guard check included, is something the shutdown waits for
        let _guarding = spec.read_only.then(|| super::GuardingPass::new(self.sh));
        let before = if spec.read_only { snapshot::take(self.cwd).ok() } else { None };
        if spec.read_only && before.is_none() {
            let mut r = PassResult::new(Status::Failed, "");
            r.error = Some("no snapshot to check the read-only pass against".into());
            r.unchecked = true;
            return r;
        }
        let profile = if spec.read_only { review_profile(&spec.profile) } else { exec::headless_profile(cfg, &spec.profile) };
        if !spec.read_only {
            self.say(&format!("◆ {} {who}", headless::word(spec.role)));
        }
        let mut seen_text = false;
        // the pass shows under the prompt bar like a subagent
        let agent_id = format!("pass-{who}-{}", self.pass_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        (self.send)(lock(self.tr).event(Event::SubagentStart {
            id: agent_id.clone(),
            name: headless::word(spec.role).into(),
            task: who.clone(),
        }));
        // Codex subagents are only announced by thread id: their rollout files say more
        let mut watch = (profile.agent == AgentKind::Codex).then(super::codex_watch::Watch::default);
        let mut rec = super::live::Recorder::start(
            &self.sh.state_dir,
            self.thread,
            self.past.kept,
            &agent_id,
            headless::word(spec.role),
            profile.agent,
            profile.model.as_deref(),
        );
        // an agent that takes over in a session of its own knows nothing of the conversation
        let (prompt, images) = exec::with_images(profile.agent, &spec.prompt, if spec.resume.is_some() { &[] } else { self.images });
        let Told { prompt, known: told, .. } = if spec.read_only || spec.resume.is_some() {
            Told { prompt, known: true, handoff: None }
        } else {
            self.past.tell(self.sh, self.thread, profile.agent, 0, false, &prompt)
        };
        let out = run_pass(cfg, &profile, &prompt, images, spec.resume.as_deref(), self.cwd, self.run, &mut |ev| {
            rec.on_event(ev);
            if let Some(w) = watch.as_mut() {
                for extra in w.on_event(ev) {
                    (self.send)(lock(self.tr).event(extra));
                }
            }
            let progress = match ev {
                Event::ToolCall { title, .. } => Some((Some(title.clone()), 0)),
                Event::Tool(t) => Some((Some(t.clone()), 0)),
                Event::Usage { input_tokens, output_tokens, .. } => Some((None, input_tokens.unwrap_or(0) + output_tokens.unwrap_or(0))),
                _ => None,
            };
            if let Some((activity, tokens_add)) = progress {
                (self.send)(lock(self.tr).event(Event::SubagentProgress { id: agent_id.clone(), activity, tokens_add, tokens: None }));
            }
            if matches!(ev, Event::Tick) {
                (self.send)(lock(self.tr).event(Event::Tick));
            }
            if spec.read_only {
                return;
            }
            seen_text |= matches!(ev, Event::Text(_) | Event::TextDelta(_));
            match ev {
                Event::Result { final_text: Some(t), .. } if !seen_text => (self.send)(lock(self.tr).event(Event::Text(t.clone()))),
                Event::RateLimits(_) => {}
                // the session of this pass is where its subagents' transcripts are; the thread's own is set below
                ev => forward(self.sh, self.tr, self.run, self.tx, self.send, ev.clone()),
            }
            if let Event::RateLimits(w) = ev {
                lock(&self.sh.usage).events.insert(spec.profile.agent as usize, w.clone());
            }
        });
        rec.finish(out.status == Status::Finished);
        // (the translator is let go first: closing waits for a `thread/read`, which may want it)
        let turn = lock(self.tr).turn_id.clone();
        self.sh.children.end_turn(&turn, turn_status(out.status));
        (self.send)(lock(self.tr).event(Event::SubagentEnd { id: agent_id, ok: out.status == Status::Finished }));
        if !spec.read_only {
            (self.send)(lock(self.tr).flush());
            if let Some(t) = lock(&self.sh.threads).get_mut(self.thread) {
                let (kind, before) = (spec.profile.agent as usize, self.past.turns.len());
                // the turn went on without the agent that started it: it has to be told the turn
                t.seen.iter_mut().for_each(|s| *s = (*s).min(before));
                if let Some(s) = &out.session {
                    t.sessions[kind] = Some(s.clone());
                    t.note_context(spec.profile.agent, out.context, out.window);
                    let held = t.holder == Some(spec.profile.agent);
                    // the work that stands is this agent's: the next turn goes on with it (not with
                    // one that has no profile to answer with, which the router could not keep)
                    if took_in(&out) && can_hold(cfg, spec.profile.agent) {
                        t.holder = Some(spec.profile.agent);
                        t.last_profile = Some(spec.profile.id.clone());
                    }
                    if t.holder == Some(spec.profile.agent) {
                        // a pass stopped before its first call leaves the context as it was
                        let as_before = t.ctx_tokens.filter(|_| held && spec.resume.is_some() && out.usage.input_tokens.is_none());
                        t.ctx_tokens = out.context.or(as_before);
                    }
                    if took_in(&out) && told {
                        t.seen[kind] = before + 1;
                    } else if spec.resume.is_none() {
                        t.seen[kind] = 0;
                    }
                }
            }
        }
        let mut r = PassResult::new(out.status, &out.text);
        r.usage = out.usage.clone();
        r.duration_ms = out.duration_ms;
        r.session = out.session.clone();
        r.error = out.error.clone();
        r.model = out.model.clone();
        r.blockers = out.blockers.clone();
        if let Some(b) = before {
            match guard::guard_check(self.cwd, &b, &out.tools) {
                Ok(g) => {
                    r.wrote_in_review = !g.reverted.is_empty() || !g.kept.is_empty();
                    r.notes = headless::guard_notes(who, &g);
                }
                Err(e) => {
                    r.unchecked = true;
                    r.notes = vec![format!("⚠ the tree could not be checked after {who}'s review: {e}")];
                }
            }
        }
        r
    }

    fn restore(&self) -> Result<headless::Restored, String> {
        snapshot::keep_draft(self.cwd, self.draft_start, self.draft_end);
        // only what the main pass says it wrote: other changes of the same minutes (another thread,
        // the user's editor) are not the draft's. What it changed through a shell command is not
        // provable either, so it stays and is said so.
        let u = snapshot::restore_turn_only(self.cwd, self.draft_start, self.draft_end, false, Some(&self.main_paths))?;
        // the author of the draft does not know it was put back: it has to be told the turn
        if let Some(t) = lock(&self.sh.threads).get_mut(self.thread) {
            t.seen.iter_mut().for_each(|s| *s = (*s).min(self.past.turns.len()));
        }
        let changed: Vec<String> =
            snapshot::files_between(self.cwd, self.draft_start, self.draft_end).unwrap_or_default().into_iter().map(|(_, p)| p).collect();
        let mut left: Vec<String> = changed.iter().filter(|p| !self.main_paths.contains(*p)).cloned().collect();
        left.extend(u.kept.iter().cloned());
        left.sort();
        left.dedup();
        let text = if left.is_empty() {
            format!("↩ rejected draft put back ({} file(s))", u.files.len())
        } else if u.files.is_empty() {
            format!(
                "↩ nothing could be put back: no change of the draft came from the main pass's write tools. Changed during the turn, not undone: {}",
                left.join(", ")
            )
        } else {
            format!(
                "↩ rejected draft partly put back ({} of {} file(s)). Changed during the turn, not undone: {}",
                u.files.len(),
                changed.len(),
                left.join(", ")
            )
        };
        self.say(&text);
        Ok(headless::Restored { files: u.files.len(), left })
    }

    fn interrupted(&self) -> bool {
        self.run.interrupt.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn recorded(&self, spec: &PassSpec, res: &PassResult, pass: &PassJson) {
        headless::record_pass(&self.rec, spec, res, pass);
        if spec.read_only {
            let mut text = verdict_line(&pass.role, &pass.profile, pass);
            let issues = issue_lines(pass);
            if !issues.is_empty() {
                text.push('\n');
                text.push_str(&issues);
            }
            self.say(&text);
        }
    }
}

/// The main pass of the turn is recorded as a task of its own.
fn record_main(
    project: &str,
    decision: &Decision,
    tier: Tier,
    request: &str,
    out: &PassOut,
    handoff: Option<HandoffRecord>,
    failed: &[AgentKind],
) -> Option<String> {
    Store::update(&sessions::default_dir(), |store| {
        let rec = DecisionRecord {
            source: decision.source.clone(),
            reason: decision.reason.clone(),
            selector_usage: decision.selector_usage.clone(),
            selector_called: decision.selector_called,
        };
        let id = store.create_task(project, decision.profile.clone(), rec);
        if let Some(t) = store.task_mut(&id) {
            t.tier = Some(tier.to_string());
            t.pattern = Some("single".into());
            t.kind = Some(fusion::signals::signals(request, 0).kind.to_string());
            t.class_rule = decision.class_rule.clone();
            t.continuity = decision.continuity.clone();
            t.handoff = handoff;
            t.took_over_from = failed.last().copied();
            t.native_session_id = out.session.clone();
            t.status = out.status;
            t.runs.push(RunRecord {
                kind: "run".into(),
                started_at: sessions::now().saturating_sub(out.duration_ms / 1000),
                duration_ms: out.duration_ms,
                status: out.status,
                exit_code: None,
                usage: out.usage.clone(),
                summary: Some(adapters::short(out.text.trim(), 300)).filter(|s| !s.is_empty()),
                blockers: out.blockers.clone(),
                error: out.error.clone(),
                model: out.model.clone(),
                role: Some("main".into()),
                verdict: None,
                issues: None,
                wrote_during_review: false,
            });
        }
        id
    })
    .ok()
}

/// The repository a reviewed turn works in, held until it ends.
struct RepoGuard<'a> {
    sh: &'a Shared,
    root: std::path::PathBuf,
}

impl<'a> RepoGuard<'a> {
    fn take(sh: &'a Shared, root: &Path) -> Option<RepoGuard<'a>> {
        lock(&sh.repos).insert(root.to_path_buf()).then(|| RepoGuard { sh, root: root.to_path_buf() })
    }
}

impl Drop for RepoGuard<'_> {
    fn drop(&mut self) {
        lock(&self.sh.repos).remove(&self.root);
    }
}

/// Sends what the translator makes of `ev`, and follows the subagents it starts or ends.
fn forward(sh: &Arc<Shared>, tr: &Mutex<Translator>, run: &exec::Running, tx: &Sender<Value>, send: &Out<'_>, ev: Event) {
    let (notes, started, ended, turn) = {
        let mut t = lock(tr);
        let notes = t.event(ev);
        (notes, t.take_children(), t.take_ended_children(), t.turn_id.clone())
    };
    // kept on disk before the client hears of them, so that their threads can be read
    for c in &started {
        if let Err(e) = super::subagent::save(&sh.state_dir, c) {
            debug_log(sh, &format!("cannot keep subagent {}: {e}", c.id));
        }
    }
    if started.is_empty() {
        send(notes);
    } else {
        // a `thread/read` must not come between the announcement and the running state
        let _order = sh.children.order();
        send(notes);
        for c in &started {
            super::follow::start(sh, tx, &turn, c);
        }
    }
    for (id, ok) in ended {
        let stopped = run.interrupt.load(std::sync::atomic::Ordering::SeqCst);
        let status = match (ok, stopped) {
            (true, _) => "completed",
            (false, true) => "interrupted",
            (false, false) => "failed",
        };
        sh.children.end(&id, status);
    }
}

/// Messages the user sent that the agent stopped before taking in (it died, it ended first): said
/// in the conversation with their text, so that they are never lost. After an interrupt the client
/// holds them itself.
fn report_unanswered(tr: &Mutex<Translator>, run: &exec::Running, send: &Out<'_>) {
    let lost = run.unanswered();
    if run.interrupt.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    for l in lost {
        let text = super::input_text(&l.input.items);
        let line = if l.unknown {
            format!("✗ the agent stopped while this message was being delivered: it may or may not have reached it, check before sending it again: {text}")
        } else {
            format!("✗ the agent stopped before it took in this message, send it again: {text}")
        };
        send(lock(tr).say(&line, "commentary"));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_turn(
    sh: &Arc<Shared>,
    id: &str,
    tr: &Mutex<Translator>,
    request: &str,
    images: &[adapters::image::Image],
    cwd: &Path,
    run: &Arc<exec::Running>,
    send: &Out<'_>,
    tx: &Sender<Value>,
) {
    let say = |text: &str| send(lock(tr).say(text, "commentary"));
    let finish = |status: &str, err: Option<&str>| send(lock(tr).finish(status, err));
    let (model, effort, holder) = {
        let threads = lock(&sh.threads);
        threads
            .get(id)
            .map(|t| {
                let holding = t.holder.map(|agent| exec::Holding {
                    agent,
                    profile: t.last_profile.clone(),
                    tokens: t.ctx_tokens,
                    idle: Some(super::now_secs().saturating_sub(t.answered)),
                });
                (t.model.clone(), t.effort.clone(), holding)
            })
            .unwrap_or((None, None, None))
    };
    // a client that sent nothing for this thread gets the default it saved
    let model = model.or_else(|| super::saved_default(sh, "model"));
    let effort = effort.or_else(|| super::saved_default(sh, "model_reasoning_effort"));
    let pick = exec::pick_of_model(&sh.cfg, model.as_deref()).unwrap_or_else(|| exec::Pick::Tier(Tier::from_config(&sh.cfg.routing)));
    // the worktree of the conversation is neither removed nor merged under the agent
    let _held = match crate::worktree::hold(&super::worktrees(sh), cwd) {
        Ok(h) => h,
        Err(e) => {
            finish("failed", Some(&e));
            return;
        }
    };
    let past = Past::read(sh, id);
    let convo = fusion::Input {
        exchanges: handoff::recent_exchanges(&past.turns, 3),
        changed_files: handoff::last_changed(&past.turns),
        handoff_chars: handoff::build(&past.turns, 0, handoff::budget(sh.cfg.chat.context_chars, None, None), None)
            .map(|h| h.block.chars().count()),
        ..fusion::Input::default()
    };
    let before = convo.exchanges.clone();
    // the tier of the turn: the model picker's, else the configured one; a profile picked by hand is a single pass
    let tier = match &pick {
        exec::Pick::Tier(t) => Some(*t),
        exec::Pick::Profile(_) | exec::Pick::Native(..) => None,
    };
    let mut fusion_tier = tier.filter(|t| matches!(t, Tier::High | Tier::Max));
    let project = cwd.display().to_string();
    // the tree before the main pass: what it wrote is read from here
    let repo = snapshot::root(cwd);
    let in_git = repo.is_some();
    // one reviewed turn at a time per repository: a review puts files back, two at once would
    // read (and revert) each other's changes
    let _repo_guard = match (fusion_tier, &repo) {
        (Some(_), Some(root)) => match RepoGuard::take(sh, root) {
            Some(g) => Some(g),
            None => {
                say("◆ another reviewed turn is running in this repository: this turn runs without review");
                fusion_tier = None;
                None
            }
        },
        _ => None,
    };
    let start = if in_git { snapshot::take(cwd).ok() } else { None };
    if let Some(d) = exec::GitDiffer::start(cwd) {
        lock(tr).set_differ(Box::new(d));
    }
    // the agents that failed on this message: it goes to another one while nothing was done yet
    let mut out_of_play: Vec<AgentKind> = vec![];
    let mut first_failure: Option<PassOut> = None;
    let (decision, main, told, handed) = loop {
        let input = fusion::Input { exclude: out_of_play.clone(), ..convo.clone() };
        let routed = exec::route_with_images(&sh.cfg, cwd, request, &pick, effort.as_deref(), holder.clone(), !images.is_empty(), input);
        let (decision, notes) = match (routed, first_failure.take()) {
            (Ok(r), _) => r,
            // nobody else can take it: the turn ends with the failure itself
            (Err(e), Some(f)) => {
                debug_log(sh, &format!("no failover: {e}"));
                report_unanswered(tr, run, send);
                say("✗ no other agent can take this message now");
                finish("failed", f.error.as_deref());
                return;
            }
            (Err(e), None) => {
                say(&format!("✗ routing failed: {e}"));
                finish("failed", Some(&e));
                return;
            }
        };
        let kind = decision.profile.agent;
        // the route and its reason go to the log; the client shows the routed model in its status line
        debug_log(sh, &format!("route: {}", exec::route_line(&decision)));
        let cat = (sh.cfg.routing.catalog != "off").then(|| crate::catalog::load(&sh.cfg, false));
        let from = model.clone().unwrap_or_else(|| format!("miso-{}", Tier::from_config(&sh.cfg.routing)));
        send(lock(tr).routed(&from, &super::models::route_label_with(cat.as_ref(), &decision.profile, decision.continuity.as_ref())));
        // the router's notes (signals, quota remarks) are for the log, not for the conversation
        for n in notes {
            debug_log(sh, &format!("route note: {n}"));
        }
        if kind == AgentKind::Acp {
            finish("failed", Some("ACP agents are not supported by miso serve yet"));
            return;
        }
        if let Some(failed) = out_of_play.last() {
            say(&format!("◆ {} takes over from {}, with the conversation", decision.profile.id, agent_name(*failed)));
        }
        // images: part of the input for the agents that take them, the path of Miso's copy for agy
        let (main_prompt, main_images) = exec::with_images(kind, request, images);
        // the turns another agent answered since this one's last (all of them when it is new here)
        let resume = lock(&sh.threads).get(id).and_then(|t| t.sessions[kind as usize].clone());
        let Told { prompt: main_prompt, known: told, handoff: handed } =
            past.tell(sh, id, kind, past.seen[kind as usize], resume.is_some(), &main_prompt);
        let level = sh.cfg.chat.permissions.clone();
        if let Some(w) = adapters::profile_permission_warning(&sh.cfg, &decision.profile, &level) {
            let first = lock(&sh.threads).get_mut(id).map(|t| !std::mem::replace(&mut t.warned[kind as usize], true)).unwrap_or(false);
            if first {
                say(&format!("⚠ {w}"));
            }
        }
        let profile = exec::headless_profile(&sh.cfg, &decision.profile);
        lock(&sh.usage).agent = Some((kind, decision.profile.model.clone()));
        let mut seen_text = false;
        let mut rec = super::live::Recorder::start(&sh.state_dir, id, past.kept, "main", "main", kind, decision.profile.model.as_deref());
        let main = run_pass(&sh.cfg, &profile, &main_prompt, main_images, resume.as_deref(), cwd, run, &mut |ev| {
            rec.on_event(ev);
            seen_text |= matches!(ev, Event::Text(_) | Event::TextDelta(_));
            match ev {
                Event::Result { final_text: Some(t), .. } if !seen_text => send(lock(tr).event(Event::Text(t.clone()))),
                Event::RateLimits(w) => {
                    lock(&sh.usage).events.insert(kind as usize, w.clone());
                }
                ev => forward(sh, tr, run, tx, send, ev.clone()),
            }
        });
        rec.finish(main.status == Status::Finished);
        // the CLI is gone: what it spawned is over too
        let turn = lock(tr).turn_id.clone();
        sh.children.end_turn(&turn, turn_status(main.status));
        let stopped = run.interrupt.load(std::sync::atomic::Ordering::SeqCst);
        let why = main.failure.as_ref().filter(|_| !stopped).map(|f| f.kind);
        // (messages sent meanwhile are the user's to send again: another agent never saw them)
        let touched = main.acted || run.has_unanswered() || changed_since(cwd, start.as_deref());
        match why.map(|k| (k, failover_action(k, usize::from(touched), tier.is_none(), out_of_play.len() >= FAILOVERS_MAX))) {
            Some((k, FailoverAction::Auto)) => {
                record_main(&project, &decision, tier.unwrap_or(Tier::from_config(&sh.cfg.routing)), request, &main, handed, &out_of_play);
                send(lock(tr).flush());
                let hint = if k == FailKind::Auth { ": log in to it, then `miso doctor` puts it back at once" } else { "" };
                say(&format!("⚠ {} cannot answer ({k}){hint}", agent_name(kind)));
                out_of_play.push(kind);
                first_failure = Some(main);
                continue;
            }
            // something was done: only the user can say whether to go on from there
            Some((k @ (FailKind::RateLimit | FailKind::Auth), FailoverAction::Offer)) if tier.is_some() => {
                say(&format!(
                    "⚠ {} stopped ({k}) after it had started to work: what it did is still there. Say \"continue\" and another agent goes on with the conversation",
                    agent_name(kind)
                ));
            }
            _ => {}
        }
        break (decision, main, told, handed);
    };
    let kind = decision.profile.agent;
    // what the user says from here on waits for the next turn: a reviewer is never influenced by it
    if fusion_tier.is_some() {
        run.set_review(true);
    }
    report_unanswered(tr, run, send);
    if let Some(t) = lock(&sh.threads).get_mut(id) {
        if let Some(s) = &main.session {
            t.sessions[kind as usize] = Some(s.clone());
        }
        t.seen[kind as usize] = if took_in(&main) && told { past.turns.len() + 1 } else { past.seen[kind as usize] };
        t.note_context(kind, main.context, main.window);
        // a turn stopped before its first call leaves the context as it was
        let as_before = t.ctx_tokens.filter(|_| t.holder == Some(kind) && main.usage.input_tokens.is_none());
        t.ctx_tokens = main.context.or(as_before);
        t.holder = Some(kind);
        t.last_profile = Some(decision.profile.id.clone());
    }
    let task_id =
        record_main(&project, &decision, tier.unwrap_or(Tier::from_config(&sh.cfg.routing)), request, &main, handed, &out_of_play);
    let mut status = turn_status(main.status);
    let mut err = main.error.clone();
    // the request is quoted in the prompt of the other passes: it says that images go with it
    let review_request =
        if images.is_empty() { request.to_string() } else { format!("{request}\n({} image(s) attached by the user)", images.len()) };
    // the kind and the risk of what the user asked, in the light of what came before
    let sig = fusion::signals::signals_after(request, 0, &before);
    if let (Some(t), Status::Finished, false) = (fusion_tier, main.status, run.interrupt.load(std::sync::atomic::Ordering::SeqCst)) {
        match &start {
            None => say("◆ review skipped: not a git repository, nothing to read the change from"),
            Some(start) => {
                let r = review(
                    sh,
                    id,
                    tr,
                    &review_request,
                    &sig,
                    images,
                    cwd,
                    run,
                    send,
                    tx,
                    &decision,
                    t,
                    start,
                    &main,
                    task_id.as_deref(),
                    &project,
                    &past,
                );
                if r.interrupted {
                    status = "interrupted";
                    err = None;
                }
            }
        }
    }
    finish(status, err.as_deref());
}

struct Reviewed {
    interrupted: bool,
}

/// The review of a turn that finished at a fusion tier.
#[allow(clippy::too_many_arguments)]
fn review(
    sh: &Arc<Shared>,
    thread: &str,
    tr: &Mutex<Translator>,
    request: &str,
    sig: &fusion::signals::Signals,
    images: &[adapters::image::Image],
    cwd: &Path,
    run: &Arc<exec::Running>,
    send: &Out<'_>,
    tx: &Sender<Value>,
    decision: &Decision,
    tier: Tier,
    start: &str,
    main: &PassOut,
    task_id: Option<&str>,
    project: &str,
    past: &Past,
) -> Reviewed {
    let cfg = &sh.cfg;
    let say = |text: &str| send(lock(tr).say(text, "commentary"));
    let end = match snapshot::take(cwd) {
        Ok(e) => e,
        Err(e) => {
            say(&format!("◆ review skipped: no snapshot of the result ({})", adapters::short(&e, 200)));
            return Reviewed { interrupted: false };
        }
    };
    let learned = if cfg.routing.learn { crate::load_learned() } else { None };
    let plan = match headless::plan_review(cfg, cwd, tier, sig, decision, start, &end, learned.as_ref()) {
        Ok(p) => p,
        Err(e) => {
            say(&format!("◆ review skipped: {}", adapters::short(&e, 200)));
            return Reviewed { interrupted: false };
        }
    };
    let who = |p: &Option<Profile>| p.as_ref().map_or("none".to_string(), |p| p.id.clone());
    let roles_text = match plan.pattern {
        Pattern::Cascade => format!(" · judge {}, escalate {}", who(&plan.team.judge), who(&plan.team.escalate)),
        Pattern::Critique => format!(" · critics {}", plan.team.critics.iter().map(|p| p.id.as_str()).collect::<Vec<_>>().join(", ")),
        Pattern::Single => String::new(),
    };
    say(&format!("◆ {} · {} — {}{roles_text}", tier.label(), plan.pattern, plan.reason));
    let (rule, fallback, skipped) = (plan.rule.clone(), plan.fallback.clone(), plan.skipped_reviewers.clone());
    if let Some(tid) = task_id {
        Store::annotate(&sessions::default_dir(), tid, |t| {
            t.pattern_rule = Some(rule);
            t.fallback = fallback;
            t.skipped_reviewers = skipped;
        });
    }
    if plan.pattern == Pattern::Single {
        return Reviewed { interrupted: false };
    }
    let chain_id = sessions::new_id();
    if let Some(tid) = task_id {
        let (pattern, cid) = (plan.pattern.to_string(), chain_id.clone());
        Store::annotate(&sessions::default_dir(), tid, |t| {
            t.pattern = Some(pattern);
            t.chain_id = Some(cid);
        });
    }
    let kind = sig.kind.to_string();
    let runner = ServeRunner {
        sh,
        thread,
        cwd,
        run,
        tr,
        send,
        tx,
        rec: RecordCtx { project, tier, pattern: plan.pattern, chain_id: &chain_id, kind: &kind },
        draft_start: start,
        draft_end: &end,
        main_paths: guard::written_paths(&main.tools, &snapshot::root(cwd).unwrap_or_else(|| cwd.to_path_buf()), cwd).into_iter().collect(),
        past,
        images,
        pass_seq: std::sync::atomic::AtomicUsize::new(0),
    };
    let ctx = headless::Ctx {
        task: request,
        diff: &plan.diff,
        stat: &plan.stat,
        diff_chars: cfg.routing.review_diff_chars,
        limits: Limits { max_passes: cfg.routing.max_passes_for(tier), review_rounds: cfg.routing.review_rounds },
        parallel_critics: cfg.routing.parallel_critics,
        main_session: main.session.clone(),
    };
    let driven = headless::drive(plan.pattern, &plan.team, &decision.profile, &ctx, &runner);
    // the put-back was said when it happened
    for n in driven.notes.iter().filter(|n| !n.starts_with("rejected draft put back") && !n.starts_with("rejected draft partly put back")) {
        say(&format!("◆ {n}"));
    }
    if let Some(text) = rejection_text(&driven.passes, driven.restored) {
        send(lock(tr).judge_rejected(&text));
    }
    if driven.restored {
        let files: Vec<String> = snapshot::files_between(cwd, start, &end)
            .map(|f| f.into_iter().filter(|(s, p)| *s != 'D' && runner.main_paths.contains(p)).map(|(_, p)| p).collect())
            .unwrap_or_default();
        let d = headless::DraftSnapshot { start: start.to_string(), end: end.clone(), files };
        let what = if driven.left.is_empty() { "the rejected draft was put back" } else { "the rejected draft's own files were put back" };
        say(&format!("↩ {what}; {}", d.recovery_text()));
    }
    if driven.unresolved && !driven.interrupted {
        say("◆ actionable issues remain after the review");
    }
    let mut passes = vec![];
    passes.extend(driven.passes.iter().cloned());
    say(&fusion_summary(tier, plan.pattern, &decision.profile.id, &passes, driven.restored, !driven.left.is_empty()));
    Reviewed { interrupted: driven.interrupted || run.interrupt.load(std::sync::atomic::Ordering::SeqCst) }
}

/// What the client's notification says when a reviewer (judge or critic) rejected the draft.
fn rejection_text(passes: &[PassJson], restored: bool) -> Option<String> {
    let p = passes.iter().find(|p| p.verdict.as_deref() == Some("reject"))?;
    let what = if restored { "rejected the draft; it was put back" } else { "rejected the draft" };
    Some(format!("{} ({}) {what}", p.role, p.profile))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fusion::verdict::{Issue, Severity};

    fn pass(role: &str, who: &str, status: &str, verdict: Option<&str>, issues: Vec<Issue>) -> PassJson {
        PassJson {
            role: role.into(),
            profile: who.into(),
            status: status.into(),
            verdict: verdict.map(String::from),
            issues,
            usage: Usage::default(),
            duration_ms: 0,
        }
    }

    fn issue(sev: Severity, file: &str, msg: &str) -> Issue {
        Issue { severity: sev, file: Some(file.into()), line: Some(3), message: msg.into() }
    }

    #[test]
    fn only_a_rejecting_reviewer_makes_a_notification() {
        let accepted = vec![pass("judge", "opus", "done", Some("accept"), vec![])];
        assert_eq!(rejection_text(&accepted, false), None);
        let rejected = vec![pass("critic", "haiku", "done", Some("revise"), vec![]), pass("judge", "opus", "done", Some("reject"), vec![])];
        assert_eq!(rejection_text(&rejected, true).as_deref(), Some("judge (opus) rejected the draft; it was put back"));
        assert_eq!(rejection_text(&rejected, false).as_deref(), Some("judge (opus) rejected the draft"));
    }

    #[test]
    fn verdict_lines_name_the_reviewer_the_verdict_and_the_worst_severity() {
        let p = pass(
            "judge",
            "codex-default",
            "finished",
            Some("revise"),
            vec![issue(Severity::Medium, "a.rs", "x"), issue(Severity::High, "b.rs", "y")],
        );
        assert_eq!(verdict_line("judge", "codex-default", &p), "◇ judge codex-default: revise · 2 issues (high)");
        let ok = pass("judge", "j", "finished", Some("accept"), vec![]);
        assert_eq!(verdict_line("judge", "j", &ok), "◇ judge j: accept · 0 issues");
        assert!(verdict_line("critic", "c", &pass("critic", "c", "failed", None, vec![])).ends_with("failed"));
        assert!(issue_lines(&p).contains("- [high] b.rs:3 y"));
    }

    #[test]
    fn the_summary_follows_the_chat_wording() {
        let reject = pass("judge", "claude-sonnet", "finished", Some("reject"), vec![issue(Severity::High, "a", "m")]);
        let esc = pass("escalate", "claude-opus", "finished", None, vec![]);
        assert_eq!(
            fusion_summary(Tier::High, Pattern::Cascade, "codex-mini", &[reject, esc], true, false),
            "◆ fusion·high · cascade · codex-mini → judge claude-sonnet reject (1 issue) → draft put back → escalated to claude-opus"
        );
        let rej = pass("judge", "j", "finished", Some("reject"), vec![issue(Severity::High, "a", "m")]);
        assert!(
            fusion_summary(Tier::High, Pattern::Cascade, "m", std::slice::from_ref(&rej), true, true).contains("→ draft partly put back")
        );
        assert!(fusion_summary(Tier::High, Pattern::Cascade, "m", &[rej], false, true).contains("→ draft not put back"));
        let acc = pass("judge", "j", "finished", Some("accept"), vec![]);
        assert_eq!(fusion_summary(Tier::Max, Pattern::Cascade, "m", &[acc], false, false), "◆ fusion·max · cascade · m → judge j ✓ accept");
        let c1 = pass("critic", "a", "finished", Some("accept"), vec![]);
        let c2 = pass("critic", "b", "finished", Some("revise"), vec![issue(Severity::Low, "f", "m")]);
        let rev = pass("revise", "m", "finished", None, vec![]);
        assert_eq!(
            fusion_summary(Tier::Max, Pattern::Critique, "m", &[c1, c2, rev], false, false),
            "◆ fusion·max · critique · m → critics a ✓ accept, b revise (1 issue) → revised by m"
        );
    }
}
