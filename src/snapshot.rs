//! Snapshots of the working tree, taken before each turn, so that `/undo` can put the files
//! back whatever agent changed them (as Claude Code's `/rewind`, Codex's backtrack or
//! OpenCode's `/undo`).
//!
//! A snapshot is a git commit object built with a private index (`GIT_INDEX_FILE`): tracked
//! and untracked files, `.gitignore` respected. The user's index, HEAD and branches are never
//! touched; a ref under `refs/miso/snapshots/` keeps the object from being garbage-collected. Outside a
//! git repository there are no snapshots. Snapshots made before the rename have their ref under
//! `refs/sr/snapshots/`: they are resolved by object id like any other, and pruning counts both
//! namespaces together.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Most snapshots kept per repository (older refs are deleted).
const KEEP: usize = 200;

/// Where new snapshots are anchored, and where they were before the rename.
const REF_NS: &str = "refs/miso/snapshots/";
const LEGACY_REF_NS: &str = "refs/sr/snapshots/";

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

/// A file as the HEAD of the git repository holding it has it, whatever the thread's folder is:
/// `None` when no repository holds it; `Some(None)` when HEAD does not know it (new file).
pub fn head_text(path: &Path) -> Option<Option<String>> {
    let mut dir = path.parent()?;
    while !dir.is_dir() {
        dir = dir.parent()?;
    }
    let dir = std::fs::canonicalize(dir).ok()?;
    let root = std::fs::canonicalize(root(&dir)?).ok()?;
    let name = path.file_name()?;
    let rel = std::fs::canonicalize(path.parent()?).unwrap_or_else(|_| dir.clone()).join(name);
    let rel = rel.strip_prefix(&root).ok()?.to_string_lossy().into_owned();
    let o = Command::new("git").args(["show", &format!("HEAD:{rel}")]).current_dir(&root).output().ok()?;
    Some(o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned()))
}

/// Snapshots are serialised in this process: `git add -A` on one index at a time.
static TREE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static INDEX_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tree of the working tree as it is now.
fn tree(root: &Path) -> Result<String, String> {
    let _guard = TREE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let gitdir = PathBuf::from(git(root, None, &["rev-parse", "--absolute-git-dir"])?);
    // unique per call, so that nothing else (another process included) shares the file
    let seq = INDEX_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let index = gitdir.join(format!("miso-index-{}-{seq}", std::process::id()));
    // start from the real index: its stat cache makes `add -A` fast
    let _ = std::fs::copy(gitdir.join("index"), &index);
    // keep the original's mtime: git re-reads (instead of trusting the stat cache of) the files
    // whose mtime is not older than the index, so a same-size rewrite within the same second as
    // the last `git add` is still seen as a change
    if let Ok(m) = std::fs::metadata(gitdir.join("index")).and_then(|m| m.modified()) {
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&index) {
            let _ = f.set_modified(m);
        }
    }
    let r = git(root, Some(&index), &["add", "-A", "--", "."]).and_then(|_| git(root, Some(&index), &["write-tree"]));
    let r = r.and_then(|t| {
        // an empty tree for a work tree that has files is a failed read, never a snapshot: undoing
        // to it would delete every file
        if t == EMPTY_TREE && !git(root, None, &["ls-files", "-c", "-o", "--exclude-standard", "--", "."])?.is_empty() {
            return Err("snapshot read an empty tree (concurrent git access?)".into());
        }
        Ok(t)
    });
    let _ = std::fs::remove_file(&index);
    r
}

const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Snapshot of the working tree; returns its commit id.
pub fn take(cwd: &Path) -> Result<String, String> {
    let root = root(cwd).ok_or("not a git repository")?;
    let t = tree(&root)?;
    let c = git(&root, None, &["commit-tree", &t, "-m", "miso snapshot"])?;
    git(&root, None, &["update-ref", &format!("{REF_NS}{c}"), &c])?;
    prune(&root, KEEP);
    Ok(c)
}

/// Snapshots younger than this are never pruned, whatever their number.
const MAX_AGE_SECS: u64 = 30 * 24 * 3600;

/// Where the snapshots around a rejected draft are anchored, so that the recovery command that
/// is printed keeps working. Pruned by age only, never by count.
const DRAFT_NS: &str = "refs/miso/drafts/";

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Deletes the refs of `namespaces` that are older than `max_age` AND beyond the `keep` newest
/// ones (counted over the namespaces together). Nothing younger than `max_age` is deleted.
fn prune_refs(root: &Path, namespaces: &[&str], keep: usize, max_age: u64, now: u64) {
    let mut args = vec!["for-each-ref", "--sort=-creatordate", "--format=%(refname) %(creatordate:unix)"];
    args.extend(namespaces);
    let Ok(list) = git(root, None, &args) else { return };
    for l in list.lines().skip(keep) {
        let Some((r, date)) = l.rsplit_once(' ') else { continue };
        let Ok(date) = date.parse::<u64>() else { continue };
        if now.saturating_sub(date) >= max_age {
            let _ = git(root, None, &["update-ref", "-d", r]);
        }
    }
}

