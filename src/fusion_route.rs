//! Fusion routing through `decide_auto`: rules, the class policy, the sticky agent, the single
//! candidate that needs no selector call, and what the selector is told.

use crate::fusion::learn::Learned;
use crate::fusion::{Exchange, Input, Tier};
use crate::quotas::{AgentQuota, QuotaRow, SourceKind, Window};
use crate::registry::{AgentKind, Config};
use crate::selector::LlmReply;
use crate::{decide_auto_in, sessions, Deps, Prefer};
use std::cell::{Cell, RefCell};

fn config() -> Config {
    Config::parse(
        "reference = \"claude-top\"\n\
         [[profile]]\nid = \"claude-top\"\nagent = \"claude\"\nclass = \"frontier\"\n\
         [[profile]]\nid = \"claude-mid\"\nagent = \"claude\"\nclass = \"balanced\"\n\
         [[profile]]\nid = \"claude-low\"\nagent = \"claude\"\nclass = \"fast\"\n\
         [[profile]]\nid = \"codex-mid\"\nagent = \"codex\"\nclass = \"balanced\"\n\
         [[profile]]\nid = \"codex-low\"\nagent = \"codex\"\nclass = \"fast\"\n\
         [[rule]]\ncontains = [\"deploy\"]\nprofile = \"codex-low\"\n",
    )
    .unwrap()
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

struct Run {
    id: String,
    source: String,
    notes: Vec<String>,
    calls: usize,
    prompt: String,
    review_worth: bool,
    cont: Option<crate::fusion::continuity::Record>,
}

/// Route `prompt`; the stand-in selector answers `answer` (a profile id) and records its prompt.
fn run(c: &Config, prompt: &str, tier: Tier, used: Option<(f64, f64)>, prefer: Option<Prefer>, input: &Input, answer: &str) -> Run {
    run_learned(c, prompt, tier, used, prefer, input, answer, None)
}

#[allow(clippy::too_many_arguments)]
fn run_learned(
    c: &Config,
    prompt: &str,
    tier: Tier,
    used: Option<(f64, f64)>,
    prefer: Option<Prefer>,
    input: &Input,
    answer: &str,
    learned: Option<&Learned>,
) -> Run {
    let qs: Vec<AgentQuota> = used.map(|(a, b)| vec![quota("claude", a), quota("codex", b)]).unwrap_or_default();
    let exe_ok = |_: AgentKind| true;
    let gather = move |_: &Config, _: &[AgentKind]| qs.clone();
    let calls = Cell::new(0);
    let seen = RefCell::new(String::new());
    let reply = format!("{{\"selected_config_id\":\"{answer}\",\"reason\":\"ok\",\"uncertain\":false,\"review_worth\":true}}");
    let llm = |_: &str, user: &str| {
        calls.set(calls.get() + 1);
        *seen.borrow_mut() = user.to_string();
        Ok(LlmReply { text: reply.clone(), usage: None })
    };
    let deps =
        Deps { exe_ok: &exe_ok, gather: &gather, llm: Some(&llm), health: &crate::fusion::health::Health::default(), now: 0, learned };
    let (d, notes) = decide_auto_in(c, &std::env::temp_dir(), prompt, false, prefer.as_ref(), &deps, tier, input).unwrap();
    Run {
        id: d.profile.id,
        source: format!("{:?}", d.source).split('(').next().unwrap().to_string(),
        notes,
        calls: calls.get(),
        prompt: seen.into_inner(),
        review_worth: d.review_worth,
        cont: d.continuity,
    }
}

fn stick(c: &Config, agent: AgentKind, keep: Option<&str>) -> Option<Prefer> {
    let keep = keep.map(|id| c.profiles.iter().find(|p| p.id == id).unwrap().clone());
    Some(Prefer { agent, keep, min_left: 0.1, lock: None })
}

fn has(r: &Run, needle: &str) -> bool {
    r.notes.iter().any(|n| n.contains(needle))
}

#[test]
fn quota_dominance_is_replaced_by_the_soft_penalty_in_fusion_tiers() {
    let c = Config::parse(
        "reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\nclass = \"balanced\"\n\
         [[profile]]\nid = \"b\"\nagent = \"codex\"\nclass = \"balanced\"\n",
    )
    .unwrap();
    let eco = run(&c, "change the colour", Tier::Eco, Some((0.9, 0.1)), None, &Input::default(), "a");
    assert_eq!((eco.id.as_str(), eco.source.as_str(), eco.calls), ("b", "Quota", 0));
    let std = run(&c, "change the colour", Tier::Standard, Some((0.9, 0.1)), None, &Input::default(), "a");
    assert_eq!((std.id.as_str(), std.source.as_str(), std.calls), ("b", "SingleCandidate", 0));
    assert!(std.notes.iter().any(|n| n.starts_with("avoided: a")));
    // both under the threshold: no dominance, no penalty, the selector decides
    let both = run(&c, "change the colour", Tier::Standard, Some((0.9, 0.9)), None, &Input::default(), "a");
    assert_eq!((both.id.as_str(), both.source.as_str(), both.calls), ("a", "Llm", 1));
}

#[test]
fn the_soft_quota_penalty_leaves_a_single_candidate_and_no_selector_call() {
    let c = config();
    let r = run(&c, "change the colour of the button", Tier::Standard, Some((0.9, 0.1)), None, &Input::default(), "claude-mid");
    assert_eq!((r.id.as_str(), r.source.as_str(), r.calls), ("codex-mid", "SingleCandidate", 0));
    assert!(has(&r, "avoided: claude-mid"), "{:?}", r.notes);
}

#[test]
fn a_rule_still_wins_whatever_the_class() {
    let c = config();
    for t in [Tier::Standard, Tier::High, Tier::Max] {
        let r = run(&c, "deploy the auth service", t, Some((0.1, 0.1)), None, &Input::default(), "claude-top");
        assert_eq!((r.id.as_str(), r.source.as_str(), r.calls), ("codex-low", "Rule", 0), "{t}");
    }
}

#[test]
fn a_single_frontier_profile_needs_no_selector_call() {
    let c = config();
    let r = run(&c, "fix the auth middleware", Tier::Standard, Some((0.1, 0.1)), None, &Input::default(), "codex-mid");
    assert_eq!((r.id.as_str(), r.source.as_str(), r.calls), ("claude-top", "SingleCandidate", 0));
    assert!(has(&r, "required class: frontier"));
    assert!(has(&r, "signals: kind=bugfix; scope=small; risk=high"));
}

#[test]
fn several_candidates_go_to_the_selector_with_signals_classes_and_exchanges() {
    let c = config();
    let input = Input {
        exchanges: vec![Exchange {
            user: "make the parser faster".into(),
            reply: "done, 12 % faster".into(),
            files: vec!["src/parser.rs".into()],
        }],
        ..Input::default()
    };
    let r = run(&c, "change the colour of the button", Tier::Standard, Some((0.1, 0.1)), None, &input, "claude-mid");
    assert_eq!((r.id.as_str(), r.source.as_str(), r.calls), ("claude-mid", "Llm", 1));
    assert!(r.review_worth, "review_worth reaches the decision");
    assert!(r.prompt.contains("Signals: kind=edit; scope=small; risk=low"), "{}", r.prompt);
    assert!(r.prompt.contains("Required class: balanced"));
    assert!(r.prompt.contains("id=codex-mid") && r.prompt.contains("class=balanced"));
    assert!(!r.prompt.contains("id=claude-low"), "fast profiles are below the required class");
    assert!(r.prompt.contains("user: make the parser faster") && r.prompt.contains("files touched: src/parser.rs"));
}

#[test]
fn eco_never_sets_review_worth_nor_adds_fusion_text() {
    let c = config();
    let r = run(&c, "change the colour of the button", Tier::Eco, Some((0.1, 0.1)), None, &Input::default(), "claude-mid");
    assert!(!r.prompt.contains("Signals:") && !r.prompt.contains("class="));
    assert!(r.notes.iter().all(|n| !n.starts_with("signals")));
}

#[test]
fn the_sticky_agent_keeps_the_conversation_when_capable() {
    // continuity off: the previous behaviour, the holder narrows the candidates
    let mut c = config();
    c.routing.continuity = "off".into();
    let r = run(
        &c,
        "change the colour of the button",
        Tier::Standard,
        Some((0.1, 0.1)),
        stick(&c, AgentKind::Codex, None),
        &Input::default(),
        "claude-mid",
    );
    assert_eq!((r.id.as_str(), r.source.as_str(), r.calls), ("codex-mid", "SingleCandidate", 0));
    assert!(has(&r, "stayed on codex"));
    assert!(!has(&r, "switch cost"));
}

#[test]
fn the_agent_is_switched_with_its_cost_when_it_cannot_do_the_task() {
    let mut c = config();
    c.routing.continuity = "off".into();
    let input = Input { handoff_chars: Some(4200), holder_ctx: (Some(1000), Some(200_000)), ..Input::default() };
    let r = run(&c, "fix the auth middleware", Tier::Standard, Some((0.1, 0.1)), stick(&c, AgentKind::Codex, None), &input, "claude-top");
    assert_eq!(r.id, "claude-top");
    assert!(has(&r, "switched: the task needs frontier"), "{:?}", r.notes);
    assert!(
        has(&r, "switch cost: ~4200 characters of conversation handed over as an excerpt; codex had used 1000 of 200000 tokens"),
        "{:?}",
        r.notes
    );
}

#[test]
fn a_continuation_keeps_the_exact_profile() {
    let c = config();
    let r =
        run(&c, "ok", Tier::Standard, Some((0.1, 0.1)), stick(&c, AgentKind::Codex, Some("codex-low")), &Input::default(), "claude-top");
    assert_eq!((r.id.as_str(), r.source.as_str(), r.calls), ("codex-low", "Continue", 0));
}

#[test]
fn max_asks_for_frontier_and_high_never_goes_below_balanced() {
    let c = config();
    let r = run(&c, "what does this function do?", Tier::Max, Some((0.1, 0.1)), None, &Input::default(), "codex-mid");
    assert_eq!((r.id.as_str(), r.source.as_str()), ("claude-top", "SingleCandidate"));
    let r = run(&c, "what does this function do?", Tier::High, Some((0.1, 0.1)), None, &Input::default(), "codex-mid");
    assert_eq!((r.id.as_str(), r.calls), ("codex-mid", 1));
    assert!(r.prompt.contains("Required class: balanced"));
    let r = run(&c, "what does this function do?", Tier::Standard, Some((0.1, 0.1)), None, &Input::default(), "codex-low");
    assert!(r.prompt.contains("Required class: fast") && r.prompt.contains("id=claude-low") && !r.prompt.contains("id=claude-mid"));
}

#[test]
fn the_unavailable_class_falls_back_to_the_best_available_with_a_note() {
    let c = Config::parse("reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\nclass = \"fast\"\n[[profile]]\nid = \"b\"\nagent = \"codex\"\nclass = \"fast\"\n")
        .unwrap();
    let r = run(&c, "fix the auth middleware", Tier::Standard, Some((0.1, 0.1)), None, &Input::default(), "b");
    assert!(has(&r, "no frontier profile available, using fast"));
    assert_eq!((r.id.as_str(), r.calls), ("b", 1));
}

#[test]
fn the_quota_floor_still_excludes_before_the_class_policy() {
    let c = config();
    // claude is out (99 % used): the frontier profile is excluded, codex-mid is the best left
    let r = run(&c, "fix the auth middleware", Tier::Standard, Some((0.99, 0.1)), None, &Input::default(), "codex-mid");
    assert!(has(&r, "excluded:"));
    assert!(has(&r, "no frontier profile available, using balanced"));
    assert_eq!(r.id, "codex-mid");
}

#[test]
fn a_failing_profile_is_replaced_by_its_twin_in_fusion_tiers_and_eco_ignores_it() {
    let c = config();
    let l = Learned::with_runs("claude-mid", 6, 10);
    let std = run_learned(&c, "change the colour of the button", Tier::Standard, None, None, &Input::default(), "claude-mid", Some(&l));
    assert_eq!((std.id.as_str(), std.source.as_str(), std.calls), ("codex-mid", "SingleCandidate", 0));
    assert!(has(&std, "learned: claude-mid failed or was undone in 60% of its last 10 runs"), "{:?}", std.notes);
    // eco never reads what was learned
    let eco = run_learned(&c, "change the colour of the button", Tier::Eco, None, None, &Input::default(), "claude-mid", Some(&l));
    let plain = run(&c, "change the colour of the button", Tier::Eco, None, None, &Input::default(), "claude-mid");
    assert_eq!((eco.id, eco.notes), (plain.id, plain.notes));
}

#[test]
fn the_class_decision_names_its_rule_in_the_notes_and_on_the_decision() {
    let c = config();
    let r = run(&c, "fix the auth middleware", Tier::Standard, Some((0.1, 0.1)), None, &Input::default(), "codex-mid");
    assert!(has(&r, "required class: frontier (rule class-risk-high)"), "{:?}", r.notes);
    let r = run(&c, "change the colour of the button", Tier::High, Some((0.1, 0.1)), None, &Input::default(), "claude-mid");
    assert!(has(&r, "(rule class-default)"), "{:?}", r.notes);
    let eco = run(&c, "change the colour of the button", Tier::Eco, Some((0.1, 0.1)), None, &Input::default(), "claude-mid");
    assert!(!has(&eco, "rule "), "{:?}", eco.notes);
}

/// `n` finished runs of `id` (`bad` of them failed), as the history of the last days.
fn runs_of(c: &Config, id: &str, n: usize, bad: usize) -> Vec<crate::sessions::Task> {
    use crate::fusion::stats::tests::task;
    (0..n)
        .map(|i| {
            let st = if i < bad { crate::sessions::Status::Failed } else { crate::sessions::Status::Finished };
            let mut t = task(0, "main", st, None, 0.1, 1);
            t.id = format!("{id}-{i}");
            t.profile = c.profiles.iter().find(|p| p.id == id).unwrap().clone();
            t
        })
        .collect()
}

fn lessons(c: &Config, hist: &[(&str, usize, usize)]) -> Learned {
    let tasks: Vec<_> = hist.iter().flat_map(|(id, n, bad)| runs_of(c, id, *n, *bad)).collect();
    crate::fusion::learn::learned(&tasks, crate::fusion::stats::tests::NOW, 30)
}

#[test]
fn a_class_is_ordered_by_quality_and_quota_and_the_rank_is_explained() {
    let c = config();
    let cm = ("claude-mid", 10, 2); // quality 0.8
    let xm = ("codex-mid", 10, 0); // quality 1.0
    let l = lessons(&c, &[cm, xm]);
    let r = run_learned(&c, "change the colour of the button", Tier::Standard, None, None, &Input::default(), "claude-mid", Some(&l));
    let rank = r.notes.iter().find(|n| n.starts_with("rank: ")).expect("a rank note");
    assert_eq!(rank, "rank: codex-mid 1.00 > claude-mid 0.80", "{:?}", r.notes);
    // the better profile is nearly out of quota: the other one goes first and the quota is named
    let r = run_learned(
        &c,
        "change the colour of the button",
        Tier::Standard,
        Some((0.1, 0.65)),
        None,
        &Input::default(),
        "claude-mid",
        Some(&l),
    );
    let rank = r.notes.iter().find(|n| n.starts_with("rank: ")).expect("a rank note");
    assert_eq!(rank, "rank: claude-mid 0.72 > codex-mid 0.35 (quota 35%)", "{:?}", r.notes);
    // no history, no rank
    let r = run_learned(
        &c,
        "change the colour of the button",
        Tier::Standard,
        None,
        None,
        &Input::default(),
        "claude-mid",
        Some(&Learned::default()),
    );
    assert!(!has(&r, "rank:"), "{:?}", r.notes);
}

#[test]
fn eco_ignores_the_quota_aware_score() {
    let c = config();
    let l = lessons(&c, &[("claude-mid", 10, 4), ("codex-mid", 10, 0)]);
    let eco =
        run_learned(&c, "change the colour of the button", Tier::Eco, Some((0.1, 0.65)), None, &Input::default(), "claude-mid", Some(&l));
    let plain = run(&c, "change the colour of the button", Tier::Eco, Some((0.1, 0.65)), None, &Input::default(), "claude-mid");
    assert_eq!((eco.id, eco.notes), (plain.id, plain.notes));
}

// ───── continuity: keep the agent holding the conversation, or switch

use crate::fusion::continuity::Outcome;

fn rec(r: &Run) -> (Outcome, &str) {
    let c = r.cont.as_ref().expect("a continuity record");
    (c.outcome, c.rule.as_str())
}

fn with_router(router: bool, tokens: Option<u64>) -> Input {
    Input { native_router: Some(router), holder_ctx: (tokens, None), ..Input::default() }
}

#[test]
fn a_capable_holder_is_kept_without_a_selector_call() {
    let c = config();
    let r = run(
        &c,
        "change the colour of the button",
        Tier::Standard,
        Some((0.1, 0.1)),
        stick(&c, AgentKind::Codex, None),
        &with_router(true, None),
        "claude-mid",
    );
    assert_eq!((r.id.as_str(), r.source.as_str(), r.calls), ("codex-mid", "Continue", 0));
    assert_eq!(rec(&r), (Outcome::Keep, "keep-default"));
    assert!(!r.cont.as_ref().unwrap().selector_saved, "one balanced codex profile: no selector call either way");
    // two efforts of the holder's model: the selector would have been asked to pick one
    let two = Config::parse(
        "reference = \"m\"\n[[profile]]\nid = \"m\"\nagent = \"codex\"\nclass = \"balanced\"\neffort = \"medium\"\n\
         [[profile]]\nid = \"h\"\nagent = \"codex\"\nclass = \"balanced\"\neffort = \"high\"\n\
         [[profile]]\nid = \"c\"\nagent = \"claude\"\nclass = \"balanced\"\n",
    )
    .unwrap();
    let r = run(
        &two,
        "change the colour of the button",
        Tier::Standard,
        Some((0.1, 0.1)),
        stick(&two, AgentKind::Codex, None),
        &with_router(true, None),
        "c",
    );
    assert_eq!((r.id.as_str(), r.calls), ("m", 0));
    assert!(r.cont.as_ref().unwrap().selector_saved);
    assert!(has(&r, "continuity: keep codex (rule keep-default)"), "{:?}", r.notes);
}

#[test]
fn a_downgrade_never_switches_and_keeps_the_last_profile() {
    let c = config();
    let input = Input { holder_profile: Some("claude-top".into()), ..with_router(true, None) };
    let r =
        run(&c, "what does this function do?", Tier::Standard, Some((0.1, 0.1)), stick(&c, AgentKind::Claude, None), &input, "codex-low");
    assert_eq!((r.id.as_str(), r.source.as_str(), r.calls), ("claude-top", "Continue", 0));
    assert_eq!(rec(&r), (Outcome::Keep, "keep-downgrade"));
}

#[test]
fn a_holder_below_the_required_class_is_switched_at_high_risk() {
    let c = config();
    let r = run(
        &c,
        "fix the auth middleware",
        Tier::Standard,
        Some((0.1, 0.1)),
        stick(&c, AgentKind::Codex, None),
        &with_router(true, Some(500_000)),
        "claude-top",
    );
    assert_eq!((r.id.as_str(), r.calls), ("claude-top", 0));
    assert_eq!(rec(&r), (Outcome::SwitchCapability, "switch-capability-risk"));
    assert_eq!(r.cont.as_ref().unwrap().switch_cost_tokens, Some(500_000));
}

#[test]
fn the_cost_guard_keeps_a_big_conversation_that_can_delegate() {
    let c = config();
    // max needs a frontier class for anything; the holder is codex (balanced at best)
    let big = |router| with_router(router, Some(100_000));
    let r = run(&c, "rename the button label", Tier::Max, Some((0.1, 0.1)), stick(&c, AgentKind::Codex, None), &big(true), "claude-top");
    assert_eq!((r.id.as_str(), r.source.as_str(), r.calls), ("codex-mid", "Continue", 0));
    assert_eq!(rec(&r), (Outcome::Keep, "keep-cost-guard"));
    // no native router: it cannot delegate, the switch goes ahead
    let r = run(&c, "rename the button label", Tier::Max, Some((0.1, 0.1)), stick(&c, AgentKind::Codex, None), &big(false), "claude-top");
    assert_eq!((r.id.as_str(), r.calls), ("claude-top", 0));
    assert_eq!(rec(&r), (Outcome::SwitchCapability, "switch-capability"));
    // a small conversation is cheap to leave
    let r = run(
        &c,
        "rename the button label",
        Tier::Max,
        Some((0.1, 0.1)),
        stick(&c, AgentKind::Codex, None),
        &with_router(true, Some(1_000)),
        "claude-top",
    );
    assert_eq!(rec(&r), (Outcome::SwitchCapability, "switch-capability"));
}

#[test]
fn a_holder_under_the_minimum_quota_is_left() {
    let c = config();
    // codex has 10 % left: above the exclusion threshold, under switch_min_quota_pct (15)
    let r = run(
        &c,
        "change the colour of the button",
        Tier::Standard,
        Some((0.1, 0.9)),
        stick(&c, AgentKind::Codex, None),
        &with_router(true, None),
        "claude-mid",
    );
    assert_eq!(r.id, "claude-mid");
    assert_eq!(rec(&r), (Outcome::SwitchQuota, "switch-quota"));
    assert!(has(&r, "left codex"), "{:?}", r.notes);
    // the threshold is configurable
    let mut c = config();
    c.routing.switch_min_quota_pct = 5.0;
    let r = run(
        &c,
        "change the colour of the button",
        Tier::Standard,
        Some((0.1, 0.9)),
        stick(&c, AgentKind::Codex, None),
        &with_router(true, None),
        "claude-mid",
    );
    assert_eq!(rec(&r), (Outcome::Keep, "keep-default"));
}

#[test]
fn a_holder_that_just_failed_is_left() {
    let c = config();
    let input = Input { exclude: vec![AgentKind::Codex], ..with_router(true, None) };
    let r = run(
        &c,
        "change the colour of the button",
        Tier::Standard,
        Some((0.1, 0.1)),
        stick(&c, AgentKind::Codex, None),
        &input,
        "claude-mid",
    );
    assert_eq!(r.id, "claude-mid");
    assert_eq!(rec(&r), (Outcome::SwitchFailure, "switch-failure"));
}

#[test]
fn nothing_better_elsewhere_keeps_the_holder() {
    let c = Config::parse(
        "reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\nclass = \"balanced\"\n\
         [[profile]]\nid = \"b\"\nagent = \"codex\"\nclass = \"balanced\"\n",
    )
    .unwrap();
    let r = run(
        &c,
        "fix the auth middleware",
        Tier::Standard,
        Some((0.1, 0.1)),
        stick(&c, AgentKind::Codex, None),
        &with_router(false, None),
        "a",
    );
    assert_eq!((r.id.as_str(), r.calls), ("b", 0));
    assert_eq!(rec(&r), (Outcome::Keep, "keep-no-better"));
}

#[test]
fn no_holder_no_continuity_and_eco_and_off_are_untouched() {
    let c = config();
    // the first message of a conversation routes as before
    let first = run(&c, "change the colour of the button", Tier::Standard, Some((0.1, 0.1)), None, &with_router(true, None), "claude-mid");
    assert!(first.cont.is_none() && first.calls == 1);
    // eco never goes through continuity
    let eco = run(
        &c,
        "change the colour of the button",
        Tier::Eco,
        Some((0.1, 0.1)),
        stick(&c, AgentKind::Codex, None),
        &with_router(true, None),
        "codex-mid",
    );
    assert!(eco.cont.is_none());
    let mut off = config();
    off.routing.continuity = "off".into();
    let r = run(
        &off,
        "change the colour of the button",
        Tier::Standard,
        Some((0.1, 0.1)),
        stick(&off, AgentKind::Codex, None),
        &with_router(true, None),
        "codex-mid",
    );
    assert!(r.cont.is_none());
}

#[test]
fn a_custom_table_without_continuity_rules_uses_the_shipped_ones() {
    let t = crate::fusion::table::Table::parse(
        "version = 1\n[[class_rule]]\nid = \"c\"\nclass = \"fast\"\n[[pattern_rule]]\nid = \"p\"\npattern = \"single\"\n",
    )
    .unwrap();
    assert!(t.continuity_rules.iter().any(|r| r.id == "keep-default"));
    let bad = crate::fusion::table::Table::parse("version = 1\n[[class_rule]]\nid = \"c\"\nclass = \"fast\"\n[[pattern_rule]]\nid = \"p\"\npattern = \"single\"\n[[continuity_rule]]\nid = \"x\"\nwhen = { quota_low = true }\noutcome = \"keep\"\n");
    assert!(bad.unwrap_err().contains("catch-all"));
}
