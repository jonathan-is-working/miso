//! Selection policy: manual choice, single candidate, one small LLM call,
//! or the reference configuration. The LLM advises, this code decides.

use crate::registry::{self, AgentKind, Config, Profile, SelectorAgent, SelectorConfig};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum Source {
    Manual,
    SingleCandidate,
    /// A configured `[[rule]]` matched; the reason names it.
    Rule,
    /// Only one agent is above the quota threshold; the reason says so.
    Quota,
    Llm,
    /// Reference configuration used; detail = why.
    Fallback(String),
    /// Same configuration as the previous message ("continue", "ok"…): no selector call.
    #[serde(rename = "continue")]
    Continue,
}

impl Source {
    pub fn describe(&self) -> String {
        match self {
            Source::Manual => "manual choice (no selector call)".into(),
            Source::SingleCandidate => "single admissible candidate (no selector call)".into(),
            Source::Rule => "configured rule (no selector call)".into(),
            Source::Quota => "quota dominance (no selector call)".into(),
            Source::Llm => "LLM selector (1 call)".into(),
            Source::Fallback(_) => "reference configuration (fallback)".into(),
            Source::Continue => "same configuration as the previous message (no selector call)".into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LlmUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
}

pub struct LlmReply {
    pub text: String,
    pub usage: Option<LlmUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Decision {
    pub profile: Profile,
    pub source: Source,
    pub reason: String,
    pub selector_usage: Option<LlmUsage>,
    /// Whether the small LLM was actually called (even if its answer was rejected).
    pub selector_called: bool,
    /// The selector found the answer worth a review pass (fusion tiers only; eco never sets it).
    #[serde(default)]
    pub review_worth: bool,
    /// The fusion table rule that set the class this turn required (fusion tiers only).
    #[serde(default)]
    pub class_rule: Option<String>,
    /// The continuity step's outcome when a conversation had a holder (fusion tiers only).
    #[serde(default)]
    pub continuity: Option<crate::fusion::continuity::Record>,
}

#[derive(Debug, Default, Clone)]
pub struct ManualChoice {
    pub profile: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl ManualChoice {
    pub fn is_set(&self) -> bool {
        self.profile.is_some() || self.agent.is_some() || self.model.is_some() || self.effort.is_some()
    }
}

/// Explicit user choice. Never calls the selector; never substitutes silently.
pub fn resolve_manual(cfg: &Config, choice: &ManualChoice, exe_available: &dyn Fn(AgentKind) -> bool) -> Result<Decision, String> {
    let profile = if let Some(id) = &choice.profile {
        if choice.agent.is_some() || choice.model.is_some() || choice.effort.is_some() {
            return Err("--profile cannot be combined with --agent/--model/--effort".into());
        }
        let p = cfg.profile(id).ok_or_else(|| {
            let ids: Vec<_> = cfg.profiles.iter().map(|p| p.id.as_str()).collect();
            format!("unknown profile \"{id}\" (profiles: {})", ids.join(", "))
        })?;
        if !p.enabled {
            return Err(format!("profile \"{id}\" is disabled in the configuration"));
        }
        p.clone()
    } else {
        let agent_s = choice.agent.as_deref().ok_or("--model/--effort require --agent (or use --profile)")?;
        let acp = agent_s.strip_prefix("acp:").map(String::from);
        if let Some(n) = &acp {
            if cfg.acp_agent(n).is_none() {
                return Err(format!("no [[acp]] named \"{n}\" in the configuration"));
            }
        }
        let agent = if acp.is_some() {
            AgentKind::Acp
        } else {
            AgentKind::parse(agent_s)
                .filter(|a| *a != AgentKind::Acp)
                .ok_or_else(|| format!("unknown agent \"{agent_s}\" (claude | codex | antigravity/agy | acp:<name>)"))?
        };
        if let Some(e) = &choice.effort {
            registry::validate_effort(agent, e)?;
        }
        if let Some(m) = &choice.model {
            if m.trim().is_empty() || m.starts_with('-') {
                return Err(format!("invalid model \"{m}\""));
            }
        }
        let matches: Vec<&Profile> = cfg
            .profiles
            .iter()
            .filter(|p| p.enabled && p.agent == agent && p.acp == acp)
            // an ACP agent's "default model" is a profile without a model, never another one's
            .filter(|p| (choice.model.is_none() && agent != AgentKind::Acp) || p.model == choice.model)
            .filter(|p| choice.effort.is_none() || p.effort == choice.effort)
            .collect();
        match matches.len() {
            1 => matches[0].clone(),
            _ if agent == AgentKind::Acp && !matches.is_empty() => matches[0].clone(),
            0 => Profile {
                // Explicit ad-hoc triplet: passed as-is to the CLI, availability unverified.
                id: format!(
                    "manual:{}/{}/{}",
                    acp.as_ref().map_or(agent.to_string(), |n| format!("acp:{n}")),
                    choice.model.as_deref().unwrap_or("default"),
                    choice.effort.as_deref().unwrap_or("default")
                ),
                agent,
                acp,
                mode: None,
                model: choice.model.clone(),
                effort: choice.effort.clone(),
                enabled: true,
                strengths: vec![],
                notes: None,
                cost_tier: None,
                class: crate::fusion::Class::Balanced,
                class_defaulted: false,
                roles: vec![],
                extra_args: vec![],
            },
            _ => {
                let ids: Vec<_> = matches.iter().map(|p| p.id.as_str()).collect();
                return Err(format!("several profiles match ({}): give --model/--effort or --profile", ids.join(", ")));
            }
        }
    };
    let found = if profile.agent == AgentKind::Acp {
        registry::resolve_exe(&cfg.exe_for(&profile)).is_some()
    } else {
        exe_available(profile.agent)
    };
    if !found {
        return Err(format!("executable \"{}\" for {} not found", cfg.exe_for(&profile), profile.agent_name()));
    }
    Ok(Decision {
        profile,
        source: Source::Manual,
        reason: "explicitly requested configuration".into(),
        selector_usage: None,
        selector_called: false,
        review_worth: false,
        class_rule: None,
        continuity: None,
    })
}

pub type LlmFn<'a> = &'a dyn Fn(&str, &str) -> Result<LlmReply, String>;

/// Automatic selection among admissible candidates. At most one LLM call.
pub fn select_auto(
    cfg: &Config,
    admissible: &[&Profile],
    request: &str,
    project_summary: &str,
    llm: Option<LlmFn>,
    quota: &dyn Fn(&Profile) -> Option<String>,
    // fraction left (0..1) in the tightest quota window, None when unknown
    quota_left: &dyn Fn(&Profile) -> Option<f64>,
) -> Result<Decision, String> {
    if admissible.is_empty() {
        return Err("no admissible configuration (see `miso profiles`)".into());
    }
    // one candidate, and no reasoning effort to choose for it (a `/lock` leaves the effort)
    if admissible.len() == 1 && cfg.efforts.get(&admissible[0].id).is_none_or(|l| l.len() < 2) {
        return Ok(Decision {
            profile: admissible[0].clone(),
            source: Source::SingleCandidate,
            reason: "only admissible configuration".into(),
            selector_usage: None,
            selector_called: false,
            review_worth: false,
            class_rule: None,
            continuity: None,
        });
    }
    if let Some(d) = resolve_local(cfg, admissible, request, quota_left) {
        return Ok(d);
    }
    let Some(llm) = llm else {
        return fallback_decision(cfg, admissible, "LLM selector not configured or API key missing".into(), None);
    };
    let (system, user) = build_prompt(cfg, admissible, request, project_summary, quota);
    ask(cfg, admissible, llm, &system, &user)
}

/// Final choice among the candidates the fusion policy left: no rule, no quota dominance
/// (the policy did both); one candidate is the answer, otherwise one selector call.
pub fn select_fusion(
    cfg: &Config,
    admissible: &[&Profile],
    request: &str,
    project_summary: &str,
    llm: Option<LlmFn>,
    quota: &dyn Fn(&Profile) -> Option<String>,
    fx: &FusionPrompt,
) -> Result<Decision, String> {
    if admissible.is_empty() {
        return Err("no admissible configuration (see `miso profiles`)".into());
    }
    if admissible.len() == 1 && cfg.efforts.get(&admissible[0].id).is_none_or(|l| l.len() < 2) {
        return Ok(local(admissible[0], Source::SingleCandidate, "only configuration left after the capability filter".into()));
    }
    let Some(llm) = llm else {
        return fallback_decision(cfg, admissible, "LLM selector not configured or API key missing".into(), None);
    };
    let (system, user) = build_prompt_fusion(cfg, admissible, request, project_summary, quota, fx);
    ask(cfg, admissible, llm, &system, &user)
}

fn fallback_decision(cfg: &Config, admissible: &[&Profile], why: String, usage: Option<LlmUsage>) -> Result<Decision, String> {
    match admissible.iter().find(|p| p.id == cfg.reference) {
        Some(p) => Ok(Decision {
            profile: (*p).clone(),
            reason: why.clone(),
            source: Source::Fallback(why),
            selector_usage: usage,
            selector_called: false,
            review_worth: false,
            class_rule: None,
            continuity: None,
        }),
        None => Err(format!("{why}; and the reference configuration \"{}\" is not admissible", cfg.reference)),
    }
}

/// One selector call and the validation of its answer (reference configuration on failure).
fn ask(cfg: &Config, admissible: &[&Profile], llm: LlmFn, system: &str, user: &str) -> Result<Decision, String> {
    let fallback = |why: String, usage: Option<LlmUsage>| fallback_decision(cfg, admissible, why, usage);
    let called = |d: Result<Decision, String>| d.map(|d| Decision { selector_called: true, ..d });
    let reply = match llm(system, user) {
        Ok(r) => r,
        Err(e) => return called(fallback(format!("selector failed ({e})"), None)),
    };
    called(match parse_reply(&reply.text, admissible) {
        Ok(Parsed { id, reason, effort, review_worth }) => {
            let p = admissible.iter().find(|p| p.id == id).expect("validated id");
            let mut profile = (*p).clone();
            // the selector may tune the reasoning effort among those the model accepts
            if let Some(e) = effort.filter(|e| cfg.efforts.get(&p.id).is_some_and(|l| l.contains(e))) {
                profile.effort = Some(e);
            }
            Ok(Decision {
                profile,
                source: Source::Llm,
                reason,
                selector_usage: reply.usage,
                selector_called: true,
                review_worth,
                class_rule: None,
                continuity: None,
            })
        }
        Err(why) => fallback(why, reply.usage),
    })
}

fn local(profile: &Profile, source: Source, reason: String) -> Decision {
    Decision {
        profile: profile.clone(),
        source,
        reason,
        selector_usage: None,
        selector_called: false,
        review_worth: false,
        class_rule: None,
        continuity: None,
    }
}

/// The first `[[rule]]` whose text appears in the request and whose profile is admissible.
pub fn resolve_rule(cfg: &Config, admissible: &[&Profile], request: &str) -> Option<Decision> {
    let lower = request.to_lowercase();
    for r in &cfg.rules {
        let Some(hit) = r.contains.iter().find(|c| !c.trim().is_empty() && lower.contains(&c.to_lowercase())) else {
            continue;
        };
        if let Some(p) = admissible.iter().find(|p| p.id == r.profile) {
            return Some(local(p, Source::Rule, format!("rule: contains \"{}\"", clean(hit, 40))));
        }
    }
    None
}

/// Deterministic stage between admissibility and the LLM: first matching rule whose profile is
/// admissible, then quota dominance. None = ask the LLM.
pub fn resolve_local(
    cfg: &Config,
    admissible: &[&Profile],
    request: &str,
    quota_left: &dyn Fn(&Profile) -> Option<f64>,
) -> Option<Decision> {
    if let Some(d) = resolve_rule(cfg, admissible, request) {
        return Some(d);
    }
    // Quota dominance needs a known quota everywhere: an unknown one could be the better pick.
    let threshold = cfg.avoid_below_pct / 100.0;
    if admissible.len() < 2 {
        return None;
    }
    let mut above = None;
    let mut n = 0;
    for p in admissible {
        let left = quota_left(p)?;
        if left >= threshold {
            n += 1;
            above = Some(*p);
        }
    }
    match (n, above) {
        (1, Some(p)) => Some(local(p, Source::Quota, format!("only agent with quota above {:.0}%", cfg.avoid_below_pct))),
        _ => None,
    }
}

#[derive(Deserialize)]
struct SelectorOutput {
    selected_config_id: String,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    uncertain: bool,
    /// Fusion tiers: the answer is worth a review pass.
    #[serde(default)]
    review_worth: bool,
}

/// A validated selector reply.
#[derive(Debug, PartialEq)]
pub struct Parsed {
    pub id: String,
    pub reason: String,
    pub effort: Option<String>,
    pub review_worth: bool,
}

/// Validate the selector's JSON. Err(explanation) → caller falls back.
pub fn parse_reply(text: &str, admissible: &[&Profile]) -> Result<Parsed, String> {
    let start = text.find('{');
    let end = text.rfind('}');
    let json = match (start, end) {
        (Some(s), Some(e)) if e > s => &text[s..=e],
        _ => return Err("selector reply is not JSON".into()),
    };
    let out: SelectorOutput = serde_json::from_str(json).map_err(|_| "invalid selector JSON".to_string())?;
    if !admissible.iter().any(|p| p.id == out.selected_config_id) {
        return Err(format!("the selector proposed \"{}\", which is not an admissible candidate", clean(&out.selected_config_id, 60)));
    }
    if out.uncertain {
        return Err(format!("selector uncertain (proposed {}: {})", out.selected_config_id, clean(&out.reason, 160)));
    }
    let reason = clean(&out.reason, 240);
    let effort = out.effort.map(|e| clean(&e, 20).to_lowercase()).filter(|e| !e.is_empty());
    Ok(Parsed {
        id: out.selected_config_id,
        reason: if reason.is_empty() { "(no reason given)".into() } else { reason },
        effort,
        review_worth: out.review_worth,
    })
}

/// Strip control characters and truncate text coming from the LLM before display.
pub fn clean(s: &str, max: usize) -> String {
    let s: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let s = s.trim();
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max).collect::<String>())
    } else {
        s.to_string()
    }
}

pub fn build_prompt(
    cfg: &Config,
    admissible: &[&Profile],
    request: &str,
    project_summary: &str,
    quota: &dyn Fn(&Profile) -> Option<String>,
) -> (String, String) {
    build_prompt_inner(cfg, admissible, request, project_summary, quota, None)
}

/// What the fusion prompt adds to the eco one.
pub struct FusionPrompt<'a> {
    /// `Signals::line()`.
    pub signals: String,
    pub required: crate::fusion::Class,
    /// Previous exchanges, oldest first (the newest 3 are shown).
    pub exchanges: &'a [crate::fusion::Exchange],
}

