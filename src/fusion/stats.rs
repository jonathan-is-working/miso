//! What the local task history says about the routing: per profile, per pattern, per kind.
//! Pure aggregation over `Task`s (read from `tasks.json`); nothing here leaves the machine.

use crate::sessions::{Status, Task};
use serde::Serialize;
use std::collections::BTreeMap;

const DAY: u64 = 86_400;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProfileStats {
    pub profile: String,
    pub runs: usize,
    /// Share of runs that finished (not failed, suspect or interrupted), in percent.
    pub success_pct: f64,
    pub median_duration_ms: u64,
    pub cost_usd: f64,
    /// Share of the profile's writing turns that the user undid soon after, in percent.
    pub undo_pct: f64,
    /// Share of its turns the user overrode by switching agent or model, in percent.
    pub override_pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PatternStats {
    pub pattern: String,
    pub turns: usize,
    /// Reviewer verdicts that accepted, over the verdicts that were understood (None: no verdict).
    pub accept_pct: Option<f64>,
    pub escalations: usize,
    pub revisions: usize,
    /// Cost of the passes after the main one.
    pub extra_cost_usd: f64,
    /// Cost of the main passes, to read the extra cost against.
    pub main_cost_usd: f64,
}

/// What one decision-table rule produced.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RuleStats {
    /// "class" or "pattern".
    pub list: String,
    pub rule: String,
    pub turns: usize,
    /// Reviewer verdicts that accepted, over the verdicts that were understood (None: no verdict).
    pub accept_pct: Option<f64>,
    /// Cost of the passes after the main one.
    pub extra_cost_usd: f64,
}

/// How many turns fell back, or reviewers were left out, for one reason.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CountStats {
    pub reason: String,
    pub count: usize,
}

/// What the continuity step did: keeps, switches by reason, selector calls it saved.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ContinuityStats {
    pub keeps: usize,
    /// Switches by reason (capability, quota, failure).
    pub switches: Vec<CountStats>,
    /// Selector calls the keeps avoided.
    pub selector_calls_saved: usize,
    /// Conversation tokens the keeps did not make another agent read again (where known).
    pub reread_tokens_avoided: u64,
    /// Turns per continuity rule.
    pub rules: Vec<CountStats>,
    /// Messages that went to an agent which had missed turns, the ones that only sent what it had
    /// missed since its last answer, and the ones where something did not fit.
    pub handoffs: usize,
    pub handoffs_delta: usize,
    pub handoffs_partial: usize,
    /// Size of a handoff, estimated at 4 characters per token.
    pub handoff_tokens_median: u64,
    /// Share of those turns that finished.
    pub handoff_success_pct: f64,
    /// Messages taken over from an agent that could not answer.
    pub failovers: usize,
    /// Share of the input read from the prompt cache, over the runs that told: those of an agent
    /// that went on, and those that started with a handoff.
    pub cached_pct: Option<f64>,
    pub cached_after_handoff_pct: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KindStats {
    pub kind: String,
    pub turns: usize,
    pub top_profile: String,
    pub success_pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Stats {
    pub days: u64,
    pub tasks: usize,
    pub profiles: Vec<ProfileStats>,
    pub patterns: Vec<PatternStats>,
    pub rules: Vec<RuleStats>,
    /// Multi-agent plans that fell back to one agent, per reason.
    pub fallbacks: Vec<CountStats>,
    /// Reviewers left out of a plan, per reason.
    pub skipped_reviewers: Vec<CountStats>,
    pub kinds: Vec<KindStats>,
    pub continuity: ContinuityStats,
}

/// A pass that read and judged but did not change the project's files.
pub fn is_reviewer(role: Option<&str>) -> bool {
    matches!(role, Some("judge" | "critic"))
}

/// A pass of the main agent: not a reviewer, not an escalation or revision.
pub fn is_main(role: Option<&str>) -> bool {
    matches!(role, None | Some("main"))
}

fn pct(n: usize, d: usize) -> f64 {
    if d == 0 {
        0.0
    } else {
        (n as f64 * 1000.0 / d as f64).round() / 10.0
    }
}

fn median(mut v: Vec<u64>) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    let m = v.len() / 2;
    if v.len() % 2 == 1 {
        v[m]
    } else {
        (v[m - 1] + v[m]) / 2
    }
}

