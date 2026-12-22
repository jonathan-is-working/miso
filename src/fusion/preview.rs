//! `miso route`: the review a prompt would get at a tier, worked out before anything runs. The
//! pattern is chosen by `policy` on a hypothetical change (the smallest one that triggers a
//! review), the reviewers by `roles`; nothing is launched.

use super::policy::{self, ChangeStats};
use super::signals::{Risk, Signals};
use super::table::Table;
use super::{Class, Pattern, Tier};

/// Who would take the roles of a pattern (profile ids; empty when nobody can).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Picked {
    pub judge: Option<String>,
    pub escalate: Option<String>,
    pub critics: Vec<String>,
}

/// What the preview needs: the routing's own results and a way to pick reviewers.
pub struct Input<'a> {
    pub tier: Tier,
    pub signals: &'a Signals,
    pub required: Class,
    /// The table rule that set `required`.
    pub required_rule: &'a str,
    pub table: &'a Table,
    pub main_id: &'a str,
    pub main_class: Class,
    pub min_lines: usize,
    /// The reviewers a pattern would have (a cascade's judge and escalation, or the critics).
    pub pick: &'a dyn Fn(Pattern) -> Picked,
}

fn who(p: &Option<String>) -> String {
    p.clone().unwrap_or_else(|| "none".into())
}

/// "cascade with judge a / escalate b", "critique with critics [a, b], the main revises".
fn plan_text(pattern: Pattern, p: &Picked) -> String {
    match pattern {
        Pattern::Single => "no review".to_string(),
        Pattern::Cascade => format!("cascade with judge {} / escalate {}", who(&p.judge), who(&p.escalate)),
        Pattern::Critique => format!(
            "critique with critics [{}], the main revises",
            if p.critics.is_empty() { "none".to_string() } else { p.critics.join(", ") }
        ),
    }
}

/// The reviewers the chat would pick for `main` under `pattern`: same rules as the turn itself
/// (health, cached quotas, read-only capability). Reads `health.json` and the quota cache.
pub fn pick_roster(cfg: &crate::registry::Config, main: &crate::registry::Profile, pattern: Pattern) -> Picked {
    use super::{health::Health, roles};
    if pattern == Pattern::Single {
        return Picked::default();
    }
    let mut agents: Vec<crate::registry::AgentKind> = cfg.profiles.iter().filter(|p| p.enabled).map(|p| p.agent).collect();
    agents.sort_by_key(|a| *a as u8);
    agents.dedup();
    let quotas = crate::limits::gather_cached(cfg, &agents);
    let left = |p: &crate::registry::Profile| crate::limits::for_profile(p, &quotas).map(|q| q.min_remaining);
    let (health, now, avoid) = (Health::load_default(), crate::sessions::now(), cfg.avoid_below_pct / 100.0);
    let capable = |p: &crate::registry::Profile| crate::adapters::review_capable(cfg, p);
    let id = |p: Option<&crate::registry::Profile>| p.map(|p| p.id.clone());
    match pattern {
        Pattern::Cascade => Picked {
            judge: id(roles::pick_judge(main, &cfg.profiles, &health, &left, avoid, now, capable)),
            escalate: id(roles::pick_escalate(main, &cfg.profiles, &health, &left, avoid, now)),
            critics: vec![],
        },
        _ => Picked {
            judge: None,
            escalate: None,
            critics: roles::pick_critics_with_quota(
                &cfg.profiles,
                Some(main),
                &health,
                now,
                cfg.routing.critics.max(1),
                &left,
                avoid,
                capable,
            )
            .into_iter()
            .map(|p| p.id.clone())
            .collect(),
        },
    }
}

