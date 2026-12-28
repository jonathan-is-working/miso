//! Staffing a review: who judges, who escalates, who criticises, and what happens when a
//! multi-agent plan cannot be staffed. Such a plan falls back to one healthy agent (Single) with
//! an explicit reason, and the reviewers left out are counted. One place for the chat, `miso run`
//! and `miso route`, so they say the same thing.

use super::health::Health;
use super::learn::Learned;
use super::roles::{self, cli, independent, QuotaLeft};
use super::{Class, Pattern, Role, Tier};
use crate::registry::{AgentKind, Config, Profile};

/// A reviewer left out, as "agent: why" (the text after ": " is the counted reason).
pub type SkippedReviewer = String;

#[derive(Debug, Clone, Default)]
pub struct Staff {
    pub judge: Option<Profile>,
    pub escalate: Option<Profile>,
    pub critics: Vec<Profile>,
    /// Reviewers that could have served but were cooling down or short of quota.
    pub skipped: Vec<SkippedReviewer>,
    /// Why the multi-agent plan cannot be staffed: the turn goes on as a single pass.
    pub fallback: Option<String>,
}

impl Staff {
    /// The pattern the turn really takes, and its reason when it fell back.
    pub fn resolve(&self, pattern: Pattern, reason: String) -> (Pattern, String) {
        match &self.fallback {
            Some(f) => (Pattern::Single, format!("fallback: {f}")),
            None => (pattern, reason),
        }
    }
}

/// What staffing reads (the clock, the health file and the quotas are the caller's).
pub struct Env<'a> {
    pub profiles: &'a [Profile],
    pub health: &'a Health,
    pub now: u64,
    pub left: QuotaLeft<'a>,
    /// Soft threshold: a reviewer under it is left out while another exists.
    pub avoid_below: f64,
    /// Hard floor: a reviewer under it is never used.
    pub floor: f64,
    pub capable: &'a dyn Fn(&Profile) -> bool,
    /// Breaks ties between equal candidates (best first); None keeps the configuration order.
    pub score: Option<&'a dyn Fn(&Profile) -> f64>,
}

/// A CLI as shown in a note: `codex`, `agy`, or the ACP agent's name.
fn label(p: &Profile) -> String {
    match (p.agent, p.acp.as_deref()) {
        (AgentKind::Antigravity, _) => "agy".into(),
        (AgentKind::Acp, Some(n)) => n.to_string(),
        (k, _) => k.to_string(),
    }
}

fn note(out: &mut Vec<SkippedReviewer>, p: &Profile, why: String) {
    let s = format!("{}: {why}", label(p));
    if !out.contains(&s) {
        out.push(s);
    }
}

/// Why nobody can take a role, looking at the stages in order. `base`: enabled profiles of other
/// vendors allowed to take the role.
fn why_none(role: &str, base: &[&Profile], env: &Env) -> String {
    if base.is_empty() {
        return "no other model family available".into();
    }
    let warm: Vec<&&Profile> = base.iter().filter(|p| env.health.cooling(p.agent, env.now).is_none()).collect();
    if warm.is_empty() {
        return format!("every {role} candidate is cooling down");
    }
    let funded: Vec<&&&Profile> = warm.iter().filter(|p| (env.left)(p).is_none_or(|l| l >= env.floor)).collect();
    if funded.is_empty() {
        return format!("every {role} candidate is out of quota");
    }
    if !funded.iter().any(|p| (env.capable)(p)) {
        return format!("no {role} candidate can run read-only");
    }
    format!("no {role} available")
}

