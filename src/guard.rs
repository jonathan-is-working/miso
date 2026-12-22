//! The read-only guard shared by the chat (`chat::review`, `chat::fanout`) and `miso run`
//! (`headless`): which files an agent's own write tools named, and putting those back after a
//! pass that was meant to be read-only.
//!
//! The tool calls handed in are the ones the stream did not report as failed: a denied write
//! wrote nothing and names no file.

use crate::chat::snapshot;
use std::path::{Path, PathBuf};

/// What the guard found after a review pass.
///
/// Blind spots, by design: the guard sees what a snapshot sees (tracked and untracked files of
/// the repository, `.gitignore` respected), so a write to an ignored path (build output,
/// `node_modules`, `.env`) or outside the repository (`--add-dir` folders, `~`) is neither
/// detected nor reverted; the read-only modes of the agents are the only protection there. And a
/// change is reverted only when the reviewer's own write tools name the file: anything else that
/// changed while the pass ran (the user's editor, a formatter) is left as it is and reported.
#[derive(Debug, Default, PartialEq)]
pub struct GuardReport {
    /// The snapshot taken when the pass ended: whatever the guard did, this is the tree as it was.
    pub after: String,
    /// Files the reviewer's write tools named and that were put back (A: created, so removed).
    pub reverted: Vec<(char, String)>,
    /// Files the reviewer wrote that were edited again since the pass ended (by the user): left alone.
    pub kept: Vec<String>,
    /// Files that changed during the pass without a write tool of the reviewer naming them: left
    /// as they are (`/review revert` puts them back).
    pub left: Vec<String>,
}

impl GuardReport {
    /// The reviewer's write tools touched the working tree.
    pub fn wrote(&self) -> bool {
        !self.reverted.is_empty() || !self.kept.is_empty()
    }

    /// Anything to tell the user.
    pub fn noteworthy(&self) -> bool {
        self.wrote() || !self.left.is_empty()
    }

    /// The warnings shown to the user (each carries the snapshot id, to recover from).
    pub fn warnings(&self, agent: &str) -> Vec<String> {
        let id: String = self.after.chars().take(12).collect();
        let mut out = vec![];
        if self.wrote() {
            let reverted = if self.reverted.is_empty() {
                "none".to_string()
            } else {
                self.reverted.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>().join(", ")
            };
            let mut s = format!("⚠ {agent} modified files during a review; changes reverted: {reverted}");
            if !self.kept.is_empty() {
                s.push_str(&format!(" (left as they are, edited since: {})", self.kept.join(", ")));
            }
            s.push_str(&format!(" · tree after the review: snapshot {id}"));
            out.push(s);
        }
        if !self.left.is_empty() {
            out.push(format!(
                "⚠ changed during the review, not by {agent}'s write tools: left as is: {} · /review revert puts them back · tree after the review: snapshot {id}",
                self.left.join(", ")
            ));
        }
        out
    }
}

/// After a review pass: compare the working tree with `before` (taken when the pass started) and
/// put back what the reviewer wrote, which is only the paths in `named` (from its own write
/// tool calls). A named file edited again since the pass ended is kept; anything else that
/// changed meanwhile is left as it is and reported in `left`.
pub fn enforce_read_only(cwd: &Path, before: &str, named: &[String]) -> Result<GuardReport, String> {
    let after = snapshot::take(cwd)?;
    enforce_between(cwd, before, &after, named)
}

/// The guard given both snapshots (the orchestrator takes the end snapshot itself).
pub fn enforce_between(cwd: &Path, before: &str, after: &str, named: &[String]) -> Result<GuardReport, String> {
    let named: std::collections::HashSet<String> = named.iter().cloned().collect();
    let changed = snapshot::files_between(cwd, before, after)?;
    let mut left: Vec<String> = changed.iter().filter(|(_, p)| !named.contains(p)).map(|(_, p)| p.clone()).collect();
    left.sort();
    let u = snapshot::restore_turn_only(cwd, before, after, false, Some(&named))?;
    Ok(GuardReport { after: after.to_string(), reverted: u.files, kept: u.kept, left })
}

/// `/review revert`: put back, from `before`, the files `report` left as they were changed.
pub fn revert_left(cwd: &Path, before: &str, report: &GuardReport) -> Result<snapshot::Undone, String> {
    let only: std::collections::HashSet<String> = report.left.iter().cloned().collect();
    snapshot::restore_turn_only(cwd, before, &report.after, false, Some(&only))
}