/// Selector prompt of the fusion tiers: the eco prompt, plus the signals, the class the task
/// needs, each candidate's class and a summary of the latest exchanges.
pub fn build_prompt_fusion(
    cfg: &Config,
    admissible: &[&Profile],
    request: &str,
    project_summary: &str,
    quota: &dyn Fn(&Profile) -> Option<String>,
    fx: &FusionPrompt,
) -> (String, String) {
    build_prompt_inner(cfg, admissible, request, project_summary, quota, Some(fx))
}

fn build_prompt_inner(
    cfg: &Config,
    admissible: &[&Profile],
    request: &str,
    project_summary: &str,
    quota: &dyn Fn(&Profile) -> Option<String>,
    fx: Option<&FusionPrompt>,
) -> (String, String) {
    let mut system = "You route a software-development request to ONE coding-agent configuration \
(agent CLI, model, effort). The user has a subscription to each agent, each with its own quota. \
Goal: get the task done well while spreading usage so no agent runs out. Size the configuration \
to the request: a greeting, a question or a small edit does not need the strongest model or a \
high effort; reserve strong models and high effort for hard, long or risky work. Among options \
able to do the task, prefer the one whose agent has the most quota left, and avoid agents low on \
quota (under ~20% in a window) unless only they fit. Model families: Fable > Opus > Sonnet > \
Haiku for Claude; agy models share the quota group shown. Do not invent capabilities beyond what \
is listed. When a candidate lists efforts, also pick the reasoning effort the request needs \
(low for trivial, higher only for hard work; it trades quota and speed for depth). \
Reply with ONE JSON object and nothing else: {\"selected_config_id\": <one listed id>, \
\"effort\": <one of that candidate's efforts, or null to keep its current one>, \
\"reason\": <max 25 words, in English>, \"uncertain\": <true if the listed \
information is insufficient to prefer an option over the reference>}."
        .to_string();
    if fx.is_some() {
        system.push_str(
            " Fusion mode: every listed candidate already has the capability class the task needs, \
and quota is a constraint, not the goal: choose the configuration that does the task best, using \
the signals and the latest exchanges. Add \"review_worth\": <true when the answer would deserve an \
independent review because it is risky, wide or hard to verify, else false> to the JSON object.",
        );
    }
    let mut user = String::new();
    user.push_str("Request:\n");
    user.push_str(&truncate(request, 4000));
    if let Some(fx) = fx {
        user.push_str(&format!("\n\nSignals: {}\nRequired class: {}", fx.signals, fx.required));
        let recent = &fx.exchanges[fx.exchanges.len().saturating_sub(3)..];
        if !recent.is_empty() {
            user.push_str("\n\nLatest exchanges (oldest first):\n");
            for e in recent {
                let files = if e.files.is_empty() { "none".to_string() } else { e.files.join(", ") };
                user.push_str(&format!(
                    "- user: {}\n  reply: {}\n  files touched: {}\n",
                    clean(&e.user, 300),
                    clean(&e.reply, 300),
                    clean(&files, 300)
                ));
            }
        }
    }
    user.push_str("\n\nProject: ");
    user.push_str(project_summary);
    user.push_str("\n\nCandidates (strengths/notes are declared by the user; cost_tier is an estimate):\n");
    for p in admissible {
        user.push_str(&format!(
            "- id={}; agent={}; model={}; effort={}",
            p.id,
            p.agent,
            p.model.as_deref().unwrap_or("cli-default"),
            p.effort.as_deref().unwrap_or("cli-default")
        ));
        if !p.strengths.is_empty() {
            user.push_str(&format!("; strengths={}", p.strengths.join(", ")));
        }
        if let Some(n) = &p.notes {
            user.push_str(&format!("; notes={}", truncate(n, 200)));
        }
        if let Some(l) = cfg.efforts.get(&p.id) {
            user.push_str(&format!("; efforts={}", l.join("|")));
        }
        if fx.is_some() {
            user.push_str(&format!("; class={}", p.class));
        }
        user.push_str(&format!("; cost_tier={}", p.cost_tier.as_deref().unwrap_or("unknown")));
        user.push_str(&format!("; quota_left={}\n", quota(p).unwrap_or_else(|| "unknown".into())));
    }
    user.push_str(&format!("Reference configuration: {}\n", cfg.reference));
    (system, user)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        format!("{}…[truncated]", s.chars().take(max).collect::<String>())
    } else {
        s.to_string()
    }
}