fn cost(t: &Task) -> f64 {
    t.runs.iter().filter_map(|r| r.usage.cost_usd).sum::<f64>() + 0.0
}

/// Tasks created in the last `days` days (and of `project`, when given).
pub fn window<'a>(tasks: &'a [Task], now: u64, days: u64, project: Option<&str>) -> Vec<&'a Task> {
    let since = now.saturating_sub(days * DAY);
    tasks.iter().filter(|t| t.created_at >= since && project.is_none_or(|p| t.project == p)).collect()
}

pub fn aggregate(tasks: &[Task], now: u64, days: u64, project: Option<&str>) -> Stats {
    let tasks = window(tasks, now, days, project);
    Stats {
        days,
        tasks: tasks.len(),
        profiles: by_profile(&tasks),
        patterns: by_pattern(&tasks),
        rules: by_rule(&tasks),
        fallbacks: by_fallback(&tasks),
        skipped_reviewers: by_skipped(&tasks),
        kinds: by_kind(&tasks),
        continuity: by_continuity(&tasks),
    }
}

fn by_profile(tasks: &[&Task]) -> Vec<ProfileStats> {
    let mut groups: BTreeMap<&str, Vec<&Task>> = BTreeMap::new();
    for t in tasks {
        groups.entry(t.profile.id.as_str()).or_default().push(t);
    }
    let mut out: Vec<ProfileStats> = groups
        .into_iter()
        .map(|(id, ts)| {
            let runs: Vec<_> = ts.iter().flat_map(|t| &t.runs).collect();
            // undo and override are judged on the turns whose result the user kept or not
            let turns: Vec<&&Task> = ts.iter().filter(|t| t.runs.iter().any(|r| !is_reviewer(r.role.as_deref()))).collect();
            ProfileStats {
                profile: id.to_string(),
                runs: runs.len(),
                success_pct: pct(runs.iter().filter(|r| r.status == Status::Finished).count(), runs.len()),
                median_duration_ms: median(runs.iter().map(|r| r.duration_ms).collect()),
                cost_usd: ts.iter().map(|t| cost(t)).sum::<f64>() + 0.0,
                undo_pct: pct(turns.iter().filter(|t| t.undone).count(), turns.len()),
                override_pct: pct(turns.iter().filter(|t| t.overridden).count(), turns.len()),
            }
        })
        .filter(|p| p.runs > 0)
        .collect();
    out.sort_by(|a, b| b.runs.cmp(&a.runs).then(a.profile.cmp(&b.profile)));
    out
}

fn by_pattern(tasks: &[&Task]) -> Vec<PatternStats> {
    let mut groups: BTreeMap<String, Vec<&Task>> = BTreeMap::new();
    for t in tasks.iter().filter(|t| t.tier.is_some() || t.pattern.is_some()) {
        groups.entry(t.pattern.clone().unwrap_or_else(|| "single".into())).or_default().push(t);
    }
    groups
        .into_iter()
        .map(|(pattern, ts)| {
            let runs: Vec<_> = ts.iter().flat_map(|t| &t.runs).collect();
            let role = |name: &str| runs.iter().filter(|r| r.role.as_deref() == Some(name)).count();
            let verdicts: Vec<&str> = runs
                .iter()
                .filter(|r| is_reviewer(r.role.as_deref()))
                .filter_map(|r| r.verdict.as_deref())
                .filter(|v| *v != "unknown")
                .collect();
            let run_cost =
                |main: bool| -> f64 { runs.iter().filter(|r| is_main(r.role.as_deref()) == main).filter_map(|r| r.usage.cost_usd).sum() };
            PatternStats {
                pattern,
                turns: ts.iter().filter(|t| t.runs.iter().any(|r| is_main(r.role.as_deref()))).count(),
                accept_pct: (!verdicts.is_empty()).then(|| pct(verdicts.iter().filter(|v| **v == "accept").count(), verdicts.len())),
                escalations: role("escalate"),
                revisions: role("revise"),
                extra_cost_usd: run_cost(false),
                main_cost_usd: run_cost(true),
            }
        })
        .collect()
}

