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

/// The working tree (tracked and untracked files, `.gitignore` respected) against HEAD.
pub fn diff_worktree(cwd: &Path) -> Result<(String, String), String> {
    let root = root(cwd).ok_or("not a git repository")?;
    let now = take(cwd)?;
    // a repository without commit: compared with the empty tree
    let head = git(&root, None, &["rev-parse", "--verify", "-q", "HEAD"]).unwrap_or_else(|_| EMPTY_TREE.to_string());
    diff(cwd, &head, &now)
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

/// End-of-turn snapshot being taken in the background. `/undo` waits on it (bounded) instead
/// of falling back to a full restore that would revert what the user edited since.
#[derive(Clone, Default)]
pub struct EndSlot(std::sync::Arc<(std::sync::Mutex<Option<Option<String>>>, std::sync::Condvar)>);

impl std::fmt::Debug for EndSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EndSlot")
    }
}

impl EndSlot {
    fn set(&self, v: Option<String>) {
        if let Ok(mut g) = self.0 .0.lock() {
            *g = Some(v);
            self.0 .1.notify_all();
        }
    }

    /// `Some(result)` once the snapshot is done (`Some(None)`: it failed), `None` on timeout.
    pub fn wait(&self, d: std::time::Duration) -> Option<Option<String>> {
        let g = self.0 .0.lock().ok()?;
        let (g, _) = self.0 .1.wait_timeout_while(g, d, |v| v.is_none()).ok()?;
        g.clone()
    }
}

/// The end-of-turn snapshot, taken now on the calling thread. Future multi-pass code calls
/// this (or waits on the slot) before chaining another pass, so the turn's diff is fixed.
pub fn take_end(cwd: &Path) -> Option<String> {
    take(cwd).ok()
}

/// Take the end-of-turn snapshot in a thread; `done` is called with the result once it is
/// stored in the returned slot.
pub fn spawn_end(cwd: PathBuf, done: impl FnOnce(Option<String>) + Send + 'static) -> EndSlot {
    let slot = EndSlot::default();
    let s = slot.clone();
    std::thread::spawn(move || {
        let end = take_end(&cwd);
        s.set(end.clone());
        done(end);
    });
    slot
}

