//! Classify how a run failed (rate limit, auth, crash, timeout) from what the CLI left behind:
//! exit code, the tail of stderr, the error of its end event and the quota windows it reported.
//! Pure functions, no I/O.

use super::health::FailKind;
use crate::adapters::LimitWindow;
use crate::registry::AgentKind;

/// What the event stream said about the run.
#[derive(Debug, Clone, Default)]
pub struct EventsSummary {
    /// The error text of a `Result { ok: false }` event.
    pub result_detail: Option<String>,
    /// Latest quota windows reported during the run.
    pub limits: Vec<LimitWindow>,
    /// Miso killed the run because it ran too long.
    pub timed_out: bool,
}

/// The verdict: the kind, the moment the limit lifts when known, and a short reason.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub kind: FailKind,
    pub reset_at: Option<u64>,
    pub detail: String,
}

/// Messages only a CLI or an API prints when a limit is hit. A bare word ("quota", "limit")
/// is not enough: a task about a rate limiter must not put its agent on cooldown.
const RATE_PHRASES: &[&str] = &[
    "usage limit",
    "rate_limit_error",
    "too many requests",
    "resource_exhausted",
    "exhausted your capacity",
    "quota exceeded",
    "exceeded your quota",
    "exceeded your current quota",
    "quota will reset",
    "limit reached",
];
/// "rate limit" counts only with a word saying it was hit.
const RATE_WITH: &[&str] = &["exceeded", "reached", "try again", "hit your", "retry after", "retry-after"];
const AUTH_PHRASES: &[&str] = &[
    "unauthorized",
    "not logged in",
    "please log in",
    "please run /login",
    "please sign in",
    "invalid api key",
    "invalid x-api-key",
    "authentication failed",
    "authentication_error",
    "failed to authenticate",
];
/// A bare status code counts only next to a word that makes it an HTTP error.
const STATUS_WITH: &[&str] = &["status", "error", "http", "code", "too many", "unauthorized"];

fn rate_limited(text: &str) -> bool {
    RATE_PHRASES.iter().any(|w| text.contains(w))
        || (text.contains("rate limit") && RATE_WITH.iter().any(|w| text.contains(w)))
        || (has_number(text, "429") && STATUS_WITH.iter().any(|w| text.contains(w)))
}

fn unauthenticated(text: &str) -> bool {
    AUTH_PHRASES.iter().any(|w| text.contains(w)) || (has_number(text, "401") && STATUS_WITH.iter().any(|w| text.contains(w)))
}

