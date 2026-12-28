//! Who reviews: the choice of critics, judge and escalation profile among the healthy profiles.

use super::health::Health;
use super::Role;
use crate::registry::{AgentKind, Profile};

/// The program that runs a profile: the CLI, and for ACP the configured agent. Sessions, quotas
/// and health belong to it. It says nothing about who made the model: see `vendor`.
pub fn cli(p: &Profile) -> (AgentKind, Option<&str>) {
    (p.agent, p.acp.as_deref())
}

/// Who made the model a profile runs. A review is independent only across vendors: Claude served
/// by agy is still Claude, and shares the blind spots of the Claude that wrote the change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vendor {
    Anthropic,
    OpenAI,
    Google,
    /// Anyone else, by the name of the model or of the ACP agent.
    Other(String),
}

/// The words of a model id or agent name, without a `provider/` prefix.
fn name_words(name: &str) -> Vec<String> {
    let name = name.to_ascii_lowercase();
    let last = name.rsplit('/').next().unwrap_or("");
    last.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// The vendor a model id or agent name plainly belongs to.
fn known_vendor(name: &str) -> Option<Vendor> {
    let words = name_words(name);
    let any = |f: &dyn Fn(&str) -> bool| words.iter().any(|w| f(w));
    // OpenAI's o-series (o1, o3-mini...): only as the leading word, "o3" further in means nothing
    let o_series = words.first().and_then(|w| w.strip_prefix('o')).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if any(&|w| w.starts_with("claude") || matches!(w, "opus" | "sonnet" | "haiku" | "fable" | "opusplan")) {
        Some(Vendor::Anthropic)
    } else if o_series || any(&|w| w.starts_with("gpt") || w.starts_with("chatgpt") || w.starts_with("codex")) {
        Some(Vendor::OpenAI)
    } else if any(&|w| w.starts_with("gemini")) {
        Some(Vendor::Google)
    } else {
        None
    }
}

/// The vendor of a profile: from its model id when it names one, else from its CLI.
pub fn vendor(p: &Profile) -> Vendor {
    if let Some(model) = p.model.as_deref() {
        if let Some(v) = known_vendor(model) {
            return v;
        }
        // Only a CLI that serves several vendors can turn an unknown name into another vendor. On
        // claude and codex it stays theirs, so a nickname never makes a CLI independent of itself.
        if matches!(p.agent, AgentKind::Antigravity | AgentKind::Acp) {
            let family: String =
                name_words(model).first().map(|w| w.chars().take_while(char::is_ascii_alphabetic).collect()).unwrap_or_default();
            if !matches!(family.as_str(), "" | "default" | "auto") {
                return Vendor::Other(family);
            }
        }
    }
    match p.agent {
        AgentKind::Claude => Vendor::Anthropic,
        AgentKind::Codex => Vendor::OpenAI,
        AgentKind::Antigravity => Vendor::Google,
        AgentKind::Acp => {
            let name = p.acp.as_deref().unwrap_or("acp");
            match name {
                "agy" | "antigravity" => Vendor::Google,
                _ => known_vendor(name).unwrap_or_else(|| Vendor::Other(name.to_string())),
            }
        }
    }
}

/// Whether `reviewer` may review what `writer` wrote.
pub fn independent(writer: &Profile, reviewer: &Profile) -> bool {
    vendor(writer) != vendor(reviewer)
}

/// The profiles that may criticise a change written by `writer`: healthy, enabled, of another
/// vendor, allowed the critic role and verified read-only; the best class first, ties in
/// configuration order.
fn critic_pool<'a>(
    profiles: &'a [Profile],
    writer: Option<&Profile>,
    health: &Health,
    now: u64,
    capable: impl Fn(&Profile) -> bool,
) -> Vec<&'a Profile> {
    let mut pool: Vec<&Profile> = super::health::healthy(profiles, health, now)
        .into_iter()
        .filter(|p| p.enabled)
        .filter(|p| p.roles.is_empty() || p.roles.contains(&Role::Critic))
        .filter(|p| writer.is_none_or(|w| independent(w, p)))
        .filter(|p| capable(p))
        .collect();
    pool.sort_by_key(|p| std::cmp::Reverse(p.class));
    pool
}