/// Staff `pattern` for a turn written by `main`; `critics` is how many critics are wanted.
pub fn staff(env: &Env, main: &Profile, pattern: Pattern, critics: usize) -> Staff {
    let mut out = Staff::default();
    if pattern == Pattern::Single {
        return out;
    }
    // hard filters: a profile whose agent is under the quota floor is not a reviewer
    let mut pool: Vec<Profile> = env.profiles.iter().filter(|p| (env.left)(p).is_none_or(|l| l >= env.floor)).cloned().collect();
    // the picks below sort stably by their own keys: ordering the pool first makes the score break their ties
    if let Some(score) = env.score {
        pool.sort_by(|a, b| score(b).total_cmp(&score(a)));
    }
    let other = |p: &&Profile| p.enabled && independent(main, p);
    // who could serve at all, to count what health and quota took away
    let role_ok = |p: &Profile, r: Role| p.roles.is_empty() || p.roles.contains(&r);
    let wanted_role = if pattern == Pattern::Cascade { Role::Judge } else { Role::Critic };
    let base: Vec<&Profile> = env
        .profiles
        .iter()
        .filter(other)
        .filter(|p| role_ok(p, wanted_role))
        .filter(|p| pattern != Pattern::Cascade || p.class >= Class::Balanced)
        .collect();
    for p in &base {
        if let Some(c) = env.health.cooling(p.agent, env.now) {
            note(&mut out.skipped, p, format!("cooling down ({})", c.reason));
        } else if (env.left)(p).is_some_and(|l| l < env.floor) {
            note(&mut out.skipped, p, "quota almost exhausted".to_string());
        }
    }
    let chosen: Vec<Profile> = match pattern {
        Pattern::Cascade => {
            out.judge = roles::pick_judge(main, &pool, env.health, env.left, env.avoid_below, env.now, env.capable).cloned();
            out.escalate = roles::pick_escalate(main, &pool, env.health, env.left, env.avoid_below, env.now).cloned();
            if out.judge.is_none() {
                out.fallback = Some(why_none("judge", &base, env));
            }
            out.judge.iter().chain(out.escalate.iter()).cloned().collect()
        }
        _ => {
            out.critics = roles::pick_critics_with_quota(
                &pool,
                Some(main),
                env.health,
                env.now,
                critics.max(1),
                env.left,
                env.avoid_below,
                env.capable,
            )
            .into_iter()
            .cloned()
            .collect();
            if out.critics.is_empty() {
                out.fallback = Some(why_none("critic", &base, env));
            }
            out.critics.clone()
        }
    };
    // a reviewer left out for a low quota while another served in its place
    for p in &base {
        let used = chosen.iter().any(|c| cli(c) == cli(p));
        let reachable = env.health.cooling(p.agent, env.now).is_none() && (env.left)(p).is_none_or(|l| l >= env.floor);
        if let (false, true, true) = (used, reachable, (env.left)(p).is_some_and(|l| l < env.avoid_below)) {
            if !chosen.is_empty() {
                note(&mut out.skipped, p, "low quota".to_string());
            }
        }
    }
    out
}

/// `staff` with the machine's health file and cached quotas.
pub fn staff_for(cfg: &Config, main: &Profile, pattern: Pattern, tier: Tier, learned: Option<&Learned>) -> Staff {
    if pattern == Pattern::Single {
        return Staff::default();
    }
    let mut agents: Vec<AgentKind> = cfg.profiles.iter().filter(|p| p.enabled).map(|p| p.agent).collect();
    agents.sort_by_key(|a| *a as u8);
    agents.dedup();
    let quotas = crate::limits::gather_cached(cfg, &agents);
    let left = |p: &Profile| crate::limits::for_profile(p, &quotas).map(|q| q.min_remaining);
    let health = Health::load_default();
    let capable = |p: &Profile| crate::adapters::review_capable(cfg, p);
    let score = |p: &Profile| learned.map_or(0.0, |l| l.score(p, left(p)));
    let env = Env {
        profiles: &cfg.profiles,
        health: &health,
        now: crate::sessions::now(),
        left: &left,
        avoid_below: cfg.avoid_below_pct / 100.0,
        floor: cfg.min_remaining_pct / 100.0,
        capable: &capable,
        score: learned.map(|_| &score as &dyn Fn(&Profile) -> f64),
    };
    staff(&env, main, pattern, cfg.routing.critics_for(tier))
}

#[cfg(test)]
mod tests {
    use super::super::health::FailKind;
    use super::*;
    use crate::registry::Config;

    fn cfg() -> Config {
        Config::parse(
            "reference = \"c-top\"\n\
             [[profile]]\nid = \"c-top\"\nagent = \"claude\"\nclass = \"frontier\"\n\
             [[profile]]\nid = \"c-mid\"\nagent = \"claude\"\nclass = \"balanced\"\n\
             [[profile]]\nid = \"x-mid\"\nagent = \"codex\"\nclass = \"balanced\"\n\
             [[profile]]\nid = \"g-mid\"\nagent = \"antigravity\"\nclass = \"balanced\"\n",
        )
        .unwrap()
    }

    fn run(c: &Config, main: &str, pattern: Pattern, h: &Health, left: &[(&str, f64)], n: usize) -> Staff {
        let m = c.profiles.iter().find(|p| p.id == main).unwrap();
        let l = |p: &Profile| left.iter().find(|(id, _)| *id == p.id).map(|(_, l)| *l);
        let cap = |_: &Profile| true;
        let env = Env { profiles: &c.profiles, health: h, now: 20, left: &l, avoid_below: 0.2, floor: 0.03, capable: &cap, score: None };
        staff(&env, m, pattern, n)
    }

    #[test]
    fn a_staffed_plan_has_no_fallback() {
        let c = cfg();
        let s = run(&c, "c-mid", Pattern::Cascade, &Health::default(), &[], 2);
        assert!(s.judge.is_some() && s.escalate.is_some() && s.fallback.is_none());
        let s = run(&c, "c-top", Pattern::Critique, &Health::default(), &[], 2);
        assert_eq!(s.critics.len(), 2);
        assert_eq!(s.resolve(Pattern::Critique, "r".into()), (Pattern::Critique, "r".into()));
    }

