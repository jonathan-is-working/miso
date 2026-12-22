//! Usage display of the client: Miso's quota readings mapped onto the `RateLimitSnapshot` of the
//! Codex protocol (`account/rateLimits/read`, `account/rateLimits/updated`).
//!
//! The client has two windows, `primary` (the short one, 5 h) and `secondary` (the long one,
//! weekly). The agent holding the thread supplies them: claude and codex report a 5 h and a
//! weekly window, agy its own buckets and its credits.

use crate::adapters::LimitWindow;
use crate::limits;
use crate::quotas::{AgentQuota, Extra, Window};
use crate::registry::AgentKind;
use serde_json::{json, Value};

/// One window as the client shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Win {
    pub mins: i64,
    /// Fraction used, 0.0-1.0.
    pub used: f64,
    pub resets_at: Option<u64>,
}

fn mins_of(w: &Window) -> Option<i64> {
    match w {
        Window::Session | Window::FiveHour => Some(300),
        Window::Day => Some(1440),
        Window::Week => Some(10080),
        Window::Other(_) => None,
    }
}

fn event_mins(name: &str) -> Option<i64> {
    match name {
        "five_hour" => Some(300),
        "seven_day" => Some(10080),
        _ => None,
    }
}

/// The windows that limit `agent` (and its `model`), from the quota reading and the rate limits
/// the agent reported during its last turn (exact reset times, fresher than the reading).
pub fn windows(agent: AgentKind, model: Option<&str>, q: Option<&AgentQuota>, events: &[LimitWindow], now: u64) -> Vec<Win> {
    let mut out: Vec<Win> = vec![];
    if let Some(q) = q {
        for r in limits::applicable(agent, model, q) {
            let (Some(mins), Some(used)) = (mins_of(&r.window), r.used) else { continue };
            // a window whose reset time has passed starts again
            let used = if r.resets_at.is_some_and(|t| t <= now) { 0.0 } else { used };
            if !out.iter().any(|w| w.mins == mins) {
                out.push(Win { mins, used, resets_at: r.resets_at.filter(|t| *t > now) });
            }
        }
    }
    for e in events {
        let (Some(mins), Some(used)) = (event_mins(&e.window), e.utilization) else { continue };
        let win = Win { mins, used, resets_at: e.resets_at.filter(|t| *t > now) };
        match out.iter_mut().find(|w| w.mins == mins) {
            Some(w) => *w = win,
            None => out.push(win),
        }
    }
    out.sort_by_key(|w| w.mins);
    out
}

fn window_json(w: &Win) -> Value {
    json!({"usedPercent": (w.used * 100.0).round().clamp(0.0, 100.0) as i64, "windowDurationMins": w.mins, "resetsAt": w.resets_at})
}

/// The `RateLimitSnapshot`: the shortest window is `primary`, a week-long (or the longest other)
/// one is `secondary`. Credits come from the agent's extras (agy).
pub fn snapshot(agent: AgentKind, wins: &[Win], extras: &[Extra]) -> Value {
    let (primary, secondary) = match wins {
        [] => (None, None),
        [one] => (Some(one), None),
        [first, .., last] => (Some(first), Some(last)),
    };
    let credits = extras.iter().find_map(|e| if let Extra::Credits(c) = e { Some(c.clone()) } else { None });
    let name = match agent {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Antigravity => "agy",
        AgentKind::Acp => "acp",
    };
    json!({
        "limitId": name, "limitName": name, "normalModelSlug": null,
        "primary": primary.map(window_json), "secondary": secondary.map(window_json),
        "credits": credits.map(|c| json!({"hasCredits": true, "unlimited": false, "balance": c})),
        "individualLimit": null, "spendControlReached": null, "planType": null, "rateLimitReachedType": null,
    })
}