/// Per decision-table rule. The passes of a reviewed turn share its chain, so they count under
/// the rule recorded on the main task.
fn by_rule(tasks: &[&Task]) -> Vec<RuleStats> {
    let mut chain: BTreeMap<&str, (Option<&str>, Option<&str>)> = BTreeMap::new();
    for t in tasks {
        if let Some(c) = t.chain_id.as_deref() {
            let e = chain.entry(c).or_default();
            e.0 = e.0.or(t.class_rule.as_deref());
            e.1 = e.1.or(t.pattern_rule.as_deref());
        }
    }
    let mut groups: BTreeMap<(&str, &str), Vec<&Task>> = BTreeMap::new();
    for t in tasks {
        let c = t.chain_id.as_deref().and_then(|c| chain.get(c));
        if let Some(r) = t.class_rule.as_deref().or(c.and_then(|c| c.0)) {
            groups.entry(("class", r)).or_default().push(t);
        }
        if let Some(r) = t.pattern_rule.as_deref().or(c.and_then(|c| c.1)) {
            groups.entry(("pattern", r)).or_default().push(t);
        }
    }
    let mut out: Vec<RuleStats> = groups
        .into_iter()
        .map(|((list, rule), ts)| {
            let runs: Vec<_> = ts.iter().flat_map(|t| &t.runs).collect();
            let verdicts: Vec<&str> = runs
                .iter()
                .filter(|r| is_reviewer(r.role.as_deref()))
                .filter_map(|r| r.verdict.as_deref())
                .filter(|v| *v != "unknown")
                .collect();
            RuleStats {
                list: list.into(),
                rule: rule.into(),
                turns: ts.iter().filter(|t| t.runs.iter().any(|r| is_main(r.role.as_deref()))).count(),
                accept_pct: (!verdicts.is_empty()).then(|| pct(verdicts.iter().filter(|v| **v == "accept").count(), verdicts.len())),
                extra_cost_usd: runs.iter().filter(|r| !is_main(r.role.as_deref())).filter_map(|r| r.usage.cost_usd).sum::<f64>() + 0.0,
            }
        })
        .collect();
    out.sort_by(|a, b| a.list.cmp(&b.list).then(b.turns.cmp(&a.turns)).then(a.rule.cmp(&b.rule)));
    out
}

fn counts(it: impl Iterator<Item = String>) -> Vec<CountStats> {
    let mut m: BTreeMap<String, usize> = BTreeMap::new();
    for r in it {
        *m.entry(r).or_default() += 1;
    }
    let mut v: Vec<CountStats> = m.into_iter().map(|(reason, count)| CountStats { reason, count }).collect();
    v.sort_by(|a, b| b.count.cmp(&a.count).then(a.reason.cmp(&b.reason)));
    v
}

fn cached_pct<'a>(tasks: impl Iterator<Item = &'a &'a Task>) -> Option<f64> {
    let (mut cached, mut input) = (0, 0);
    for r in tasks.flat_map(|t| &t.runs).filter(|r| is_main(r.role.as_deref())) {
        if let (Some(c), Some(i)) = (r.usage.cached_input_tokens, r.usage.input_tokens) {
            cached += c;
            input += i;
        }
    }
    (input > 0).then_some(cached as f64 * 100.0 / input as f64)
}