/// Ask one installed agent CLI (its own login, no API key) in print mode: no tools, no
/// saved session, neutral cwd (temp dir), prompt on stdin when the CLI supports it.
pub fn call_cli(exe: &std::path::Path, a: &SelectorAgent, timeout_secs: u64, system: &str, user: &str) -> Result<LlmReply, String> {
    let (mut cmd, stdin_text) = build_cli_command(exe, a, system, user)?;
    cmd.current_dir(std::env::temp_dir());
    let o = crate::proc::run_with_timeout(&mut cmd, stdin_text.as_deref(), Duration::from_secs(timeout_secs))
        .map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
    if o.timed_out {
        return Err(format!("timed out after {timeout_secs} s"));
    }
    if !o.success() {
        let why = clean(o.stderr.lines().last().unwrap_or(""), 120);
        return Err(if why.is_empty() { format!("exit code {}", o.code()) } else { format!("exit code {}: {why}", o.code()) });
    }
    let out = o.stdout;
    parse_cli_reply(a.agent, &out)
}

/// The command to run for a selector call, and the text to write on its stdin.
fn build_cli_command(
    exe: &std::path::Path,
    a: &SelectorAgent,
    system: &str,
    user: &str,
) -> Result<(std::process::Command, Option<String>), String> {
    use std::process::Command;
    let mut cmd = Command::new(exe);
    let stdin_text;
    match a.agent {
        AgentKind::Claude => {
            cmd.args(["-p", "--output-format", "json", "--tools", "", "--no-session-persistence", "--strict-mcp-config"]);
            cmd.args(["--disable-slash-commands", "--system-prompt", system]);
            if let Some(m) = &a.model {
                cmd.args(["--model", m]);
            }
            if let Some(e) = &a.effort {
                cmd.args(["--effort", e]);
            }
            stdin_text = Some(user.to_string());
        }
        AgentKind::Antigravity => {
            // the prompt goes on stdin (one NDJSON message): no argv size limit, not visible in `ps`
            cmd.args(["--input-format", "stream-json", "--output-format", "stream-json", "--disable-slash-commands"]);
            stdin_text = Some(format!("{}\n", serde_json::json!({"event": "user", "message": {"content": format!("{system}\n\n{user}")}})));
            if let Some(m) = &a.model {
                cmd.arg(format!("--model={m}"));
            }
            if let Some(e) = &a.effort {
                cmd.arg(format!("--effort={e}"));
            }
        }
        AgentKind::Codex => {
            cmd.args(["exec", "--json", "--ephemeral", "--skip-git-repo-check", "--sandbox", "read-only"]);
            if let Some(m) = &a.model {
                cmd.args(["-m", m]);
            }
            if let Some(e) = &a.effort {
                cmd.args(["-c", &format!("model_reasoning_effort=\"{e}\"")]);
            }
            cmd.arg("-");
            stdin_text = Some(format!("{system}\n\n{user}"));
        }
        AgentKind::Acp => return Err("an ACP agent cannot be the selector".into()),
    }
    Ok((cmd, stdin_text))
}