/// The best profile of each vendor, in pool order.
fn one_per_vendor<'a>(pool: &[&'a Profile]) -> Vec<&'a Profile> {
    let mut out: Vec<&Profile> = vec![];
    for p in pool {
        if !out.iter().any(|o| vendor(o) == vendor(p)) {
            out.push(p);
        }
    }
    out
}

/// Up to `n` critics: one per vendor first, then (to reach `n`) the next best profiles of those
/// same non-writer vendors that run a different model than every critic already chosen.
fn fill<'a>(mut out: Vec<&'a Profile>, extra_pool: &[&'a Profile], n: usize) -> Vec<&'a Profile> {
    out.truncate(n);
    for p in extra_pool {
        if out.len() >= n {
            break;
        }
        if !out.iter().any(|o| o.id == p.id || o.model == p.model) {
            out.push(p);
        }
    }
    out
}

/// Quota left of a profile's agent, as a fraction (None: unknown).
pub type QuotaLeft<'a> = &'a dyn Fn(&Profile) -> Option<f64>;

fn left(q: QuotaLeft, p: &Profile) -> f64 {
    // unknown counts as plenty: an agent with no reading must not lose to one nearly empty
    q(p).unwrap_or(1.0)
}

/// Drop what is under `avoid_below` of quota while something above it exists.
fn avoid_low<'a>(pool: Vec<&'a Profile>, q: QuotaLeft, avoid_below: f64) -> Vec<&'a Profile> {
    let above: Vec<&Profile> = pool.iter().copied().filter(|p| left(q, p) >= avoid_below).collect();
    if above.is_empty() {
        pool
    } else {
        above
    }
}

#[allow(clippy::too_many_arguments)]
/// `pick_critics`, skipping a critic whose quota is under `avoid_below` when another exists. Up
/// to three at tier max: a vendor each, then another model of a vendor that is not the writer's.
pub fn pick_critics_with_quota<'a>(
    profiles: &'a [Profile],
    writer: Option<&Profile>,
    health: &Health,
    now: u64,
    n: usize,
    quota_left: QuotaLeft,
    avoid_below: f64,
    capable: impl Fn(&Profile) -> bool,
) -> Vec<&'a Profile> {
    let pool = critic_pool(profiles, writer, health, now, capable);
    // a vendor served by two CLIs is represented by the one that still has quota
    let funded = |p: &Profile| left(quota_left, p) >= avoid_below;
    let reps = one_per_vendor(&pool)
        .into_iter()
        .map(|best| {
            let elsewhere = || pool.iter().copied().find(|p| vendor(p) == vendor(best) && cli(p) != cli(best) && funded(p));
            if funded(best) {
                best
            } else {
                elsewhere().unwrap_or(best)
            }
        })
        .collect();
    let reps = avoid_low(reps, quota_left, avoid_below);
    let rest = avoid_low(pool, quota_left, avoid_below);
    fill(reps, &rest, n)
}

/// The judge of a cascade: another vendor than `main`, class at least balanced, allowed to
/// judge, healthy, and able to run read-only. The most quota first, then the cheaper class.
#[allow(clippy::too_many_arguments)]
pub fn pick_judge<'a>(
    main: &Profile,
    profiles: &'a [Profile],
    health: &Health,
    quota_left: QuotaLeft,
    avoid_below: f64,
    now: u64,
    capable: impl Fn(&Profile) -> bool,
) -> Option<&'a Profile> {
    let pool: Vec<&Profile> = super::health::healthy(profiles, health, now)
        .into_iter()
        .filter(|p| p.enabled && p.class >= super::Class::Balanced)
        .filter(|p| p.roles.is_empty() || p.roles.contains(&Role::Judge))
        .filter(|p| independent(main, p))
        .filter(|p| capable(p))
        .collect();
    let mut pool = avoid_low(pool, quota_left, avoid_below);
    pool.sort_by(|a, b| left(quota_left, b).total_cmp(&left(quota_left, a)).then(a.class.cmp(&b.class)));
    pool.first().copied()
}