fn by_continuity(tasks: &[&Task]) -> ContinuityStats {
    use super::continuity::Outcome;
    let recs: Vec<&super::continuity::Record> = tasks.iter().filter_map(|t| t.continuity.as_ref()).collect();
    let keeps: Vec<&&super::continuity::Record> = recs.iter().filter(|r| r.outcome == Outcome::Keep).collect();
    let handed: Vec<(&&Task, crate::sessions::HandoffRecord)> = tasks.iter().filter_map(|t| t.handoff.map(|h| (t, h))).collect();
    ContinuityStats {
        keeps: keeps.len(),
        switches: counts(recs.iter().filter(|r| r.outcome != Outcome::Keep).map(|r| r.outcome.reason_word().to_string())),
        selector_calls_saved: keeps.iter().filter(|r| r.selector_saved).count(),
        reread_tokens_avoided: keeps.iter().filter_map(|r| r.switch_cost_tokens).sum(),
        rules: counts(recs.iter().map(|r| r.rule.clone())),
        handoffs: handed.len(),
        handoffs_delta: handed.iter().filter(|(_, h)| h.delta).count(),
        handoffs_partial: handed.iter().filter(|(_, h)| h.omitted > 0).count(),
        handoff_tokens_median: median(handed.iter().map(|(_, h)| h.chars as u64 / 4).collect()),
        handoff_success_pct: pct(handed.iter().filter(|(t, _)| t.status == Status::Finished).count(), handed.len()),
        cached_pct: cached_pct(tasks.iter().filter(|t| t.handoff.is_none())),
        cached_after_handoff_pct: cached_pct(tasks.iter().filter(|t| t.handoff.is_some())),
        failovers: tasks.iter().filter(|t| t.took_over_from.is_some()).count(),
    }
}

fn by_fallback(tasks: &[&Task]) -> Vec<CountStats> {
    counts(tasks.iter().filter_map(|t| t.fallback.clone()))
}

/// "codex: cooling down (rate limit)" counts under "cooling down (rate limit)".
fn by_skipped(tasks: &[&Task]) -> Vec<CountStats> {
    counts(tasks.iter().flat_map(|t| &t.skipped_reviewers).map(|s| s.split_once(": ").map_or(s.as_str(), |x| x.1).to_string()))
}

fn by_kind(tasks: &[&Task]) -> Vec<KindStats> {
    let mut groups: BTreeMap<&str, Vec<&Task>> = BTreeMap::new();
    for t in tasks {
        if let Some(k) = t.kind.as_deref() {
            groups.entry(k).or_default().push(t);
        }
    }
    let mut out: Vec<KindStats> = groups
        .into_iter()
        .map(|(kind, ts)| {
            let mut used: BTreeMap<&str, usize> = BTreeMap::new();
            for t in &ts {
                *used.entry(t.profile.id.as_str()).or_default() += 1;
            }
            // most used; the name breaks a tie so the output is stable
            let top = used.iter().max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0))).map(|(p, _)| p.to_string()).unwrap_or_default();
            let runs: Vec<_> = ts.iter().flat_map(|t| &t.runs).collect();
            KindStats {
                kind: kind.to_string(),
                turns: ts.len(),
                top_profile: top,
                success_pct: pct(runs.iter().filter(|r| r.status == Status::Finished).count(), runs.len()),
            }
        })
        .collect();
    out.sort_by(|a, b| b.turns.cmp(&a.turns).then(a.kind.cmp(&b.kind)));
    out
}

fn secs(ms: u64) -> String {
    format!("{:.1} s", ms as f64 / 1000.0)
}

