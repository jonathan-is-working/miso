//! Structured review verdicts: parsing what a reviewer agent answered, and merging the
//! verdicts of several reviewers. Pure, no I/O.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt;

/// What a reviewer concludes about a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Accept,
    Revise,
    Reject,
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Decision::Accept => "accept",
            Decision::Revise => "revise",
            Decision::Reject => "reject",
        })
    }
}

/// How serious an issue is. Ordered: `Nit < Low < Medium < High < Critical`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Nit,
    Low,
    Medium,
    High,
    Critical,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Severity::Critical => "critical",
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
            Severity::Nit => "nit",
        })
    }
}

impl Severity {
    /// Case-insensitive, with the usual synonyms (blocker, major, minor, info, style...).
    pub fn parse(s: &str) -> Option<Severity> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "critical" | "blocker" | "fatal" => Severity::Critical,
            "high" | "major" | "error" | "severe" => Severity::High,
            "medium" | "moderate" | "warning" | "warn" | "normal" => Severity::Medium,
            "low" | "minor" => Severity::Low,
            "nit" | "nitpick" | "info" | "style" | "trivial" | "suggestion" => Severity::Nit,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub severity: Severity,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub verdict: Decision,
    pub issues: Vec<Issue>,
    pub summary: String,
}

/// What `parse_verdict` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Ok(Verdict),
    /// No usable verdict: the text as the reviewer wrote it (shown, never acted upon).
    Unknown(String),
}

impl Verdict {
    /// The most severe issue, if any.
    pub fn max_severity(&self) -> Option<Severity> {
        self.issues.iter().map(|i| i.severity).max()
    }

    /// Worth a revision. A reviewer that asks for one is heeded from medium up, or on its summary
    /// when it lists nothing (low and nit stay remarks); one that accepts is overruled only by
    /// its own high or critical issue; a reject always is.
    pub fn actionable(&self) -> bool {
        match self.verdict {
            Decision::Reject => true,
            Decision::Revise => self.max_severity().is_none_or(|s| s >= Severity::Medium),
            Decision::Accept => self.max_severity().is_some_and(|s| s >= Severity::High),
        }
    }
}

fn parse_decision(v: &Value) -> Option<Decision> {
    Some(match v.as_str()?.trim().to_ascii_lowercase().as_str() {
        "accept" | "accepted" | "approve" | "approved" | "lgtm" | "ok" => Decision::Accept,
        "revise" | "revision" | "request_changes" | "changes_requested" | "needs_changes" => Decision::Revise,
        "reject" | "rejected" => Decision::Reject,
        _ => return None,
    })
}

fn parse_line(v: Option<&Value>) -> Option<u32> {
    match v? {
        Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
        Value::String(s) => {
            let digits: String = s.trim().chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().ok()
        }
        _ => None,
    }
}

fn parse_issue(v: &Value) -> Option<Issue> {
    match v {
        Value::String(s) if !s.trim().is_empty() => {
            Some(Issue { severity: Severity::Medium, file: None, line: None, message: s.trim().to_string() })
        }
        Value::Object(o) => {
            let message = ["message", "description", "issue", "text"]
                .iter()
                .find_map(|k| o.get(*k).and_then(Value::as_str))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())?;
            let severity = o.get("severity").and_then(Value::as_str).and_then(Severity::parse).unwrap_or(Severity::Medium);
            let file = o.get("file").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
            Some(Issue { severity, file, line: parse_line(o.get("line")), message })
        }
        _ => None,
    }
}

fn from_object(o: &serde_json::Map<String, Value>) -> Option<Verdict> {
    let verdict = parse_decision(o.get("verdict")?)?;
    let issues = o.get("issues").and_then(Value::as_array).map(|a| a.iter().filter_map(parse_issue).collect()).unwrap_or_default();
    let summary = o.get("summary").and_then(Value::as_str).unwrap_or("").trim().to_string();
    Some(Verdict { verdict, issues, summary })
}

/// Every JSON object of `text` that has a `verdict` key, in order, as (raw text, object).
/// Objects nested in one already taken are not repeated; any whose exact text is in `context`
/// (the diff the reviewer was shown: a verdict-shaped fixture is not the reviewer's) are dropped.
fn verdict_objects<'a>(text: &'a str, context: &str) -> Vec<(&'a str, serde_json::Map<String, Value>)> {
    let mut out = vec![];
    let mut skip_to = 0;
    for (i, c) in text.char_indices() {
        if c != '{' || i < skip_to {
            continue;
        }
        let mut it = serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>();
        let Some(Ok(Value::Object(o))) = it.next() else { continue };
        let end = i + it.byte_offset();
        if o.contains_key("verdict") {
            skip_to = end;
            let raw = &text[i..end];
            if !context.is_empty() && context.contains(raw) {
                continue;
            }
            out.push((raw, o));
        }
    }
    out
}