/// A path as the repository knows it: relative to the repository root, `.` and `..` resolved.
/// Relative paths are taken from `cwd`. None for a path outside the repository.
pub fn repo_relative(root: &Path, cwd: &Path, p: &str) -> Option<String> {
    let canon = |x: &Path| std::fs::canonicalize(x).unwrap_or_else(|_| x.to_path_buf());
    let (root_c, cwd_c) = (canon(root), canon(cwd));
    let raw = Path::new(p.trim());
    let abs = if raw.is_absolute() { raw.to_path_buf() } else { cwd_c.join(raw) };
    let mut parts: Vec<std::ffi::OsString> = vec![];
    for c in abs.components() {
        match c {
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::CurDir => {}
            other => parts.push(other.as_os_str().to_os_string()),
        }
    }
    let norm: PathBuf = parts.iter().collect();
    let rel = norm.strip_prefix(&root_c).or_else(|_| norm.strip_prefix(root)).ok()?;
    let s = rel.to_string_lossy().to_string();
    (!s.is_empty()).then_some(s)
}

/// Raw paths a tool call says it writes. A call is classified by the name of its tool (the first
/// word of the title, or the structured `kind` an ACP agent reports), never by the rest of the
/// title: that is a path, and `Read /home/u/code-editor/a.rs` writes nothing. Only an explicit
/// list of write tools counts; every other call (Read, Grep, Glob, LS, NotebookRead, WebFetch,
/// WebSearch, Bash, an ACP read, search, fetch, execute or think) names no file.
///
/// By what each agent's stream exposes: claude and codex (app-server) pass the paths in the
/// call's input (`file_path`, `notebook_path`, `path`, `paths`); codex exec only prints `files:
/// <path> (<kind>), ...`; agy names a tool and its first argument; ACP gives `locations` for
/// edit, delete and move calls.
pub fn tool_paths(title: &str, input: &serde_json::Value) -> Vec<String> {
    let name = title.split(' ').next().unwrap_or("");
    let strings = |v: &serde_json::Value| -> Vec<String> {
        match v {
            serde_json::Value::String(s) => vec![s.clone()],
            serde_json::Value::Array(a) => {
                a.iter().filter_map(|x| x.as_str().map(String::from).or_else(|| x["path"].as_str().map(String::from))).collect()
            }
            _ => vec![],
        }
    };
    let from_input = |keys: &[&str]| keys.iter().flat_map(|k| strings(&input[*k])).collect::<Vec<_>>();
    let locations = || -> Vec<String> {
        input["locations"].as_array().into_iter().flatten().filter_map(|l| l["path"].as_str().map(String::from)).collect()
    };
    // an ACP call says what it is: only edit, delete and move write
    let kind = input["kind"].as_str();
    if kind.is_some_and(|k| !matches!(k, "edit" | "delete" | "move")) {
        return vec![];
    }
    match name {
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" | "apply_patch" | "fileChange" => {
            let mut v = from_input(&["file_path", "notebook_path", "path", "paths"]);
            v.extend(locations());
            v
        }
        // agy
        "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "write_file"
        | "edit_file"
        | "create_file"
        | "delete_file" => title.split_once(' ').map(|(_, a)| vec![a.trim().to_string()]).unwrap_or_default(),
        // codex exec
        "files:" => {
            let body = title.trim_start_matches("files:").trim();
            let mut items: Vec<&str> = body.split(", ").collect();
            // a title cut by `short` ends in an ellipsis: its last item may be partial
            if body.ends_with('…') {
                items.pop();
            }
            items.iter().map(|i| i.rsplit_once(" (").map_or(*i, |(p, _)| p).trim().to_string()).filter(|p| !p.is_empty()).collect()
        }
        _ if kind.is_some() => locations(),
        // an ACP call without a kind: its title starts with the verb
        _ if input.is_object()
            && matches!(name.to_ascii_lowercase().as_str(), "write" | "edit" | "delete" | "move" | "create" | "patch" | "rename") =>
        {
            let mut v = from_input(&["file_path", "path"]);
            v.extend(locations());
            v
        }
        _ => vec![],
    }
}

/// The repository paths a pass's tool calls say they wrote (`(title, input)` of each call).
pub fn written_paths(tools: &[(String, serde_json::Value)], root: &Path, cwd: &Path) -> Vec<String> {
    let mut out: Vec<String> =
        tools.iter().flat_map(|(title, input)| tool_paths(title, input)).filter_map(|p| repo_relative(root, cwd, &p)).collect();
    out.sort();
    out.dedup();
    out
}