/// Extract the answer and token usage from a CLI's print-mode output. Cost is not
/// reported: the call is covered by the subscription.
pub fn parse_cli_reply(agent: AgentKind, out: &str) -> Result<LlmReply, String> {
    let usage = |i: Option<u64>, o: Option<u64>| i.map(|i| LlmUsage { input_tokens: i, output_tokens: o.unwrap_or(0), cost_usd: None });
    match agent {
        AgentKind::Claude => {
            let v: serde_json::Value = serde_json::from_str(out.trim()).map_err(|_| "unreadable claude output".to_string())?;
            if v["is_error"].as_bool() == Some(true) {
                return Err(format!("claude: {}", clean(v["result"].as_str().unwrap_or("error"), 120)));
            }
            let u = &v["usage"];
            let input = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"]
                .iter()
                .map(|k| u[*k].as_u64())
                .try_fold(0u64, |acc, x| x.map(|x| acc + x).or(Some(acc)));
            Ok(LlmReply { text: v["result"].as_str().unwrap_or_default().to_string(), usage: usage(input, u["output_tokens"].as_u64()) })
        }
        AgentKind::Antigravity => {
            // `--output-format json` gives one object; `stream-json` gives lines, the last event being `result`
            let whole = serde_json::from_str::<serde_json::Value>(out.trim()).ok().filter(|v| v["event"].is_null());
            let v = whole
                .or_else(|| {
                    out.lines()
                        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                        .filter(|v| v["event"] == "result")
                        .map(|v| v["result"].clone())
                        .next_back()
                })
                .ok_or_else(|| "sortie d'agy illisible".to_string())?;
            if v["status"].as_str().is_some_and(|s| s != "SUCCESS") {
                return Err(format!("agy: status {}", clean(v["status"].as_str().unwrap_or("?"), 40)));
            }
            let u = &v["usage"];
            Ok(LlmReply {
                text: v["response"].as_str().unwrap_or_default().to_string(),
                usage: usage(u["input_tokens"].as_u64(), u["output_tokens"].as_u64()),
            })
        }
        AgentKind::Codex => {
            use crate::adapters::{Adapter, Event};
            let mut text = String::new();
            let (mut i, mut o) = (None, None);
            for line in out.lines() {
                for ev in crate::adapters::codex::Codex.parse_line(line) {
                    match ev {
                        Event::Text(t) => text = t,
                        Event::Result { final_text: Some(t), .. } => text = t,
                        Event::Usage { input_tokens, output_tokens, .. } => {
                            i = input_tokens.or(i);
                            o = output_tokens.or(o);
                        }
                        _ => {}
                    }
                }
            }
            if text.is_empty() {
                return Err("codex: no answer".into());
            }
            Ok(LlmReply { text, usage: usage(i, o) })
        }
        AgentKind::Acp => Err("an ACP agent cannot be the selector".into()),
    }
}