fn prune(root: &Path, keep: usize) {
    prune_refs(root, &[REF_NS, LEGACY_REF_NS], keep, MAX_AGE_SECS, now_secs());
}

/// Anchors the snapshots around a rejected draft (`start`, `end`) under `refs/miso/drafts/`, so
/// the `git restore --source <end>` command printed for it survives the pruning and `git gc`.
/// Drafts older than 30 days are dropped; to drop one by hand: `git update-ref -d <ref>`.
pub fn keep_draft(cwd: &Path, start: &str, end: &str) {
    let Some(root) = root(cwd) else { return };
    for (id, tag) in [(end, "end"), (start, "start")] {
        let _ = git(&root, None, &["update-ref", &format!("{DRAFT_NS}{end}-{tag}"), id]);
    }
    prune_refs(&root, &[DRAFT_NS], 0, MAX_AGE_SECS, now_secs());
}

/// Unified diff and `--stat` between two commit-ish (snapshots, HEAD). Color off, no renames
/// heuristics, binary files summarised.
pub fn diff(cwd: &Path, from: &str, to: &str) -> Result<(String, String), String> {
    let root = root(cwd).ok_or("not a git repository")?;
    let d = git(&root, None, &["diff", "--no-color", "--no-ext-diff", "--no-renames", from, to])?;
    let st = git(&root, None, &["diff", "--no-color", "--stat", "--no-renames", from, to])?;
    Ok((d, st))
}

/// The unified diff between two snapshots with renames detected (`-M50%`): a deleted and an
/// added file that are at least half alike are one rename.
pub fn diff_renames(cwd: &Path, from: &str, to: &str) -> Result<String, String> {
    let root = root(cwd).ok_or("not a git repository")?;
    git(&root, None, &["diff", "--no-color", "--no-ext-diff", "-M50%", from, to])
}

/// What putting a turn's changes back did.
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
    restore_turn_only(cwd, before, end, all, None)
}

/// The files that differ between two snapshots: (status, path), status A, D or M.
pub fn files_between(cwd: &Path, before: &str, end: &str) -> Result<Vec<(char, String)>, String> {
    let root = root(cwd).ok_or("not a git repository")?;
    name_status(&root, &format!("{before}^{{tree}}"), &format!("{end}^{{tree}}"))
}