/// The text `miso route` prints under the decision.
pub fn lines(i: &Input) -> Vec<String> {
    let s = i.signals;
    let mut out = vec![
        format!("  Signals: {}", s.line()),
        format!("  Required class: {} · main {} ({}) · rule {}", i.required, i.main_id, i.main_class, i.required_rule),
    ];
    if !matches!(i.tier, Tier::High | Tier::Max) {
        out.push(format!("  Review: none, tier {} never reviews", i.tier));
        return out;
    }
    out.push(format!("  Planned review (tier {}), judged on what the turn writes:", i.tier));
    let always = i.tier == Tier::Max || s.risk == Risk::High;
    let (changed, when) = if i.tier == Tier::Max {
        (ChangeStats { files: 1, lines: 1 }, "if the turn writes anything".to_string())
    } else if s.risk == Risk::High {
        (ChangeStats { files: 1, lines: 1 }, "if the turn writes anything (this request is high risk)".to_string())
    } else {
        (
            ChangeStats { files: 1, lines: i.min_lines.max(1) },
            format!("if the turn writes ≥ {} lines (or touches ≥ 3 files, or the selector finds it worth a review)", i.min_lines.max(1)),
        )
    };
    let hit = policy::pattern_in(i.table, i.tier, s, i.main_class, changed, false, i.min_lines, None);
    let pattern = hit.pattern;
    out.push(format!("    {when}: {} [rule {}]", plan_text(pattern, &(i.pick)(pattern)), hit.rule));
    if !always {
        out.push("    otherwise: no review".to_string());
    }
    // a text answer is read only at max, for a high-risk question
    if i.tier == Tier::Max && s.risk == Risk::High {
        let min = i.table.answer_chars_min();
        let h = policy::pattern_in(i.table, i.tier, s, i.main_class, ChangeStats::default(), false, i.min_lines, Some(min));
        out.push(format!(
            "    if it writes nothing and the answer has ≥ {min} characters: {} [rule {}]",
            plan_text(h.pattern, &(i.pick)(h.pattern)),
            h.rule
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fusion::signals::signals;

    fn run(tier: Tier, prompt: &str, class: Class) -> Vec<String> {
        let sig = signals(prompt, 0);
        let pick = |p: Pattern| match p {
            Pattern::Cascade => Picked { judge: Some("claude-sonnet".into()), escalate: Some("claude-opus".into()), critics: vec![] },
            _ => Picked { critics: vec!["codex-5".into(), "agy-pro".into()], ..Picked::default() },
        };
        let table = Table::embedded();
        let (required, rule) = policy::class_in(&table, &sig, tier);
        lines(&Input {
            tier,
            signals: &sig,
            required,
            required_rule: &rule,
            table: &table,
            main_id: "codex-mini",
            main_class: class,
            min_lines: 20,
            pick: &pick,
        })
    }

    #[test]
    fn high_names_the_trigger_the_pattern_and_the_reviewers() {
        let t = run(Tier::High, "fix the typo in the readme", Class::Balanced).join("\n");
        assert!(t.contains("Signals: kind="), "{t}");
        assert!(t.contains("Required class: balanced · main codex-mini (balanced)"), "{t}");
        assert!(
            t.contains("if the turn writes ≥ 20 lines (or touches ≥ 3 files, or the selector finds it worth a review): cascade with judge claude-sonnet / escalate claude-opus"),
            "{t}"
        );
        assert!(t.contains("otherwise: no review"), "{t}");
    }

    #[test]
    fn a_frontier_main_gets_critics_and_max_reviews_any_write() {
        let t = run(Tier::Max, "refactor the auth middleware", Class::Frontier).join("\n");
        assert!(t.contains("if the turn writes anything: critique with critics [codex-5, agy-pro], the main revises"), "{t}");
        assert!(!t.contains("otherwise"), "{t}");
    }

    #[test]
    fn a_high_risk_request_is_reviewed_whatever_its_size_and_standard_never() {
        let t = run(Tier::High, "delete the users table in the migration", Class::Balanced).join("\n");
        assert!(t.contains("if the turn writes anything (this request is high risk): cascade"), "{t}");
        let t = run(Tier::Standard, "fix the typo", Class::Balanced).join("\n");
        assert!(t.contains("Review: none, tier standard never reviews"), "{t}");
        assert!(!t.contains("Planned review"));
    }
}