/// One HTTP call to the configured small model. Short timeout; no retry.
pub fn call_llm(sc: &SelectorConfig, api_key: &str, system: &str, user: &str) -> Result<LlmReply, String> {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(sc.timeout_secs)).build();
    let (text, usage) = if sc.provider == "anthropic" {
        let url = format!("{}/v1/messages", sc.base_url.as_deref().unwrap_or("https://api.anthropic.com").trim_end_matches('/'));
        let body = serde_json::json!({
            "model": sc.model,
            "max_tokens": sc.max_tokens,
            "system": system,
            "messages": [{"role": "user", "content": user}],
        });
        let v: serde_json::Value = agent
            .post(&url)
            .set("x-api-key", api_key)
            .set("anthropic-version", "2023-06-01")
            .send_json(body)
            .map_err(http_err)?
            .into_json()
            .map_err(|e| format!("unreadable reply: {e}"))?;
        let text =
            v["content"].as_array().map(|a| a.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("")).unwrap_or_default();
        let usage = v["usage"]["input_tokens"].as_u64().map(|i| (i, v["usage"]["output_tokens"].as_u64().unwrap_or(0)));
        (text, usage)
    } else {
        let url = format!("{}/chat/completions", sc.base_url.as_deref().unwrap_or("https://api.openai.com/v1").trim_end_matches('/'));
        let body = serde_json::json!({
            "model": sc.model,
            "max_tokens": sc.max_tokens,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user}
            ],
        });
        let v: serde_json::Value = agent
            .post(&url)
            .set("Authorization", &format!("Bearer {api_key}"))
            .send_json(body)
            .map_err(http_err)?
            .into_json()
            .map_err(|e| format!("unreadable reply: {e}"))?;
        let text = v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string();
        let usage = v["usage"]["prompt_tokens"].as_u64().map(|i| (i, v["usage"]["completion_tokens"].as_u64().unwrap_or(0)));
        (text, usage)
    };
    let usage = usage.map(|(i, o)| LlmUsage {
        input_tokens: i,
        output_tokens: o,
        cost_usd: match (sc.input_usd_per_mtok, sc.output_usd_per_mtok) {
            (Some(pi), Some(po)) => Some(i as f64 * pi / 1e6 + o as f64 * po / 1e6),
            _ => None,
        },
    });
    Ok(LlmReply { text, usage })
}

