//! Adaptive gating from the local history (`routing.learn`). Pure: the caller loads the tasks.
//!
//! Two lessons, both over a sliding window with a minimum number of samples:
//! - a review is skipped for a (kind of request, class of the main) pair when the judge accepted
//!   more than 90 % of the turns; the samples age out of the window, so the review comes back
//!   by itself when no new evidence arrives;
//! - a profile that failed or was undone in more than 30 % of its runs is ranked after the others.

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
    for t in &tasks {
        for r in t.runs.iter().filter(|r| r.status != Status::Interrupted) {
            let e = out.runs.entry(t.profile.id.clone()).or_default();
            e.1 += 1;
            if matches!(r.status, Status::Failed | Status::Suspect) || t.undone {
                e.0 += 1;
            }
        }
    }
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
}