/// What `/undo` must do for a turn, given what is known of its end-of-turn snapshot.
#[derive(Debug, PartialEq)]
pub enum UndoPlan {
    /// Put back only the turn's own changes (`restore_turn`).
    Turn(String),
    /// No end snapshot exists (conversation from an older version): put the whole tree back.
    Full,
    /// The end snapshot is still being taken or failed: do nothing, tell the user why.
    Refuse(&'static str),
    /// The end snapshot is still being taken: retry when it arrives.
    Wait,
}

/// `legacy`: the reply was saved by a version that did not record end snapshots, so a missing
/// one says nothing. Never blocks: `Wait` means "ask again when the snapshot is stored".
pub fn plan_undo(snap_end: Option<&str>, pending: Option<&EndSlot>, legacy: bool, all: bool) -> UndoPlan {
    if let Some(e) = snap_end {
        return UndoPlan::Turn(e.to_string());
    }
    let full_or = |why: &'static str| if all { UndoPlan::Full } else { UndoPlan::Refuse(why) };
    match pending.map(|s| s.wait(std::time::Duration::ZERO)) {
        Some(Some(Some(e))) => UndoPlan::Turn(e),
        Some(None) => UndoPlan::Wait,
        Some(Some(None)) => {
            full_or("the end-of-turn snapshot failed; /undo all puts the whole tree back (it also reverts your own edits)")
        }
        None if legacy => UndoPlan::Full,
        None => full_or(
            "this turn has no end-of-turn snapshot (miso quit before it was stored); /undo all puts the whole tree back (it also reverts your own edits)",
        ),
    }
}

/// What `/redo` did.
pub struct Redone {
    /// Files put back to their state before the `/undo`.
    pub files: Vec<(char, String)>,
    /// Files the undo changed but that were edited since: left alone.
    pub kept: Vec<String>,
}

/// Cancel an undo: `before_undo` is the working tree just before it, `undo_end` the tree just
/// after it. Only the files the undo changed are put back, and a file edited since the undo
/// (it differs from `undo_end` now) is kept.
pub fn redo(cwd: &Path, undo_end: &str, before_undo: &str) -> Result<Redone, String> {
    let root = root(cwd).ok_or("not a git repository")?;
    let (u, b) = (format!("{undo_end}^{{tree}}"), format!("{before_undo}^{{tree}}"));
    let undone = name_status(&root, &u, &b)?;
    let now = tree(&root)?;
    let drift: std::collections::HashSet<String> = name_status(&root, &u, &now)?.into_iter().map(|(_, p)| p).collect();
    let (mut files, mut kept) = (vec![], vec![]);
    for (st, p) in undone {
        if drift.contains(&p) {
            kept.push(p);
        } else {
            files.push((st, p));
        }
    }
    // status is from undo_end to before_undo: D means the file did not exist before the undo
    let back: Vec<&str> = files.iter().filter(|(s, _)| *s != 'D').map(|(_, p)| p.as_str()).collect();
    for chunk in back.chunks(200) {
        let mut args = vec!["restore", "--source", before_undo, "--worktree", "--"];
        args.extend(chunk);
        git(&root, None, &args)?;
    }
    for (_, p) in files.iter().filter(|(s, _)| *s == 'D') {
        let _ = std::fs::remove_file(root.join(p));
    }
    Ok(Redone { files, kept })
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
    fn a_restored_draft_comes_back_with_redo() {
        let dir = repo("draft");
        let start = take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "draft\n").unwrap();
        std::fs::write(dir.join("new.txt"), "n\n").unwrap();
        let end = take(&dir).unwrap();
        // what the restore worker does: snapshot, restore, snapshot
        let before = take(&dir).unwrap();
        restore_turn(&dir, &start, &end, false).unwrap();
        let after = take(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert!(!dir.join("new.txt").exists());
        // the pair is (before_undo, undo_end), as the redo stack keeps it
        redo(&dir, &after, &before).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "draft\n");
        assert_eq!(std::fs::read_to_string(dir.join("new.txt")).unwrap(), "n\n");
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
    fn undo_right_after_a_reply_waits_for_the_end_snapshot_and_keeps_user_edits() {
        let dir = repo("pending");
        let before = take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "agent\n").unwrap();
        let end = take(&dir).unwrap();
        // the user edits right after the reply, while the end snapshot is "still being taken"
        std::fs::write(dir.join("b.txt"), "human edit\n").unwrap();
        std::fs::write(dir.join("a.txt"), "agent + human\n").unwrap();
        let slot = EndSlot::default();
        let (s2, e2) = (slot.clone(), end.clone());
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            s2.set(Some(e2));
        });
        let plan = plan_undo(None, Some(&slot), false, false);
        assert_eq!(plan, UndoPlan::Wait);
        let plan = loop {
            match plan_undo(None, Some(&slot), false, false) {
                UndoPlan::Wait => std::thread::sleep(std::time::Duration::from_millis(20)),
                p => break p,
            }
        };
        assert_eq!(plan, UndoPlan::Turn(end.clone()));
        let UndoPlan::Turn(e) = plan else { unreachable!() };
        let u = restore_turn(&dir, &before, &e, false).unwrap();
        assert_eq!(u.kept, vec!["a.txt".to_string()]);
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "human edit\n");
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "agent + human\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_never_takes_the_destructive_fallback_unless_legacy_or_all() {
        let never = EndSlot::default();
        assert_eq!(plan_undo(None, Some(&never), false, true), UndoPlan::Wait);
        let failed = EndSlot::default();
        failed.set(None);
        assert!(matches!(plan_undo(None, Some(&failed), false, false), UndoPlan::Refuse(_)));
        assert_eq!(plan_undo(None, Some(&failed), false, true), UndoPlan::Full);
        // a resumed conversation saved by this version, end snapshot never stored
        assert!(matches!(plan_undo(None, None, false, false), UndoPlan::Refuse(_)));
        assert_eq!(plan_undo(None, None, false, true), UndoPlan::Full);
        // saved by an older version: legacy behaviour
        assert_eq!(plan_undo(None, None, true, false), UndoPlan::Full);
        assert_eq!(plan_undo(Some("e"), Some(&never), false, false), UndoPlan::Turn("e".into()));
    }

    #[test]
    fn spawn_end_fills_the_slot() {
        let dir = repo("spawn");
        let (tx, rx) = std::sync::mpsc::channel();
        let slot = spawn_end(dir.clone(), move |e| {
            let _ = tx.send(e);
        });
        let got = slot.wait(std::time::Duration::from_secs(10)).unwrap();
        assert!(got.is_some());
        assert_eq!(rx.recv().unwrap(), got);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redo_keeps_what_the_user_edited_since_the_undo() {
        let dir = repo("redo");
        let before = take(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "agent a\n").unwrap();
        std::fs::write(dir.join("new.txt"), "agent new\n").unwrap();
        std::fs::write(dir.join("c.txt"), "agent c\n").unwrap();
        let end = take(&dir).unwrap();
        // /undo: remember the tree before and after it
        let before_undo = take(&dir).unwrap();
        restore_turn(&dir, &before, &end, false).unwrap();
        let undo_end = take(&dir).unwrap();
        assert!(!dir.join("new.txt").exists());
        // the user then edits a.txt (touched by the turn) and b.txt (not touched)
        std::fs::write(dir.join("a.txt"), "human a\n").unwrap();
        std::fs::write(dir.join("b.txt"), "human b\n").unwrap();

        let r = redo(&dir, &undo_end, &before_undo).unwrap();
        assert_eq!(r.kept, vec!["a.txt".to_string()]);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "human a\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "human b\n");
        assert_eq!(std::fs::read_to_string(dir.join("new.txt")).unwrap(), "agent new\n");
        assert_eq!(std::fs::read_to_string(dir.join("c.txt")).unwrap(), "agent c\n");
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