/// The contents of the fenced code blocks of `text`, in order (an unclosed last block counts).
fn fenced_blocks(text: &str) -> Vec<&str> {
    let mut out = vec![];
    let mut open: Option<usize> = None;
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        let start = pos;
        pos += line.len();
        if line.trim_start().starts_with("```") {
            match open.take() {
                Some(from) => out.push(&text[from..start]),
                None => open = Some(pos),
            }
        }
    }
    if let Some(from) = open {
        out.push(&text[from..]);
    }
    out
}

/// The reviewer's verdict in `text`: the last fenced block holding an object with a `verdict` key,
/// else (no such block) the last such object bare in the prose. An object whose exact text is in
/// `context` is ignored. Whatever object is chosen decides: unreadable means Unknown.
pub fn parse_verdict_in(text: &str, context: &str) -> Parsed {
    let fenced = fenced_blocks(text).into_iter().rev().find_map(|b| verdict_objects(b, context).pop());
    let chosen = fenced.or_else(|| verdict_objects(text, context).pop());
    match chosen.and_then(|(_, o)| from_object(&o)) {
        Some(v) => Parsed::Ok(v),
        None => Parsed::Unknown(text.to_string()),
    }
}

/// `parse_verdict_in` with no context to ignore.
#[cfg(test)]
pub fn parse_verdict(text: &str) -> Parsed {
    parse_verdict_in(text, "")
}

/// An issue reported by one or several reviewers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedIssue {
    pub issue: Issue,
    /// Who reported it, in the order of the verdicts.
    pub reported_by: Vec<String>,
}

fn words(s: &str) -> HashSet<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// Jaccard similarity of the lowercase word sets (two empty messages are identical).
pub fn similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (words(a), words(b));
    let union = a.union(&b).count();
    if union == 0 {
        return 1.0;
    }
    a.intersection(&b).count() as f64 / union as f64
}

fn same_issue(a: &Issue, b: &Issue) -> bool {
    if a.file != b.file {
        return false;
    }
    let near = match (a.line, b.line) {
        (Some(x), Some(y)) => x.abs_diff(y) <= 3,
        (None, None) => true,
        _ => false,
    };
    near && similarity(&a.message, &b.message) >= 0.5
}