    #[test]
    fn no_other_family_falls_back_to_single_with_the_reason() {
        let c = Config::parse("reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\nclass = \"frontier\"\n").unwrap();
        for p in [Pattern::Cascade, Pattern::Critique] {
            let s = run(&c, "a", p, &Health::default(), &[], 2);
            assert_eq!(s.fallback.as_deref(), Some("no other model family available"));
            assert_eq!(s.resolve(p, "x".into()), (Pattern::Single, "fallback: no other model family available".into()));
        }
    }

    #[test]
    fn cooling_reviewers_are_skipped_counted_and_can_force_the_fallback() {
        let c = cfg();
        let mut h = Health::default();
        h.record_failure(AgentKind::Codex, FailKind::RateLimit, Some(1000), "429", 10);
        let s = run(&c, "c-top", Pattern::Critique, &h, &[], 2);
        assert_eq!(s.critics.len(), 1);
        assert!(s.skipped.iter().any(|x| x.starts_with("codex: cooling down")), "{:?}", s.skipped);
        h.record_failure(AgentKind::Antigravity, FailKind::Auth, None, "", 10);
        let s = run(&c, "c-top", Pattern::Critique, &h, &[], 2);
        assert_eq!(s.fallback.as_deref(), Some("every critic candidate is cooling down"));
        assert_eq!(s.skipped.len(), 2);
        let s = run(&c, "c-mid", Pattern::Cascade, &h, &[], 2);
        assert_eq!(s.fallback.as_deref(), Some("every judge candidate is cooling down"));
    }

    #[test]
    fn reviewers_under_the_quota_floor_are_left_out_and_low_ones_are_counted() {
        let c = cfg();
        let s = run(&c, "c-top", Pattern::Critique, &Health::default(), &[("x-mid", 0.01), ("g-mid", 0.01)], 2);
        assert_eq!(s.fallback.as_deref(), Some("every critic candidate is out of quota"));
        assert!(s.skipped.iter().any(|x| x.starts_with("codex: quota almost exhausted")), "{:?}", s.skipped);
        let s = run(&c, "c-top", Pattern::Critique, &Health::default(), &[("x-mid", 0.1), ("g-mid", 0.9)], 1);
        assert_eq!(s.critics.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["g-mid"]);
        assert!(s.skipped.iter().any(|x| x.starts_with("codex: low quota")), "{:?}", s.skipped);
    }

    #[test]
    fn no_read_only_capable_reviewer_is_named() {
        let c = cfg();
        let m = &c.profiles[0];
        let cap = |_: &Profile| false;
        let l = |_: &Profile| None;
        let h = Health::default();
        let env = Env { profiles: &c.profiles, health: &h, now: 0, left: &l, avoid_below: 0.2, floor: 0.03, capable: &cap, score: None };
        assert_eq!(staff(&env, m, Pattern::Critique, 2).fallback.as_deref(), Some("no critic candidate can run read-only"));
    }

    #[test]
    fn single_needs_no_staff() {
        let c = cfg();
        let s = run(&c, "c-top", Pattern::Single, &Health::default(), &[], 2);
        assert!(s.fallback.is_none() && s.critics.is_empty());
    }

    #[test]
    fn the_score_breaks_ties_between_equal_reviewers_only() {
        let c = cfg();
        let m = c.profiles.iter().find(|p| p.id == "c-mid").unwrap();
        let (l, cap, h) = (|_: &Profile| None, |_: &Profile| true, Health::default());
        let favour_g = |p: &Profile| if p.id == "g-mid" { 1.0 } else { 0.5 };
        let mut env =
            Env { profiles: &c.profiles, health: &h, now: 0, left: &l, avoid_below: 0.2, floor: 0.03, capable: &cap, score: None };
        // same class, same quota: the configuration order decides without a score
        assert_eq!(staff(&env, m, Pattern::Cascade, 2).judge.unwrap().id, "x-mid");
        env.score = Some(&favour_g);
        assert_eq!(staff(&env, m, Pattern::Cascade, 2).judge.unwrap().id, "g-mid");
        // a worse class still loses whatever the score
        let low = |p: &Profile| if p.id == "c-top" { 9.0 } else { 0.0 };
        env.score = Some(&low);
        let c2 = staff(&env, &c.profiles[0], Pattern::Critique, 1);
        assert_eq!(c2.critics.len(), 1);
    }

    #[test]
    fn claude_behind_agy_is_no_other_model_family_for_claude_code() {
        let c = Config::parse(
            "reference = \"a\"\n\
             [[profile]]\nid = \"a\"\nagent = \"claude\"\nclass = \"frontier\"\n\
             [[profile]]\nid = \"b\"\nagent = \"antigravity\"\nmodel = \"claude-sonnet-4-6\"\nclass = \"balanced\"\n",
        )
        .unwrap();
        for p in [Pattern::Cascade, Pattern::Critique] {
            let s = run(&c, "a", p, &Health::default(), &[], 2);
            assert_eq!(s.fallback.as_deref(), Some("no other model family available"));
            assert!(s.judge.is_none() && s.critics.is_empty());
        }
    }
}
