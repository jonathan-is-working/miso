//! Fusion routing policy: which class a request needs and which candidates may serve it.
//! Pure functions over the candidate list, the signals and the quota readings: no I/O.

use super::signals::{Kind, Risk, Scope, Signals};
use super::{Class, Pattern, Role, Tier};
use crate::registry::{AgentKind, Profile};

/// The class a request needs at this tier.
pub fn required_class(s: &Signals, tier: Tier) -> Class {
    if tier == Tier::Max {
        return Class::Frontier;
    }
    let base = if s.risk == Risk::High || (matches!(s.kind, Kind::Refactor | Kind::Feature) && s.scope == Scope::Multi) {
        Class::Frontier
    } else if matches!(s.kind, Kind::Question | Kind::Explain) && s.risk == Risk::Low {
        Class::Fast
    } else {
        Class::Balanced
    };
    if tier == Tier::High {
        base.max(Class::Balanced)
    } else {
        base
    }
}

/// The agent holding the conversation.
#[derive(Debug, Clone)]
pub struct Holder {
    pub agent: AgentKind,
    /// It has enough quota left to keep the conversation.
    pub eligible: bool,
    /// Note to show when it is not eligible (why the conversation moves).
    pub left_note: Option<String>,
}

#[derive(Debug)]
pub struct Narrowed<'a> {
    pub candidates: Vec<&'a Profile>,
    pub notes: Vec<String>,
    pub required: Class,
}

fn name(k: AgentKind) -> String {
    if k == AgentKind::Antigravity {
        "agy".into()
    } else {
        k.to_string()
    }
}

/// Narrow the candidates (already admissible and above `min_remaining_pct`) for a fusion tier:
/// role, capability (class >= required, else the best class there is), the agent holding the
/// conversation when it is capable, the cheapest sufficient class, then a soft quota penalty.
/// What is left goes to the selector (or is the answer when it is a single configuration).
pub fn narrow<'a>(
    cands: &[&'a Profile],
    s: &Signals,
    tier: Tier,
    avoid_below: f64,
    quota_left: &dyn Fn(&Profile) -> Option<f64>,
    holder: Option<&Holder>,
) -> Narrowed<'a> {
    let required = required_class(s, tier);
    let mut notes = vec![];
    let mut set: Vec<&'a Profile> = cands.to_vec();
    if set.is_empty() {
        return Narrowed { candidates: set, notes, required };
    }
    // roles: a profile that lists roles must list `main` (the pass that answers the user)
    let can_main: Vec<&Profile> = set.iter().copied().filter(|p| p.roles.is_empty() || p.roles.contains(&Role::Main)).collect();
    if !can_main.is_empty() && can_main.len() < set.len() {
        notes.push(format!("not main: {} (roles exclude it)", ids(set.iter().copied().filter(|p| !can_main.iter().any(|m| m.id == p.id)))));
        set = can_main;
    }
    // capability
    let before_capability = set.clone();
    let sufficient: Vec<&Profile> = set.iter().copied().filter(|p| p.class >= required).collect();
    if sufficient.is_empty() {
        let top = set.iter().map(|p| p.class).max().expect("non-empty");
        notes.push(format!("no {required} profile available, using {top}"));
        set.retain(|p| p.class == top);
    } else {
        set = sufficient;
    }
    // the agent holding the conversation, when it can do the task
    if let Some(h) = holder {
        let mine: Vec<&Profile> = set.iter().copied().filter(|p| p.agent == h.agent).collect();
        let had = before_capability.iter().any(|p| p.agent == h.agent);
        if !h.eligible {
            notes.extend(h.left_note.clone());
        } else if !mine.is_empty() {
            if mine.len() < set.len() {
                notes.push(format!("stayed on {}: its session holds the conversation", name(h.agent)));
            }
            set = mine;
        } else if had {
            notes.push(format!("switched: the task needs {required}"));
        }
    }
    // cheapest sufficient class
    let cheapest = set.iter().map(|p| p.class).min().expect("non-empty");
    set.retain(|p| p.class == cheapest);
    // soft quota penalty
    let thr = avoid_below;
    let above: Vec<&Profile> = set.iter().copied().filter(|p| quota_left(p).is_none_or(|l| l >= thr)).collect();
    if !above.is_empty() && above.len() < set.len() {
        notes.push(format!(
            "avoided: {} (under {:.0} % quota left)",
            ids(set.iter().copied().filter(|p| !above.iter().any(|a| a.id == p.id))),
            thr * 100.0
        ));
        set = above;
    }
    Narrowed { candidates: set, notes, required }
}

