//! Adaptive gating from the local history (`routing.learn`). Pure: the caller loads the tasks.
//!
//! Two lessons, both over a sliding window with a minimum number of samples:
//! - a review is skipped for a (kind of request, class of the main) pair when the judge accepted
//!   more than 90 % of the turns; the samples age out of the window, so the review comes back
//!   by itself when no new evidence arrives;
//! - a profile that failed or was undone in more than 30 % of its runs is ranked after the others.
//!
//! A third lesson orders the profiles of one class: a score that weighs quality (how often the
//! user kept the result), the quota left on the profile's agent and how many tokens the profile
//! uses compared with its class. A profile that wins on quality while draining a subscription
//! must not win: quota is a cost. Fusion tiers only; eco never reads it.

use super::stats::{is_reviewer, window};
use super::Class;
use crate::registry::Profile;
use crate::sessions::{Status, Task};
use std::collections::BTreeMap;

pub const WINDOW_DAYS: u64 = 30;
pub const MIN_SAMPLES: usize = 10;
/// Judge accept rate above which the review is skipped, in percent.
pub const SKIP_ABOVE_PCT: usize = 90;
/// Failure rate above which a profile is penalised, in percent.
pub const PENALTY_ABOVE_PCT: usize = 30;

/// (accepted, total) judge verdicts per "kind/class", and (failed, total) runs per profile id.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Learned {
    judged: BTreeMap<String, (usize, usize)>,
    runs: BTreeMap<String, (usize, usize)>,
    /// Per profile id: what the score reads.
    usage: BTreeMap<String, Usage>,
    /// Median tokens per run of all the runs of a class.
    class_tokens: BTreeMap<Class, u64>,
}

/// What the window says about one profile.
#[derive(Debug, Clone, Default, PartialEq)]
struct Usage {
    runs: usize,
    /// Runs that failed, looked wrong, or whose turn was undone or overridden.
    bad: usize,
    tokens: Vec<u64>,
}

/// Runs a profile needs before its quality counts.
pub const MIN_QUALITY_RUNS: usize = 5;
/// The quality of a profile with too few runs.
pub const NEUTRAL_QUALITY: f64 = 0.8;
/// The quota factor never goes under this: a nearly empty agent is still better than none.
pub const MIN_QUOTA_FACTOR: f64 = 0.2;

fn median(mut v: Vec<u64>) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[v.len() / 2])
}

fn key(kind: &str, class: Class) -> String {
    format!("{kind}/{class}")
}

fn percent(n: usize, d: usize) -> usize {
    (n * 100 + d / 2) / d.max(1)
}

impl Learned {
    /// A history with `bad` failures out of `n` runs of one profile.
    #[cfg(test)]
    pub(crate) fn with_runs(profile_id: &str, bad: usize, n: usize) -> Learned {
        let mut l = Learned::default();
        l.runs.insert(profile_id.into(), (bad, n));
        l
    }

    /// Why the review of this kind of turn can be skipped, when the judge nearly always accepts.
    pub fn skip_review(&self, kind: &str, main_class: Class) -> Option<String> {
        let (ok, n) = *self.judged.get(&key(kind, main_class))?;
        (n >= MIN_SAMPLES && ok * 100 > SKIP_ABOVE_PCT * n)
            .then(|| format!("review skipped: judge accepted {}% of {n} similar turns", percent(ok, n)))
    }

    /// Why this profile is ranked after the others, when it fails too often.
    pub fn penalty(&self, profile_id: &str) -> Option<String> {
        let (bad, n) = *self.runs.get(profile_id)?;
        (n >= MIN_SAMPLES && bad * 100 > PENALTY_ABOVE_PCT * n)
            .then(|| format!("{profile_id} failed or was undone in {}% of its last {n} runs", percent(bad, n)))
    }
}

impl Learned {
    /// 1 - (failed + suspect + undone + overridden) / runs over the window; neutral under
    /// `MIN_QUALITY_RUNS` runs.
    pub fn quality(&self, profile_id: &str) -> f64 {
        match self.usage.get(profile_id) {
            Some(u) if u.runs >= MIN_QUALITY_RUNS => 1.0 - (u.bad.min(u.runs) as f64 / u.runs as f64),
            _ => NEUTRAL_QUALITY,
        }
    }

    /// Tokens per run of the profile over those of its class, kept within 0.5..2.0; 1 when
    /// either is unknown.
    pub fn usage_factor(&self, p: &Profile) -> f64 {
        let own = self.usage.get(&p.id).and_then(|u| median(u.tokens.clone()));
        match (own, self.class_tokens.get(&p.class)) {
            (Some(o), Some(c)) if o > 0 && *c > 0 => (o as f64 / *c as f64).clamp(0.5, 2.0),
            _ => 1.0,
        }
    }