/// Merge the verdicts of several reviewers (`(who, verdict)`): same file, line within 3 and a
/// similar message count as one issue, kept at the highest severity and attributed to everyone
/// who reported it. Most severe first (stable otherwise).
pub fn merge(verdicts: &[(String, Verdict)]) -> Vec<MergedIssue> {
    let mut out: Vec<MergedIssue> = vec![];
    for (who, v) in verdicts {
        for i in &v.issues {
            match out.iter_mut().find(|m| same_issue(&m.issue, i)) {
                Some(m) => {
                    if i.severity > m.issue.severity {
                        m.issue.severity = i.severity;
                        m.issue.message = i.message.clone();
                    }
                    if m.issue.line.is_none() {
                        m.issue.line = i.line;
                    }
                    if !m.reported_by.contains(who) {
                        m.reported_by.push(who.clone());
                    }
                }
                None => out.push(MergedIssue { issue: i.clone(), reported_by: vec![who.clone()] }),
            }
        }
    }
    out.sort_by_key(|m| std::cmp::Reverse(m.issue.severity));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(t: &str) -> Verdict {
        match parse_verdict(t) {
            Parsed::Ok(v) => v,
            Parsed::Unknown(s) => panic!("unknown: {s}"),
        }
    }
    fn unknown(t: &str) {
        assert!(matches!(parse_verdict(t), Parsed::Unknown(_)), "{t}");
    }
    fn issue(sev: Severity, file: Option<&str>, line: Option<u32>, msg: &str) -> Issue {
        Issue { severity: sev, file: file.map(String::from), line, message: msg.into() }
    }
    fn verdict(d: Decision, issues: Vec<Issue>) -> Verdict {
        Verdict { verdict: d, issues, summary: String::new() }
    }

    #[test]
    fn clean_json() {
        let v = ok(r#"{"verdict":"accept","issues":[],"summary":"fine"}"#);
        assert_eq!(v, Verdict { verdict: Decision::Accept, issues: vec![], summary: "fine".into() });
    }

    #[test]
    fn fenced_json_with_language() {
        let v = ok("Here:\n```json\n{\"verdict\":\"revise\",\"issues\":[{\"severity\":\"high\",\"file\":\"a.rs\",\"line\":3,\"message\":\"bug\"}],\"summary\":\"s\"}\n```\n");
        assert_eq!(v.verdict, Decision::Revise);
        assert_eq!(v.issues, vec![issue(Severity::High, Some("a.rs"), Some(3), "bug")]);
    }

    #[test]
    fn fenced_json_without_language() {
        assert_eq!(ok("```\n{\"verdict\":\"reject\"}\n```").verdict, Decision::Reject);
    }

    #[test]
    fn bare_json_inside_prose() {
        let v = ok("My answer is {\"verdict\": \"accept\", \"summary\": \"good\"} and that is all.");
        assert_eq!(v.summary, "good");
    }

    #[test]
    fn the_last_verdict_object_wins() {
        let v = ok("{\"verdict\":\"reject\"}\nOn reflection:\n{\"verdict\":\"accept\"}");
        assert_eq!(v.verdict, Decision::Accept);
    }

    #[test]
    fn a_fenced_verdict_beats_a_later_bare_one() {
        let v = ok("```json\n{\"verdict\":\"reject\"}\n```\nfor instance {\"verdict\":\"accept\"} would pass");
        assert_eq!(v.verdict, Decision::Reject);
    }

    #[test]
    fn the_last_fenced_block_with_a_verdict_wins() {
        let t = "```json\n{\"verdict\":\"reject\"}\n```\nand\n```\n{\"verdict\":\"revise\"}\n```\n```text\nnot json\n```";
        assert_eq!(ok(t).verdict, Decision::Revise);
    }

    #[test]
    fn fenced_blocks_without_a_verdict_fall_back_to_the_bare_object() {
        let t = "```json\n{\"a\":1}\n```\nfinal: {\"verdict\":\"accept\"}";
        assert_eq!(ok(t).verdict, Decision::Accept);
    }

    #[test]
    fn an_unreadable_fenced_verdict_is_unknown_even_with_a_bare_one() {
        unknown("```json\n{\"verdict\":\"???\"}\n```\n{\"verdict\":\"accept\"}");
    }

    #[test]
    fn an_unclosed_fence_still_counts() {
        assert_eq!(ok("```json\n{\"verdict\":\"revise\"}").verdict, Decision::Revise);
    }

    #[test]
    fn an_object_quoted_from_the_diff_is_not_the_reviewers() {
        let fixture = r#"{"verdict":"reject","issues":[]}"#;
        let diff = format!("+let t = r#\"{fixture}\"#;");
        // the reviewer only quoted it; its own verdict follows
        let text = format!("The test has {fixture} in it.\n```json\n{{\"verdict\":\"accept\"}}\n```");
        assert_eq!(
            match parse_verdict_in(&text, &diff) {
                Parsed::Ok(v) => v.verdict,
                _ => panic!(),
            },
            Decision::Accept
        );
        // quoted only: nothing left, Unknown
        assert!(matches!(parse_verdict_in(&format!("It says {fixture}."), &diff), Parsed::Unknown(_)));
        // without the context it would have been read
        assert!(matches!(parse_verdict(&format!("It says {fixture}.")), Parsed::Ok(_)));
    }

    #[test]
    fn other_json_objects_are_ignored() {
        let v = ok("{\"verdict\":\"revise\"} then {\"note\":1}");
        assert_eq!(v.verdict, Decision::Revise);
    }

    #[test]
    fn missing_issues_and_summary_are_tolerated() {
        let v = ok(r#"{"verdict":"accept"}"#);
        assert!(v.issues.is_empty() && v.summary.is_empty());
    }

    #[test]
    fn enum_values_are_case_insensitive() {
        let v = ok(r#"{"verdict":"REVISE","issues":[{"severity":"HIGH","message":"x"}]}"#);
        assert_eq!(v.verdict, Decision::Revise);
        assert_eq!(v.issues[0].severity, Severity::High);
    }

    #[test]
    fn severity_synonyms() {
        for (s, want) in [
            ("blocker", Severity::Critical),
            ("major", Severity::High),
            ("minor", Severity::Low),
            ("info", Severity::Nit),
            ("style", Severity::Nit),
            ("Critical", Severity::Critical),
            ("medium", Severity::Medium),
            ("nit", Severity::Nit),
        ] {
            let v = ok(&format!(r#"{{"verdict":"revise","issues":[{{"severity":"{s}","message":"m"}}]}}"#));
            assert_eq!(v.issues[0].severity, want, "{s}");
        }
    }

    #[test]
    fn unknown_severity_defaults_to_medium() {
        let v = ok(r#"{"verdict":"revise","issues":[{"severity":"spicy","message":"m"}]}"#);
        assert_eq!(v.issues[0].severity, Severity::Medium);
    }

    #[test]
    fn line_as_string_or_range() {
        let v =
            ok(r#"{"verdict":"revise","issues":[{"line":"42","message":"a"},{"line":"L10-12","message":"b"},{"line":"x","message":"c"}]}"#);
        assert_eq!(v.issues.iter().map(|i| i.line).collect::<Vec<_>>(), vec![Some(42), Some(10), None]);
    }

    #[test]
    fn null_and_negative_lines_are_none() {
        let v = ok(r#"{"verdict":"revise","issues":[{"line":null,"file":null,"message":"a"},{"line":-4,"message":"b"}]}"#);
        assert!(v.issues.iter().all(|i| i.line.is_none() && i.file.is_none()));
    }

    #[test]
    fn issues_without_a_message_are_dropped() {
        let v = ok(r#"{"verdict":"revise","issues":[{"severity":"high"},{"message":"  "},{"message":"real"}]}"#);
        assert_eq!(v.issues.len(), 1);
    }

    #[test]
    fn string_issues_become_medium() {
        let v = ok(r#"{"verdict":"revise","issues":["forgot the test"]}"#);
        assert_eq!(v.issues, vec![issue(Severity::Medium, None, None, "forgot the test")]);
    }

    #[test]
    fn description_is_accepted_for_message() {
        let v = ok(r#"{"verdict":"revise","issues":[{"description":"d"}]}"#);
        assert_eq!(v.issues[0].message, "d");
    }

    #[test]
    fn issues_of_the_wrong_type_are_ignored() {
        let v = ok(r#"{"verdict":"accept","issues":"none","summary":5}"#);
        assert!(v.issues.is_empty() && v.summary.is_empty());
    }

    #[test]
    fn verdict_synonyms() {
        assert_eq!(ok(r#"{"verdict":"approve"}"#).verdict, Decision::Accept);
        assert_eq!(ok(r#"{"verdict":"request_changes"}"#).verdict, Decision::Revise);
    }

    #[test]
    fn unknown_verdict_value_is_unknown() {
        unknown(r#"{"verdict":"maybe"}"#);
        unknown(r#"{"verdict":3}"#);
    }

    #[test]
    fn plain_text_is_unknown_and_kept_whole() {
        let t = "Looks fine to me, nothing to add.";
        assert_eq!(parse_verdict(t), Parsed::Unknown(t.into()));
    }

    #[test]
    fn truncated_json_is_unknown() {
        unknown("```json\n{\"verdict\":\"revise\",\"issues\":[{\"severity\":\"hi");
    }

    #[test]
    fn json_without_a_verdict_key_is_unknown() {
        unknown(r#"{"result":"accept"}"#);
    }

    #[test]
    fn empty_text_is_unknown() {
        unknown("");
    }

    #[test]
    fn braces_in_prose_do_not_confuse() {
        let v = ok("fn main() { } see {oops and then {\"verdict\":\"accept\"}");
        assert_eq!(v.verdict, Decision::Accept);
    }

    #[test]
    fn a_later_unreadable_verdict_replaces_an_earlier_one() {
        unknown("{\"verdict\":\"accept\"} then {\"verdict\":\"???\"}");
    }

    #[test]
    fn unicode_text_around_the_json() {
        let v = ok("Revue terminée — voilà : {\"verdict\":\"accept\",\"summary\":\"é ok\"} ✓");
        assert_eq!(v.summary, "é ok");
    }

    #[test]
    fn nested_object_inside_an_issue_does_not_hide_the_verdict() {
        let v = ok(r#"{"verdict":"revise","issues":[{"message":"m","extra":{"verdict":"accept"}}]}"#);
        assert_eq!(v.verdict, Decision::Revise);
    }

    #[test]
    fn max_severity_and_actionable() {
        let v = verdict(Decision::Accept, vec![]);
        assert_eq!(v.max_severity(), None);
        assert!(!v.actionable());
        let v = verdict(Decision::Revise, vec![issue(Severity::Low, None, None, "a"), issue(Severity::Medium, None, None, "b")]);
        assert_eq!(v.max_severity(), Some(Severity::Medium));
        assert!(v.actionable(), "a revise is heeded from medium");
        let v = verdict(Decision::Revise, vec![issue(Severity::High, None, None, "a")]);
        assert!(v.actionable());
        let v = verdict(Decision::Reject, vec![]);
        assert!(v.actionable());
        assert!(verdict(Decision::Revise, vec![]).actionable());
        let small = vec![issue(Severity::Low, None, None, "a"), issue(Severity::Nit, None, None, "b")];
        assert!(!verdict(Decision::Revise, small).actionable());
        assert!(!verdict(Decision::Accept, vec![issue(Severity::Medium, None, None, "a")]).actionable());
        let v = verdict(Decision::Accept, vec![issue(Severity::Critical, None, None, "a")]);
        assert!(v.actionable());
    }

    #[test]
    fn severity_order() {
        assert!(Severity::Critical > Severity::High && Severity::High > Severity::Medium);
        assert!(Severity::Medium > Severity::Low && Severity::Low > Severity::Nit);
    }

    #[test]
    fn similarity_table() {
        assert_eq!(similarity("", ""), 1.0);
        assert_eq!(similarity("a b c", "c b a"), 1.0);
        assert_eq!(similarity("a b", "c d"), 0.0);
        assert!((similarity("null deref in parse", "Null deref in parse!") - 1.0).abs() < 1e-9);
        assert!(similarity("missing check for empty input", "missing check on empty input") >= 0.5);
    }

    #[test]
    fn merge_dedupes_close_lines_and_similar_messages() {
        let a = verdict(Decision::Revise, vec![issue(Severity::Medium, Some("a.rs"), Some(10), "missing null check on input")]);
        let b = verdict(Decision::Revise, vec![issue(Severity::High, Some("a.rs"), Some(12), "Missing null check on the input")]);
        let m = merge(&[("claude".into(), a), ("agy".into(), b)]);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].issue.severity, Severity::High);
        assert_eq!(m[0].reported_by, vec!["claude".to_string(), "agy".to_string()]);
    }

    #[test]
    fn merge_keeps_distinct_issues_apart() {
        let a = verdict(
            Decision::Revise,
            vec![
                issue(Severity::Medium, Some("a.rs"), Some(10), "missing null check"),
                issue(Severity::Low, Some("a.rs"), Some(40), "missing null check"),
                issue(Severity::Low, Some("b.rs"), Some(10), "missing null check"),
                issue(Severity::Low, Some("a.rs"), Some(10), "totally different problem here"),
            ],
        );
        assert_eq!(merge(&[("x".into(), a)]).len(), 4);
    }

    #[test]
    fn merge_line_boundary_is_three() {
        let mk = |l| verdict(Decision::Revise, vec![issue(Severity::Low, Some("a"), Some(l), "same words here")]);
        assert_eq!(merge(&[("x".into(), mk(10)), ("y".into(), mk(13))]).len(), 1);
        assert_eq!(merge(&[("x".into(), mk(10)), ("y".into(), mk(14))]).len(), 2);
    }

    #[test]
    fn merge_issues_without_lines() {
        let mk = |l| verdict(Decision::Revise, vec![issue(Severity::Low, Some("a"), l, "same words here")]);
        assert_eq!(merge(&[("x".into(), mk(None)), ("y".into(), mk(None))]).len(), 1);
        assert_eq!(merge(&[("x".into(), mk(None)), ("y".into(), mk(Some(3)))]).len(), 2);
    }

    #[test]
    fn merge_sorts_by_severity_and_attributes_once() {
        let a = verdict(
            Decision::Revise,
            vec![issue(Severity::Low, None, None, "alpha beta"), issue(Severity::Critical, None, None, "gamma delta")],
        );
        let m = merge(&[("x".into(), a.clone()), ("x".into(), a)]);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].issue.severity, Severity::Critical);
        assert_eq!(m[0].reported_by, vec!["x".to_string()]);
    }
}