fn http_err(e: ureq::Error) -> String {
    match e {
        // The body is not echoed: it could contain request details.
        ureq::Error::Status(code, _) => format!("HTTP {code}"),
        ureq::Error::Transport(t) => format!("network: {}", t.kind()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::SAMPLE;
    use crate::registry::Rule;
    use std::cell::Cell;

    fn cfg() -> Config {
        Config::parse(SAMPLE).unwrap()
    }
    fn all(_: AgentKind) -> bool {
        true
    }
    fn reply(t: &str) -> Result<LlmReply, String> {
        Ok(LlmReply { text: t.into(), usage: None })
    }

    #[test]
    fn manual_profile_and_triplet_never_call_llm() {
        let c = cfg();
        let d = resolve_manual(&c, &ManualChoice { profile: Some("codex-fast".into()), ..Default::default() }, &all).unwrap();
        assert_eq!(d.profile.id, "codex-fast");
        assert_eq!(d.source, Source::Manual);
        let d = resolve_manual(
            &c,
            &ManualChoice {
                agent: Some("codex".into()),
                model: Some("other-model".into()),
                effort: Some("high".into()),
                ..Default::default()
            },
            &all,
        )
        .unwrap();
        assert_eq!(d.profile.id, "manual:codex/other-model/high");
        // incompatible option → error, no substitution
        let e =
            resolve_manual(&c, &ManualChoice { agent: Some("claude".into()), effort: Some("turbo".into()), ..Default::default() }, &all);
        assert!(e.is_err());
        let e = resolve_manual(&c, &ManualChoice { profile: Some("agy-off".into()), ..Default::default() }, &all);
        assert!(e.unwrap_err().contains("disabled"));
        let e = resolve_manual(&c, &ManualChoice { profile: Some("codex-fast".into()), ..Default::default() }, &|k| k != AgentKind::Codex);
        assert!(e.unwrap_err().contains("not found"));
    }

    #[test]
    fn agy_selector_prompt_goes_on_stdin_not_in_argv() {
        let a = SelectorAgent { agent: AgentKind::Antigravity, model: Some("m".into()), effort: None };
        let (cmd, stdin) = build_cli_command(std::path::Path::new("agy"), &a, "SYS", "USER PROMPT").unwrap();
        let args: Vec<String> = cmd.get_args().map(|x| x.to_string_lossy().into_owned()).collect();
        assert!(args.iter().all(|x| !x.contains("USER PROMPT") && !x.contains("SYS")), "{args:?}");
        assert!(args.contains(&"--input-format".to_string()) && args.contains(&"--model=m".to_string()));
        let line: serde_json::Value = serde_json::from_str(stdin.unwrap().trim()).unwrap();
        assert_eq!(line["event"], "user");
        assert!(line["message"]["content"].as_str().unwrap().contains("USER PROMPT"));
    }

    #[test]
    fn agy_stream_json_result_is_parsed() {
        let out = "{\"event\":\"init\",\"init\":{}}\n{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"PONG\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n";
        let r = parse_cli_reply(AgentKind::Antigravity, out).unwrap();
        assert_eq!(r.text, "PONG");
        assert_eq!(r.usage.unwrap().input_tokens, 5);
        let bad = "{\"event\":\"result\",\"result\":{\"status\":\"ERROR\",\"response\":\"\"}}";
        assert!(parse_cli_reply(AgentKind::Antigravity, bad).is_err());
    }

    #[test]
    fn acp_default_model_means_the_profile_without_a_model_else_an_ad_hoc_one() {
        let c = Config::parse(
            r#"reference = "a-m"
[[acp]]
name = "x"
command = ["/bin/sh"]
[[profile]]
id = "a-m"
agent = "acp:x"
model = "m1"
mode = "plan"
[[profile]]
id = "a-m2"
agent = "acp:x"
model = "m2"
"#,
        )
        .unwrap();
        let by = |model: Option<&str>| {
            resolve_manual(&c, &ManualChoice { agent: Some("acp:x".into()), model: model.map(Into::into), ..Default::default() }, &all)
                .unwrap()
                .profile
        };
        // two profiles with models, none without: no "several profiles match", no borrowed model or mode
        let p = by(None);
        assert_eq!((p.id.as_str(), p.model, p.mode, p.acp.as_deref()), ("manual:acp:x/default/default", None, None, Some("x")));
        assert_eq!(by(Some("m2")).id, "a-m2");
        // a profile without a model is the agent's default
        let mut c2 = c.clone();
        c2.profiles.push(Profile { id: "a-def".into(), model: None, mode: None, ..c.profiles[1].clone() });
        let p = resolve_manual(&c2, &ManualChoice { agent: Some("acp:x".into()), ..Default::default() }, &all).unwrap().profile;
        assert_eq!(p.id, "a-def");
    }

    #[test]
    fn review_worth_is_optional_and_defaults_to_false() {
        let c = cfg();
        let cands: Vec<&Profile> = c.profiles.iter().collect();
        let id = &cands[0].id;
        let base = format!("{{\"selected_config_id\":\"{id}\",\"reason\":\"r\",\"uncertain\":false");
        assert!(!parse_reply(&format!("{base}}}"), &cands).unwrap().review_worth);
        assert!(parse_reply(&format!("{base},\"review_worth\":true}}"), &cands).unwrap().review_worth);
        assert!(!parse_reply(&format!("{base},\"review_worth\":false}}"), &cands).unwrap().review_worth);
        assert!(parse_reply(&format!("{base},\"review_worth\":\"yes\"}}"), &cands).is_err());
    }

    #[test]
    fn fusion_prompt_adds_signals_classes_and_the_last_three_exchanges() {
        use crate::fusion::{Class, Exchange};
        let c = cfg();
        let cands: Vec<&Profile> = c.profiles.iter().collect();
        let ex = |i: usize| Exchange {
            user: format!("user{i} {}", "u".repeat(400)),
            reply: format!("reply{i} {}", "r".repeat(400)),
            files: vec![format!("src/f{i}.rs")],
        };
        let all: Vec<Exchange> = (0..5).map(ex).collect();
        let fx = FusionPrompt {
            signals: "kind=bugfix; scope=small; risk=low; continuation=false; paths=0".into(),
            required: Class::Balanced,
            exchanges: &all,
        };
        let (sys, user) = build_prompt_fusion(&c, &cands, "fix it", "", &|_| None, &fx);
        assert!(sys.contains("review_worth"));
        assert!(user.starts_with("Request:\nfix it\n\nSignals: kind=bugfix"));
        assert!(user.contains("Required class: balanced"));
        assert!(user.contains("class=balanced") || user.contains("class=fast") || user.contains("class=frontier"));
        assert!(!user.contains("user1 ") && user.contains("user2 ") && user.contains("user4 "), "only the last three");
        assert!(user.contains("files touched: src/f4.rs"));
        // each side is cut at 300 characters
        let line = user.lines().find(|l| l.contains("user4")).unwrap();
        assert!(line.chars().count() < 330, "{}", line.chars().count());
        // the eco prompt is the same text as before, without any of it
        let (esys, euser) = build_prompt(&c, &cands, "fix it", "", &|_| None);
        assert!(!esys.contains("review_worth") && !euser.contains("Signals:") && !euser.contains("class="));
    }

    #[test]
    fn single_candidate_skips_llm() {
        let c = cfg();
        let calls = Cell::new(0);
        let llm = |_: &str, _: &str| {
            calls.set(calls.get() + 1);
            reply("{}")
        };
        let cands = vec![&c.profiles[1]];
        let d = select_auto(&c, &cands, "x", "", Some(&llm), &|_| None, &|_| None).unwrap();
        assert_eq!(d.source, Source::SingleCandidate);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn valid_llm_choice_is_used_with_one_call() {
        let c = cfg();
        let calls = Cell::new(0);
        let llm = |_: &str, _: &str| {
            calls.set(calls.get() + 1);
            reply("```json\n{\"selected_config_id\":\"codex-fast\",\"reason\":\"simple task\",\"uncertain\":false}\n```")
        };
        let cands = vec![&c.profiles[0], &c.profiles[1]];
        let d = select_auto(&c, &cands, "x", "", Some(&llm), &|_| None, &|_| None).unwrap();
        assert_eq!((d.profile.id.as_str(), d.source), ("codex-fast", Source::Llm));
        assert_eq!(d.reason, "simple task");
        assert_eq!(calls.get(), 1);
        assert!(d.selector_called);
    }

    #[test]
    fn selector_tunes_effort_within_the_model_efforts() {
        let mut c = cfg();
        c.efforts.insert("codex-fast".into(), vec!["low".into(), "xhigh".into()]);
        let cands = vec![&c.profiles[0], &c.profiles[1]];
        let pick = |e: &str| {
            let text = format!("{{\"selected_config_id\":\"codex-fast\",\"effort\":\"{e}\",\"reason\":\"r\",\"uncertain\":false}}");
            let llm = move |_: &str, _: &str| reply(&text);
            select_auto(&c, &cands, "x", "", Some(&llm), &|_| None, &|_| None).unwrap().profile.effort
        };
        assert_eq!(pick("XHIGH").as_deref(), Some("xhigh"));
        let before = c.profiles[1].effort.clone();
        assert_eq!(pick("ultra"), before, "an effort the model does not accept is ignored");
        let (_, user) = build_prompt(&c, &cands, "x", "", &|_| None);
        assert!(user.contains("id=codex-fast;") && user.contains("; efforts=low|xhigh"), "{user}");
    }

    #[test]
    fn invalid_unknown_uncertain_or_error_fall_back_to_reference() {
        let c = cfg();
        let cands = vec![&c.profiles[0], &c.profiles[1]];
        let cases: Vec<(&str, Result<LlmReply, String>)> = vec![
            ("not JSON", reply("I think codex")),
            ("invalid", reply("{\"selected\": 3}")),
            ("not an admissible", reply("{\"selected_config_id\":\"agy-off\",\"reason\":\"r\",\"uncertain\":false}")),
            ("uncertain", reply("{\"selected_config_id\":\"codex-fast\",\"reason\":\"?\",\"uncertain\":true}")),
            ("failed", Err("timeout".into())),
        ];
        for (needle, r) in cases {
            let cell = std::cell::RefCell::new(Some(r));
            let llm = |_: &str, _: &str| cell.borrow_mut().take().unwrap();
            let d = select_auto(&c, &cands, "x", "", Some(&llm), &|_| None, &|_| None).unwrap();
            assert_eq!(d.profile.id, "claude-main", "case {needle}");
            assert!(d.selector_called, "a call was made in case {needle}");
            match d.source {
                Source::Fallback(why) => assert!(why.contains(needle), "{why} !~ {needle}"),
                s => panic!("expected fallback, got {s:?}"),
            }
        }
        // no selector configured → reference, no call
        let d = select_auto(&c, &cands, "x", "", None, &|_| None, &|_| None).unwrap();
        assert!(matches!(d.source, Source::Fallback(_)));
        assert!(!d.selector_called);
    }

    #[test]
    fn fallback_errors_when_reference_not_admissible() {
        let c = cfg();
        let p2 = Profile { id: "codex-2".into(), ..c.profiles[1].clone() };
        let cands = vec![&c.profiles[1], &p2];
        let llm = |_: &str, _: &str| reply("garbage");
        let e = select_auto(&c, &cands, "x", "", Some(&llm), &|_| None, &|_| None).unwrap_err();
        assert!(e.contains("reference"));
    }

    #[test]
    fn prompt_only_lists_admissible_candidates() {
        let c = cfg();
        let cands = vec![&c.profiles[0], &c.profiles[1]];
        let (_, user) = build_prompt(&c, &cands, "fix bug", "languages: Rust", &|_| Some("5h 80% restant".into()));
        assert!(user.contains("quota_left=5h 80% restant"));
        assert!(user.contains("id=claude-main") && user.contains("id=codex-fast"));
        assert!(!user.contains("agy-off"));
    }

    fn three() -> Config {
        let t = format!("{SAMPLE}\n[[profile]]\nid = \"codex-high\"\nagent = \"codex\"\neffort = \"high\"\n");
        Config::parse(&t).unwrap()
    }
    fn counting_llm(calls: &Cell<u32>) -> impl Fn(&str, &str) -> Result<LlmReply, String> + '_ {
        move |_, _| {
            calls.set(calls.get() + 1);
            reply("{\"selected_config_id\":\"claude-main\",\"reason\":\"r\",\"uncertain\":false}")
        }
    }

    #[test]
    fn rules_first_match_wins_case_insensitive() {
        let mut c = three();
        c.rules = vec![
            Rule { contains: vec!["deploy".into()], profile: "codex-fast".into() },
            Rule { contains: vec!["relis".into(), "REVIEW".into()], profile: "codex-high".into() },
            Rule { contains: vec!["review".into()], profile: "claude-main".into() },
        ];
        let cands: Vec<&Profile> = c.profiles.iter().filter(|p| p.enabled).collect();
        let calls = Cell::new(0);
        let llm = counting_llm(&calls);
        let d = select_auto(&c, &cands, "Please Review this diff", "", Some(&llm), &|_| None, &|_| None).unwrap();
        assert_eq!((d.profile.id.as_str(), &d.source), ("codex-high", &Source::Rule));
        assert_eq!(d.reason, "rule: contains \"REVIEW\"");
        assert!(!d.selector_called);
        let d = select_auto(&c, &cands, "RELIS ca", "", Some(&llm), &|_| None, &|_| None).unwrap();
        assert_eq!(d.profile.id, "codex-high");
        assert_eq!(calls.get(), 0);
        // an earlier rule wins over a later one
        let d = select_auto(&c, &cands, "review before deploy", "", Some(&llm), &|_| None, &|_| None).unwrap();
        assert_eq!(d.profile.id, "codex-fast");
        // no match goes to the LLM
        let d = select_auto(&c, &cands, "hello", "", Some(&llm), &|_| None, &|_| None).unwrap();
        assert_eq!(d.source, Source::Llm);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn rule_on_inadmissible_profile_is_skipped() {
        let mut c = three();
        c.rules = vec![
            Rule { contains: vec!["review".into()], profile: "codex-fast".into() },
            Rule { contains: vec!["review".into()], profile: "codex-high".into() },
        ];
        // codex-fast is not among the candidates: the next rule applies
        let cands = vec![&c.profiles[0], &c.profiles[3]];
        let d = resolve_local(&c, &cands, "review", &|_| None).unwrap();
        assert_eq!(d.profile.id, "codex-high");
        // none of the rule profiles admissible: no local decision
        let cands = vec![&c.profiles[0]];
        assert!(resolve_local(&c, &cands, "review", &|_| None).is_none());
    }

    #[test]
    fn rules_parse_and_reject_unknown_profile() {
        let c = cfg();
        assert!(c.rules.is_empty());
        assert_eq!(c.avoid_below_pct, 20.0);
        let ok = SAMPLE.replacen("[cli]", "[[rule]]\ncontains = [\"a\"]\nprofile = \"codex-fast\"\n\n[cli]", 1);
        assert_eq!(Config::parse(&ok).unwrap().rules.len(), 1);
        assert!(Config::parse(&ok.replace("profile = \"codex-fast\"\n\n[cli]", "profile = \"nope\"\n\n[cli]")).is_err());
    }

    #[test]
    fn quota_dominance_zero_one_two_above() {
        let c = three();
        let cands = vec![&c.profiles[0], &c.profiles[1], &c.profiles[3]];
        let q = |left: [f64; 3]| {
            move |p: &Profile| {
                Some(match p.id.as_str() {
                    "claude-main" => left[0],
                    "codex-fast" => left[1],
                    _ => left[2],
                })
            }
        };
        let calls = Cell::new(0);
        let llm = counting_llm(&calls);
        // zero above: LLM
        let d = select_auto(&c, &cands, "x", "", Some(&llm), &|_| None, &q([0.1, 0.05, 0.19])).unwrap();
        assert_eq!(d.source, Source::Llm);
        // two above: LLM
        let d = select_auto(&c, &cands, "x", "", Some(&llm), &|_| None, &q([0.9, 0.5, 0.1])).unwrap();
        assert_eq!(d.source, Source::Llm);
        assert_eq!(calls.get(), 2);
        // exactly one above: local
        let d = select_auto(&c, &cands, "x", "", Some(&llm), &|_| None, &q([0.1, 0.2, 0.05])).unwrap();
        assert_eq!((d.profile.id.as_str(), &d.source), ("codex-fast", &Source::Quota));
        assert_eq!(d.reason, "only agent with quota above 20%");
        assert!(!d.selector_called);
        assert_eq!(calls.get(), 2);
        // unknown quota somewhere: LLM
        let partial = |p: &Profile| (p.id != "codex-high").then_some(if p.id == "codex-fast" { 0.9 } else { 0.1 });
        let d = select_auto(&c, &cands, "x", "", Some(&llm), &|_| None, &partial).unwrap();
        assert_eq!(d.source, Source::Llm);
    }
}