    /// quality x quota factor / usage factor. `left`: the quota left on the profile's agent
    /// (0..1, None when unknown, which counts as plenty).
    pub fn score(&self, p: &Profile, left: Option<f64>) -> f64 {
        self.quality(&p.id) * left.unwrap_or(1.0).clamp(MIN_QUOTA_FACTOR, 1.0) / self.usage_factor(p)
    }

    /// The candidates of each class, best score first (stable: equal scores keep their order,
    /// classes keep the order they first appear in), and a note naming the scores when they
    /// differ.
    pub fn order<'a>(&self, cands: Vec<&'a Profile>, left: &dyn Fn(&Profile) -> Option<f64>) -> (Vec<&'a Profile>, Option<String>) {
        if cands.len() < 2 {
            return (cands, None);
        }
        let mut classes: Vec<Class> = vec![];
        for p in &cands {
            if !classes.contains(&p.class) {
                classes.push(p.class);
            }
        }
        let mut out: Vec<&Profile> = vec![];
        for c in classes {
            let mut g: Vec<&Profile> = cands.iter().copied().filter(|p| p.class == c).collect();
            g.sort_by(|a, b| self.score(b, left(b)).total_cmp(&self.score(a, left(a))));
            out.extend(g);
        }
        let scores: Vec<f64> = out.iter().map(|p| (self.score(p, left(p)) * 100.0).round()).collect();
        if scores.windows(2).all(|w| w[0] == w[1]) {
            return (out, None);
        }
        let parts: Vec<String> = out
            .iter()
            .map(|p| {
                let l = left(p).filter(|l| *l < 0.5).map(|l| format!(" (quota {:.0}%)", l * 100.0)).unwrap_or_default();
                format!("{} {:.2}{l}", p.id, self.score(p, left(p)))
            })
            .collect();
        let note = format!("rank: {}", parts.join(" > "));
        (out, Some(note))
    }

    /// The candidates with the failing profiles dropped (when a non-failing one of the same class
    /// is left) or moved after the others, and a note for each. Order is otherwise kept.
    pub fn rank<'a>(&self, cands: Vec<&'a Profile>) -> (Vec<&'a Profile>, Vec<String>) {
        let bad: Vec<Option<String>> = cands.iter().map(|p| self.penalty(&p.id)).collect();
        if bad.iter().all(Option::is_none) {
            return (cands, vec![]);
        }
        let (mut good, mut last, mut notes) = (vec![], vec![], vec![]);
        for (p, why) in cands.iter().zip(&bad) {
            let Some(why) = why else {
                good.push(*p);
                continue;
            };
            let twin = cands.iter().zip(&bad).find(|(q, w)| w.is_none() && q.class == p.class).map(|(q, _)| q.id.clone());
            match twin {
                Some(alt) => notes.push(format!("learned: {why}; {alt} of the same class takes its place")),
                None => {
                    notes.push(format!("learned: {why}; no other of its class, ranked after the others"));
                    last.push(*p);
                }
            }
        }
        good.extend(last);
        (good, notes)
    }
}