/// `restore_turn` limited to `only` (repository-relative paths) when given: the other files the
/// turn changed are not touched and not reported.
pub fn restore_turn_only(
    cwd: &Path,
    before: &str,
    end: &str,
    all: bool,
    only: Option<&std::collections::HashSet<String>>,
) -> Result<Undone, String> {
    let root = root(cwd).ok_or("not a git repository")?;
    let (b, e) = (format!("{before}^{{tree}}"), format!("{end}^{{tree}}"));
    let turn: Vec<(char, String)> = name_status(&root, &b, &e)?.into_iter().filter(|(_, p)| only.is_none_or(|o| o.contains(p))).collect();
    if turn.is_empty() {
        return Ok(Undone { files: vec![], kept: vec![] });
    }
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

    /// Files that differ between snapshot `snap` and the working tree: (status, path).
    fn changed(cwd: &Path, snap: &str) -> Result<Vec<(char, String)>, String> {
        let root = root(cwd).ok_or("not a git repository")?;
        let now = tree(&root)?;
        name_status(&root, &format!("{snap}^{{tree}}"), &now)
    }

    /// Put the working tree back as it was in `snap`.
    fn restore(cwd: &Path, snap: &str) -> Result<Vec<(char, String)>, String> {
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

    /// A snapshot commit dated `secs` seconds after the epoch (distinct dates order the refs).
    fn dated_snapshot(dir: &Path, tag: &str, secs: u64) -> String {
        let t = git(dir, None, &["write-tree"]).unwrap();
        let o = Command::new("git")
            .args(["commit-tree", &t, "-m", tag])
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "miso")
            .env("GIT_AUTHOR_EMAIL", "m@l")
            .env("GIT_COMMITTER_NAME", "miso")
            .env("GIT_COMMITTER_EMAIL", "m@l")
            .env("GIT_COMMITTER_DATE", format!("@{secs} +0000"))
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn refs(dir: &Path) -> Vec<String> {
        git(dir, None, &["for-each-ref", "--format=%(refname)", "refs/miso/", "refs/sr/"]).unwrap().lines().map(String::from).collect()
    }

    #[test]
    fn new_snapshots_use_refs_miso() {
        let dir = repo("refns");
        let c = take(&dir).unwrap();
        assert_eq!(refs(&dir), vec![format!("refs/miso/snapshots/{c}")]);
    }

    #[test]
    fn a_snapshot_under_refs_sr_is_still_restorable_and_counted_by_pruning() {
        let dir = repo("legacy");
        // a snapshot made by the previous version: anchored under refs/sr only
        let old = take(&dir).unwrap();
        git(&dir, None, &["update-ref", "-d", &format!("{REF_NS}{old}")]).unwrap();
        git(&dir, None, &["update-ref", &format!("{LEGACY_REF_NS}{old}"), &old]).unwrap();
        std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
        // restoring resolves by object id: the namespace does not matter
        restore(&dir, &old).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");

        // pruning counts both namespaces: the oldest of three goes, a legacy one younger than the limit stays
        let a = dated_snapshot(&dir, "a", 1_000);
        let b = dated_snapshot(&dir, "b", 2_000);
        let c = dated_snapshot(&dir, "c", 3_000);
        git(&dir, None, &["update-ref", &format!("{LEGACY_REF_NS}{a}"), &a]).unwrap();
        git(&dir, None, &["update-ref", &format!("{LEGACY_REF_NS}{b}"), &b]).unwrap();
        git(&dir, None, &["update-ref", &format!("{REF_NS}{c}"), &c]).unwrap();
        git(&dir, None, &["update-ref", "-d", &format!("{LEGACY_REF_NS}{old}")]).unwrap();
        // all three are older than 30 days: only the count protects them
        prune_refs(&dir, &[REF_NS, LEGACY_REF_NS], 2, MAX_AGE_SECS, 1_000_000_000);
        let left = refs(&dir);
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(left.contains(&format!("{LEGACY_REF_NS}{b}")), "legacy ref within the limit is kept: {left:?}");
        assert!(left.contains(&format!("{REF_NS}{c}")));
        // a legacy snapshot still held by its ref restores after the prune
        restore(&dir, &b).unwrap();
    }

    #[test]
    fn pruning_never_deletes_a_snapshot_younger_than_the_age_limit() {
        let dir = repo("age");
        let day = 24 * 3600;
        let now = 100 * day;
        let ids: Vec<String> = (0..4).map(|i| dated_snapshot(&dir, &format!("s{i}"), now - (i + 1) * 10 * day)).collect();
        // ages 10, 20, 30 and 40 days; keep 1
        for id in &ids {
            git(&dir, None, &["update-ref", &format!("{REF_NS}{id}"), id]).unwrap();
        }
        prune_refs(&dir, &[REF_NS, LEGACY_REF_NS], 1, 30 * day, now);
        let left = refs(&dir);
        // 10 d (newest, kept) and 20 d (younger than 30 d) stay; 30 d and 40 d go
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(left.contains(&format!("{REF_NS}{}", ids[0])) && left.contains(&format!("{REF_NS}{}", ids[1])));
    }

    #[test]
    fn a_draft_stays_recoverable_after_pruning_and_gc() {
        let dir = repo("draft-keep");
        let start = take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "draft\n").unwrap();
        let end = take(&dir).unwrap();
        keep_draft(&dir, &start, &end);
        // the ordinary snapshot refs go away (what a prune does), then git gc
        for id in [&start, &end] {
            git(&dir, None, &["update-ref", "-d", &format!("{REF_NS}{id}")]).unwrap();
        }
        git(&dir, None, &["reflog", "expire", "--expire=now", "--all"]).unwrap();
        git(&dir, None, &["gc", "-q", "--prune=now"]).unwrap();
        git(&dir, None, &["restore", "--source", &end, "--worktree", "--", "a.txt"]).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "draft\n");
        // a draft older than the limit is dropped by age, a young one never
        prune_refs(&dir, &[DRAFT_NS], 0, MAX_AGE_SECS, now_secs());
        assert_eq!(git(&dir, None, &["for-each-ref", DRAFT_NS]).unwrap().lines().count(), 2);
        prune_refs(&dir, &[DRAFT_NS], 0, MAX_AGE_SECS, now_secs() + 31 * 24 * 3600);
        assert!(git(&dir, None, &["for-each-ref", DRAFT_NS]).unwrap().is_empty());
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
        // what an agent might do (a same-size rewrite right after the last `git add`)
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

    #[test]
    fn concurrent_snapshots_all_succeed_with_the_same_non_empty_tree() {
        let dir = repo("concurrent");
        let trees: Vec<_> = (0..8)
            .map(|_| {
                let d = dir.clone();
                std::thread::spawn(move || (0..10).map(|_| tree(&root(&d).unwrap())).collect::<Vec<_>>())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        let first = trees[0].clone().unwrap();
        assert_ne!(first, EMPTY_TREE);
        assert!(trees.iter().all(|t| t.as_deref() == Ok(first.as_str())), "{trees:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