fn ids<'a>(it: impl Iterator<Item = &'a Profile>) -> String {
    let v: Vec<&str> = it.map(|p| p.id.as_str()).collect();
    if v.len() > 3 {
        format!("{}, {} and {} more", v[0], v[1], v.len() - 2)
    } else {
        v.join(", ")
    }
}

/// What a turn changed, counted on its diff.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChangeStats {
    pub files: usize,
    /// Added and removed lines.
    pub lines: usize,
}

/// Whether the turn that just wrote `changed` is reviewed, and how. Only a turn that wrote is
/// ever reviewed (the caller leaves read-only answers alone). `Eco` and `Standard` never review.
/// `High` reviews when a trigger holds: `min_lines` written lines, a high risk, three files or
/// more, or the selector's `review_worth`. `Max` reviews any written line. A review is a cascade
/// when the main is below the top class (a judge, then a stronger agent if needed) and a
/// critique when it is already top class (critics, then the main revises).
pub fn choose_pattern(
    tier: Tier,
    s: &Signals,
    main_class: Class,
    changed: ChangeStats,
    review_worth: bool,
    min_lines: usize,
) -> (Pattern, String) {
    if !matches!(tier, Tier::High | Tier::Max) {
        return (Pattern::Single, format!("{tier}: no review"));
    }
    if changed.lines == 0 && changed.files == 0 {
        return (Pattern::Single, "nothing written: no review".into());
    }
    let trigger = match tier {
        Tier::Max => Some("max: every written change is reviewed".to_string()),
        _ if changed.lines >= min_lines.max(1) => Some(format!("{} line(s) written (from {min_lines})", changed.lines)),
        _ if s.risk == Risk::High => Some("high risk".to_string()),
        _ if changed.files >= 3 => Some(format!("{} files written", changed.files)),
        _ if review_worth => Some("the selector found it worth a review".to_string()),
        _ => None,
    };
    match trigger {
        None => (Pattern::Single, format!("small change ({} line(s), {} file(s)): no review", changed.lines, changed.files)),
        Some(why) if main_class < Class::Frontier => {
            (Pattern::Cascade, format!("{why}; {main_class} main: a judge reads, a stronger agent takes over if needed"))
        }
        Some(why) => (Pattern::Critique, format!("{why}; frontier main: critics read, the main revises")),
    }
}

/// An answer shorter than this (in characters) is not worth a critique.
pub const MIN_ANSWER_CHARS: usize = 200;