/// What the history of the last `window_days` days says. Interrupted runs say nothing.
pub fn learned(tasks: &[Task], now: u64, window_days: u64) -> Learned {
    let tasks = window(tasks, now, window_days, None);
    let mut out = Learned::default();
    let mut by_class: BTreeMap<Class, Vec<u64>> = BTreeMap::new();
    for t in &tasks {
        for r in t.runs.iter().filter(|r| r.status != Status::Interrupted) {
            let e = out.runs.entry(t.profile.id.clone()).or_default();
            e.1 += 1;
            if matches!(r.status, Status::Failed | Status::Suspect) || t.undone {
                e.0 += 1;
            }
            let u = out.usage.entry(t.profile.id.clone()).or_default();
            u.runs += 1;
            if matches!(r.status, Status::Failed | Status::Suspect) || t.undone || t.overridden {
                u.bad += 1;
            }
            if r.usage.input_tokens.is_some() || r.usage.output_tokens.is_some() {
                let n = r.usage.input_tokens.unwrap_or(0) + r.usage.output_tokens.unwrap_or(0);
                u.tokens.push(n);
                by_class.entry(t.profile.class).or_default().push(n);
            }
        }
    }
    out.class_tokens = by_class.into_iter().filter_map(|(c, v)| median(v).map(|m| (c, m))).collect();
    // judge verdicts, read against the main of the same chain
    let mains: BTreeMap<&str, &Task> = tasks
        .iter()
        .filter(|t| t.chain_id.is_some() && t.kind.is_some())
        .filter(|t| t.runs.iter().any(|r| matches!(r.role.as_deref(), None | Some("main"))))
        .map(|t| (t.chain_id.as_deref().unwrap_or_default(), *t))
        .collect();
    for t in &tasks {
        let Some(main) = t.chain_id.as_deref().and_then(|c| mains.get(c)) else { continue };
        for r in t.runs.iter().filter(|r| r.role.as_deref() == Some("judge") && is_reviewer(r.role.as_deref())) {
            match r.verdict.as_deref() {
                Some("unknown") | None => {}
                Some(v) => {
                    let e = out.judged.entry(key(main.kind.as_deref().unwrap_or_default(), main.profile.class)).or_default();
                    e.1 += 1;
                    if v == "accept" {
                        e.0 += 1;
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::stats::tests::{task, NOW};
    use super::*;

    /// n chains: a main (profile 0) and a judge verdict each; `accepted` of them accept.
    fn chains(n: usize, accepted: usize, age: u64) -> Vec<Task> {
        let mut v = vec![];
        for i in 0..n {
            let mut m = task(0, "main", Status::Finished, None, 0.1, age);
            let mut j = task(1, "judge", Status::Finished, Some(if i < accepted { "accept" } else { "revise" }), 0.05, age);
            m.chain_id = Some(format!("c{i}"));
            j.chain_id = Some(format!("c{i}"));
            m.id = format!("m{i}");
            j.id = format!("j{i}");
            v.push(m);
            v.push(j);
        }
        v
    }

    #[test]
    fn skips_the_review_only_above_90_percent_over_10_samples() {
        let class = task(0, "main", Status::Finished, None, 0.0, 0).profile.class;
        let l = learned(&chains(17, 16, 1), NOW, 30);
        assert_eq!(l.skip_review("bugfix", class).as_deref(), Some("review skipped: judge accepted 94% of 17 similar turns"));
        // another kind or another class: no lesson
        assert!(l.skip_review("feature", class).is_none());
        let other = if class == Class::Fast { Class::Frontier } else { Class::Fast };
        assert!(l.skip_review("bugfix", other).is_none());
        // exactly 90 % is not above
        assert!(learned(&chains(10, 9, 1), NOW, 30).skip_review("bugfix", class).is_none());
        // too few samples
        assert!(learned(&chains(9, 9, 1), NOW, 30).skip_review("bugfix", class).is_none());
        // 10 of 10
        assert!(learned(&chains(10, 10, 1), NOW, 30).skip_review("bugfix", class).is_some());
    }

    #[test]
    fn rank_drops_a_failing_profile_with_a_twin_and_demotes_one_without() {
        use crate::registry::Config;
        let cfg = Config::parse(
            "reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\nclass = \"balanced\"\n\
             [[profile]]\nid = \"b\"\nagent = \"codex\"\nclass = \"balanced\"\n\
             [[profile]]\nid = \"c\"\nagent = \"claude\"\nclass = \"frontier\"\n",
        )
        .unwrap();
        let ps: Vec<&Profile> = cfg.profiles.iter().collect();
        let mut l = Learned::default();
        assert_eq!(l.rank(ps.clone()).0.len(), 3);
        l.runs.insert("a".into(), (5, 10));
        let (out, notes) = l.rank(ps.clone());
        assert_eq!(out.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["b", "c"]);
        assert!(notes[0].contains("b of the same class"), "{notes:?}");
        // the frontier one has no twin: it goes last
        l.runs.insert("c".into(), (5, 10));
        l.runs.remove("a");
        let (out, notes) = l.rank(vec![ps[2], ps[0], ps[1]]);
        assert_eq!(out.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert!(notes[0].contains("ranked after"), "{notes:?}");
    }

    #[test]
    fn old_samples_leave_the_window() {
        let class = task(0, "main", Status::Finished, None, 0.0, 0).profile.class;
        assert!(learned(&chains(12, 12, 45), NOW, 30).skip_review("bugfix", class).is_none());
    }

    #[test]
    fn unknown_verdicts_do_not_count() {
        let class = task(0, "main", Status::Finished, None, 0.0, 0).profile.class;
        let mut t = chains(10, 10, 1);
        for x in t.iter_mut().filter(|x| x.runs[0].role.as_deref() == Some("judge")).take(2) {
            x.runs[0].verdict = Some("unknown".into());
        }
        // 8 samples left
        assert!(learned(&t, NOW, 30).skip_review("bugfix", class).is_none());
    }

    #[test]
    fn penalises_a_profile_failing_more_than_30_percent() {
        let id = task(0, "main", Status::Finished, None, 0.0, 0).profile.id;
        let mut t: Vec<Task> = (0..12).map(|_| task(0, "main", Status::Finished, None, 0.1, 1)).collect();
        assert!(learned(&t, NOW, 30).penalty(&id).is_none());
        // 4 failures of 12 = 33 %
        for x in t.iter_mut().take(3) {
            x.runs[0].status = Status::Failed;
        }
        assert!(learned(&t, NOW, 30).penalty(&id).is_none(), "25 % is under the bar");
        t[3].undone = true;
        let why = learned(&t, NOW, 30).penalty(&id).unwrap();
        assert!(why.contains("33%") && why.contains("12"), "{why}");
        // interrupted runs are ignored: 4 of 12 -> 4 of 10
        t[5].runs[0].status = Status::Interrupted;
        t[6].runs[0].status = Status::Interrupted;
        assert!(learned(&t, NOW, 30).penalty(&id).unwrap().contains("40%"));
        // below the sample floor
        assert!(learned(&t[..8], NOW, 30).penalty(&id).is_none());
    }

    // ───── the quota-aware score

    use crate::registry::Config;

    fn two() -> Config {
        Config::parse(
            "reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\nclass = \"balanced\"\n\
             [[profile]]\nid = \"b\"\nagent = \"codex\"\nclass = \"balanced\"\n\
             [[profile]]\nid = \"c\"\nagent = \"codex\"\nclass = \"frontier\"\n",
        )
        .unwrap()
    }

    /// `n` runs of profile `p` of `cfg`, `bad` of them failed, each using `tokens`.
    fn history(cfg: &Config, p: usize, n: usize, bad: usize, tokens: u64) -> Vec<Task> {
        (0..n)
            .map(|i| {
                let mut t = task(0, "main", if i < bad { Status::Failed } else { Status::Finished }, None, 0.1, 1);
                t.id = format!("{}-{i}", cfg.profiles[p].id);
                t.profile = cfg.profiles[p].clone();
                t.runs[0].usage.input_tokens = Some(tokens);
                t
            })
            .collect()
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn quality_counts_failures_undos_and_overrides_and_is_neutral_under_five_runs() {
        let c = two();
        let mut h = history(&c, 0, 10, 2, 100);
        h[2].undone = true;
        h[3].overridden = true;
        let l = learned(&h, NOW, 30);
        assert!(near(l.quality("a"), 0.6), "{}", l.quality("a"));
        assert!(near(learned(&history(&c, 0, 4, 4, 100), NOW, 30).quality("a"), NEUTRAL_QUALITY), "four runs say nothing");
        assert!(near(l.quality("nobody"), NEUTRAL_QUALITY));
    }

    #[test]
    fn the_score_weighs_quota_and_usage() {
        let c = two();
        let mut h = history(&c, 0, 10, 0, 100); // a: perfect, 100 tokens
        h.extend(history(&c, 1, 10, 0, 300)); // b: perfect, 300 tokens
        let l = learned(&h, NOW, 30);
        let (a, b) = (&c.profiles[0], &c.profiles[1]);
        // the class median is 200 (a balanced mix of 100 and 300 -> 300 as the upper median)
        assert!(l.usage_factor(a) < 1.0 && l.usage_factor(b) >= 1.0, "{} {}", l.usage_factor(a), l.usage_factor(b));
        assert!(l.score(a, None) > l.score(b, None));
        // a quota of 35 % costs 35 %; under 20 % the factor stops falling
        assert!(near(l.score(a, Some(0.35)) / l.score(a, None), 0.35));
        assert!(near(l.score(a, Some(0.01)) / l.score(a, None), MIN_QUOTA_FACTOR));
        // unknown usage is neutral
        assert!(near(l.usage_factor(&c.profiles[2]), 1.0));
    }

    #[test]
    fn order_ranks_a_class_by_score_keeps_ties_and_names_the_scores() {
        let c = two();
        let ps: Vec<&Profile> = c.profiles.iter().take(2).collect();
        let mut h = history(&c, 0, 10, 4, 100); // a: quality 0.6
        h.extend(history(&c, 1, 10, 1, 100)); // b: quality 0.9
        let l = learned(&h, NOW, 30);
        let none = |_: &Profile| None;
        let (out, note) = l.order(ps.clone(), &none);
        assert_eq!(out.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!(note.as_deref(), Some("rank: b 0.90 > a 0.60"));
        // b's agent is nearly empty: a wins and the quota is named
        let left = |p: &Profile| (p.id == "b").then_some(0.35);
        let (out, note) = l.order(ps.clone(), &left);
        assert_eq!(out[0].id, "a");
        assert_eq!(note.as_deref(), Some("rank: a 0.60 > b 0.32 (quota 35%)"));
        // no history: nothing moves and nothing is said
        let (out, note) = Learned::default().order(ps, &none);
        assert_eq!(out.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(note.is_none());
    }

    #[test]
    fn order_never_mixes_classes() {
        let c = two();
        let ps = vec![&c.profiles[2], &c.profiles[0], &c.profiles[1]];
        let h = history(&c, 2, 10, 9, 100);
        let (out, _) = learned(&h, NOW, 30).order(ps, &|_| None);
        assert_eq!(out.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["c", "a", "b"]);
    }
}
