//! `miso diff`: the uncommitted changes of a git repository in kitty's side-by-side `kitten diff`.
//!
//! `kitten diff` compares two folders, so the changed files are copied into a temporary left tree
//! (HEAD) and right tree (the working tree, or the index with `--staged`).

use crate::view::is_kitty;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Change {
    Added(String),
    Deleted(String),
    Modified(String),
    /// old path, new path
    Renamed(String, String),
}

impl Change {
    fn new_path(&self) -> &str {
        match self {
            Change::Added(p) | Change::Deleted(p) | Change::Modified(p) | Change::Renamed(_, p) => p,
        }
    }
}

pub struct Trees {
    pub left: PathBuf,
    pub right: PathBuf,
    pub changes: Vec<Change>,
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let o = Command::new("git").arg("-C").arg(repo).args(args).stdin(Stdio::null()).output().map_err(|e| format!("git: {e}"))?;
    if !o.status.success() {
        return Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(o.stdout)
}

pub fn repo_root(dir: &Path) -> Result<PathBuf, String> {
    let out = git(dir, &["rev-parse", "--show-toplevel"]).map_err(|_| "not inside a git repository".to_string())?;
    Ok(PathBuf::from(String::from_utf8_lossy(&out).trim()))
}

fn has_head(repo: &Path) -> bool {
    git(repo, &["rev-parse", "--verify", "-q", "HEAD"]).is_ok()
}

/// Parse `git diff --name-status -z` output.
pub fn parse_name_status(raw: &[u8]) -> Vec<Change> {
    let mut parts = raw.split(|b| *b == 0).map(|p| String::from_utf8_lossy(p).into_owned());
    let mut out = vec![];
    while let Some(st) = parts.next() {
        if st.is_empty() {
            continue;
        }
        let Some(a) = parts.next() else { break };
        match st.chars().next() {
            Some('A') => out.push(Change::Added(a)),
            Some('D') => out.push(Change::Deleted(a)),
            Some('R') | Some('C') => {
                let Some(b) = parts.next() else { break };
                out.push(if st.starts_with('R') { Change::Renamed(a, b) } else { Change::Added(b) });
            }
            _ => out.push(Change::Modified(a)),
        }
    }
    out
}

pub fn changes(repo: &Path, staged: bool, paths: &[PathBuf]) -> Result<Vec<Change>, String> {
    let base = if has_head(repo) { "HEAD" } else { "4b825dc642cb6eb9a060e54bf8d69288fbee4904" };
    let mut args: Vec<String> = vec!["diff".into(), "--name-status".into(), "-z".into(), "-M".into()];
    if staged {
        args.push("--cached".into());
    }
    args.push(base.into());
    args.push("--".into());
    args.extend(paths.iter().map(|p| p.to_string_lossy().into_owned()));
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut ch = parse_name_status(&git(repo, &a)?);
    if !staged {
        let mut u: Vec<&str> = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
        let ps: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        u.extend(ps.iter().map(String::as_str));
        for p in git(repo, &u)?.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            ch.push(Change::Added(String::from_utf8_lossy(p).into_owned()));
        }
    }
    Ok(ch)
}

fn write_file(root: &Path, rel: &str, data: &[u8]) -> Result<(), String> {
    let p = root.join(rel);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    std::fs::write(&p, data).map_err(|e| format!("{}: {e}", p.display()))
}

fn working_bytes(repo: &Path, rel: &str) -> Result<Vec<u8>, String> {
    let p = repo.join(rel);
    let md = std::fs::symlink_metadata(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    if md.file_type().is_symlink() {
        let t = std::fs::read_link(&p).map_err(|e| e.to_string())?;
        return Ok(format!("-> {}\n", t.display()).into_bytes());
    }
    std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))
}