/// Who takes over a draft: a class strictly above the main's, allowed to escalate (or to be a
/// main), healthy. The main's own agent first (its session continues, nothing to hand over),
/// then the highest class, then the most quota.
pub fn pick_escalate<'a>(
    main: &Profile,
    profiles: &'a [Profile],
    health: &Health,
    quota_left: QuotaLeft,
    avoid_below: f64,
    now: u64,
) -> Option<&'a Profile> {
    let pool: Vec<&Profile> = super::health::healthy(profiles, health, now)
        .into_iter()
        .filter(|p| p.enabled && p.class > main.class)
        .filter(|p| p.roles.is_empty() || p.roles.contains(&Role::Escalate) || p.roles.contains(&Role::Main))
        .collect();
    let mut pool = avoid_low(pool, quota_left, avoid_below);
    pool.sort_by(|a, b| {
        (cli(a) != cli(main))
            .cmp(&(cli(b) != cli(main)))
            .then(b.class.cmp(&a.class))
            .then(left(quota_left, b).total_cmp(&left(quota_left, a)))
    });
    pool.first().copied()
}

#[cfg(test)]
mod tests {
    use super::super::health::FailKind;
    use super::super::Class;
    use super::*;

    /// Critics for a change written by `writer`: one per agent first, then more of them, at most `n`.
    fn pick_critics<'a>(
        profiles: &'a [Profile],
        writer: Option<&Profile>,
        health: &Health,
        now: u64,
        n: usize,
        capable: impl Fn(&Profile) -> bool,
    ) -> Vec<&'a Profile> {
        let pool = critic_pool(profiles, writer, health, now, capable);
        fill(one_per_vendor(&pool), &pool, n)
    }

    fn p(id: &str, agent: AgentKind, class: Class) -> Profile {
        Profile {
            id: id.into(),
            agent,
            acp: None,
            mode: None,
            model: None,
            effort: None,
            enabled: true,
            strengths: vec![],
            notes: None,
            cost_tier: None,
            class,
            class_defaulted: false,
            roles: vec![],
            extra_args: vec![],
        }
    }

    fn ids(v: &[&Profile]) -> Vec<String> {
        v.iter().map(|p| p.id.clone()).collect()
    }

    fn set() -> Vec<Profile> {
        vec![
            p("c-fast", AgentKind::Claude, Class::Fast),
            p("c-top", AgentKind::Claude, Class::Frontier),
            p("x-mid", AgentKind::Codex, Class::Balanced),
            p("x-top", AgentKind::Codex, Class::Frontier),
            p("g-mid", AgentKind::Antigravity, Class::Balanced),
        ]
    }

    #[test]
    fn other_agents_best_class_first_one_each() {
        let s = set();
        let w = s[1].clone();
        let c = pick_critics(&s, Some(&w), &Health::default(), 0, 2, |_| true);
        assert_eq!(ids(&c), ["x-top", "g-mid"]);
    }

    #[test]
    fn at_most_n() {
        let s = set();
        let w = s[1].clone();
        assert_eq!(ids(&pick_critics(&s, Some(&w), &Health::default(), 0, 1, |_| true)), ["x-top"]);
        assert!(pick_critics(&s, Some(&w), &Health::default(), 0, 0, |_| true).is_empty());
    }

    #[test]
    fn without_a_writer_every_agent_may_review() {
        let s = set();
        let c = pick_critics(&s, None, &Health::default(), 0, 3, |_| true);
        assert_eq!(ids(&c), ["c-top", "x-top", "g-mid"]);
    }

    #[test]
    fn a_cooling_agent_is_skipped() {
        let s = set();
        let w = s[1].clone();
        let mut h = Health::default();
        h.record_failure(AgentKind::Codex, FailKind::RateLimit, Some(1000), "429", 10);
        assert_eq!(ids(&pick_critics(&s, Some(&w), &h, 20, 2, |_| true)), ["g-mid"]);
        assert_eq!(ids(&pick_critics(&s, Some(&w), &h, 2000, 2, |_| true)), ["x-top", "g-mid"]);
    }

    #[test]
    fn the_writers_own_agent_is_never_a_critic() {
        let s = vec![p("c-top", AgentKind::Claude, Class::Frontier), p("c-fast", AgentKind::Claude, Class::Fast)];
        let w = s[0].clone();
        assert!(pick_critics(&s, Some(&w), &Health::default(), 0, 2, |_| true).is_empty());
    }

    #[test]
    fn roles_and_enabled_and_capability_are_honoured() {
        let mut s = set();
        s[3].roles = vec![Role::Main];
        s[4].enabled = false;
        let w = s[1].clone();
        assert_eq!(ids(&pick_critics(&s, Some(&w), &Health::default(), 0, 2, |_| true)), ["x-mid"]);
        s[3].roles = vec![Role::Critic];
        assert_eq!(ids(&pick_critics(&s, Some(&w), &Health::default(), 0, 2, |p| p.id != "x-top")), ["x-mid"]);
    }

    #[test]
    fn acp_agents_are_their_own_vendor() {
        let mut a = p("a1", AgentKind::Acp, Class::Balanced);
        a.acp = Some("gemini".into());
        let mut b = p("b1", AgentKind::Acp, Class::Frontier);
        b.acp = Some("other".into());
        let mut a2 = p("a2", AgentKind::Acp, Class::Frontier);
        a2.acp = Some("gemini".into());
        let s = vec![a, b, a2];
        let w = s[0].clone();
        assert_eq!(ids(&pick_critics(&s, Some(&w), &Health::default(), 0, 3, |_| true)), ["b1"]);
        assert_eq!(ids(&pick_critics(&s, None, &Health::default(), 0, 3, |_| true)), ["b1", "a2"]);
    }

    fn q<'a>(v: &'a [(&'a str, f64)]) -> impl Fn(&Profile) -> Option<f64> + 'a {
        move |p: &Profile| v.iter().find(|(id, _)| *id == p.id).map(|(_, l)| *l)
    }

    #[test]
    fn the_judge_is_another_vendor_balanced_or_better_with_the_most_quota() {
        let s = set();
        let main = s[0].clone(); // c-fast
        let none = [];
        let j = pick_judge(&main, &s, &Health::default(), &q(&none), 0.2, 0, |_| true);
        // codex and agy qualify; equal (unknown) quota: the cheaper class wins
        assert_eq!(j.unwrap().id, "x-mid");
        let lefts = [("x-mid", 0.5), ("x-top", 0.9), ("g-mid", 0.3)];
        let j = pick_judge(&main, &s, &Health::default(), &q(&lefts), 0.2, 0, |_| true);
        assert_eq!(j.unwrap().id, "x-top", "the most quota first");
    }

    #[test]
    fn the_judge_skips_low_quota_while_another_exists_and_never_the_mains_vendor() {
        let s = set();
        let main = s[1].clone();
        let lefts = [("x-mid", 0.05), ("x-top", 0.05), ("g-mid", 0.4)];
        assert_eq!(pick_judge(&main, &s, &Health::default(), &q(&lefts), 0.2, 0, |_| true).unwrap().id, "g-mid");
        // all low: still someone
        let lefts = [("x-mid", 0.05), ("x-top", 0.04), ("g-mid", 0.03)];
        assert_eq!(pick_judge(&main, &s, &Health::default(), &q(&lefts), 0.2, 0, |_| true).unwrap().id, "x-mid");
        // only the main's vendor left: none
        let only = vec![s[0].clone(), s[1].clone()];
        assert!(pick_judge(&main, &only, &Health::default(), &q(&[]), 0.2, 0, |_| true).is_none());
    }

    #[test]
    fn the_judge_needs_the_role_health_class_and_read_only_capability() {
        let mut s = set();
        let main = s[0].clone();
        s[2].roles = vec![Role::Main];
        let mut h = Health::default();
        h.record_failure(AgentKind::Antigravity, FailKind::Auth, None, "", 10);
        // x-mid cannot judge, g-mid is cooling: x-top
        assert_eq!(pick_judge(&main, &s, &h, &q(&[]), 0.2, 20, |_| true).unwrap().id, "x-top");
        assert!(pick_judge(&main, &s, &h, &q(&[]), 0.2, 20, |p| p.id != "x-top").is_none());
        // a fast profile never judges
        let fast = vec![p("c", AgentKind::Claude, Class::Frontier), p("x", AgentKind::Codex, Class::Fast)];
        assert!(pick_judge(&fast[0], &fast, &Health::default(), &q(&[]), 0.2, 0, |_| true).is_none());
    }

    #[test]
    fn escalate_needs_a_strictly_higher_class_and_prefers_the_mains_own_agent() {
        let s = set();
        let main = s[0].clone(); // c-fast
        let e = pick_escalate(&main, &s, &Health::default(), &q(&[]), 0.2, 0).unwrap();
        assert_eq!(e.id, "c-top", "same agent first, whatever the other classes");
        // the main is already the best claude: another agent's top class
        let main = s[1].clone();
        let e = pick_escalate(&main, &s, &Health::default(), &q(&[]), 0.2, 0);
        assert!(e.is_none(), "nothing strictly above frontier");
        let main = s[2].clone(); // x-mid (balanced)
        let e = pick_escalate(&main, &s, &Health::default(), &q(&[]), 0.2, 0).unwrap();
        assert_eq!(e.id, "x-top");
    }

    #[test]
    fn escalate_falls_back_to_another_agent_then_quota_breaks_ties() {
        let mut s = set();
        let main = s[0].clone(); // c-fast
        let mut h = Health::default();
        h.record_failure(AgentKind::Claude, FailKind::RateLimit, Some(1000), "", 10);
        // claude cooling (main's own agent too): codex top
        assert_eq!(pick_escalate(&main, &s, &h, &q(&[]), 0.2, 20).unwrap().id, "x-top");
        // two frontier candidates of other agents: the most quota
        s.push(p("g-top", AgentKind::Antigravity, Class::Frontier));
        let lefts = [("x-top", 0.3), ("g-top", 0.8)];
        assert_eq!(pick_escalate(&main, &s, &h, &q(&lefts), 0.2, 20).unwrap().id, "g-top");
        // roles: a profile limited to critic cannot escalate
        for p in s.iter_mut().skip(2) {
            p.roles = vec![Role::Critic];
        }
        assert!(pick_escalate(&main, &s, &h, &q(&[]), 0.2, 20).is_none());
    }

    #[test]
    fn critics_skip_low_quota_when_another_exists() {
        let s = set();
        let w = s[1].clone();
        let lefts = [("x-top", 0.05), ("g-mid", 0.6)];
        let c = pick_critics_with_quota(&s, Some(&w), &Health::default(), 0, 2, &q(&lefts), 0.2, |_| true);
        assert_eq!(ids(&c), ["g-mid"]);
        let lefts = [("x-top", 0.05), ("g-mid", 0.04)];
        let c = pick_critics_with_quota(&s, Some(&w), &Health::default(), 0, 2, &q(&lefts), 0.2, |_| true);
        assert_eq!(ids(&c), ["x-top", "g-mid"]);
    }

    fn pm(id: &str, agent: AgentKind, class: Class, model: &str) -> Profile {
        let mut x = p(id, agent, class);
        x.model = Some(model.into());
        x
    }

    #[test]
    fn a_third_critic_is_another_model_of_a_vendor_that_is_not_the_writers() {
        let s = vec![
            pm("c-top", AgentKind::Claude, Class::Frontier, "opus"),
            pm("c-mid", AgentKind::Claude, Class::Balanced, "sonnet"),
            pm("x-top", AgentKind::Codex, Class::Frontier, "gpt-a"),
            pm("x-mid", AgentKind::Codex, Class::Balanced, "gpt-b"),
            pm("x-dup", AgentKind::Codex, Class::Balanced, "gpt-b"),
            pm("g-mid", AgentKind::Antigravity, Class::Balanced, "gem"),
        ];
        let w = s[0].clone();
        let h = Health::default();
        assert_eq!(ids(&pick_critics(&s, Some(&w), &h, 0, 2, |_| true)), ["x-top", "g-mid"]);
        // never the writer's own vendor (c-mid), never the same model twice (x-dup)
        assert_eq!(ids(&pick_critics(&s, Some(&w), &h, 0, 3, |_| true)), ["x-top", "g-mid", "x-mid"]);
        assert_eq!(ids(&pick_critics(&s, Some(&w), &h, 0, 9, |_| true)), ["x-top", "g-mid", "x-mid"]);
    }

    #[test]
    fn the_third_critic_honours_health_roles_capability_and_quota() {
        let mut s = vec![
            pm("c-top", AgentKind::Claude, Class::Frontier, "opus"),
            pm("x-top", AgentKind::Codex, Class::Frontier, "gpt-a"),
            pm("x-mid", AgentKind::Codex, Class::Balanced, "gpt-b"),
            pm("g-mid", AgentKind::Antigravity, Class::Balanced, "gem"),
        ];
        let w = s[0].clone();
        let none = [];
        let ok = |l: &[(&str, f64)], s: &[Profile], h: &Health| ids(&pick_critics_with_quota(s, Some(&w), h, 20, 3, &q(l), 0.2, |_| true));
        assert_eq!(ok(&none, &s, &Health::default()), ["x-top", "g-mid", "x-mid"]);
        // the other model is skipped when its agent is cooling (so is its sibling)
        let mut h = Health::default();
        h.record_failure(AgentKind::Codex, FailKind::RateLimit, Some(1000), "", 10);
        assert_eq!(ok(&none, &s, &h), ["g-mid"]);
        // a role that excludes the critic role
        s[2].roles = vec![Role::Main];
        assert_eq!(ok(&none, &s, &Health::default()), ["x-top", "g-mid"]);
        // not read-only capable
        s[2].roles = vec![];
        let c = pick_critics_with_quota(&s, Some(&w), &Health::default(), 20, 3, &q(&none), 0.2, |p| p.id != "x-mid");
        assert_eq!(ids(&c), ["x-top", "g-mid"]);
        // a low quota drops the extra while others are above
        let lefts = [("x-mid", 0.05)];
        assert_eq!(ok(&lefts, &s, &Health::default()), ["x-top", "g-mid"]);
    }

    #[test]
    fn the_vendor_comes_from_the_model_first_then_from_the_cli() {
        use AgentKind::{Acp, Antigravity, Claude, Codex};
        let of = |agent, model: &str| vendor(&pm("x", agent, Class::Fast, model));
        for m in ["opus", "fable", "claude-sonnet-4-6", "claude-opus-4-6-thinking", "anthropic/claude-haiku-4-5"] {
            assert_eq!(of(Antigravity, m), Vendor::Anthropic, "{m}");
        }
        for m in ["gpt-6.2-sol", "gpt-oss-120b-medium", "codex-mini", "o3-mini", "openai/o4"] {
            assert_eq!(of(Antigravity, m), Vendor::OpenAI, "{m}");
        }
        assert_eq!(of(Antigravity, "gemini-3.8-flash-high"), Vendor::Google);
        assert_eq!(of(Antigravity, "llama-4"), of(Antigravity, "llama3"));
        assert_eq!(of(Antigravity, "llama-4"), Vendor::Other("llama".into()));
        // a name nobody knows never makes claude or codex independent of itself
        assert_eq!(of(Claude, "my-alias"), Vendor::Anthropic);
        assert_eq!(of(Codex, "my-alias"), Vendor::OpenAI);
        assert_eq!(vendor(&p("x", Antigravity, Class::Fast)), Vendor::Google);
        let mut a = p("a", Acp, Class::Fast);
        for (name, want) in [("claude-code", Vendor::Anthropic), ("agy", Vendor::Google), ("goose", Vendor::Other("goose".into()))] {
            a.acp = Some(name.into());
            assert_eq!(vendor(&a), want, "{name}");
        }
    }

    /// Claude Code, codex, and what agy serves: Claude, GPT and Gemini.
    fn mixed() -> Vec<Profile> {
        vec![
            pm("claude", AgentKind::Claude, Class::Frontier, "opus"),
            pm("codex", AgentKind::Codex, Class::Balanced, "gpt-6"),
            pm("agy-claude", AgentKind::Antigravity, Class::Frontier, "claude-opus-4-6-thinking"),
            pm("agy-gpt", AgentKind::Antigravity, Class::Frontier, "gpt-oss-120b"),
            pm("agy-gemini", AgentKind::Antigravity, Class::Balanced, "gemini-3.8-pro"),
        ]
    }

    #[test]
    fn claude_served_by_agy_never_judges_or_criticises_claude_code() {
        let s = vec![mixed()[0].clone(), mixed()[2].clone()];
        let h = Health::default();
        assert!(pick_judge(&s[0], &s, &h, &q(&[]), 0.2, 0, |_| true).is_none());
        assert!(pick_critics(&s, Some(&s[0]), &h, 0, 2, |_| true).is_empty());
    }

    #[test]
    fn gemini_served_by_agy_may_review_claude_code() {
        let s = vec![mixed()[0].clone(), mixed()[2].clone(), mixed()[4].clone()];
        let h = Health::default();
        assert_eq!(pick_judge(&s[0], &s, &h, &q(&[]), 0.2, 0, |_| true).unwrap().id, "agy-gemini");
        assert_eq!(ids(&pick_critics(&s, Some(&s[0]), &h, 0, 2, |_| true)), ["agy-gemini"]);
    }

    #[test]
    fn gpt_served_by_agy_never_reviews_codex() {
        let s = mixed();
        let h = Health::default();
        assert_eq!(ids(&pick_critics(&s, Some(&s[1]), &h, 0, 9, |p| p.id != "agy-claude")), ["claude", "agy-gemini"]);
        let only = vec![s[1].clone(), s[3].clone()];
        assert!(pick_judge(&only[0], &only, &h, &q(&[]), 0.2, 0, |_| true).is_none());
        assert!(pick_critics(&only, Some(&only[0]), &h, 0, 2, |_| true).is_empty());
    }

    #[test]
    fn two_critics_are_of_two_vendors() {
        let s = mixed();
        // codex and agy-gpt are one vendor, claude and agy-claude too
        let c = pick_critics(&s, Some(&s[4]), &Health::default(), 0, 2, |_| true);
        assert_eq!(ids(&c), ["claude", "agy-gpt"]);
        // the vendor is represented by the CLI that still has quota
        let c = pick_critics_with_quota(&s, Some(&s[4]), &Health::default(), 0, 2, &q(&[("claude", 0.05)]), 0.2, |_| true);
        assert_eq!(ids(&c), ["agy-claude", "agy-gpt"]);
    }
}
