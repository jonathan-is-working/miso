//! Prompts of the review roles (judge, critic, revise, escalate), as plain strings.

use super::verdict::Issue;

/// The reply every reviewer ends with.
pub const SCHEMA: &str = r#"Reply with a short analysis if you need one, then end with exactly one JSON object (in a ```json block), nothing after it:
{"verdict": "accept" | "revise" | "reject", "issues": [{"severity": "critical" | "high" | "medium" | "low" | "nit", "file": "path or null", "line": 0, "message": "what is wrong and how to fix it"}], "summary": "one sentence"}
"accept": correct as it is. "revise": fixable defects. "reject": the approach is wrong, start over. Use "issues": [] when there is nothing to report."#;

/// Cut a unified diff on file boundaries to at most `max_chars` characters. Returns the diff and
/// whether anything was left out. A first file larger than the cap is cut on a line boundary.
pub fn cap_diff(diff: &str, max_chars: usize) -> (String, bool) {
    if diff.chars().count() <= max_chars {
        return (diff.to_string(), false);
    }
    let mut files: Vec<&str> = vec![];
    let mut start = 0;
    for (i, _) in diff.match_indices("\ndiff --git ") {
        files.push(&diff[start..=i]);
        start = i + 1;
    }
    files.push(&diff[start..]);
    let mut out = String::new();
    let mut size = 0;
    for f in files {
        let n = f.chars().count();
        if size + n > max_chars {
            if out.is_empty() {
                let cut: String = f.chars().take(max_chars).collect();
                // end on a whole line
                let cut = cut.rsplit_once('\n').map_or(cut.as_str(), |(head, _)| head);
                out.push_str(cut);
                out.push('\n');
            }
            break;
        }
        size += n;
        out.push_str(f);
    }
    (out, true)
}

fn change_block(diff: &str, truncated: bool, stat: &str) -> String {
    if truncated {
        format!(
            "The diff is too large and was cut. `git diff --stat` of the whole change:\n{}\n\nThe part of the diff that fits:\n```diff\n{}\n```\nRead the files themselves to see the rest.",
            stat.trim_end(),
            diff.trim_end()
        )
    } else {
        format!("The change:\n```diff\n{}\n```", diff.trim_end())
    }
}

fn reviewer(task: &str, diff: &str, truncated: bool, stat: &str, focus: &str) -> String {
    format!(
        "You are reviewing another agent's change. Do not modify any file.\n{focus}\n\nThe task it was given:\n{}\n\n{}\n\n{SCHEMA}",
        task.trim(),
        change_block(diff, truncated, stat)
    )
}

/// A judge: correctness, regressions and missing tests against the task.
pub fn judge(task: &str, diff: &str, truncated: bool, stat: &str) -> String {
    reviewer(task, diff, truncated, stat, "Judge correctness, regressions and missing tests against the task. Read files if needed.")
}

/// A critic: defects only, no style.
pub fn critic(task: &str, diff: &str, truncated: bool, stat: &str) -> String {
    reviewer(
        task,
        diff,
        truncated,
        stat,
        "Look for defects only: bugs, regressions, unhandled cases, security problems, missing tests. No style, naming or formatting remarks. Read files if needed.",
    )
}

