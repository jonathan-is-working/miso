//! Snapshots of the working tree, taken before each turn, so that `/undo` can put the files
//! back whatever agent changed them (as Claude Code's `/rewind`, Codex's backtrack or
//! OpenCode's `/undo`).
//!
//! A snapshot is a git commit object built with a private index (`GIT_INDEX_FILE`): tracked
//! and untracked files, `.gitignore` respected. The user's index, HEAD and branches are never
//! touched; a ref under `refs/sr/` keeps the object from being garbage-collected. Outside a
//! git repository there are no snapshots.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Most snapshots kept per repository (older refs are deleted).
const KEEP: usize = 200;

fn git(root: &Path, index: Option<&Path>, args: &[&str]) -> Result<String, String> {
    let mut c = Command::new("git");
    c.args(args).current_dir(root);
    if let Some(i) = index {
        c.env("GIT_INDEX_FILE", i);
    }
    c.env("GIT_AUTHOR_NAME", "miso")
        .env("GIT_AUTHOR_EMAIL", "miso@localhost")
        .env("GIT_COMMITTER_NAME", "miso")
        .env("GIT_COMMITTER_EMAIL", "miso@localhost");
    let o = c.output().map_err(|e| e.to_string())?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

/// Root of the git work tree containing `cwd`.
pub fn root(cwd: &Path) -> Option<PathBuf> {
    git(cwd, None, &["rev-parse", "--show-toplevel"]).ok().filter(|s| !s.is_empty()).map(PathBuf::from)
}

/// Tree of the working tree as it is now.
fn tree(root: &Path) -> Result<String, String> {
    let gitdir = PathBuf::from(git(root, None, &["rev-parse", "--absolute-git-dir"])?);
    let index = gitdir.join(format!("sr-index-{}", std::process::id()));
    // start from the real index: its stat cache makes `add -A` fast
    let _ = std::fs::copy(gitdir.join("index"), &index);
    let r = git(root, Some(&index), &["add", "-A", "--", "."]).and_then(|_| git(root, Some(&index), &["write-tree"]));
    let _ = std::fs::remove_file(&index);
    r
}

/// Snapshot of the working tree; returns its commit id.
pub fn take(cwd: &Path) -> Result<String, String> {
    let root = root(cwd).ok_or("not a git repository")?;
    let t = tree(&root)?;
    let c = git(&root, None, &["commit-tree", &t, "-m", "miso snapshot"])?;
    git(&root, None, &["update-ref", &format!("refs/sr/snapshots/{c}"), &c])?;
    prune(&root);
    Ok(c)
}

fn prune(root: &Path) {
    let Ok(list) = git(root, None, &["for-each-ref", "--sort=-creatordate", "--format=%(refname)", "refs/sr/snapshots/"]) else { return };
    for r in list.lines().skip(KEEP) {
        let _ = git(root, None, &["update-ref", "-d", r]);
    }
}

/// Files that differ between snapshot `snap` and the working tree: (status, path), status
/// being A (created since), D (deleted since) or M (modified).
pub fn changed(cwd: &Path, snap: &str) -> Result<Vec<(char, String)>, String> {
    let root = root(cwd).ok_or("not a git repository")?;
    let now = tree(&root)?;
    let out = git(&root, None, &["diff", "--name-status", "--no-renames", &format!("{snap}^{{tree}}"), &now])?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let (st, path) = l.split_once('\t')?;
            Some((st.chars().next()?, path.to_string()))
        })
        .collect())
}

/// Put the working tree back as it was in `snap`: files created since are deleted, the others
/// restored. The index and HEAD stay as they are. Returns the files changed.
pub fn restore(cwd: &Path, snap: &str) -> Result<Vec<(char, String)>, String> {
    let root = root(cwd).ok_or("not a git repository")?;
    let files = changed(cwd, snap)?;
    let back: Vec<&str> = files.iter().filter(|(s, _)| *s != 'A').map(|(_, p)| p.as_str()).collect();
    for chunk in back.chunks(200) {
        let mut args = vec!["restore", "--source", snap, "--worktree", "--"];
        args.extend(chunk);
        git(&root, None, &args)?;
    }
    for (_, p) in files.iter().filter(|(s, _)| *s == 'A') {
        let _ = std::fs::remove_file(root.join(p));
    }
    Ok(files)
}

/// What `/undo` did for a turn that has an end-of-turn snapshot.
pub struct Undone {
    /// Files put back (A: created by the turn, so removed).
    pub files: Vec<(char, String)>,
    /// Files the turn changed but that differ again from its end: edited since (by the user),
    /// so left alone. `/undo all` puts them back too.
    pub kept: Vec<String>,
}