/// Copy the changed files into `<out>/HEAD` and `<out>/worktree` (or `index`).
/// A renamed file keeps its old name on the left and its new one on the right: `kitten diff` pairs
/// the two by content and shows the rename.
pub fn build_trees(repo: &Path, staged: bool, paths: &[PathBuf], out: &Path) -> Result<Trees, String> {
    let changes = changes(repo, staged, paths)?;
    let (left, right) = (out.join("HEAD"), out.join(if staged { "index" } else { "worktree" }));
    std::fs::create_dir_all(&left).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&right).map_err(|e| e.to_string())?;
    let head = has_head(repo);
    let show = |spec: String| git(repo, &["show", &spec]);
    // a side that cannot be read (a submodule, a directory where a file was, a file git cannot
    // show) is a note in its place: one odd entry must not hide the other changes
    let note = |r: Result<Vec<u8>, String>| r.unwrap_or_else(|e| format!("<cannot show this side: {e}>\n").into_bytes());
    for c in &changes {
        let new = c.new_path();
        // git lists an untracked repository (or a directory) as `name/`: nothing to compare
        if new.ends_with('/') {
            continue;
        }
        let old = match c {
            Change::Renamed(o, _) => o.as_str(),
            other => other.new_path(),
        };
        if !matches!(c, Change::Added(_)) && head {
            write_file(&left, old, &note(show(format!("HEAD:{old}"))))?;
        }
        if !matches!(c, Change::Deleted(_)) {
            let data = note(if staged { show(format!(":{new}")) } else { working_bytes(repo, new) });
            write_file(&right, new, &data)?;
        }
    }
    Ok(Trees { left, right, changes })
}

fn kitten_available() -> bool {
    Command::new("kitten").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// Where the private working folder goes: the runtime dir (already 0700 and ours), else the state dir.
fn private_base() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(crate::sessions::default_dir)
}

/// A fresh folder created with mode 0700 that fails when the name already exists (so a pre-made
/// folder or symlink is never reused); removed on drop, also when the diff fails or panics.
struct PrivateDir(PathBuf);

impl PrivateDir {
    fn create(base: &Path) -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::create_dir_all(base).map_err(|e| format!("{}: {e}", base.display()))?;
        let mut last = String::new();
        for i in 0..16u32 {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
            let dir = base.join(format!("miso-diff-{}-{nanos:x}-{i}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = e.to_string(),
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            }
        }
        Err(format!("cannot create a private folder in {}: {last}", base.display()))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn run(staged: bool, paths: Vec<PathBuf>) -> Result<ExitCode, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let repo = repo_root(&cwd)?;
    // paths are given relative to where the command runs
    let paths: Vec<PathBuf> = paths.iter().map(|p| if p.is_absolute() { p.clone() } else { cwd.join(p) }).collect();
    let rel: Vec<PathBuf> = paths.iter().map(|p| p.strip_prefix(&repo).map(Path::to_path_buf).unwrap_or_else(|_| p.clone())).collect();
    if std::io::stdout().is_terminal() && is_kitty() && kitten_available() {
        let guard = PrivateDir::create(&private_base())?;
        let tmp = guard.path().to_path_buf();
        let r = build_trees(&repo, staged, &rel, &tmp).and_then(|t| {
            if t.changes.is_empty() {
                println!("no changes");
                return Ok(());
            }
            Command::new("kitten").arg("diff").arg(&t.left).arg(&t.right).status().map_err(|e| format!("kitten diff: {e}"))?;
            Ok(())
        });
        drop(guard);
        return r.map(|_| ExitCode::SUCCESS);
    }
    // not in kitty, or no kitten: git's own coloured diff through its pager
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(&repo).args(["diff", "--color=auto"]);
    cmd.arg(if staged { "--cached" } else { "HEAD" }).arg("--").args(&rel);
    cmd.status().map_err(|e| format!("git: {e}"))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::tmp_dir;

    fn g(repo: &Path, args: &[&str]) {
        let o = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    }

    #[test]
    fn private_dir_is_0700_unique_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let base = tmp_dir("kdiff-private");
        let (a, b) = (PrivateDir::create(&base).unwrap(), PrivateDir::create(&base).unwrap());
        assert_ne!(a.path(), b.path());
        assert_eq!(std::fs::metadata(a.path()).unwrap().permissions().mode() & 0o777, 0o700);
        std::fs::write(a.path().join("f"), "x").unwrap();
        let p = a.path().to_path_buf();
        drop(a);
        assert!(!p.exists());
        assert!(b.path().is_dir());
    }

    fn repo() -> PathBuf {
        let d = tmp_dir("kdiff");
        g(&d, &["init", "-q"]);
        std::fs::write(d.join("keep.txt"), "one\ntwo\n").unwrap();
        std::fs::write(d.join("gone.txt"), "bye\n").unwrap();
        std::fs::write(d.join("old name.txt"), "a long enough line\nanother line here\nthird line of text\n").unwrap();
        g(&d, &["add", "."]);
        g(&d, &["commit", "-q", "-m", "init"]);
        d
    }