fn issue_list(issues: &[Issue]) -> String {
    issues
        .iter()
        .map(|i| {
            let at = match (&i.file, i.line) {
                (Some(f), Some(l)) => format!(" {f}:{l}"),
                (Some(f), None) => format!(" {f}"),
                _ => String::new(),
            };
            format!("- [{}]{at} {}", i.severity, i.message)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The author fixes what the reviewers reported.
pub fn revise(task: &str, merged_issues: &[Issue]) -> String {
    format!(
        "Reviewers reported these issues on your change. Fix the valid ones; for each one you reject, say why in one line.\n\nThe task:\n{}\n\nIssues:\n{}",
        task.trim(),
        issue_list(merged_issues)
    )
}

/// The author corrects its text answer after the critics (no file is touched).
pub fn revise_answer(task: &str, merged_issues: &[Issue]) -> String {
    format!(
        "Reviewers reported these issues on your answer. Correct it where they are right; for each one you reject, say why in one line. Answer in text only: do not modify any file. Give the corrected answer in full.\n\nThe question or task:\n{}\n\nIssues:\n{}",
        task.trim(),
        issue_list(merged_issues)
    )
}

/// A stronger agent takes over a draft. `rejected`: the draft was reverted.
pub fn escalate(task: &str, diff: &str, issues: &[Issue], rejected: bool) -> String {
    escalate_left(task, diff, issues, rejected, &[])
}

/// `escalate`, for a draft that could not be put back whole: `left` are the files that changed
/// during the draft and were not undone (they may hold its work, or someone else's).
pub fn escalate_left(task: &str, diff: &str, issues: &[Issue], rejected: bool, left: &[String]) -> String {
    let partial = rejected && !left.is_empty();
    let intro = if partial {
        format!("A first attempt at this task was rejected by a reviewer. It was only partly reverted: these files changed during it and were not undone, so they may still hold its work: {}. Inspect them, then do the task from scratch, avoiding what was wrong with the attempt.", left.join(", "))
    } else if rejected {
        "A first attempt at this task was rejected by a reviewer and has been reverted: the files are as they were before it. Do the task from scratch, avoiding what was wrong with it.".to_string()
    } else {
        "A first attempt at this task is in the working tree. A reviewer found problems with it. Take over: fix what is wrong and finish the task.".to_string()
    };
    let problems = if issues.is_empty() { "(none listed)".to_string() } else { issue_list(issues) };
    let draft = if partial {
        "The rejected attempt (partly reverted)"
    } else if rejected {
        "The reverted attempt"
    } else {
        "The draft"
    };
    format!("{intro}\n\nThe task:\n{}\n\nWhat was wrong:\n{problems}\n\n{draft}:\n```diff\n{}\n```", task.trim(), diff.trim_end())
}

/// A critic of a text answer (no diff).
pub fn answer_critic(task: &str, answer_text: &str) -> String {
    format!(
        "You are reviewing another agent's answer. Do not modify any file.\nLook for factual errors, wrong reasoning, missing cases and risky advice. Read files if needed to check it.\n\nThe question or task:\n{}\n\nThe answer:\n{}\n\n{SCHEMA}",
        task.trim(),
        answer_text.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::super::verdict::Severity;
    use super::*;

    fn iss(sev: Severity, file: Option<&str>, line: Option<u32>, m: &str) -> Issue {
        Issue { severity: sev, file: file.map(String::from), line, message: m.into() }
    }

    fn big(n: usize) -> String {
        (0..n).map(|i| format!("diff --git a/f{i}.rs b/f{i}.rs\n--- a/f{i}.rs\n+++ b/f{i}.rs\n@@ -1 +1 @@\n-old\n+new{i}\n")).collect()
    }

    #[test]
    fn judge_has_the_task_the_diff_and_the_schema() {
        let p = judge("add a flag", "diff --git a/x b/x\n+1", false, "");
        assert!(p.contains("Do not modify any file"));
        assert!(p.contains("correctness, regressions and missing tests"));
        assert!(p.contains("add a flag") && p.contains("+1"));
        assert!(p.ends_with(SCHEMA));
        assert!(!p.contains("--stat"));
    }

    #[test]
    fn a_truncated_judge_prompt_carries_the_stat_and_says_to_read_files() {
        let p = judge("t", "diff --git a/x b/x", true, " x | 2 +-\n 1 file changed");
        assert!(p.contains("was cut") && p.contains("x | 2 +-") && p.contains("Read the files"));
        assert!(p.contains("git diff --stat"));
    }

    #[test]
    fn critic_is_about_defects_not_style() {
        let p = critic("t", "d", false, "");
        assert!(p.contains("defects only") && p.contains("No style"));
        assert!(p.contains("Do not modify any file"));
        assert!(p.ends_with(SCHEMA));
    }

    #[test]
    fn revise_lists_the_issues() {
        let p = revise("do x", &[iss(Severity::High, Some("a.rs"), Some(7), "bad"), iss(Severity::Low, None, None, "meh")]);
        assert!(p.contains("Fix the valid ones") && p.contains("say why in one line"));
        assert!(p.contains("- [high] a.rs:7 bad") && p.contains("- [low] meh"));
    }

    #[test]
    fn revise_answer_asks_for_text_only() {
        let p = revise_answer("why?", &[iss(Severity::High, None, None, "wrong claim")]);
        assert!(p.contains("do not modify any file") && p.contains("corrected answer in full"));
        assert!(p.contains("- [high] wrong claim") && p.contains("why?"));
    }

    #[test]
    fn escalate_tells_whether_the_draft_was_reverted() {
        let i = [iss(Severity::Critical, Some("a"), None, "wrong")];
        let p = escalate("t", "diff", &i, true);
        assert!(p.contains("reverted") && p.contains("from scratch") && p.contains("- [critical] a wrong"));
        let p = escalate("t", "diff", &i, false);
        assert!(p.contains("working tree") && !p.contains("from scratch"));
        assert!(escalate("t", "d", &[], false).contains("(none listed)"));
        let p = escalate_left("t", "diff", &i, true, &["gen.rs".into(), "b.txt".into()]);
        assert!(p.contains("partly reverted") && p.contains("gen.rs, b.txt") && !p.contains("the files are as they were"), "{p}");
        assert_eq!(escalate_left("t", "diff", &i, true, &[]), escalate("t", "diff", &i, true));
    }

    #[test]
    fn answer_critic_has_the_answer_and_the_schema() {
        let p = answer_critic("why?", "because");
        assert!(p.contains("because") && p.contains("why?") && p.ends_with(SCHEMA));
    }

    #[test]
    fn cap_keeps_a_small_diff_whole() {
        let d = big(2);
        assert_eq!(cap_diff(&d, 10_000), (d, false));
    }

    #[test]
    fn cap_cuts_on_file_boundaries() {
        let d = big(5);
        let one = big(1).chars().count();
        let (out, cut) = cap_diff(&d, one * 2 + 3);
        assert!(cut);
        assert_eq!(out, big(2));
        assert!(out.chars().count() <= one * 2 + 3);
    }

    #[test]
    fn cap_cuts_a_huge_first_file_on_a_line() {
        let d = format!("diff --git a/a b/a\n{}", "+line of text\n".repeat(100));
        let (out, cut) = cap_diff(&d, 100);
        assert!(cut && out.chars().count() <= 101);
        assert!(out.ends_with("+line of text\n"));
    }

    #[test]
    fn cap_counts_characters_not_bytes() {
        let d = format!("diff --git a/a b/a\n{}", "+é€\n".repeat(50));
        let (out, cut) = cap_diff(&d, 60);
        assert!(cut && out.chars().count() <= 61);
    }
}