/// The text report; `bold` styles the headings (identity when colours are off).
pub fn render(s: &Stats, bold: &dyn Fn(&str) -> String) -> String {
    let mut o = String::new();
    o.push_str(&format!("{}\n", bold(&format!("Routing statistics · last {} days · {} tasks (local data only)", s.days, s.tasks))));
    if s.tasks == 0 {
        o.push_str("\nNo task recorded in this period.\n");
        return o;
    }
    o.push_str(&format!("\n{}\n", bold("Per profile")));
    o.push_str(&format!(
        "  {:<30} {:>5} {:>9} {:>9} {:>10} {:>7} {:>9}\n",
        "profile", "runs", "success", "median", "cost", "undo", "override"
    ));
    for p in &s.profiles {
        o.push_str(&format!(
            "  {:<30} {:>5} {:>8.0}% {:>9} {:>10} {:>6.0}% {:>8.0}%\n",
            p.profile,
            p.runs,
            p.success_pct,
            secs(p.median_duration_ms),
            format!("{:.4} USD", p.cost_usd),
            p.undo_pct,
            p.override_pct
        ));
    }
    if !s.patterns.is_empty() {
        o.push_str(&format!("\n{}\n", bold("Per pattern")));
        o.push_str(&format!(
            "  {:<10} {:>6} {:>8} {:>11} {:>10} {:>12}  {}\n",
            "pattern", "turns", "accept", "escalations", "revisions", "extra cost", "vs main"
        ));
        for p in &s.patterns {
            let accept = p.accept_pct.map(|a| format!("{a:.0}%")).unwrap_or_else(|| "—".into());
            let vs = if p.main_cost_usd > 0.0 && p.extra_cost_usd > 0.0 {
                format!("+{:.0}%", p.extra_cost_usd * 100.0 / p.main_cost_usd)
            } else {
                "—".into()
            };
            o.push_str(&format!(
                "  {:<10} {:>6} {:>8} {:>11} {:>10} {:>12}  {}\n",
                p.pattern,
                p.turns,
                accept,
                p.escalations,
                p.revisions,
                format!("{:.4} USD", p.extra_cost_usd),
                vs
            ));
        }
    }
    if !s.rules.is_empty() {
        o.push_str(&format!("\n{}\n", bold("Per decision rule")));
        o.push_str(&format!("  {:<8} {:<28} {:>6} {:>8} {:>12}\n", "list", "rule", "turns", "accept", "extra cost"));
        for r in &s.rules {
            let accept = r.accept_pct.map(|a| format!("{a:.0}%")).unwrap_or_else(|| "—".into());
            o.push_str(&format!(
                "  {:<8} {:<28} {:>6} {:>8} {:>12}\n",
                r.list,
                r.rule,
                r.turns,
                accept,
                format!("{:.4} USD", r.extra_cost_usd)
            ));
        }
    }
    for (title, list) in [("Fallbacks to one agent", &s.fallbacks), ("Reviewers left out", &s.skipped_reviewers)] {
        if !list.is_empty() {
            o.push_str(&format!("\n{}\n", bold(title)));
            for c in list {
                o.push_str(&format!("  {:>5}  {}\n", c.count, c.reason));
            }
        }
    }
    let c = &s.continuity;
    if c.keeps + c.switches.iter().map(|x| x.count).sum::<usize>() > 0 {
        o.push_str(&format!("\n{}\n", bold("Continuity")));
        o.push_str(&format!("  {:>5}  kept the agent holding the conversation\n", c.keeps));
        for x in &c.switches {
            o.push_str(&format!("  {:>5}  switched: {}\n", x.count, x.reason));
        }
        o.push_str(&format!("  {:>5}  selector calls saved\n", c.selector_calls_saved));
        if c.reread_tokens_avoided > 0 {
            o.push_str(&format!("  {:>5}  tokens of conversation not read again by another agent\n", c.reread_tokens_avoided));
        }
        for x in &c.rules {
            o.push_str(&format!("          rule {:<26} {:>4}\n", x.reason, x.count));
        }
    }
    if c.handoffs + c.failovers > 0 {
        o.push_str(&format!("\n{}\n", bold("Context handoffs")));
        o.push_str(&format!(
            "  {:>5}  handoffs, {} of them only the missed turns, {} with turns left out\n",
            c.handoffs, c.handoffs_delta, c.handoffs_partial
        ));
        o.push_str(&format!("  {:>5}  tokens each (median, estimated)\n", c.handoff_tokens_median));
        o.push_str(&format!("  {:>4.0}%  of those turns finished\n", c.handoff_success_pct));
        o.push_str(&format!("  {:>5}  messages taken over from an agent that could not answer\n", c.failovers));
    }
    if c.cached_pct.or(c.cached_after_handoff_pct).is_some() {
        o.push_str(&format!("\n{}\n", bold("Input read from the prompt cache")));
        for (v, what) in [(c.cached_pct, "agent that went on"), (c.cached_after_handoff_pct, "agent that was handed the conversation")] {
            if let Some(v) = v {
                o.push_str(&format!("  {v:>4.0}%  {what}\n"));
            }
        }
    }
    if !s.kinds.is_empty() {
        o.push_str(&format!("\n{}\n", bold("Per kind of request")));
        o.push_str(&format!("  {:<10} {:>6}  {:<22} {:>8}\n", "kind", "turns", "most used profile", "success"));
        for k in &s.kinds {
            o.push_str(&format!("  {:<10} {:>6}  {:<22} {:>7.0}%\n", k.kind, k.turns, k.top_profile, k.success_pct));
        }
    }
    o
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::registry::tests::SAMPLE;
    use crate::registry::Config;
    use crate::selector::Source;
    use crate::sessions::{DecisionRecord, RunRecord, Usage};

    pub const NOW: u64 = 100 * DAY;

    /// One pass as a task: (profile index, role, status, verdict, cost, age in days).
    #[allow(clippy::too_many_arguments)]
    pub fn task(profile: usize, role: &str, status: Status, verdict: Option<&str>, cost: f64, age_days: u64) -> Task {
        let cfg = Config::parse(SAMPLE).unwrap();
        let at = NOW - age_days * DAY;
        Task {
            id: format!("t{at}-{profile}-{role}"),
            project: "/p".into(),
            created_at: at,
            updated_at: at,
            profile: cfg.profiles[profile].clone(),
            decision: DecisionRecord { source: Source::Llm, reason: "r".into(), selector_usage: None, selector_called: true },
            native_session_id: None,
            status,
            runs: vec![RunRecord {
                kind: "chat".into(),
                started_at: at,
                duration_ms: 4000,
                status,
                exit_code: Some(0),
                usage: Usage { cost_usd: Some(cost), ..Usage::default() },
                summary: None,
                blockers: vec![],
                error: None,
                model: None,
                role: Some(role.into()),
                verdict: verdict.map(String::from),
                issues: None,
                wrote_during_review: false,
            }],
            tier: Some("high".into()),
            pattern: Some("cascade".into()),
            kind: (role == "main").then(|| "bugfix".into()),
            chain_id: Some("c".into()),
            undone: false,
            overridden: false,
            class_rule: None,
            continuity: None,
            pattern_rule: None,
            fallback: None,
            skipped_reviewers: vec![],
            handoff: None,
            took_over_from: None,
        }
    }

    #[test]
    fn handoffs_failovers_and_the_cache_are_counted() {
        let mut went_on = task(0, "main", Status::Finished, None, 0.0, 1);
        let mut handed = task(1, "main", Status::Finished, None, 0.0, 1);
        for (t, cached) in [(&mut went_on, 90), (&mut handed, 10)] {
            t.runs[0].usage = Usage { input_tokens: Some(100), cached_input_tokens: Some(cached), ..Usage::default() };
        }
        handed.handoff = Some(crate::sessions::HandoffRecord { chars: 4000, budget_chars: 48_000, turns: 3, omitted: 1, delta: true });
        handed.took_over_from = Some(crate::registry::AgentKind::Claude);
        let s = aggregate(&[went_on, handed], NOW, 30, None);
        let c = &s.continuity;
        assert_eq!((c.handoffs, c.handoffs_delta, c.handoffs_partial, c.handoff_tokens_median, c.failovers), (1, 1, 1, 1000, 1));
        assert_eq!((c.cached_pct, c.cached_after_handoff_pct), (Some(90.0), Some(10.0)));
        let text = render(&s, &|t| t.to_string());
        assert!(text.contains("Context handoffs") && text.contains("90%  agent that went on"), "{text}");
    }

    #[test]
    fn aggregates_profiles_patterns_and_kinds_over_the_window() {
        let mut main_a = task(0, "main", Status::Finished, None, 0.10, 1);
        main_a.undone = true;
        let main_b = task(0, "main", Status::Failed, None, 0.20, 2);
        let mut main_c = task(1, "main", Status::Finished, None, 0.30, 3);
        main_c.overridden = true;
        let judge = task(1, "judge", Status::Finished, Some("accept"), 0.05, 1);
        let judge2 = task(1, "judge", Status::Finished, Some("revise"), 0.05, 2);
        let judge3 = task(1, "judge", Status::Finished, Some("unknown"), 0.05, 2);
        let esc = task(0, "escalate", Status::Finished, None, 0.40, 2);
        let rev = task(0, "revise", Status::Finished, None, 0.10, 2);
        let old = task(0, "main", Status::Failed, None, 9.0, 60);
        let all = vec![main_a, main_b, main_c, judge, judge2, judge3, esc, rev, old];
        let s = aggregate(&all, NOW, 30, None);
        assert_eq!(s.tasks, 8);

        let p0 = s.profiles.iter().find(|p| p.profile == all[0].profile.id).unwrap();
        // main_a, main_b, escalate, revise
        assert_eq!(p0.runs, 4);
        assert_eq!(p0.success_pct, 75.0);
        assert_eq!(p0.median_duration_ms, 4000);
        assert!((p0.cost_usd - 0.80).abs() < 1e-9);
        // 4 writing turns, one undone
        assert_eq!(p0.undo_pct, 25.0);
        let p1 = s.profiles.iter().find(|p| p.profile == all[2].profile.id).unwrap();
        // the judges are not writing turns: 1 turn, overridden
        assert_eq!(p1.override_pct, 100.0);

        let c = s.patterns.iter().find(|p| p.pattern == "cascade").unwrap();
        assert_eq!(c.turns, 3);
        assert_eq!(c.accept_pct, Some(50.0));
        assert_eq!((c.escalations, c.revisions), (1, 1));
        assert!((c.extra_cost_usd - 0.65).abs() < 1e-9);
        assert!((c.main_cost_usd - 0.60).abs() < 1e-9);

        let k = &s.kinds[0];
        assert_eq!((k.kind.as_str(), k.turns), ("bugfix", 3));
        assert_eq!(k.top_profile, all[0].profile.id);
        // old task outside the window
        assert!(aggregate(&all, NOW, 90, None).tasks == 9);
    }

    #[test]
    fn rules_are_aggregated_with_the_passes_of_their_chain() {
        let mut m1 = task(0, "main", Status::Finished, None, 0.10, 1);
        m1.chain_id = Some("a".into());
        m1.class_rule = Some("class-default".into());
        m1.pattern_rule = Some("review-lines-cascade".into());
        let mut j1 = task(1, "judge", Status::Finished, Some("accept"), 0.05, 1);
        j1.chain_id = Some("a".into());
        let mut m2 = task(0, "main", Status::Finished, None, 0.10, 1);
        m2.chain_id = Some("b".into());
        m2.pattern_rule = Some("review-lines-cascade".into());
        let mut j2 = task(1, "judge", Status::Finished, Some("revise"), 0.07, 1);
        j2.chain_id = Some("b".into());
        let plain = task(0, "main", Status::Finished, None, 0.10, 1);
        let s = aggregate(&[m1, j1, m2, j2, plain], NOW, 30, None);
        let p = s.rules.iter().find(|r| r.rule == "review-lines-cascade").unwrap();
        assert_eq!((p.list.as_str(), p.turns, p.accept_pct), ("pattern", 2, Some(50.0)));
        assert!((p.extra_cost_usd - 0.12).abs() < 1e-9);
        let c = s.rules.iter().find(|r| r.rule == "class-default").unwrap();
        assert_eq!((c.list.as_str(), c.turns), ("class", 1));
        let text = render(&s, &|t| t.to_string());
        assert!(text.contains("Per decision rule") && text.contains("review-lines-cascade"), "{text}");
        assert!(serde_json::to_value(&s).unwrap()["rules"][0]["rule"].is_string());
    }

    #[test]
    fn fallbacks_and_left_out_reviewers_are_counted_per_reason() {
        let mut a = task(0, "main", Status::Finished, None, 0.1, 1);
        a.fallback = Some("no other model family available".into());
        let mut b = task(0, "main", Status::Finished, None, 0.1, 1);
        b.fallback = Some("no other model family available".into());
        b.skipped_reviewers = vec!["codex: cooling down (rate limit)".into(), "agy: low quota".into()];
        let mut c = task(0, "main", Status::Finished, None, 0.1, 1);
        c.skipped_reviewers = vec!["claude: cooling down (rate limit)".into()];
        let s = aggregate(&[a, b, c], NOW, 30, None);
        assert_eq!(s.fallbacks, [CountStats { reason: "no other model family available".into(), count: 2 }]);
        assert_eq!(s.skipped_reviewers[0], CountStats { reason: "cooling down (rate limit)".into(), count: 2 });
        assert_eq!(s.skipped_reviewers.len(), 2);
        let text = render(&s, &|t| t.to_string());
        assert!(text.contains("Fallbacks to one agent") && text.contains("Reviewers left out"), "{text}");
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["fallbacks"][0]["count"], 2);
        assert_eq!(j["skipped_reviewers"][0]["reason"], "cooling down (rate limit)");
    }

    #[test]
    fn continuity_counts_keeps_switches_and_saved_selector_calls() {
        use crate::fusion::continuity::{Outcome, Record};
        let rec = |outcome, rule: &str, cost, saved| Record { outcome, rule: rule.into(), switch_cost_tokens: cost, selector_saved: saved };
        let mut a = task(0, "main", Status::Finished, None, 0.1, 1);
        a.continuity = Some(rec(Outcome::Keep, "keep-default", Some(30_000), true));
        let mut b = task(0, "main", Status::Finished, None, 0.1, 1);
        b.continuity = Some(rec(Outcome::Keep, "keep-downgrade", None, false));
        let mut c = task(0, "main", Status::Finished, None, 0.1, 1);
        c.continuity = Some(rec(Outcome::SwitchQuota, "switch-quota", Some(9_000), false));
        let mut d = task(0, "main", Status::Finished, None, 0.1, 1);
        d.continuity = Some(rec(Outcome::SwitchQuota, "switch-quota", None, false));
        let plain = task(0, "main", Status::Finished, None, 0.1, 1);
        let s = aggregate(&[a, b, c, d, plain], NOW, 30, None);
        let k = &s.continuity;
        assert_eq!((k.keeps, k.selector_calls_saved, k.reread_tokens_avoided), (2, 1, 30_000));
        assert_eq!(k.switches, [CountStats { reason: "quota".into(), count: 2 }]);
        assert_eq!(k.rules.iter().find(|r| r.reason == "switch-quota").map(|r| r.count), Some(2));
        let text = render(&s, &|t| t.to_string());
        assert!(text.contains("Continuity") && text.contains("switched: quota") && text.contains("selector calls saved"), "{text}");
        assert_eq!(serde_json::to_value(&s).unwrap()["continuity"]["keeps"], 2);
        // no continuity recorded: no section
        let none = aggregate(&[task(0, "main", Status::Finished, None, 0.1, 1)], NOW, 30, None);
        assert!(!render(&none, &|t| t.to_string()).contains("Continuity"));
    }

    #[test]
    fn project_filter_and_empty_history() {
        let t = task(0, "main", Status::Finished, None, 0.1, 1);
        assert_eq!(aggregate(std::slice::from_ref(&t), NOW, 30, Some("/other")).tasks, 0);
        assert_eq!(aggregate(std::slice::from_ref(&t), NOW, 30, Some("/p")).tasks, 1);
        let empty = aggregate(&[], NOW, 30, None);
        assert!(render(&empty, &|s| s.to_string()).contains("No task recorded"));
    }

    #[test]
    fn median_of_even_and_odd() {
        assert_eq!(median(vec![5, 1, 3]), 3);
        assert_eq!(median(vec![1, 2, 3, 10]), 2);
        assert_eq!(median(vec![]), 0);
    }

    #[test]
    fn text_report_has_the_three_tables_and_json_serializes() {
        let all = vec![task(0, "main", Status::Finished, None, 0.1, 1), task(0, "judge", Status::Finished, Some("accept"), 0.1, 1)];
        let s = aggregate(&all, NOW, 30, None);
        let text = render(&s, &|s| s.to_string());
        for head in ["Per profile", "Per pattern", "Per kind of request"] {
            assert!(text.contains(head), "{text}");
        }
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["tasks"], 2);
        assert!(j["patterns"][0]["accept_pct"].is_number());
    }
}
