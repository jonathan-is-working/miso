//! Diffs of file edits, shown under the tool call (as Claude Code and Codex do): from Claude's
//! `Edit` / `MultiEdit` / `Write` inputs (line diff of the old and new text, line numbers found
//! in the edited file), or from a unified diff (Codex's file changes).

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct DiffLine {
    /// '+', '-', ' ' (context) or '⋮' (gap between hunks)
    pub kind: char,
    pub line: Option<usize>,
    pub text: String,
}

/// Lines added and removed.
pub fn counts(d: &[DiffLine]) -> (usize, usize) {
    (d.iter().filter(|l| l.kind == '+').count(), d.iter().filter(|l| l.kind == '-').count())
}

/// Line diff (longest common subsequence); `start` numbers the first line on both sides.
fn lines_diff(old: &str, new: &str, start: usize) -> Vec<DiffLine> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let (n, m) = (a.len(), b.len());
    if n * m > 250_000 {
        // too big to align: everything removed, then everything added
        let mut out: Vec<DiffLine> =
            a.iter().enumerate().map(|(i, t)| DiffLine { kind: '-', line: Some(start + i), text: t.to_string() }).collect();
        out.extend(b.iter().enumerate().map(|(i, t)| DiffLine { kind: '+', line: Some(start + i), text: t.to_string() }));
        return out;
    }
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, vec![]);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            out.push(DiffLine { kind: ' ', line: Some(start + j), text: a[i].to_string() });
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[i + 1][j] >= lcs[i][j + 1]) {
            // removals first, as in a unified diff
            out.push(DiffLine { kind: '-', line: Some(start + i), text: a[i].to_string() });
            i += 1;
        } else {
            out.push(DiffLine { kind: '+', line: Some(start + j), text: b[j].to_string() });
            j += 1;
        }
    }
    out
}

/// Keep the changed lines with `ctx` lines of context around them, `⋮` between hunks.
fn trim_context(d: Vec<DiffLine>, ctx: usize) -> Vec<DiffLine> {
    let changed: Vec<usize> = d.iter().enumerate().filter(|(_, l)| l.kind != ' ').map(|(i, _)| i).collect();
    if changed.is_empty() {
        return vec![];
    }
    let keep = |i: usize| changed.iter().any(|&c| i + ctx >= c && i <= c + ctx);
    let mut out = vec![];
    let mut gap = false;
    for (i, l) in d.into_iter().enumerate() {
        if keep(i) {
            if gap && !out.is_empty() {
                out.push(DiffLine { kind: '⋮', line: None, text: String::new() });
            }
            gap = false;
            out.push(l);
        } else {
            gap = true;
        }
    }
    out
}

/// 1-based line where `needle` starts in the file (after the edit), if found.
fn line_of(path: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let at = text.find(needle)?;
    Some(text[..at].matches('\n').count() + 1)
}

/// Diff of a Claude edit tool from its input (`tool`: Edit, MultiEdit or Write).
pub fn from_claude(tool: &str, input: &Value) -> Vec<DiffLine> {
    let path = input["file_path"].as_str().unwrap_or("");
    let one = |old: &str, new: &str| {
        let start = line_of(path, new).unwrap_or(1);
        trim_context(lines_diff(old, new, start), 2)
    };
    match tool {
        "Edit" => one(input["old_string"].as_str().unwrap_or(""), input["new_string"].as_str().unwrap_or("")),
        "MultiEdit" => {
            let mut out = vec![];
            for e in input["edits"].as_array().into_iter().flatten() {
                if !out.is_empty() {
                    out.push(DiffLine { kind: '⋮', line: None, text: String::new() });
                }
                out.extend(one(e["old_string"].as_str().unwrap_or(""), e["new_string"].as_str().unwrap_or("")));
            }
            out
        }
        "Write" => lines_diff("", input["content"].as_str().unwrap_or(""), 1),
        _ => vec![],
    }
}

/// Parse a unified diff (`@@ -a,b +c,d @@` hunks); file headers are skipped.
pub fn from_unified(text: &str) -> Vec<DiffLine> {
    let (mut old, mut new) = (0usize, 0usize);
    let mut out = vec![];
    let mut in_hunk = false;
    for l in text.lines() {
        if let Some(h) = l.strip_prefix("@@") {
            let nums = |sign: char| {
                h.split_whitespace()
                    .find(|p| p.starts_with(sign))
                    .and_then(|p| p[1..].split(',').next())
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(1)
            };
            old = nums('-');
            new = nums('+');
            if in_hunk {
                out.push(DiffLine { kind: '⋮', line: None, text: String::new() });
            }
            in_hunk = true;
            continue;
        }
        if !in_hunk || l.starts_with("+++") || l.starts_with("---") || l.starts_with('\\') {
            continue;
        }
        let (kind, rest) = l.split_at(l.chars().next().map(|c| c.len_utf8()).unwrap_or(0));
        match kind {
            "+" => {
                out.push(DiffLine { kind: '+', line: Some(new), text: rest.into() });
                new += 1;
            }
            "-" => {
                out.push(DiffLine { kind: '-', line: Some(old), text: rest.into() });
                old += 1;
            }
            _ => {
                out.push(DiffLine { kind: ' ', line: Some(new), text: rest.into() });
                old += 1;
                new += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn edit_diff_with_context_and_line_numbers() {
        let dir = std::env::temp_dir().join(format!("sr-diff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.rs");
        std::fs::write(&f, "fn a() {}\nfn main() {\n    let x = 2;\n    run(x);\n}\n").unwrap();
        let d = from_claude(
            "Edit",
            &json!({"file_path": f.display().to_string(), "old_string": "fn main() {\n    let x = 1;\n    run(x);", "new_string": "fn main() {\n    let x = 2;\n    run(x);"}),
        );
        let kinds: String = d.iter().map(|l| l.kind).collect();
        assert_eq!(kinds, " -+ ");
        assert_eq!(d[2].line, Some(3), "the new line is line 3 of the file");
        assert_eq!(counts(&d), (1, 1));
        let w = from_claude("Write", &json!({"file_path": "/x", "content": "a\nb"}));
        assert_eq!(counts(&w), (2, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unified_diff() {
        let u = "--- a/x\n+++ b/x\n@@ -10,3 +10,3 @@\n keep\n-old\n+new\n tail\n@@ -40 +40,2 @@\n+more\n same\n";
        let d = from_unified(u);
        let kinds: String = d.iter().map(|l| l.kind).collect();
        assert_eq!(kinds, " -+ ⋮+ ");
        assert_eq!((d[1].line, d[2].line), (Some(11), Some(11)));
        assert_eq!(d[5].line, Some(40));
    }
}