/// What the guard worker does at the end of a pass: the paths the reviewer wrote, then the check.
pub fn guard_check(cwd: &Path, before: &str, tools: &[(String, serde_json::Value)]) -> Result<GuardReport, String> {
    let root = snapshot::root(cwd).ok_or("not a git repository")?;
    enforce_read_only(cwd, before, &written_paths(tools, &root, cwd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn temp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("miso-guard-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        std::fs::write(
            dir.join("a.txt"),
            "one
",
        )
        .unwrap();
        std::fs::write(
            dir.join("b.txt"),
            "one
",
        )
        .unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "init"]);
        dir
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_clean_pass_reports_nothing() {
        let dir = temp_repo("clean");
        let before = snapshot::take(&dir).unwrap();
        let r = enforce_read_only(&dir, &before, &[]).unwrap();
        assert!(!r.noteworthy() && r.warnings("claude").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_files_the_reviewer_named_are_reverted() {
        let dir = temp_repo("named");
        let before = snapshot::take(&dir).unwrap();
        // during the pass: the reviewer writes a.txt and creates new.txt; the user (an editor,
        // a formatter) edits b.txt and creates mine.txt
        std::fs::write(dir.join("a.txt"), "reviewer\n").unwrap();
        std::fs::write(dir.join("new.txt"), "reviewer\n").unwrap();
        std::fs::write(dir.join("b.txt"), "user\n").unwrap();
        std::fs::write(dir.join("mine.txt"), "user\n").unwrap();
        let after = snapshot::take(&dir).unwrap();

        let r = enforce_between(&dir, &before, &after, &names(&["a.txt", "new.txt"])).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert!(!dir.join("new.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "user\n", "the user's edit survives");
        assert_eq!(std::fs::read_to_string(dir.join("mine.txt")).unwrap(), "user\n", "the user's new file survives");
        assert_eq!(r.left, vec!["b.txt".to_string(), "mine.txt".to_string()]);
        let mut rev: Vec<_> = r.reverted.iter().map(|(_, p)| p.clone()).collect();
        rev.sort();
        assert_eq!(rev, names(&["a.txt", "new.txt"]));
        assert!(r.kept.is_empty());
        let w = r.warnings("codex");
        assert_eq!(w.len(), 2);
        assert!(w[0].starts_with("⚠ codex modified files during a review; changes reverted: ") && w[0].contains(&r.after[..12]), "{w:?}");
        assert!(
            w[1].contains("not by codex's write tools") && w[1].contains("b.txt, mine.txt") && w[1].contains("/review revert"),
            "{w:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reviewer_file_edited_again_after_the_pass_is_kept() {
        let dir = temp_repo("kept");
        let before = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "reviewer\n").unwrap();
        std::fs::write(dir.join("b.txt"), "reviewer\n").unwrap();
        let after = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("b.txt"), "reviewer + human\n").unwrap();
        let r = enforce_between(&dir, &before, &after, &names(&["a.txt", "b.txt"])).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "reviewer + human\n");
        assert_eq!(r.kept, vec!["b.txt".to_string()]);
        assert!(r.wrote() && r.left.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_no_write_tool_nothing_is_reverted_and_the_changes_are_reported() {
        let dir = temp_repo("nonamed");
        let before = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "someone\n").unwrap();
        let r = enforce_read_only(&dir, &before, &[]).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "someone\n");
        assert!(!r.wrote() && r.noteworthy() && r.left == names(&["a.txt"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_revert_puts_back_what_was_left_unless_edited_since() {
        let dir = temp_repo("revert");
        let before = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "shell write\n").unwrap();
        std::fs::write(dir.join("b.txt"), "shell write\n").unwrap();
        let r = enforce_read_only(&dir, &before, &[]).unwrap();
        assert_eq!(r.left, names(&["a.txt", "b.txt"]));
        std::fs::write(dir.join("b.txt"), "then the user\n").unwrap();
        let u = revert_left(&dir, &before, &r).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "then the user\n");
        assert_eq!(u.kept, vec!["b.txt".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_guard_fails_outside_a_repository() {
        let dir = std::env::temp_dir().join(format!("miso-review-norepo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(enforce_read_only(&dir, "abc", &[]).is_err());
        assert!(guard_check(&dir, "abc", &[]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn call(title: &str, input: serde_json::Value) -> (String, serde_json::Value) {
        (title.to_string(), input)
    }

    #[test]
    fn written_paths_come_from_each_agents_write_calls() {
        let dir = temp_repo("paths");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let root = snapshot::root(&dir).unwrap();
        let abs = |p: &str| root.join(p).display().to_string();
        let tools = vec![
            // claude
            call("Write a.txt", serde_json::json!({"file_path": abs("a.txt")})),
            call("Edit sub/x.rs", serde_json::json!({"file_path": abs("sub/x.rs"), "old_string": "a"})),
            call("NotebookEdit n.ipynb", serde_json::json!({"notebook_path": abs("n.ipynb")})),
            call("Read b.txt", serde_json::json!({"file_path": abs("b.txt")})),
            call("Bash ls", serde_json::Value::Null),
            // codex app-server
            call("Edit c.txt, d.txt", serde_json::json!({"paths": ["c.txt", "./sub/../d.txt"]})),
            // codex exec
            call("files: e.txt (add), f.txt (update)", serde_json::Value::Null),
            // agy (the cwd prefix is already stripped from the title)
            call("write_to_file g.txt", serde_json::Value::Null),
            call("view_file h.txt", serde_json::Value::Null),
            // ACP
            call("Write i.txt", serde_json::json!({"kind": "edit", "locations": [{"path": abs("i.txt")}]})),
            call("read j.txt", serde_json::json!({"kind": "read", "locations": [{"path": abs("j.txt")}]})),
            // outside the repository
            call("Write /etc/passwd", serde_json::json!({"file_path": "/etc/passwd"})),
        ];
        let got = written_paths(&tools, &root, &dir);
        assert_eq!(got, names(&["a.txt", "c.txt", "d.txt", "e.txt", "f.txt", "g.txt", "i.txt", "n.ipynb", "sub/x.rs"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_call_is_classified_by_its_tool_name_never_by_the_path_in_its_title() {
        let none = |t: &str, i: serde_json::Value| assert!(tool_paths(t, &i).is_empty(), "{t}");
        // claude: a read of a file whose path says "edit", "patch" or "code-editor"
        none("Read /home/u/code-editor/src/editor.rs", serde_json::json!({"file_path": "/home/u/code-editor/src/editor.rs"}));
        none("Grep patch", serde_json::json!({"path": "/home/u/patch"}));
        none("Glob **/*.rs", serde_json::json!({"path": "/home/u/rename"}));
        none("NotebookRead /w/edit.ipynb", serde_json::json!({"notebook_path": "/w/edit.ipynb"}));
        none("WebFetch https://x/edit", serde_json::json!({"url": "https://x/edit"}));
        none("Bash rm -f edit.txt", serde_json::Value::Null);
        // ACP: a read, a search, a fetch, an execute or a think names nothing
        for k in ["read", "search", "fetch", "execute", "think", "other"] {
            none("ReadFile src/patch.rs", serde_json::json!({"kind": k, "locations": [{"path": "src/patch.rs"}]}));
        }
        // while the real writes still count
        assert_eq!(tool_paths("Write /w/a.rs", &serde_json::json!({"file_path": "/w/a.rs"})), vec!["/w/a.rs".to_string()]);
        assert_eq!(
            tool_paths("Apply it", &serde_json::json!({"kind": "delete", "locations": [{"path": "old.rs"}]})),
            vec!["old.rs".to_string()]
        );
        assert_eq!(tool_paths("Edit a.rs, b.rs", &serde_json::json!({"paths": ["a.rs", "b.rs"]})).len(), 2);
    }

    #[test]
    fn a_cut_codex_exec_title_drops_its_partial_last_item() {
        let p = tool_paths("files: a.txt (add), b.tx…", &serde_json::Value::Null);
        assert_eq!(p, names(&["a.txt"]));
    }

    #[test]
    fn relative_paths_are_taken_from_the_working_directory() {
        let dir = temp_repo("rel");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let root = snapshot::root(&dir).unwrap();
        assert_eq!(repo_relative(&root, &dir.join("sub"), "x.rs"), Some("sub/x.rs".into()));
        assert_eq!(repo_relative(&root, &dir.join("sub"), "../a.txt"), Some("a.txt".into()));
        assert_eq!(repo_relative(&root, &dir, "../../outside"), None);
        assert_eq!(repo_relative(&root, &dir, root.to_str().unwrap()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