/// Is `num` in `text` as a whole number (429, not 14290)?
fn has_number(text: &str, num: &str) -> bool {
    text.match_indices(num).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + num.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

/// A unix timestamp after a `|` as Claude prints it: "Claude AI usage limit reached|1760000000".
fn reset_in_text(text: &str) -> Option<u64> {
    let (_, tail) = text.split_once("limit reached|")?;
    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok().filter(|t| *t > 1_000_000_000)
}

fn exhausted(w: &LimitWindow) -> bool {
    let status = w.status.as_deref().unwrap_or("").to_ascii_lowercase();
    matches!(status.as_str(), "rejected" | "exceeded" | "exhausted" | "limit_reached" | "blocked" | "denied")
        || w.utilization.is_some_and(|u| u >= 1.0)
}

fn short(s: &str) -> String {
    crate::adapters::short(s.trim(), 160)
}

/// Classify a failed run. `exit_code` is `None` when the process died of a signal.
pub fn classify_failure(agent: AgentKind, exit_code: Option<i32>, stderr_tail: &str, ev: &EventsSummary) -> Failure {
    let result = ev.result_detail.as_deref().unwrap_or("");
    // stderr also carries what is not the failure (an MCP server that is not logged in): it only
    // counts when the CLI gave no reason itself
    // (agy only ever gives a status word: its reason is on stderr)
    let unexplained = result.trim().is_empty() || (agent == AgentKind::Antigravity && result.starts_with("statut "));
    let text = if unexplained { stderr_tail } else { result }.to_ascii_lowercase();
    let detail = if !result.trim().is_empty() { short(result) } else { short(stderr_tail.lines().last().unwrap_or("")) };
    let fail = |kind, reset_at| Failure { kind, reset_at, detail: detail.clone() };

    if ev.timed_out {
        return fail(FailKind::Timeout, None);
    }
    if let Some(w) = ev.limits.iter().find(|w| exhausted(w)) {
        return fail(FailKind::RateLimit, w.resets_at);
    }
    if rate_limited(&text) {
        return fail(FailKind::RateLimit, reset_in_text(&text));
    }
    if unauthenticated(&text) {
        return fail(FailKind::Auth, None);
    }
    match exit_code {
        Some(0) => fail(FailKind::Other, None),
        _ => fail(FailKind::Crash, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AgentKind::*;

    fn ev(result: Option<&str>) -> EventsSummary {
        EventsSummary { result_detail: result.map(String::from), ..Default::default() }
    }

    fn kind(agent: AgentKind, code: Option<i32>, stderr: &str, e: &EventsSummary) -> FailKind {
        classify_failure(agent, code, stderr, e).kind
    }

    #[test]
    fn rate_limit_messages_of_each_cli() {
        let cases = [
            (Claude, "Claude AI usage limit reached|1760000000"),
            (Claude, "API Error: 429 {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\"}}"),
            (Codex, "ERROR: You've hit your usage limit. Upgrade to Pro or try again at 3:05 PM."),
            (Codex, "stream error: exceeded retry limit, last status: 429 Too Many Requests"),
            (Antigravity, "Error: RESOURCE_EXHAUSTED: Quota exceeded for model gemini-3-pro"),
            (Antigravity, "You have exhausted your capacity on this model"),
        ];
        for (agent, msg) in cases {
            // in the end event and in stderr alike
            assert_eq!(kind(agent, Some(1), "", &ev(Some(msg))), FailKind::RateLimit, "{msg}");
            assert_eq!(kind(agent, Some(1), msg, &ev(None)), FailKind::RateLimit, "{msg}");
        }
    }

    #[test]
    fn the_reset_time_comes_from_the_event_or_the_message() {
        let mut e = ev(Some("blocked"));
        e.limits = vec![
            LimitWindow {
                window: "five_hour".into(),
                utilization: Some(0.4),
                resets_at: Some(1_900_000_000),
                status: Some("allowed".into()),
            },
            LimitWindow {
                window: "seven_day".into(),
                utilization: Some(1.0),
                resets_at: Some(1_900_100_000),
                status: Some("rejected".into()),
            },
        ];
        let f = classify_failure(Claude, Some(1), "", &e);
        assert_eq!((f.kind, f.reset_at), (FailKind::RateLimit, Some(1_900_100_000)));
        let f = classify_failure(Claude, Some(1), "", &ev(Some("Claude AI usage limit reached|1760000000")));
        assert_eq!(f.reset_at, Some(1_760_000_000));
        // windows under their limit say nothing
        let mut calm = ev(None);
        calm.limits = vec![LimitWindow { window: "w".into(), utilization: Some(0.5), resets_at: None, status: Some("allowed".into()) }];
        assert_eq!(kind(Claude, Some(1), "", &calm), FailKind::Crash);
    }

    #[test]
    fn the_noise_on_stderr_does_not_decide_when_the_cli_gave_its_reason() {
        let noise = "mcp server linear: HTTP status 401 Unauthorized";
        let e = ev(Some("Your input exceeds the context window of this model"));
        assert_eq!(kind(Codex, Some(0), noise, &e), FailKind::Other);
        assert_eq!(kind(Codex, Some(1), noise, &e), FailKind::Crash);
        // agy's result never says why
        let e = ev(Some("statut ERROR"));
        assert_eq!(kind(Antigravity, Some(1), "RESOURCE_EXHAUSTED: Quota exceeded", &e), FailKind::RateLimit);
        assert_eq!(kind(Antigravity, Some(0), "RESOURCE_EXHAUSTED: Quota exceeded", &e), FailKind::RateLimit);
    }

    #[test]
    fn auth_messages_of_each_cli() {
        let cases = [
            (Claude, "Invalid API key · Please run /login"),
            (Claude, "Not logged in · Please run /login"),
            (Claude, "API Error: 401 {\"type\":\"authentication_error\"}"),
            (Codex, "ERROR: unexpected status 401 Unauthorized: Missing bearer or basic authentication in header"),
            (Codex, "Not logged in. Run `codex login` first"),
            (Antigravity, "Failed to authenticate. Please sign in again"),
        ];
        for (agent, msg) in cases {
            assert_eq!(kind(agent, Some(1), msg, &ev(None)), FailKind::Auth, "{msg}");
            assert_eq!(kind(agent, Some(1), "", &ev(Some(msg))), FailKind::Auth, "{msg}");
        }
    }

    #[test]
    fn ordinary_task_failures_are_not_availability_failures() {
        let cases = [
            "tests failed: login form validation (3 failed)",
            "I implemented a rate limiter but the quota tests fail",
            "error: src/auth/login.rs:12: cannot find value `credentials`",
            "failed to parse the config: no authentication section",
            "AssertionError: expected 4290 got 4010",
            "the task asks to handle 429 responses: not done yet",
            "please log out and ask again",
        ];
        for msg in cases {
            assert_eq!(kind(Claude, Some(1), msg, &ev(None)), FailKind::Crash, "stderr: {msg}");
            assert_eq!(kind(Codex, Some(1), "", &ev(Some(msg))), FailKind::Crash, "result: {msg}");
            assert_eq!(kind(Antigravity, Some(0), "", &ev(Some(msg))), FailKind::Other, "exit 0: {msg}");
        }
    }

    #[test]
    fn timeouts_crashes_and_the_rest() {
        let mut t = ev(None);
        t.timed_out = true;
        assert_eq!(kind(Codex, None, "usage limit", &t), FailKind::Timeout);
        assert_eq!(kind(Codex, Some(101), "thread 'main' panicked at src/lib.rs:1", &ev(None)), FailKind::Crash);
        assert_eq!(kind(Claude, None, "", &ev(None)), FailKind::Crash); // killed by a signal
        assert_eq!(kind(Claude, Some(0), "", &ev(Some("the model refused the task"))), FailKind::Other);
        // numbers inside other numbers are not status codes
        assert_eq!(kind(Claude, Some(1), "pid 14290 and 14010 died", &ev(None)), FailKind::Crash);
    }
}