/// Whether a turn that wrote nothing (a text answer) is criticised: only at the `Max` tier, only
/// when the question carries a high risk, and only for an answer with some substance. Always a
/// critique (critics read the answer, the main corrects it in text): there is no draft to judge.
pub fn choose_answer_review(tier: Tier, s: &Signals, answer_chars: usize) -> (Pattern, String) {
    if tier != Tier::Max {
        return (Pattern::Single, format!("{tier}: no review of a text answer"));
    }
    if s.risk != Risk::High {
        return (Pattern::Single, "nothing written, not a high-risk question: no review".into());
    }
    if answer_chars < MIN_ANSWER_CHARS {
        return (Pattern::Single, format!("answer of {answer_chars} character(s) (under {MIN_ANSWER_CHARS}): no review"));
    }
    (Pattern::Critique, "max: a high-risk answer is read by critics, the main corrects it in text".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_answer_is_criticised_only_at_max_for_a_high_risk_question() {
        let long = MIN_ANSWER_CHARS;
        let hi = s(Kind::Explain, Scope::Small, Risk::High);
        let lo = s(Kind::Explain, Scope::Small, Risk::Low);
        assert_eq!(choose_answer_review(Tier::Max, &hi, long).0, Pattern::Critique);
        assert_eq!(choose_answer_review(Tier::High, &hi, long).0, Pattern::Single);
        assert_eq!(choose_answer_review(Tier::Standard, &hi, long).0, Pattern::Single);
        assert_eq!(choose_answer_review(Tier::Max, &lo, long).0, Pattern::Single);
        let (p, why) = choose_answer_review(Tier::Max, &hi, long - 1);
        assert_eq!(p, Pattern::Single);
        assert!(why.contains("no review"));
    }

    fn s(kind: Kind, scope: Scope, risk: Risk) -> Signals {
        Signals { kind, scope, risk, continuation: false, paths: vec![] }
    }

    use crate::registry::Config;

    /// (id, agent, class) -> a config; the first id is the reference.
    fn cfg(spec: &[(&str, &str, &str)]) -> Config {
        let mut t = format!("reference = \"{}\"\n", spec[0].0);
        for (id, agent, class) in spec {
            t.push_str(&format!("[[profile]]\nid = \"{id}\"\nagent = \"{agent}\"\nclass = \"{class}\"\n"));
        }
        Config::parse(&t).unwrap()
    }

    fn narrowed(
        c: &Config,
        kind: Kind,
        risk: Risk,
        tier: Tier,
        left: &[(&str, f64)],
        holder: Option<&Holder>,
    ) -> (Vec<String>, Vec<String>) {
        let cands: Vec<&Profile> = c.profiles.iter().collect();
        let q = |p: &Profile| left.iter().find(|(id, _)| *id == p.id).map(|(_, l)| *l);
        let n = narrow(&cands, &s(kind, Scope::Small, risk), tier, 0.2, &q, holder);
        (n.candidates.iter().map(|p| p.id.clone()).collect(), n.notes)
    }

    fn holder(agent: AgentKind) -> Holder {
        Holder { agent, eligible: true, left_note: None }
    }

    const MIX: &[(&str, &str, &str)] = &[
        ("c-top", "claude", "frontier"),
        ("c-mid", "claude", "balanced"),
        ("c-low", "claude", "fast"),
        ("x-mid", "codex", "balanced"),
        ("x-low", "codex", "fast"),
    ];

    #[test]
    fn the_class_filter_keeps_what_is_capable_enough_then_the_cheapest() {
        let c = cfg(MIX);
        // balanced needed: c-top, c-mid, x-mid qualify, the cheapest class (balanced) is kept
        let (ids, _) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[], None);
        assert_eq!(ids, ["c-mid", "x-mid"]);
        let (ids, _) = narrowed(&c, Kind::Question, Risk::Low, Tier::Standard, &[], None);
        assert_eq!(ids, ["c-low", "x-low"], "a question is fast work");
        let (ids, _) = narrowed(&c, Kind::Edit, Risk::High, Tier::Standard, &[], None);
        assert_eq!(ids, ["c-top"], "risk needs frontier");
        let (ids, _) = narrowed(&c, Kind::Question, Risk::Low, Tier::High, &[], None);
        assert_eq!(ids, ["c-mid", "x-mid"], "high never goes below balanced");
        let (ids, _) = narrowed(&c, Kind::Question, Risk::Low, Tier::Max, &[], None);
        assert_eq!(ids, ["c-top"], "max is frontier");
    }

    #[test]
    fn without_a_capable_profile_the_best_class_available_is_used() {
        let c = cfg(&[("a", "claude", "fast"), ("b", "codex", "balanced"), ("c", "codex", "fast")]);
        let (ids, notes) = narrowed(&c, Kind::Edit, Risk::High, Tier::Standard, &[], None);
        assert_eq!(ids, ["b"]);
        assert_eq!(notes, ["no frontier profile available, using balanced"]);
        let c = cfg(&[("a", "claude", "fast")]);
        let (ids, notes) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[], None);
        assert_eq!((ids, notes), (vec!["a".to_string()], vec!["no balanced profile available, using fast".to_string()]));
    }

    #[test]
    fn the_cheapest_sufficient_class_wins_even_when_a_stronger_one_has_more_quota() {
        let c = cfg(MIX);
        let (ids, _) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[("c-top", 0.9), ("c-mid", 0.5), ("x-mid", 0.5)], None);
        assert_eq!(ids, ["c-mid", "x-mid"]);
    }

    #[test]
    fn quota_is_a_soft_penalty_while_something_else_is_above_the_threshold() {
        let c = cfg(MIX);
        let (ids, notes) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[("c-mid", 0.1), ("x-mid", 0.6)], None);
        assert_eq!(ids, ["x-mid"]);
        assert_eq!(notes, ["avoided: c-mid (under 20 % quota left)"]);
        // all under the threshold: nothing is dropped
        let (ids, notes) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[("c-mid", 0.1), ("x-mid", 0.05)], None);
        assert_eq!(ids, ["c-mid", "x-mid"]);
        assert!(notes.is_empty());
        // an unknown quota counts as roomy
        let (ids, _) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[("c-mid", 0.1)], None);
        assert_eq!(ids, ["x-mid"]);
    }

    #[test]
    fn the_holder_keeps_the_conversation_when_it_is_capable() {
        let c = cfg(MIX);
        let h = holder(AgentKind::Codex);
        let (ids, notes) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[], Some(&h));
        assert_eq!(ids, ["x-mid"]);
        assert_eq!(notes, ["stayed on codex: its session holds the conversation"]);
        // it picks its own cheapest sufficient profile
        let (ids, _) = narrowed(&c, Kind::Question, Risk::Low, Tier::Standard, &[], Some(&holder(AgentKind::Claude)));
        assert_eq!(ids, ["c-low"]);
    }

    #[test]
    fn the_holder_is_left_when_it_has_no_profile_of_a_sufficient_class() {
        let c = cfg(MIX);
        let h = holder(AgentKind::Codex);
        let (ids, notes) = narrowed(&c, Kind::Edit, Risk::High, Tier::Standard, &[], Some(&h));
        assert_eq!(ids, ["c-top"]);
        assert_eq!(notes, ["switched: the task needs frontier"]);
    }

    #[test]
    fn a_holder_without_enough_quota_does_not_stick_and_says_why() {
        let c = cfg(MIX);
        let h = Holder { agent: AgentKind::Codex, eligible: false, left_note: Some("left codex: low".into()) };
        let (ids, notes) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[], Some(&h));
        assert_eq!(ids, ["c-mid", "x-mid"]);
        assert_eq!(notes, ["left codex: low"]);
    }

    #[test]
    fn a_holder_with_no_profile_left_is_ignored_quietly() {
        let c = cfg(&[("c-mid", "claude", "balanced")]);
        let (ids, notes) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[], Some(&holder(AgentKind::Codex)));
        assert_eq!(ids, ["c-mid"]);
        assert!(notes.is_empty());
        // and when it is the only agent there is nothing to announce either
        let (_, notes) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[], Some(&holder(AgentKind::Claude)));
        assert!(notes.is_empty());
    }

    #[test]
    fn the_holder_in_the_best_class_available_keeps_the_conversation() {
        let c = cfg(&[("c", "claude", "balanced"), ("x", "codex", "fast")]);
        let (ids, notes) = narrowed(&c, Kind::Edit, Risk::High, Tier::Standard, &[], Some(&holder(AgentKind::Claude)));
        assert_eq!(ids, ["c"]);
        assert_eq!(notes, ["no frontier profile available, using balanced"]);
    }

    #[test]
    fn roles_exclude_profiles_that_cannot_answer_the_user() {
        let t = "reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\nclass = \"balanced\"\nroles = [\"judge\"]\n\
                 [[profile]]\nid = \"b\"\nagent = \"codex\"\nclass = \"balanced\"\nroles = [\"main\", \"judge\"]\n";
        let c = Config::parse(t).unwrap();
        let (ids, notes) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[], None);
        assert_eq!(ids, ["b"]);
        assert_eq!(notes, ["not main: a (roles exclude it)"]);
        let c = Config::parse(&t.replace("\"main\", ", "")).unwrap();
        let (ids, _) = narrowed(&c, Kind::Edit, Risk::Low, Tier::Standard, &[], None);
        assert_eq!(ids, ["a", "b"], "when none can be main, none is excluded");
    }

    #[test]
    fn an_empty_candidate_list_stays_empty() {
        let n = narrow(&[], &s(Kind::Edit, Scope::Small, Risk::Low), Tier::Standard, 0.2, &|_| None, None);
        assert!(n.candidates.is_empty());
    }

    #[test]
    fn required_class_table() {
        use Class::*;
        use Kind::*;
        use Risk::{High as Hi, Low};
        use Scope::{Multi, Small};
        let table = [
            // (signals, standard, high, max)
            (s(Question, Small, Low), Fast, Balanced, Frontier),
            (s(Explain, Multi, Low), Fast, Balanced, Frontier),
            (s(Question, Small, Hi), Frontier, Frontier, Frontier),
            (s(Edit, Small, Low), Balanced, Balanced, Frontier),
            (s(Bugfix, Small, Low), Balanced, Balanced, Frontier),
            (s(Review, Multi, Low), Balanced, Balanced, Frontier),
            (s(Ops, Small, Low), Balanced, Balanced, Frontier),
            (s(Refactor, Small, Low), Balanced, Balanced, Frontier),
            (s(Refactor, Multi, Low), Frontier, Frontier, Frontier),
            (s(Feature, Multi, Low), Frontier, Frontier, Frontier),
            (s(Feature, Small, Low), Balanced, Balanced, Frontier),
            (s(Edit, Small, Hi), Frontier, Frontier, Frontier),
            (s(Bugfix, Multi, Low), Balanced, Balanced, Frontier),
        ];
        for (sig, std, high, max) in table {
            assert_eq!(required_class(&sig, Tier::Standard), std, "{sig:?} standard");
            assert_eq!(required_class(&sig, Tier::High), high, "{sig:?} high");
            assert_eq!(required_class(&sig, Tier::Max), max, "{sig:?} max");
        }
    }

    fn sg(risk: Risk) -> Signals {
        s(Kind::Edit, Scope::Small, risk)
    }

    #[test]
    fn choose_pattern_table() {
        use Class::*;
        use Pattern::*;
        let c = |files, lines| ChangeStats { files, lines };
        let table = [
            // (tier, risk, class, changed, review_worth, expected)
            (Tier::Eco, Risk::High, Balanced, c(5, 500), true, Single),
            (Tier::Standard, Risk::High, Balanced, c(5, 500), true, Single),
            (Tier::High, Risk::Low, Balanced, c(1, 5), false, Single),
            (Tier::High, Risk::Low, Balanced, c(1, 20), false, Cascade),
            (Tier::High, Risk::Low, Balanced, c(1, 19), false, Single),
            (Tier::High, Risk::High, Fast, c(1, 2), false, Cascade),
            (Tier::High, Risk::Low, Fast, c(3, 6), false, Cascade),
            (Tier::High, Risk::Low, Fast, c(2, 6), false, Single),
            (Tier::High, Risk::Low, Balanced, c(1, 2), true, Cascade),
            (Tier::High, Risk::Low, Frontier, c(1, 40), false, Critique),
            (Tier::High, Risk::High, Frontier, c(1, 1), false, Critique),
            (Tier::Max, Risk::Low, Balanced, c(1, 1), false, Cascade),
            (Tier::Max, Risk::Low, Frontier, c(1, 1), false, Critique),
            (Tier::Max, Risk::Low, Frontier, c(0, 0), false, Single),
            (Tier::High, Risk::High, Frontier, c(0, 0), true, Single),
        ];
        for (tier, risk, class, changed, worth, want) in table {
            let (p, why) = choose_pattern(tier, &sg(risk), class, changed, worth, 20);
            assert_eq!(p, want, "{tier} {risk} {class} {changed:?} worth={worth}: {why}");
            assert!(!why.is_empty());
        }
    }

    #[test]
    fn choose_pattern_honours_the_configured_minimum_and_names_the_trigger() {
        let (p, why) = choose_pattern(Tier::High, &sg(Risk::Low), Class::Balanced, ChangeStats { files: 1, lines: 8 }, false, 5);
        assert_eq!(p, Pattern::Cascade);
        assert!(why.contains("8 line(s) written (from 5)"), "{why}");
        let (_, why) = choose_pattern(Tier::High, &sg(Risk::High), Class::Fast, ChangeStats { files: 1, lines: 1 }, false, 20);
        assert!(why.contains("high risk"), "{why}");
        let (_, why) = choose_pattern(Tier::Max, &sg(Risk::Low), Class::Frontier, ChangeStats { files: 1, lines: 1 }, false, 20);
        assert!(why.contains("critics read"), "{why}");
    }
}
