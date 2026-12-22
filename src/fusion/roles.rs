//! Who reviews: the choice of critics among the healthy profiles of the other agents.

use super::health::Health;
use super::Role;
use crate::registry::{AgentKind, Profile};

/// What makes an agent "the same one": the CLI, and for ACP the configured agent.
pub fn family(p: &Profile) -> (AgentKind, Option<&str>) {
    (p.agent, p.acp.as_deref())
}

/// Critics for a change written by `writer`: healthy, enabled profiles of OTHER agents that may
/// take the critic role and pass `capable` (verified read-only), the best class first, one per
/// agent, at most `n`. Ties keep the configuration order.
pub fn pick_critics<'a>(
    profiles: &'a [Profile],
    writer: Option<&Profile>,
    health: &Health,
    now: u64,
    n: usize,
    capable: impl Fn(&Profile) -> bool,
) -> Vec<&'a Profile> {
    let mut pool: Vec<&Profile> = super::health::healthy(profiles, health, now)
        .into_iter()
        .filter(|p| p.enabled)
        .filter(|p| p.roles.is_empty() || p.roles.contains(&Role::Critic))
        .filter(|p| writer.is_none_or(|w| family(w) != family(p)))
        .filter(|p| capable(p))
        .collect();
    pool.sort_by_key(|p| std::cmp::Reverse(p.class));
    let mut out: Vec<&Profile> = vec![];
    for p in pool {
        if out.len() >= n {
            break;
        }
        if !out.iter().any(|o| family(o) == family(p)) {
            out.push(p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::health::FailKind;
    use super::super::Class;
    use super::*;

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
    fn acp_agents_are_their_own_family() {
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
}
