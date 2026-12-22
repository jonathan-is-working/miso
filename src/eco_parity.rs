//! Eco parity: with tier `eco` the routing must keep producing exactly the decisions the
//! router produced before fusion existed. The expected values below are literals recorded
//! from the routing code at that point (`decide_auto` untouched by the fusion work), so a
//! change to the eco path shows up as a diff here. Fusion tiers share this path for now.

use crate::fusion::Tier;
use crate::quotas::{AgentQuota, QuotaRow, SourceKind, Window};
use crate::registry::{self, AgentKind, Config};
use crate::selector::LlmReply;
use crate::{decide_auto, sessions, Deps, Prefer};

fn config() -> Config {
    let t = format!(
        "{}\n[[profile]]\nid = \"codex-high\"\nagent = \"codex\"\neffort = \"high\"\n\n\
         [[rule]]\ncontains = [\"deploy\"]\nprofile = \"codex-fast\"\n\n\
         [[rule]]\ncontains = [\"review\", \"relis\"]\nprofile = \"codex-high\"\n",
        registry::tests::SAMPLE
    );
    Config::parse(&t).unwrap()
}

fn quota(agent: &str, used: f64) -> AgentQuota {
    AgentQuota {
        agent: agent.into(),
        source: SourceKind::CodexJournal,
        observed_at: sessions::now(),
        rows: vec![QuotaRow { scope: String::new(), window: Window::Week, used: Some(used), resets_at: None, reset_text: None }],
        extra: vec![],
        error: None,
    }
}

/// A selector standing in for the LLM: it reads the request out of the prompt it is given.
fn llm(_sys: &str, user: &str) -> Result<LlmReply, String> {
    let pick = if user.contains("LLMFAIL") {
        return Err("boom".into());
    } else if user.contains("refactor") {
        "codex-high"
    } else if user.contains("typo") {
        "codex-fast"
    } else if user.contains("BADID") {
        "nope"
    } else {
        "claude-main"
    };
    Ok(LlmReply { text: format!("{{\"selected_config_id\":\"{pick}\",\"reason\":\"picked {pick}\",\"uncertain\":false}}"), usage: None })
}

#[derive(Clone, Copy)]
enum Pref {
    None,
    /// sticky on codex, continuing codex-fast, with this minimum share left
    Codex(f64),
    /// sticky on claude, no exact continuation
    Claude,
}

/// Quota used by (claude, codex); None = unknown.
type Used = Option<(f64, f64)>;

const FRESH: Used = Some((0.1, 0.1));
const CLAUDE_OUT: Used = Some((0.99, 0.1));
const CODEX_OUT: Used = Some((0.1, 0.99));
const BOTH_OUT: Used = Some((0.99, 0.99));
const CLAUDE_ONLY_ROOMY: Used = Some((0.1, 0.9));
const UNKNOWN: Used = None;