/// The `account/rateLimits/read` result around one snapshot.
pub fn read_result(snap: Value) -> Value {
    let id = snap["limitId"].as_str().unwrap_or("miso").to_string();
    json!({
        "ordinaryUsageAllowed": true,
        "rateLimits": snap.clone(),
        "rateLimitsByLimitId": {id: snap},
        "rateLimitResetCredits": {"availableCount": 0, "credits": []},
        "accountId": null, "rateLimitUpsell": null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quotas::{QuotaRow, SourceKind};

    fn row(scope: &str, w: Window, used: f64, at: Option<u64>) -> QuotaRow {
        QuotaRow { scope: scope.into(), window: w, used: Some(used), resets_at: at, reset_text: None }
    }

    fn quota(agent: &str, rows: Vec<QuotaRow>, extra: Vec<Extra>) -> AgentQuota {
        AgentQuota { agent: agent.into(), source: SourceKind::ClaudeUsage, observed_at: 0, rows, extra, error: None }
    }

    #[test]
    fn claude_five_hours_and_week_become_primary_and_secondary() {
        let q = quota(
            "claude",
            vec![
                row("", Window::Week, 0.07, Some(2000)),
                row("", Window::Session, 0.19, None),
                row("Sonnet only", Window::Week, 0.5, None),
            ],
            vec![],
        );
        let w = windows(AgentKind::Claude, Some("haiku"), Some(&q), &[], 1000);
        let s = snapshot(AgentKind::Claude, &w, &q.extra);
        assert_eq!(s["primary"], json!({"usedPercent": 19, "windowDurationMins": 300, "resetsAt": null}));
        assert_eq!(s["secondary"], json!({"usedPercent": 7, "windowDurationMins": 10080, "resetsAt": 2000}));
        assert_eq!(s["limitId"], "claude");
    }

    #[test]
    fn the_events_of_the_last_turn_give_exact_resets() {
        let q = quota("claude", vec![row("", Window::Session, 0.19, None)], vec![]);
        let ev = vec![
            LimitWindow { window: "five_hour".into(), utilization: Some(0.21), resets_at: Some(5000), status: None },
            LimitWindow { window: "seven_day".into(), utilization: Some(0.08), resets_at: Some(9000), status: None },
        ];
        let w = windows(AgentKind::Claude, None, Some(&q), &ev, 1000);
        assert_eq!(w, vec![Win { mins: 300, used: 0.21, resets_at: Some(5000) }, Win { mins: 10080, used: 0.08, resets_at: Some(9000) }]);
        // events alone are enough (no reading yet)
        assert_eq!(windows(AgentKind::Claude, None, None, &ev, 1000).len(), 2);
    }

    #[test]
    fn a_window_past_its_reset_starts_again() {
        let q = quota("codex", vec![row("codex", Window::FiveHour, 0.9, Some(500))], vec![]);
        let w = windows(AgentKind::Codex, None, Some(&q), &[], 1000);
        assert_eq!(w, vec![Win { mins: 300, used: 0.0, resets_at: None }]);
    }

    #[test]
    fn agy_keeps_its_credits_and_a_single_window_is_primary() {
        let q = quota("antigravity", vec![row("Gemini Models", Window::Week, 0.25, Some(3000))], vec![Extra::Credits("120".into())]);
        let w = windows(AgentKind::Antigravity, Some("gemini-3.8-flash"), Some(&q), &[], 1000);
        let s = snapshot(AgentKind::Antigravity, &w, &q.extra);
        assert_eq!(s["primary"]["windowDurationMins"], 10080);
        assert_eq!(s["secondary"], Value::Null);
        assert_eq!(s["credits"], json!({"hasCredits": true, "unlimited": false, "balance": "120"}));
    }

    #[test]
    fn no_reading_gives_empty_windows_and_a_valid_result() {
        let s = snapshot(AgentKind::Claude, &[], &[]);
        assert_eq!((s["primary"].clone(), s["secondary"].clone()), (Value::Null, Value::Null));
        let r = read_result(s);
        assert_eq!(r["ordinaryUsageAllowed"], true);
        assert!(r["rateLimitsByLimitId"]["claude"].is_object());
    }
}