fn name_status(root: &Path, from_tree: &str, to_tree: &str) -> Result<Vec<(char, String)>, String> {
    let out = git(root, None, &["diff", "--name-status", "--no-renames", from_tree, to_tree])?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let (st, path) = l.split_once('\t')?;
            Some((st.chars().next()?, path.to_string()))
        })
        .collect())
}

/// Put back only what the turn changed: the files that differ between `before` and `end` (the
/// snapshots taken around the turn). A file edited since the end of the turn (it differs from
/// `end` now) is kept, unless `all`. Files the turn did not touch are never reverted.
pub fn restore_turn(cwd: &Path, before: &str, end: &str, all: bool) -> Result<Undone, String> {
    let root = root(cwd).ok_or("not a git repository")?;
    let (b, e) = (format!("{before}^{{tree}}"), format!("{end}^{{tree}}"));
    let turn = name_status(&root, &b, &e)?;
    let now = tree(&root)?;
    let drift: std::collections::HashSet<String> = name_status(&root, &e, &now)?.into_iter().map(|(_, p)| p).collect();
    let (mut files, mut kept) = (vec![], vec![]);
    for (st, p) in turn {
        if !all && drift.contains(&p) {
            kept.push(p);
        } else {
            files.push((st, p));
        }
    }
    let back: Vec<&str> = files.iter().filter(|(s, _)| *s != 'A').map(|(_, p)| p.as_str()).collect();
    for chunk in back.chunks(200) {
        let mut args = vec!["restore", "--source", before, "--worktree", "--"];
        args.extend(chunk);
        git(&root, None, &args)?;
    }
    for (_, p) in files.iter().filter(|(s, _)| *s == 'A') {
        let _ = std::fs::remove_file(root.join(p));
    }
    Ok(Undone { files, kept })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sr-snap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, None, &["init", "-q"]).unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("b.txt"), "mine\n").unwrap();
        git(&dir, None, &["add", "."]).unwrap();
        git(&dir, None, &["commit", "-qm", "init"]).unwrap();
        dir
    }

    #[test]
    fn undo_turn_spares_what_the_user_edited_since() {
        let dir = repo("turn");
        let before = take(&dir).unwrap();
        // the agent edits a.txt and creates new.txt and c.txt
        std::fs::write(dir.join("a.txt"), "agent\n").unwrap();
        std::fs::write(dir.join("new.txt"), "x\n").unwrap();
        std::fs::write(dir.join("c.txt"), "agent c\n").unwrap();
        let end = take(&dir).unwrap();
        // afterwards the user edits a.txt again, and b.txt (never touched by the turn)
        std::fs::write(dir.join("a.txt"), "agent + user\n").unwrap();
        std::fs::write(dir.join("b.txt"), "mine, changed\n").unwrap();

        let u = restore_turn(&dir, &before, &end, false).unwrap();
        assert_eq!(u.kept, vec!["a.txt".to_string()]);
        let mut f = u.files.clone();
        f.sort();
        assert_eq!(f, vec![('A', "c.txt".into()), ('A', "new.txt".into())]);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "agent + user\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "mine, changed\n");
        assert!(!dir.join("new.txt").exists());

        // `all` puts the kept file back too, still without touching b.txt
        let u = restore_turn(&dir, &before, &end, true).unwrap();
        assert!(u.kept.is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "mine, changed\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_restores_edits_and_removes_new_files() {
        let dir = std::env::temp_dir().join(format!("sr-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, None, &["init", "-q"]).unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        git(&dir, None, &["add", "."]).unwrap();
        git(&dir, None, &["commit", "-qm", "init"]).unwrap();
        std::fs::write(dir.join("draft.txt"), "untracked before\n").unwrap();

        let snap = take(&dir).unwrap();
        // what an agent might do
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        std::fs::write(dir.join("new.txt"), "x\n").unwrap();
        std::fs::remove_file(dir.join("draft.txt")).unwrap();
        std::fs::write(dir.join("ignored.txt"), "build output\n").unwrap();

        let mut ch = changed(&dir, &snap).unwrap();
        ch.sort();
        assert_eq!(ch, vec![('A', "new.txt".into()), ('D', "draft.txt".into()), ('M', "a.txt".into())]);
        restore(&dir, &snap).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("draft.txt")).unwrap(), "untracked before\n");
        assert!(!dir.join("new.txt").exists());
        // ignored files are not the snapshot's business
        assert!(dir.join("ignored.txt").exists());
        // the user's index is untouched: draft.txt is still untracked
        assert!(git(&dir, None, &["status", "--porcelain"]).unwrap().contains("?? draft.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