const TABLE: &[(&str, Used, Pref, &str, &str, &str)] = &[
    // (prompt, quotas, prefer, profile id, source, reason)
    ("rename this variable", FRESH, Pref::None, "claude-main", "Llm", "picked claude-main"),
    ("fix the typo in the readme", FRESH, Pref::None, "codex-fast", "Llm", "picked codex-fast"),
    ("refactor the parser module", FRESH, Pref::None, "codex-high", "Llm", "picked codex-high"),
    ("deploy to staging", FRESH, Pref::None, "codex-fast", "Rule", "rule: contains \"deploy\""),
    ("Please REVIEW my diff", FRESH, Pref::None, "codex-high", "Rule", "rule: contains \"review\""),
    ("relis ce fichier", FRESH, Pref::None, "codex-high", "Rule", "rule: contains \"relis\""),
    ("review before deploy", FRESH, Pref::None, "codex-fast", "Rule", "rule: contains \"deploy\""),
    // claude out of quota: the selector's pick is not admissible, the reference is replaced
    (
        "rename this variable",
        CLAUDE_OUT,
        Pref::None,
        "codex-high",
        "Fallback",
        "the selector proposed \"claude-main\", which is not an admissible candidate",
    ),
    ("refactor the parser module", CLAUDE_OUT, Pref::None, "codex-high", "Llm", "picked codex-high"),
    ("rename this variable", CODEX_OUT, Pref::None, "claude-main", "SingleCandidate", "only admissible configuration"),
    ("refactor the parser module", CODEX_OUT, Pref::None, "claude-main", "SingleCandidate", "only admissible configuration"),
    ("rename this variable", BOTH_OUT, Pref::None, "claude-main", "Llm", "picked claude-main"),
    ("deploy to staging", CLAUDE_ONLY_ROOMY, Pref::None, "codex-fast", "Rule", "rule: contains \"deploy\""),
    ("rename this variable", UNKNOWN, Pref::None, "claude-main", "Llm", "picked claude-main"),
    ("something with LLMFAIL in it", UNKNOWN, Pref::None, "claude-main", "Fallback", "selector failed (boom)"),
    (
        "something with BADID in it",
        FRESH,
        Pref::None,
        "claude-main",
        "Fallback",
        "the selector proposed \"nope\", which is not an admissible candidate",
    ),
    ("ok continue", FRESH, Pref::Codex(0.2), "codex-fast", "Continue", "continuation of the previous message"),
    ("ok continue", Some((0.1, 0.9)), Pref::Codex(0.3), "claude-main", "Quota", "only agent with quota above 20%"),
    ("refactor the parser module", FRESH, Pref::Claude, "claude-main", "SingleCandidate", "only admissible configuration"),
    ("deploy to staging", FRESH, Pref::Claude, "claude-main", "SingleCandidate", "only admissible configuration"),
];

fn prefer(c: &Config, p: Pref) -> Option<Prefer> {
    let profile = |id: &str| c.profiles.iter().find(|p| p.id == id).unwrap().clone();
    match p {
        Pref::None => None,
        Pref::Codex(min) => Some(Prefer { agent: AgentKind::Codex, keep: Some(profile("codex-fast")), min_left: min, lock: None }),
        Pref::Claude => Some(Prefer { agent: AgentKind::Claude, keep: None, min_left: 0.1, lock: None }),
    }
}

fn route(c: &Config, prompt: &str, used: Used, pref: Pref, tier: Tier) -> (String, String, String) {
    let qs: Vec<AgentQuota> = used.map(|(a, b)| vec![quota("claude", a), quota("codex", b)]).unwrap_or_default();
    let exe_ok = |_: AgentKind| true;
    let gather = move |_: &Config, _: &[AgentKind]| qs.clone();
    let l = llm;
    let deps = Deps { exe_ok: &exe_ok, gather: &gather, llm: Some(&l) };
    let (d, _) = decide_auto(c, &std::env::temp_dir(), prompt, false, prefer(c, pref).as_ref(), &deps, tier).unwrap();
    (d.profile.id, format!("{:?}", d.source).split('(').next().unwrap().to_string(), d.reason)
}

#[test]
fn eco_decisions_match_the_recorded_ones() {
    let c = config();
    for (prompt, used, pref, id, source, reason) in TABLE {
        let (gid, gsource, greason) = route(&c, prompt, *used, *pref, Tier::Eco);
        assert_eq!((gid.as_str(), gsource.as_str()), (*id, *source), "{prompt:?}: {greason}");
        assert_eq!(greason, *reason, "{prompt:?}");
    }
}

#[test]
fn fusion_tiers_route_like_eco_for_now() {
    let c = config();
    for (prompt, used, pref, ..) in TABLE {
        let eco = route(&c, prompt, *used, *pref, Tier::Eco);
        for t in [Tier::Standard, Tier::High, Tier::Max] {
            assert_eq!(route(&c, prompt, *used, *pref, t), eco, "{prompt:?} at {t}");
        }
    }
}