    #[test]
    fn parses_name_status() {
        let c = parse_name_status(b"M\0a.rs\0A\0b.rs\0D\0c.rs\0R100\0old.rs\0new.rs\0");
        assert_eq!(
            c,
            [
                Change::Modified("a.rs".into()),
                Change::Added("b.rs".into()),
                Change::Deleted("c.rs".into()),
                Change::Renamed("old.rs".into(), "new.rs".into())
            ]
        );
    }

    #[test]
    fn builds_left_and_right_trees_for_every_kind_of_change() {
        let r = repo();
        std::fs::write(r.join("keep.txt"), "one\nTWO\n").unwrap();
        std::fs::remove_file(r.join("gone.txt")).unwrap();
        std::fs::rename(r.join("old name.txt"), r.join("new name.txt")).unwrap();
        std::fs::write(r.join("fresh.txt"), "new\n").unwrap();
        g(&r, &["add", "new name.txt", "old name.txt"]);
        let out = tmp_dir("kdiff-out");
        let t = build_trees(&r, false, &[], &out).unwrap();
        let read = |p: PathBuf| std::fs::read_to_string(p).ok();
        assert_eq!(read(t.left.join("keep.txt")).as_deref(), Some("one\ntwo\n"));
        assert_eq!(read(t.right.join("keep.txt")).as_deref(), Some("one\nTWO\n"));
        assert_eq!(read(t.left.join("gone.txt")).as_deref(), Some("bye\n"));
        assert!(!t.right.join("gone.txt").exists());
        assert!(!t.left.join("fresh.txt").exists());
        assert_eq!(read(t.right.join("fresh.txt")).as_deref(), Some("new\n"));
        // the rename keeps its old name on the left and its new name on the right
        assert!(read(t.left.join("old name.txt")).unwrap().starts_with("a long enough line"));
        assert!(!t.left.join("new name.txt").exists() && !t.right.join("old name.txt").exists());
        assert!(t.right.join("new name.txt").exists());
        assert_eq!(t.changes.len(), 4);
    }

    #[test]
    fn staged_compares_head_with_the_index_and_paths_filter() {
        let r = repo();
        std::fs::write(r.join("keep.txt"), "staged\n").unwrap();
        g(&r, &["add", "keep.txt"]);
        std::fs::write(r.join("keep.txt"), "unstaged\n").unwrap();
        std::fs::write(r.join("gone.txt"), "edited\n").unwrap();
        let t = build_trees(&r, true, &[], &tmp_dir("kdiff-staged")).unwrap();
        assert_eq!(t.changes, [Change::Modified("keep.txt".into())]);
        assert_eq!(std::fs::read_to_string(t.right.join("keep.txt")).unwrap(), "staged\n");
        assert!(t.right.ends_with("index"));
        let t = build_trees(&r, false, &[PathBuf::from("gone.txt")], &tmp_dir("kdiff-paths")).unwrap();
        assert_eq!(t.changes, [Change::Modified("gone.txt".into())]);
    }

    #[test]
    fn a_nested_repository_or_a_directory_in_place_of_a_file_does_not_stop_the_diff() {
        let r = repo();
        std::fs::write(r.join("keep.txt"), "one\nTWO\n").unwrap();
        // an untracked repository inside the work tree is listed by git as `inner/`
        let inner = r.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        g(&inner, &["init", "-q"]);
        std::fs::write(inner.join("f"), "x").unwrap();
        // a tracked file replaced by a directory
        std::fs::remove_file(r.join("gone.txt")).unwrap();
        std::fs::create_dir(r.join("gone.txt")).unwrap();
        std::fs::write(r.join("gone.txt/inside"), "x").unwrap();
        let t = build_trees(&r, false, &[], &tmp_dir("kdiff-odd")).expect("one odd entry must not fail the whole diff");
        assert_eq!(std::fs::read_to_string(t.right.join("keep.txt")).unwrap(), "one\nTWO\n");
        assert!(t.changes.iter().any(|c| c.new_path() == "keep.txt"));
    }

    #[test]
    fn a_repository_without_commits_shows_everything_as_added() {
        let d = tmp_dir("kdiff-empty");
        g(&d, &["init", "-q"]);
        std::fs::write(d.join("a.txt"), "x\n").unwrap();
        let t = build_trees(&d, false, &[], &tmp_dir("kdiff-empty-out")).unwrap();
        assert_eq!(t.changes, [Change::Added("a.txt".into())]);
        assert!(t.right.join("a.txt").exists());
    }
}
