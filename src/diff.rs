//! `miso diff`: the uncommitted changes of a git repository side by side in nvim, with the list of
//! the files (nvim's own `DiffTool`, since 0.12); git's pager without it.
//!
//! `DiffTool` compares two folders: a temporary left one holds the files as they are in HEAD, the
//! right one links to those of the working tree, which can then be edited in the diff (or holds the
//! ones of the index with `--staged`).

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

/// Puts a file of the working tree into `root`: a link to it, or a note for what is not a file.
fn link_working(repo: &Path, root: &Path, rel: &str) -> Result<(), String> {
    let p = repo.join(rel);
    let note = match std::fs::symlink_metadata(&p) {
        Ok(m) if m.is_file() => {
            let at = root.join(rel);
            std::fs::create_dir_all(at.parent().unwrap_or(root)).map_err(|e| format!("{}: {e}", at.display()))?;
            return std::os::unix::fs::symlink(&p, &at).map_err(|e| format!("{}: {e}", at.display()));
        }
        // git compares where a link goes, not what is there
        Ok(m) if m.is_symlink() => std::fs::read_link(&p).map(|t| t.display().to_string()).unwrap_or_else(|e| e.to_string()),
        Ok(_) => "<cannot show this side: not a file>\n".to_string(),
        Err(e) => format!("<cannot show this side: {e}>\n"),
    };
    write_file(root, rel, note.as_bytes())
}

/// The changed files in `<out>/HEAD` and `<out>/worktree` (or `index`). The two sides of a file are
/// paired by name: one renamed and edited has its new name on both, one only renamed is a deleted
/// file and a new one.
pub fn build_trees(repo: &Path, staged: bool, changes: &[Change], out: &Path) -> Result<Trees, String> {
    let (left, right) = (out.join("HEAD"), out.join(if staged { "index" } else { "worktree" }));
    std::fs::create_dir_all(&left).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&right).map_err(|e| e.to_string())?;
    let head = has_head(repo);
    let show = |spec: String| git(repo, &["show", &spec]);
    // a side that cannot be read (a submodule, a directory where a file was, a file git cannot
    // show) is a note in its place: one odd entry must not hide the other changes
    let note = |r: Result<Vec<u8>, String>| r.unwrap_or_else(|e| format!("<cannot show this side: {e}>\n").into_bytes());
    for c in changes {
        let new = c.new_path();
        // git lists an untracked repository (or a directory) as `name/`: nothing to compare
        if new.ends_with('/') {
            continue;
        }
        let old = match c {
            Change::Renamed(o, _) => o.as_str(),
            other => other.new_path(),
        };
        if !matches!(c, Change::Deleted(_)) {
            if staged {
                write_file(&right, new, &note(show(format!(":{new}"))))?;
            } else {
                link_working(repo, &right, new)?;
            }
        }
        if !matches!(c, Change::Added(_)) && head {
            let was = note(show(format!("HEAD:{old}")));
            let same = std::fs::read(right.join(new)).is_ok_and(|now| now == was);
            write_file(&left, if same { old } else { new }, &was)?;
        }
    }
    Ok(Trees { left, right })
}

/// Whether the first line of `nvim --version` is of a release that has `DiffTool`.
fn has_difftool(version: &str) -> bool {
    let mut n = version.trim_start_matches("NVIM v").split(['.', '-']).map_while(|p| p.trim().parse::<u32>().ok());
    (n.next().unwrap_or(0), n.next().unwrap_or(0)) >= (0, 12)
}

fn nvim_available() -> bool {
    let out = Command::new("nvim").arg("--version").stdin(Stdio::null()).stderr(Stdio::null()).output();
    out.is_ok_and(|o| has_difftool(String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("")))
}

/// What nvim runs once its configuration is loaded.
const VIEW: &str = include_str!("diff.lua");

