//! Review passes: the read-only guard (this file's `enforce_read_only`) and, below it, what
//! `/review` and later the fusion orchestrator build on.

use super::snapshot;
use std::path::Path;

/// What the guard found after a review pass.
#[derive(Debug, Default, PartialEq)]
pub struct GuardReport {
    /// Files the reviewer changed and that were put back (A: created, so removed).
    pub reverted: Vec<(char, String)>,
    /// Files the reviewer changed but that were edited again since (by the user): left alone.
    pub kept: Vec<String>,
}

impl GuardReport {
    /// The pass wrote to the working tree.
    pub fn wrote(&self) -> bool {
        !self.reverted.is_empty() || !self.kept.is_empty()
    }

    /// The warning shown to the user, when the pass wrote.
    pub fn warning(&self, agent: &str) -> Option<String> {
        if !self.wrote() {
            return None;
        }
        let names = |v: Vec<&str>| v.join(", ");
        let mut s = format!(
            "⚠ {agent} modified files during a review; changes reverted: {}",
            if self.reverted.is_empty() { "none".to_string() } else { names(self.reverted.iter().map(|(_, p)| p.as_str()).collect()) }
        );
        if !self.kept.is_empty() {
            s.push_str(&format!(" (left as they are, edited since: {})", names(self.kept.iter().map(String::as_str).collect())));
        }
        Some(s)
    }
}

/// After a review pass: compare the working tree with `before` (taken when the pass started) and
/// put back whatever the reviewer wrote. Only what the pass changed is reverted
/// (`restore_turn`, not `all`): a file edited by the user since the pass ended is kept.
pub fn enforce_read_only(cwd: &Path, before: &str) -> Result<GuardReport, String> {
    let after = snapshot::take(cwd)?;
    enforce_between(cwd, before, &after)
}

/// The guard given both snapshots (the orchestrator takes the end snapshot itself).
pub fn enforce_between(cwd: &Path, before: &str, after: &str) -> Result<GuardReport, String> {
    let u = snapshot::restore_turn(cwd, before, after, false)?;
    Ok(GuardReport { reverted: u.files, kept: u.kept })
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

    pub(super) fn temp_repo(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("miso-review-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("b.txt"), "one\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "init"]);
        dir
    }

    #[test]
    fn a_clean_pass_reports_nothing() {
        let dir = temp_repo("clean");
        let before = snapshot::take(&dir).unwrap();
        let r = enforce_read_only(&dir, &before).unwrap();
        assert!(!r.wrote() && r.warning("claude").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reviewer_that_writes_is_reverted_and_the_human_edit_is_kept() {
        let dir = temp_repo("write");
        let before = snapshot::take(&dir).unwrap();
        // the reviewer ignores its read-only mode: edits two files and creates one
        std::fs::write(dir.join("a.txt"), "reviewer\n").unwrap();
        std::fs::write(dir.join("b.txt"), "reviewer\n").unwrap();
        std::fs::write(dir.join("new.txt"), "reviewer\n").unwrap();
        let after = snapshot::take(&dir).unwrap();
        // the user edits one of them once the pass is over
        std::fs::write(dir.join("b.txt"), "reviewer + human\n").unwrap();

        let r = enforce_between(&dir, &before, &after).unwrap();
        assert!(r.wrote());
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "reviewer + human\n");
        assert!(!dir.join("new.txt").exists());
        assert_eq!(r.kept, vec!["b.txt".to_string()]);
        let mut names: Vec<_> = r.reverted.iter().map(|(_, p)| p.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["a.txt".to_string(), "new.txt".to_string()]);
        let w = r.warning("codex").unwrap();
        assert!(w.starts_with("⚠ codex modified files during a review; changes reverted: "), "{w}");
        assert!(w.contains("a.txt") && w.contains("new.txt") && w.contains("b.txt"), "{w}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_one_call_guard_snapshots_after_the_pass_itself() {
        let dir = temp_repo("one");
        let before = snapshot::take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "reviewer\n").unwrap();
        let r = enforce_read_only(&dir, &before).unwrap();
        assert_eq!(r.reverted, vec![('M', "a.txt".to_string())]);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_guard_fails_outside_a_repository() {
        let dir = std::env::temp_dir().join(format!("miso-review-norepo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(enforce_read_only(&dir, "abc").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
