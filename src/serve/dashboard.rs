//! `/dashboard` of the Miso TUI: the quota of every provider and what the agents did lately, in
//! one screen. The answer goes through `account/rateLimits/read`, like `/usage`: the quota
//! buckets, plus one whose `limitName` is the activity as JSON.

use super::usage;
use crate::fusion::stats::{is_main, is_reviewer};
use crate::sessions::{RunRecord, Status, Task};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// `threadId` the client sends for the dashboard; also the id of the activity bucket.
pub const MARKER: &str = "miso:dashboard";
const DAYS: u64 = 7;
const DAY: u64 = 86_400;
const MODELS_MAX: usize = 6;
const RECENT_MAX: usize = 5;
const TEXT_MAX: usize = 160;

#[derive(Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    days: u64,
    turns: usize,
    /// Turns of the models that do not fit in `models`.
    other_turns: usize,
    reviews: usize,
    accepted: usize,
    /// Rejected or criticised drafts another pass took over or revised.
    reworked: usize,
    /// Turns whose agent was told what it had missed.
    handoffs: usize,
    /// Turns taken over from an agent that could not answer.
    failovers: usize,
    models: Vec<Model>,
    recent: Vec<Recent>,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    agent: String,
    model: String,
    turns: usize,
    /// Share that finished, the turns the user stopped left out (None: nothing to judge).
    finished_pct: Option<u32>,
    median_secs: u64,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Recent {
    at: u64,
    project: String,
    model: String,
    status: Status,
    secs: u64,
    text: String,
}

/// The model of a run without what its agent already says: `opus-5-6`, `gpt-6-sol`.
fn model_name(t: &Task, r: &RunRecord) -> String {
    let id = r.model.as_deref().or(t.profile.model.as_deref()).unwrap_or(&t.profile.id);
    id.strip_prefix("claude-").unwrap_or(id).to_string()
}

fn first_line(s: &str) -> String {
    // claude reports a usage limit as `success <why>`
    let s = s.strip_prefix("success ").unwrap_or(s);
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().chars().take(TEXT_MAX).collect()
}

/// What the last `DAYS` days of history say, every project together.
pub fn activity(tasks: &[Task], now: u64) -> Activity {
    let since = now.saturating_sub(DAYS * DAY);
    let mut a = Activity { days: DAYS, ..Activity::default() };
    let mut models: BTreeMap<(String, String), Vec<&RunRecord>> = BTreeMap::new();
    for t in tasks {
        let mut runs = t.runs.iter().filter(|r| r.started_at >= since).peekable();
        if runs.peek().is_some() {
            a.handoffs += usize::from(t.handoff.is_some());
            a.failovers += usize::from(t.took_over_from.is_some());
        }
        for r in runs {
            let role = r.role.as_deref();
            if is_reviewer(role) {
                a.reviews += 1;
                a.accepted += usize::from(r.verdict.as_deref() == Some("accept"));
            } else if is_main(role) {
                a.turns += 1;
                models.entry((t.profile.agent.to_string(), model_name(t, r))).or_default().push(r);
                a.recent.push(Recent {
                    at: r.started_at,
                    project: Path::new(&t.project).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
                    model: model_name(t, r),
                    status: r.status,
                    secs: r.duration_ms / 1000,
                    text: first_line(
                        r.error.as_deref().filter(|_| r.status == Status::Failed).or(r.summary.as_deref()).unwrap_or_default(),
                    ),
                });
            } else {
                a.reworked += 1;
            }
        }
    }
    a.recent.sort_by_key(|r| std::cmp::Reverse(r.at));
    a.recent.truncate(RECENT_MAX);
    a.models = models
        .into_iter()
        .map(|((agent, model), runs)| {
            let judged = runs.iter().filter(|r| matches!(r.status, Status::Finished | Status::Suspect | Status::Failed)).count();
            let finished = runs.iter().filter(|r| r.status == Status::Finished).count();
            let mut ms: Vec<u64> = runs.iter().map(|r| r.duration_ms).collect();
            ms.sort_unstable();
            Model {
                agent,
                model,
                turns: runs.len(),
                finished_pct: (finished * 100).checked_div(judged).map(|p| p as u32),
                median_secs: ms[ms.len() / 2] / 1000,
            }
        })
        .collect();
    a.models.sort_by_key(|m| std::cmp::Reverse(m.turns));
    a.other_turns = a.models.iter().skip(MODELS_MAX).map(|m| m.turns).sum();
    a.models.truncate(MODELS_MAX);
    a
}

/// The answer to the client: `quotas` (the buckets of `/usage`) and the activity.
pub fn result(mut quotas: Vec<Value>, activity: &Activity) -> Value {
    let json = serde_json::to_string(activity).unwrap_or_default();
    quotas.push(usage::bucket(MARKER, &json, "", &[], &[]));
    usage::providers_result(quotas)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fusion::stats::tests::{task, NOW};
    use crate::registry::AgentKind;

    #[test]
    fn turns_reviews_and_reworks_are_counted_apart_over_seven_days() {
        let mut taken = task(0, "main", Status::Failed, None, 0.0, 2);
        taken.took_over_from = Some(AgentKind::Codex);
        let tasks = [
            task(0, "main", Status::Finished, None, 0.0, 1),
            taken,
            task(0, "main", Status::Interrupted, None, 0.0, 3),
            task(1, "judge", Status::Finished, Some("accept"), 0.0, 1),
            task(1, "judge", Status::Finished, Some("reject"), 0.0, 1),
            task(1, "escalate", Status::Finished, None, 0.0, 1),
            task(0, "main", Status::Finished, None, 0.0, 8), // too old
        ];
        let a = activity(&tasks, NOW);
        assert_eq!((a.turns, a.reviews, a.accepted, a.reworked, a.failovers, a.handoffs), (3, 2, 1, 1, 1, 0));
        assert_eq!(a.models.len(), 1);
        // the turn the user stopped says nothing about the model
        assert_eq!((a.models[0].turns, a.models[0].finished_pct, a.models[0].median_secs), (3, Some(50), 4));
        assert_eq!(a.recent.iter().map(|r| r.status).collect::<Vec<_>>(), [Status::Finished, Status::Failed, Status::Interrupted]);
        assert_eq!(a.recent[0].project, "p");
    }

    #[test]
    fn the_models_that_do_not_fit_are_summed() {
        let tasks: Vec<Task> = (0..MODELS_MAX + 2)
            .map(|i| {
                let mut t = task(0, "main", Status::Finished, None, 0.0, 1);
                t.runs[0].model = Some(format!("claude-m{i}"));
                t
            })
            .collect();
        let a = activity(&tasks, NOW);
        assert_eq!((a.models.len(), a.other_turns, a.recent.len()), (MODELS_MAX, 2, RECENT_MAX));
        assert_eq!(a.models[0].model, "m0");
    }

    #[test]
    fn no_history_is_an_empty_activity_the_client_can_read() {
        let r = result(vec![], &activity(&[], NOW));
        let text = r["rateLimitsByLimitId"][MARKER]["limitName"].as_str().unwrap();
        let v: Value = serde_json::from_str(text).unwrap();
        assert_eq!((v["days"].as_u64(), v["turns"].as_u64()), (Some(7), Some(0)));
        assert!(v["models"].as_array().unwrap().is_empty());
    }
}