fn nvim(t: &Trees, tmp: &Path) -> Result<Command, String> {
    write_file(tmp, "view.lua", VIEW.as_bytes())?;
    let mut c = Command::new("nvim");
    c.args(["-c", "lua dofile(vim.env.MISO_DIFF_VIEW)"]);
    c.env("MISO_DIFF_VIEW", tmp.join("view.lua")).env("MISO_DIFF_LEFT", &t.left).env("MISO_DIFF_RIGHT", &t.right);
    Ok(c)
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

/// `dir`: where to look for the repository (else the current folder). `list`: only print the names
/// of the changed files.
pub fn run(dir: Option<PathBuf>, staged: bool, list: bool, paths: Vec<PathBuf>) -> Result<ExitCode, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let cwd = dir.map_or(cwd.clone(), |d| cwd.join(d));
    let repo = repo_root(&cwd)?;
    // paths are given relative to where the command runs
    let paths: Vec<PathBuf> = paths.iter().map(|p| if p.is_absolute() { p.clone() } else { cwd.join(p) }).collect();
    let rel: Vec<PathBuf> = paths.iter().map(|p| p.strip_prefix(&repo).map(Path::to_path_buf).unwrap_or_else(|_| p.clone())).collect();
    let changed = changes(&repo, staged, &rel)?;
    if list {
        changed.iter().for_each(|c| println!("{}", c.new_path()));
        return Ok(ExitCode::SUCCESS);
    }
    if changed.is_empty() {
        println!("no changes");
        return Ok(ExitCode::SUCCESS);
    }
    if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() && nvim_available() {
        // (removed when nvim is closed, also when something fails)
        let tmp = PrivateDir::create(&private_base())?;
        let trees = build_trees(&repo, staged, &changed, tmp.path())?;
        nvim(&trees, tmp.path())?.current_dir(&repo).status().map_err(|e| format!("nvim: {e}"))?;
        return Ok(ExitCode::SUCCESS);
    }
    // no recent nvim, or no terminal: git's own coloured diff through its pager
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

    struct Built {
        left: PathBuf,
        right: PathBuf,
        changes: Vec<Change>,
    }

    fn build(repo: &Path, staged: bool, paths: &[PathBuf], out: &Path) -> Result<Built, String> {
        let changes = changes(repo, staged, paths)?;
        let Trees { left, right } = build_trees(repo, staged, &changes, out)?;
        Ok(Built { left, right, changes })
    }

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
        let base = tmp_dir("diff-private");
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
        let d = tmp_dir("diff");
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
        let out = tmp_dir("diff-out");
        let t = build(&r, false, &[], &out).unwrap();
        let read = |p: PathBuf| std::fs::read_to_string(p).ok();
        assert_eq!(read(t.left.join("keep.txt")).as_deref(), Some("one\ntwo\n"));
        assert_eq!(read(t.right.join("keep.txt")).as_deref(), Some("one\nTWO\n"));
        assert_eq!(read(t.left.join("gone.txt")).as_deref(), Some("bye\n"));
        assert!(!t.right.join("gone.txt").exists());
        assert!(!t.left.join("fresh.txt").exists());
        assert_eq!(read(t.right.join("fresh.txt")).as_deref(), Some("new\n"));
        // the working tree itself is what the right side edits
        std::fs::write(t.right.join("keep.txt"), "edited\n").unwrap();
        assert_eq!(read(r.join("keep.txt")).as_deref(), Some("edited\n"));
        // a file only renamed: its old name on the left and its new name on the right
        assert!(read(t.left.join("old name.txt")).unwrap().starts_with("a long enough line"));
        assert!(!t.left.join("new name.txt").exists() && !t.right.join("old name.txt").exists());
        assert!(t.right.join("new name.txt").exists());
        assert_eq!(t.changes.len(), 4);
    }

    #[test]
    fn a_file_renamed_and_edited_is_compared_with_what_it_was() {
        let r = repo();
        std::fs::remove_file(r.join("old name.txt")).unwrap();
        std::fs::write(r.join("new name.txt"), "a long enough line\nanother line here\nthird line, edited\n").unwrap();
        g(&r, &["add", "-A"]);
        let t = build(&r, false, &[], &tmp_dir("diff-renamed")).unwrap();
        assert_eq!(t.changes, [Change::Renamed("old name.txt".into(), "new name.txt".into())]);
        assert!(std::fs::read_to_string(t.left.join("new name.txt")).unwrap().contains("third line of text"));
        assert!(!t.left.join("old name.txt").exists());
    }

    #[test]
    fn a_link_shows_where_it_goes_and_not_what_is_there() {
        let r = repo();
        std::os::unix::fs::symlink("keep.txt", r.join("link")).unwrap();
        let t = build(&r, false, &[], &tmp_dir("diff-link")).unwrap();
        assert_eq!(std::fs::read_to_string(t.right.join("link")).unwrap(), "keep.txt");
        assert!(!std::fs::symlink_metadata(t.right.join("link")).unwrap().is_symlink());
    }

    #[test]
    fn nvim_is_used_from_the_release_that_has_the_tool() {
        for (v, yes) in [("NVIM v0.13.0", true), ("NVIM v0.12.0-dev-1", true), ("NVIM v1.0.0", true), ("NVIM v0.11.5", false), ("", false)]
        {
            assert_eq!(has_difftool(v), yes, "{v}");
        }
    }

    #[test]
    fn staged_compares_head_with_the_index_and_paths_filter() {
        let r = repo();
        std::fs::write(r.join("keep.txt"), "staged\n").unwrap();
        g(&r, &["add", "keep.txt"]);
        std::fs::write(r.join("keep.txt"), "unstaged\n").unwrap();
        std::fs::write(r.join("gone.txt"), "edited\n").unwrap();
        let t = build(&r, true, &[], &tmp_dir("diff-staged")).unwrap();
        assert_eq!(t.changes, [Change::Modified("keep.txt".into())]);
        assert_eq!(std::fs::read_to_string(t.right.join("keep.txt")).unwrap(), "staged\n");
        assert!(t.right.ends_with("index"));
        let t = build(&r, false, &[PathBuf::from("gone.txt")], &tmp_dir("diff-paths")).unwrap();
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
        let t = build(&r, false, &[], &tmp_dir("diff-odd")).expect("one odd entry must not fail the whole diff");
        assert_eq!(std::fs::read_to_string(t.right.join("keep.txt")).unwrap(), "one\nTWO\n");
        assert!(t.changes.iter().any(|c| c.new_path() == "keep.txt"));
    }

    #[test]
    fn a_repository_without_commits_shows_everything_as_added() {
        let d = tmp_dir("diff-empty");
        g(&d, &["init", "-q"]);
        std::fs::write(d.join("a.txt"), "x\n").unwrap();
        let t = build(&d, false, &[], &tmp_dir("diff-empty-out")).unwrap();
        assert_eq!(t.changes, [Change::Added("a.txt".into())]);
        assert!(t.right.join("a.txt").exists());
    }
}
