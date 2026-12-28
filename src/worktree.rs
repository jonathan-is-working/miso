//! Git worktrees Miso owns, one per conversation. Miso makes them itself (never a CLI's own
//! `--worktree`): one conversation moves between agents, which all work in the same folder.
//!
//! Layout under `<state dir>/worktrees` (the `home` every function takes):
//! `<repo>-<hash>/<name>` is a checkout on the branch `miso/<name>`, `<repo>-<hash>/.meta/<name>.json`
//! what is known about it, `<repo>-<hash>/.repo.json` the user's checkout (it outlives the worktrees,
//! so that a kept conversation is still found from the folder it started in).
//!
//! Work is never lost without `--force`, and only what has a metadata file here is ever touched.

use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

/// The file, at the root of the user's checkout, naming git-ignored files to copy.
const INCLUDE: &str = ".worktreeinclude";
const BRANCH_PREFIX: &str = "miso/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    /// Root of the user's checkout the worktree was made from.
    pub repo: PathBuf,
    pub name: String,
    pub branch: String,
    /// The branch checked out then (`None`: a detached HEAD).
    pub base_branch: Option<String>,
    pub base_commit: String,
    pub created: u64,
    /// Made for one conversation without being asked for by name: removed if never used.
    pub auto: bool,
    /// The served thread it was made for.
    pub thread: Option<String>,
    /// The files copied through `.worktreeinclude`, with a hash of what was copied.
    pub copied: Vec<(PathBuf, u64)>,
}

#[derive(Serialize, Deserialize)]
struct Repo {
    root: PathBuf,
}

/// A worktree made or found again.
#[derive(Debug)]
pub struct Opened {
    pub name: String,
    /// The root of the worktree.
    pub path: PathBuf,
    /// Where to work: the same subfolder as the one the user was in.
    pub cwd: PathBuf,
    pub branch: String,
    pub created: bool,
    /// Uncommitted files of the user's checkout, which are not in the new worktree.
    pub uncommitted: usize,
    /// Files of `.worktreeinclude` that were not copied, with the reason.
    pub skipped: Vec<String>,
}

impl Opened {
    /// What the user should know about it, in one line.
    pub fn summary(&self) -> String {
        let mut s = format!("{} worktree {} on branch {}", if self.created { "new" } else { "reusing" }, self.path.display(), self.branch);
        if self.uncommitted > 0 {
            s.push_str(&format!(" · {} uncommitted file(s) of your checkout are not in it", self.uncommitted));
        }
        for k in &self.skipped {
            s.push_str(&format!(" · not copied: {k}"));
        }
        s
    }
}

/// One line of `miso worktree list`.
pub struct Info {
    pub meta: Meta,
    pub path: PathBuf,
    /// `None`: the folder is gone.
    pub state: Option<(usize, usize)>,
}

/// What `miso worktree pr` is going to do.
pub struct Pr {
    pub remote: String,
    pub branch: String,
    pub base: String,
    pub path: PathBuf,
}

/// Where the worktrees live under a state folder.
pub fn home(state: &Path) -> PathBuf {
    state.join("worktrees")
}

// --- git ---

/// `git <args>` in `dir`, by argv. The variables that would point git somewhere else are dropped.
fn git_raw<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Output, String> {
    let mut c = Command::new("git");
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_NAMESPACE", "GIT_PREFIX"] {
        c.env_remove(v);
    }
    c.arg("-C").arg(dir).args(args).output().map_err(|e| format!("cannot run git: {e}"))
}

fn failure<S: AsRef<OsStr>>(args: &[S], o: &Output) -> String {
    let words: Vec<String> = args.iter().map(|a| a.as_ref().to_string_lossy().into_owned()).collect();
    let why = String::from_utf8_lossy(if o.stderr.is_empty() { &o.stdout } else { &o.stderr });
    format!("git {} failed: {}", words.join(" "), why.trim())
}

/// Standard output of a git command that must succeed.
fn git_bytes<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Vec<u8>, String> {
    let o = git_raw(dir, args)?;
    if !o.status.success() {
        return Err(failure(args, &o));
    }
    Ok(o.stdout)
}

fn git<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<String, String> {
    git_bytes(dir, args).map(|b| String::from_utf8_lossy(&b).trim_end_matches('\n').to_string())
}

fn git_ok<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> bool {
    git_raw(dir, args).is_ok_and(|o| o.status.success())
}

/// The NUL separated names a git command printed.
fn names(bytes: &[u8]) -> Vec<PathBuf> {
    bytes.split(|b| *b == 0).filter(|n| !n.is_empty()).map(|n| PathBuf::from(OsStr::from_bytes(n))).collect()
}

/// The `XY path` entries of `git status`, untracked files one by one.
fn status(dir: &Path, ignored: bool) -> Result<Vec<(String, PathBuf)>, String> {
    let mut args = vec!["status", "--porcelain", "-z", "--no-renames", "--untracked-files=all"];
    if ignored {
        args.push("--ignored");
    }
    let out = git_bytes(dir, &args)?;
    Ok(out
        .split(|b| *b == 0)
        .filter(|e| e.len() > 3)
        .map(|e| (String::from_utf8_lossy(&e[..2]).into_owned(), PathBuf::from(OsStr::from_bytes(&e[3..]))))
        .collect())
}

fn current_branch(dir: &Path) -> Option<String> {
    git(dir, &["symbolic-ref", "--short", "-q", "HEAD"]).ok()
}

fn commit_of(dir: &Path, rev: &str) -> Result<String, String> {
    git(dir, &["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")]).map_err(|_| format!("no commit at {rev}"))
}

fn is_ancestor(dir: &Path, a: &str, b: &str) -> bool {
    git_ok(dir, &["merge-base", "--is-ancestor", a, b])
}

/// The base branch as it is now, else the commit the worktree started from.
fn base_ref(m: &Meta) -> String {
    match &m.base_branch {
        Some(b) if git_ok(&m.repo, &["show-ref", "--verify", "-q", &format!("refs/heads/{b}")]) => format!("refs/heads/{b}"),
        _ => m.base_commit.clone(),
    }
}

// --- layout ---

/// FNV-1a: stable across builds (the folder names depend on it).
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

fn repo_key(root: &Path) -> String {
    let name: String = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(32)
        .collect();
    let name = if name.is_empty() { "repo".to_string() } else { name };
    format!("{name}-{:08x}", hash(root.as_os_str().as_bytes()) as u32)
}

fn meta_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(".meta").join(format!("{name}.json"))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<(), String> {
    let body = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    path.parent()
        .map_or(Ok(()), crate::private::dir)
        .and_then(|()| crate::private::write_via(&path.with_extension(format!("{}.tmp", std::process::id())), path, body.as_bytes()))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// One Miso process at a time changes the worktrees of a repository (released when dropped).
struct Lock(#[allow(dead_code)] std::fs::File);

fn lock(dir: &Path) -> Result<Lock, String> {
    flock(dir, &dir.join(".lock"), libc::LOCK_EX).map_err(|e| format!("cannot lock {}: {e}", dir.display()))
}

fn flock(dir: &Path, file: &Path, how: libc::c_int) -> std::io::Result<Lock> {
    use std::os::fd::AsRawFd;
    crate::private::dir(dir)?;
    let f = crate::private::append(file)?;
    // SAFETY: the descriptor is open for as long as `f`, which the lock keeps
    while unsafe { libc::flock(f.as_raw_fd(), how) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(Lock(f))
}

/// The file an agent at work in the worktree holds a shared lock on.
fn use_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(".meta").join(format!("{name}.use"))
}

/// Held while an agent works in the worktree around `cwd` (None: `cwd` is in none), so that it is
/// neither removed nor merged meanwhile. Released by the system if Miso dies.
pub fn hold(home: &Path, cwd: &Path) -> Result<Option<InUse>, String> {
    let Some((dir, name, _)) = locate(home, cwd) else { return Ok(None) };
    let l = flock(&dir.join(".meta"), &use_file(&dir, &name), libc::LOCK_SH).map_err(|e| format!("cannot use the worktree {name}: {e}"))?;
    if removed(home, cwd) {
        return Err(format!("the git worktree {name} was removed"));
    }
    Ok(Some(InUse(l)))
}

/// See [`hold`].
pub struct InUse(#[allow(dead_code)] Lock);

/// Fails while an agent works in the worktree; none can start until it is dropped.
fn idle(dir: &Path, name: &str) -> Result<Lock, String> {
    flock(&dir.join(".meta"), &use_file(dir, name), libc::LOCK_EX | libc::LOCK_NB).map_err(|e| match e.kind() {
        std::io::ErrorKind::WouldBlock => format!("an agent is working in {name}: wait for it, or stop it first"),
        _ => format!("cannot lock the worktree {name}: {e}"),
    })
}

/// `path` as `(repository folder, worktree name, rest)` when it is inside a Miso worktree
/// (which may be gone).
fn locate(home: &Path, path: &Path) -> Option<(PathBuf, String, PathBuf)> {
    let real = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let (base, rel) = [real.as_path(), home].into_iter().find_map(|h| path.strip_prefix(h).ok().map(|r| (h, r)))?;
    let mut parts = rel.components();
    let (Component::Normal(key), Component::Normal(name)) = (parts.next()?, parts.next()?) else { return None };
    let name = name.to_str()?;
    valid_name(name).ok()?;
    Some((base.join(key), name.to_string(), parts.as_path().to_path_buf()))
}

fn join_rest(root: PathBuf, rest: &Path) -> PathBuf {
    if rest.as_os_str().is_empty() {
        root
    } else {
        root.join(rest)
    }
}

/// The folder of the user's checkout that `path`, inside a Miso worktree, stands for. Works
/// after the worktree is removed.
pub fn origin(home: &Path, path: &Path) -> Option<PathBuf> {
    let (dir, _, rest) = locate(home, path)?;
    let repo: Repo = read_json(&dir.join(".repo.json"))?;
    Some(join_rest(repo.root, &rest))
}

/// `path` was inside a Miso worktree whose folder is gone.
pub fn removed(home: &Path, path: &Path) -> bool {
    locate(home, path).is_some_and(|(dir, name, _)| !dir.join(name).is_dir())
}

/// A folder the client still names after its worktree was cleaned up: back to where it came from.
pub fn revive(home: &Path, path: PathBuf) -> PathBuf {
    match removed(home, &path).then(|| origin(home, &path)).flatten() {
        Some(o) => o,
        None => path,
    }
}

/// A name the user may give.
pub fn valid_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.starts_with(['-', '.'])
        && !name.ends_with('.')
        && !name.ends_with(".lock")
        && !name.contains("..");
    if ok {
        Ok(())
    } else {
        Err(format!("invalid worktree name \"{name}\": letters, digits, - _ . only, not starting with - or ., without \"..\""))
    }
}

fn generated_name() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let seed = format!("{ns}-{}-{n}", std::process::id());
    format!("w{:06x}", hash(seed.as_bytes()) & 0xff_ffff)
}

// --- the user's checkout ---

struct Checkout {
    /// Root of the user's checkout.
    root: PathBuf,
    /// Where the user is in it.
    sub: PathBuf,
}

/// The user's checkout around `cwd`; from inside a Miso worktree, the one it was made from.
fn checkout(home: &Path, cwd: &Path) -> Result<Checkout, String> {
    let cwd = cwd.canonicalize().map_err(|e| format!("{}: {e}", cwd.display()))?;
    let cwd = origin(home, &cwd).unwrap_or(cwd);
    let at = if cwd.is_dir() { cwd.clone() } else { cwd.ancestors().find(|a| a.is_dir()).map(Path::to_path_buf).unwrap_or_default() };
    let top = git(&at, &["rev-parse", "--show-toplevel"]).map_err(|_| format!("{} is not in a git repository", cwd.display()))?;
    let root = PathBuf::from(top);
    let root = root.canonicalize().unwrap_or(root);
    let sub = cwd.strip_prefix(&root).map(Path::to_path_buf).unwrap_or_default();
    Ok(Checkout { root, sub })
}

/// Why no worktree can be made from `cwd`, if so.
pub fn check(home: &Path, cwd: &Path) -> Result<(), String> {
    let c = checkout(home, cwd)?;
    commit_of(&c.root, "HEAD").map(drop).map_err(|_| format!("{} has no commit yet: a worktree starts from one", c.root.display()))
}

// --- creating ---

/// Makes a worktree from the HEAD of the checkout around `cwd`, or reopens the one of that name.
/// Without a name one is generated; `thread` marks it as made for that served thread, to be
/// removed if the thread never has a turn.
pub fn open(home: &Path, cwd: &Path, name: Option<&str>, thread: Option<&str>) -> Result<Opened, String> {
    if let Some(n) = name {
        valid_name(n)?;
    }
    check(home, cwd)?;
    let c = checkout(home, cwd)?;
    crate::private::dir(home).map_err(|e| format!("cannot create {}: {e}", home.display()))?;
    let dir = home.canonicalize().map_err(|e| e.to_string())?.join(repo_key(&c.root));
    let _lock = lock(&dir)?;
    write_json(&dir.join(".repo.json"), &Repo { root: c.root.clone() })?;
    let taken = |n: &str| {
        meta_file(&dir, n).exists()
            || dir.join(n).symlink_metadata().is_ok()
            || git_ok(&c.root, &["show-ref", "--verify", "-q", &format!("refs/heads/{BRANCH_PREFIX}{n}")])
    };
    let name = match name {
        Some(n) => {
            if let Some(mut m) = read_json::<Meta>(&meta_file(&dir, n)) {
                let path = dir.join(n);
                if !path.is_dir() {
                    return Err(format!("the folder of worktree {n} is gone: `miso worktree remove {n}` forgets it"));
                }
                // asked for by name: it is the user's now, never cleaned up
                if m.auto {
                    m.auto = false;
                    write_json(&meta_file(&dir, n), &m)?;
                }
                let cwd = subfolder(&path, &c.sub);
                return Ok(Opened { name: n.into(), cwd, path, branch: m.branch, created: false, uncommitted: 0, skipped: vec![] });
            }
            if taken(n) {
                return Err(format!(
                    "the branch {BRANCH_PREFIX}{n} or the folder of that name exists and was not made by Miso: choose another name"
                ));
            }
            n.to_string()
        }
        None => std::iter::repeat_with(generated_name).take(20).find(|n| !taken(n)).ok_or("no free worktree name")?,
    };
    let path = dir.join(&name);
    let branch = format!("{BRANCH_PREFIX}{name}");
    let base_commit = commit_of(&c.root, "HEAD")?;
    let uncommitted = status(&c.root, false)?.len();
    let mut args: Vec<&OsStr> = ["worktree", "add", "-q", "-b", &branch, "--"].map(OsStr::new).to_vec();
    args.extend([path.as_os_str(), OsStr::new(&base_commit)]);
    if let Err(e) = git(&c.root, &args) {
        // neither the folder nor the branch existed: what is there now is this call's (a failing
        // checkout hook leaves both)
        let _ = git_raw(&c.root, &[OsStr::new("worktree"), OsStr::new("remove"), OsStr::new("--force"), path.as_os_str()]);
        let _ = git_raw(&c.root, &["branch", "-D", &branch]);
        return Err(e);
    }
    let mut meta = Meta {
        repo: c.root.clone(),
        name: name.clone(),
        branch: branch.clone(),
        base_branch: current_branch(&c.root),
        base_commit,
        created: crate::sessions::now(),
        auto: thread.is_some(),
        thread: thread.map(String::from),
        copied: vec![],
    };
    write_json(&meta_file(&dir, &name), &meta)?;
    let (copied, skipped) = copy_included(&c.root, &path);
    meta.copied = copied;
    write_json(&meta_file(&dir, &name), &meta)?;
    let cwd = subfolder(&path, &c.sub);
    Ok(Opened { name, cwd, path, branch, created: true, uncommitted, skipped })
}

/// `<path>/<sub>`, made if the checkout lacks it; the root when a link stands in the way.
fn subfolder(path: &Path, sub: &Path) -> PathBuf {
    if !sub.as_os_str().is_empty() && plain_dirs(path, sub) {
        path.join(sub)
    } else {
        path.to_path_buf()
    }
}

/// Creates the folders of `rel` under `root`, refusing to go through a link or a file.
fn plain_dirs(root: &Path, rel: &Path) -> bool {
    let mut at = root.to_path_buf();
    for c in rel.components() {
        let Component::Normal(c) = c else { return false };
        at.push(c);
        match at.symlink_metadata() {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return false,
            Err(_) => {
                if std::fs::create_dir(&at).is_err() && !at.is_dir() {
                    return false;
                }
            }
        }
    }
    true
}

/// `*` matches any run of characters of one path component.
fn glob(pattern: &[u8], name: &[u8]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some((b'*', rest)) => (0..=name.len()).any(|i| glob(rest, &name[i..])),
        Some((p, rest)) => name.split_first().is_some_and(|(n, tail)| n == p && glob(rest, tail)),
    }
}

/// The regular files under `root` that match the components of a pattern. Links are neither
/// followed nor taken.
fn expand(root: &Path, rel: &Path, parts: &[&str], out: &mut Vec<PathBuf>) {
    let Some((part, rest)) = parts.split_first() else { return };
    let candidates: Vec<PathBuf> = if part.contains('*') {
        std::fs::read_dir(root.join(rel))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| glob(part.as_bytes(), e.file_name().as_bytes()))
            .map(|e| rel.join(e.file_name()))
            .collect()
    } else {
        vec![rel.join(part)]
    };
    for c in candidates {
        if c.file_name() == Some(OsStr::new(".git")) {
            continue;
        }
        let Ok(m) = root.join(&c).symlink_metadata() else { continue };
        if rest.is_empty() && m.is_file() {
            out.push(c);
        } else if !rest.is_empty() && m.is_dir() {
            expand(root, &c, rest, out);
        }
    }
}

fn ignored(dir: &Path, rel: &Path) -> bool {
    git_ok(dir, &[OsStr::new("check-ignore"), OsStr::new("-q"), OsStr::new("--"), rel.as_os_str()])
}

/// Copies the git-ignored files `.worktreeinclude` names: what was copied, and what was not.
fn copy_included(root: &Path, to: &Path) -> (Vec<(PathBuf, u64)>, Vec<String>) {
    let text = std::fs::read_to_string(root.join(INCLUDE)).unwrap_or_default();
    let mut found = vec![];
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with(['#', '!'])) {
        let parts: Vec<&str> = line.trim_start_matches('/').split('/').collect();
        if parts.iter().any(|p| matches!(*p, "" | "." | ".." | ".git")) {
            continue;
        }
        expand(root, Path::new(""), &parts, &mut found);
    }
    found.sort();
    found.dedup();
    let (mut copied, mut skipped) = (vec![], vec![]);
    for rel in found {
        if !ignored(root, &rel) {
            continue;
        }
        match copy_one(root, to, &rel) {
            Ok(h) => copied.push((rel, h)),
            Err(e) => skipped.push(format!("{} ({e})", rel.display())),
        }
    }
    (copied, skipped)
}

fn copy_one(root: &Path, to: &Path, rel: &Path) -> Result<u64, String> {
    let e = |e: std::io::Error| e.to_string();
    let from = root.join(rel);
    let body = std::fs::read(&from).map_err(e)?;
    let mode = from.metadata().map_err(e)?.permissions().mode() & 0o777;
    if !rel.parent().is_none_or(|p| plain_dirs(to, p)) {
        return Err("a link is in the way".into());
    }
    let dest = to.join(rel);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&dest).map_err(e)?;
    f.write_all(&body).map_err(e)?;
    // a file the worktree does not ignore (an uncommitted .gitignore) would end up in a commit
    if !ignored(to, rel) {
        let _ = std::fs::remove_file(&dest);
        return Err("not ignored in the worktree: commit your .gitignore".into());
    }
    Ok(hash(&body))
}

// --- what a served thread does ---

/// The folder a new served thread works in, with a line to show the user. Unchanged (and
/// silent) outside a git repository with a commit, and in a worktree the user named.
pub fn for_thread(home: &Path, cwd: &Path, thread: &str) -> (PathBuf, Option<String>) {
    let same = || (cwd.to_path_buf(), None);
    if let Some((dir, name, _)) = cwd.canonicalize().ok().and_then(|c| locate(home, &c)) {
        // a `/new` from another conversation's own worktree gets its own one
        if read_json::<Meta>(&meta_file(&dir, &name)).is_none_or(|m| !m.auto) {
            return same();
        }
    }
    if check(home, cwd).is_err() {
        return same();
    }
    match open(home, cwd, None, Some(thread)) {
        Ok(w) => {
            let note = w.summary();
            (w.cwd, Some(note))
        }
        Err(e) => (cwd.to_path_buf(), Some(format!("no worktree, working in {}: {e}", cwd.display()))),
    }
}

/// Removes the worktree made for `thread` when nothing at all happened in it. The caller knows
/// the thread never had a turn.
pub fn cleanup(home: &Path, cwd: &Path, thread: &str) {
    let Some((dir, name, _)) = locate(home, cwd) else { return };
    let Ok(_lock) = lock(&dir) else { return };
    let Ok(_idle) = idle(&dir, &name) else { return };
    let Some(m) = read_json::<Meta>(&meta_file(&dir, &name)) else { return };
    let path = dir.join(&name);
    if !m.auto || m.thread.as_deref() != Some(thread) || !path.is_dir() {
        return;
    }
    let untouched = current_branch(&path).as_deref() == Some(&m.branch)
        && commit_of(&path, "HEAD").is_ok_and(|h| h == m.base_commit)
        && status(&path, true).is_ok_and(|s| s.iter().all(|(xy, p)| xy == "!!" && copy_unchanged(&m, &path, p)));
    if untouched && git_ok(&m.repo, &[OsStr::new("worktree"), OsStr::new("remove"), path.as_os_str()]) {
        let _ = git_raw(&m.repo, &["branch", "-D", &m.branch]);
        let _ = std::fs::remove_file(meta_file(&dir, &name));
    }
}

fn copy_unchanged(m: &Meta, path: &Path, rel: &Path) -> bool {
    m.copied.iter().any(|(p, h)| p == rel && std::fs::read(path.join(rel)).is_ok_and(|b| hash(&b) == *h))
}

// --- the `miso worktree` commands ---

struct Found {
    meta: Meta,
    dir: PathBuf,
    path: PathBuf,
}

fn repo_dir(home: &Path, cwd: &Path) -> Result<PathBuf, String> {
    let c = checkout(home, cwd)?;
    let real = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    Ok(real.join(repo_key(&c.root)))
}

fn find(home: &Path, cwd: &Path, name: &str) -> Result<Found, String> {
    valid_name(name)?;
    let dir = repo_dir(home, cwd)?;
    let meta = read_json::<Meta>(&meta_file(&dir, name))
        .ok_or_else(|| format!("no Miso worktree \"{name}\" for this repository (see `miso worktree list`)"))?;
    let path = dir.join(name);
    Ok(Found { meta, dir, path })
}

fn present(f: &Found) -> Result<(), String> {
    if f.path.is_dir() {
        Ok(())
    } else {
        Err(format!("the folder of worktree {} is gone: `miso worktree remove {}` forgets it", f.meta.name, f.meta.name))
    }
}

/// The worktrees of the repository around `cwd`, oldest first.
pub fn list(home: &Path, cwd: &Path) -> Result<Vec<Info>, String> {
    let dir = repo_dir(home, cwd)?;
    let mut all: Vec<Info> = std::fs::read_dir(dir.join(".meta"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| read_json::<Meta>(&e.path()))
        .map(|meta| {
            let path = dir.join(&meta.name);
            let state = path.is_dir().then(|| {
                let dirty = status(&path, false).map_or(0, |s| s.len());
                let ahead = git(&path, &["rev-list", "--count", &format!("{}..HEAD", base_ref(&meta))]);
                (dirty, ahead.ok().and_then(|n| n.parse().ok()).unwrap_or(0))
            });
            Info { meta, path, state }
        })
        .collect();
    all.sort_by(|a, b| a.meta.created.cmp(&b.meta.created).then(a.meta.name.cmp(&b.meta.name)));
    Ok(all)
}

pub fn path(home: &Path, cwd: &Path, name: &str) -> Result<PathBuf, String> {
    let f = find(home, cwd, name)?;
    present(&f)?;
    Ok(f.path)
}

/// Everything the worktree changed since it left the base: commits, uncommitted and new files.
pub fn diff(home: &Path, cwd: &Path, name: &str, color: bool) -> Result<Vec<u8>, String> {
    let f = find(home, cwd, name)?;
    present(&f)?;
    let color = if color { "--color=always" } else { "--color=never" };
    let base = git(&f.path, &["merge-base", &base_ref(&f.meta), "HEAD"]).unwrap_or_else(|_| f.meta.base_commit.clone());
    let mut out = git_bytes(&f.path, &["diff", "--no-ext-diff", color, &base, "--"])?;
    for file in names(&git_bytes(&f.path, &["ls-files", "--others", "--exclude-standard", "-z"])?) {
        let args: Vec<&OsStr> = ["diff", "--no-ext-diff", color, "--no-index", "--", "/dev/null"]
            .map(OsStr::new)
            .into_iter()
            .chain([file.as_os_str()])
            .collect();
        let o = git_raw(&f.path, &args)?;
        // 1: the two differ, as they must
        if !matches!(o.status.code(), Some(0 | 1)) {
            return Err(failure(&args, &o));
        }
        out.extend(o.stdout);
    }
    Ok(out)
}

/// What git does not track in the checkout and moving it from HEAD to `tree` would overwrite. Git
/// itself only spares what is not ignored.
fn in_the_way(repo: &Path, tree: &str) -> Result<Option<PathBuf>, String> {
    let mut suspects: Vec<PathBuf> = vec![];
    for p in names(&git_bytes(repo, &["diff", "--name-only", "-z", "--no-renames", "HEAD", tree])?) {
        if repo.join(&p).symlink_metadata().is_ok() {
            suspects.push(p.clone());
        }
        // a file or a link where the merge needs a folder
        let parents = p.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty());
        suspects.extend(parents.filter(|a| repo.join(a).symlink_metadata().is_ok_and(|m| !m.is_dir())).map(Path::to_path_buf));
    }
    suspects.sort();
    suspects.dedup();
    for some in suspects.chunks(200) {
        let mut args: Vec<&OsStr> = ["--literal-pathspecs", "ls-files", "--others", "-z", "--"].map(OsStr::new).to_vec();
        args.extend(some.iter().map(|p| p.as_os_str()));
        if let Some(p) = names(&git_bytes(repo, &args)?).into_iter().next() {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

/// Merges the worktree's branch into its base branch, in the user's checkout.
pub fn merge(home: &Path, cwd: &Path, name: &str, commit: Option<&str>) -> Result<String, String> {
    let f = find(home, cwd, name)?;
    let _lock = lock(&f.dir)?;
    let _idle = idle(&f.dir, name)?;
    present(&f)?;
    let (repo, branch) = (&f.meta.repo, &f.meta.branch);
    let base = f.meta.base_branch.as_deref().ok_or_else(|| format!("{name} was made from a detached HEAD: merge {branch} by hand"))?;
    if current_branch(repo).as_deref() != Some(base) {
        return Err(format!("check out {base} in {} first: {name} merges into it", repo.display()));
    }
    // a merge resolved to "ours" leaves a clean status
    for (head, what) in [("MERGE_HEAD", "merge"), ("CHERRY_PICK_HEAD", "cherry-pick"), ("REVERT_HEAD", "revert")] {
        if git_ok(repo, &["rev-parse", "-q", "--verify", head]) {
            return Err(format!("a {what} is in progress in {}: finish or abort it first", repo.display()));
        }
    }
    let dirty = status(repo, false)?.len();
    if dirty > 0 {
        return Err(format!("{} has {dirty} uncommitted or untracked file(s): commit or stash them first", repo.display()));
    }
    if current_branch(&f.path).as_deref() != Some(branch) {
        return Err(format!("the worktree {name} is not on {branch} any more: merge it by hand ({})", f.path.display()));
    }
    let pending = status(&f.path, false)?.len();
    if pending > 0 {
        let Some(message) = commit else {
            return Err(format!("{name} has {pending} uncommitted file(s): pass --commit \"<message>\" to commit them first"));
        };
        git(&f.path, &["add", "-A"])?;
        git(&f.path, &["commit", "-q", "-m", message])?;
    }
    let target = format!("refs/heads/{branch}");
    if is_ancestor(repo, &target, "HEAD") {
        return Ok(format!("nothing to merge: {base} already has everything of {branch}"));
    }
    // worked out away from the checkout first: a conflict never touches it
    let args = ["merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", "HEAD", &target];
    let o = git_raw(repo, &args)?;
    let mut merged = names(&o.stdout).into_iter();
    let tree = match (o.status.code(), merged.next()) {
        (Some(0), Some(t)) => t.display().to_string(),
        (Some(1), Some(_)) => {
            let files: Vec<String> = merged.map(|p| p.display().to_string()).collect();
            return Err(format!(
                "conflicts in {}: nothing was merged, {} is as before. Merge {branch} by hand, or merge {base} into it in {}",
                files.join(", "),
                repo.display(),
                f.path.display()
            ));
        }
        _ => return Err(format!("{} (git 2.38 or later is needed)", failure(&args, &o))),
    };
    if let Some(p) = in_the_way(repo, &tree)? {
        return Err(format!("{} in {} is not tracked by git and the merge would overwrite it: move it first", p.display(), repo.display()));
    }
    let message = format!("Merge branch '{branch}' into {base}");
    let args = ["merge", "--no-ff", "-m", &message, branch.as_str()];
    let o = git_raw(repo, &args)?;
    if !o.status.success() {
        // this call's own: there was none before
        if git_ok(repo, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]) {
            git(repo, &["merge", "--abort"])?;
        }
        return Err(failure(&args, &o));
    }
    Ok(format!("merged {branch} into {base} · `miso worktree remove {name}` when you are done with it"))
}

/// Removes a worktree and its branch. Without `force`, only when nothing would be lost.
pub fn remove(home: &Path, cwd: &Path, name: &str, force: bool) -> Result<String, String> {
    let f = find(home, cwd, name)?;
    let _lock = lock(&f.dir)?;
    let _idle = idle(&f.dir, name)?;
    let (repo, branch, m) = (&f.meta.repo, &f.meta.branch, &f.meta);
    let here = f.path.is_dir();
    let base = base_ref(m);
    let tip = commit_of(repo, &format!("refs/heads/{branch}")).ok();
    let head = if here { commit_of(&f.path, "HEAD").ok() } else { None };
    let mut notes = vec![];
    if here {
        let entries = status(&f.path, true)?;
        let pending = entries.iter().filter(|(xy, _)| xy != "!!").count();
        if !force && pending > 0 {
            return Err(format!("{name} has {pending} uncommitted or untracked file(s): commit them, or remove with --force"));
        }
        let changed = m.copied.iter().find(|(p, _)| f.path.join(p).is_file() && !copy_unchanged(m, &f.path, p));
        if let (false, Some((p, _))) = (force, changed) {
            return Err(format!("{} was changed in {name} (copied by {INCLUDE}): save it, or remove with --force", p.display()));
        }
        let ignored = entries.iter().filter(|(xy, p)| xy == "!!" && !copy_unchanged(m, &f.path, p)).count();
        if ignored > 0 {
            notes.push(format!("{ignored} git-ignored file(s) went with the folder"));
        }
    }
    if !force && [&head, &tip].into_iter().flatten().any(|c| !is_ancestor(repo, c, &base)) {
        let into = m.base_branch.as_deref().unwrap_or("its base commit");
        return Err(format!("{name} has commits that are not in {into}: merge them, or remove with --force"));
    }
    if force {
        for c in [&head, &tip].into_iter().flatten().filter(|c| !is_ancestor(repo, c, &base)) {
            let lost = format!("unmerged commits were at {c} (`git branch <name> {c}` brings them back)");
            if !notes.contains(&lost) {
                notes.push(lost);
            }
        }
    }
    // git checks again, and refuses a worktree the user locked
    let mut args: Vec<&OsStr> = vec![OsStr::new("worktree"), OsStr::new("remove")];
    if force {
        args.push(OsStr::new("--force"));
    }
    args.push(f.path.as_os_str());
    let listed = git(repo, &["worktree", "list", "--porcelain"])?;
    let registered = listed.lines().any(|l| l.strip_prefix("worktree ").is_some_and(|p| Path::new(p) == f.path));
    if here || registered {
        git(repo, &args)?;
    }
    if tip.is_some() && !git_ok(repo, &["branch", "-D", branch]) {
        notes.push(format!("the branch {branch} is checked out elsewhere and was kept"));
    }
    std::fs::remove_file(meta_file(&f.dir, name)).map_err(|e| format!("cannot forget {name}: {e}"))?;
    let mut out = format!("removed worktree {name}");
    for n in notes {
        out.push_str(&format!("\n  {n}"));
    }
    Ok(out)
}

/// What a pull request of the worktree would push and where, after the checks.
pub fn pr_plan(home: &Path, cwd: &Path, name: &str) -> Result<Pr, String> {
    let f = find(home, cwd, name)?;
    present(&f)?;
    let (repo, branch) = (&f.meta.repo, f.meta.branch.clone());
    let base = f.meta.base_branch.clone().ok_or_else(|| format!("{name} was made from a detached HEAD: open the request by hand"))?;
    if current_branch(&f.path).as_deref() != Some(&branch) {
        return Err(format!("the worktree {name} is not on {branch} any more: open the request by hand"));
    }
    let pending = status(&f.path, false)?.len();
    if pending > 0 {
        return Err(format!(
            "{name} has {pending} uncommitted file(s) that would not be in the request: commit them in {}",
            f.path.display()
        ));
    }
    if is_ancestor(repo, &format!("refs/heads/{branch}"), &base_ref(&f.meta)) {
        return Err(format!("{branch} has no commit that {base} lacks"));
    }
    let remotes: Vec<String> = git(repo, &["remote"])?.lines().map(String::from).collect();
    let remote = git(repo, &["config", "--get", &format!("branch.{base}.remote")])
        .ok()
        .filter(|r| remotes.contains(r))
        .or_else(|| remotes.iter().find(|r| *r == "origin").cloned())
        .or_else(|| (remotes.len() == 1).then(|| remotes[0].clone()))
        .ok_or("no remote to push to (add one named origin)")?;
    Ok(Pr { remote, branch, base, path: f.path })
}

/// Pushes the branch, then `gh pr create <extra>` (its output goes to the terminal).
pub fn pr_run(pr: &Pr, extra: &[&str]) -> Result<(), String> {
    git(&pr.path, &["push", "-u", &pr.remote, &pr.branch])?;
    let status = Command::new("gh")
        .args(["pr", "create", "--head", &pr.branch, "--base", &pr.base])
        .args(extra)
        .current_dir(&pr.path)
        .status()
        .map_err(|e| format!("cannot run gh: {e} ({} is pushed to {})", pr.branch, pr.remote))?;
    if !status.success() {
        return Err(format!("gh pr create failed ({status}); {} is already pushed to {}", pr.branch, pr.remote));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Env {
        dir: PathBuf,
        repo: PathBuf,
        home: PathBuf,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn run(dir: &Path, args: &[&str]) {
        git(dir, args).unwrap();
    }

    fn put(dir: &Path, rel: &str, body: &str) {
        std::fs::create_dir_all(dir.join(rel).parent().unwrap()).unwrap();
        std::fs::write(dir.join(rel), body).unwrap();
    }

    fn env(tag: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("miso-wt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        let dir = dir.canonicalize().unwrap();
        let (repo, home) = (dir.join("repo"), dir.join("state/worktrees"));
        run(&repo, &["init", "-q", "-b", "main"]);
        for (k, v) in [("user.name", "t"), ("user.email", "t@t"), ("commit.gpgsign", "false"), ("core.hooksPath", "/dev/null")] {
            run(&repo, &["config", k, v]);
        }
        put(&repo, "a.txt", "one\n");
        put(&repo, "sub/b.txt", "b\n");
        put(&repo, ".gitignore", ".env*\nsecrets/\nlink\ntarget/\n");
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "init"]);
        Env { dir, repo, home }
    }

    #[test]
    fn names_are_validated() {
        for ok in ["a", "fix-1", "v1.2_x"] {
            assert!(valid_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-x", ".x", "a..b", "a/b", "a b", "x.lock", "x.", "é"] {
            assert!(valid_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn it_is_made_from_head_in_the_same_subfolder_with_the_included_files_only() {
        let e = env("create");
        put(&e.repo, "a.txt", "dirty\n");
        put(&e.repo, "new.txt", "new\n");
        put(&e.repo, ".env", "KEY=1\n");
        put(&e.repo, ".env.local", "KEY=2\n");
        put(&e.repo, "secrets/k", "s\n");
        put(&e.repo, "secrets/other", "s\n");
        put(&e.dir, "outside", "no\n");
        std::os::unix::fs::symlink(e.dir.join("outside"), e.repo.join("link")).unwrap();
        std::os::unix::fs::symlink(&e.dir, e.repo.join("secrets/out")).unwrap();
        put(&e.repo, INCLUDE, "# c\n.env*\nsecrets/k\nsecrets/out/outside\nlink\n../outside\nnew.txt\na.txt\n");
        let w = open(&e.home, &e.repo.join("sub"), Some("one"), None).unwrap();
        assert!(w.created && w.branch == "miso/one");
        assert!(w.path.starts_with(&e.home) && w.cwd == w.path.join("sub"));
        assert_eq!(w.uncommitted, 3, "a.txt, new.txt, .worktreeinclude");
        assert_eq!(std::fs::read_to_string(w.path.join("a.txt")).unwrap(), "one\n");
        for (f, there) in [(".env", true), (".env.local", true), ("secrets/k", true), ("secrets/other", false)] {
            assert_eq!(w.path.join(f).exists(), there, "{f}");
        }
        assert!(!w.path.join("link").exists() && !w.path.join("secrets/out").exists() && !w.path.join("new.txt").exists());
        // the same name reopens it; from inside it, the repository is still the user's
        let again = open(&e.home, &w.cwd, Some("one"), None).unwrap();
        assert!(!again.created && again.cwd == w.cwd);
        assert_eq!(list(&e.home, &w.path).unwrap().len(), 1);
        assert_eq!(origin(&e.home, &w.cwd), Some(e.repo.join("sub")));
        // a changed copy is work
        put(&w.path, ".env", "KEY=changed\n");
        assert!(remove(&e.home, &e.repo, "one", false).unwrap_err().contains(".env"));
        put(&w.path, ".env", "KEY=1\n");
        remove(&e.home, &e.repo, "one", false).unwrap();
        assert!(removed(&e.home, &w.cwd));
        assert_eq!(revive(&e.home, w.cwd.clone()), e.repo.join("sub"));
    }

    #[test]
    fn a_file_the_worktree_would_not_ignore_is_not_copied() {
        let e = env("unignored");
        put(&e.repo, ".gitignore", ".env*\nlocal.key\n");
        put(&e.repo, "local.key", "secret\n");
        put(&e.repo, INCLUDE, "local.key\n");
        let w = open(&e.home, &e.repo, None, None).unwrap();
        assert!(!w.path.join("local.key").exists());
        assert!(w.skipped[0].contains("local.key"), "{:?}", w.skipped);
    }

    #[test]
    fn a_name_that_miso_did_not_make_is_never_touched() {
        let e = env("foreign");
        run(&e.repo, &["branch", "miso/mine"]);
        assert!(open(&e.home, &e.repo, Some("mine"), None).unwrap_err().contains("not made by Miso"));
        let other = e.dir.join("other");
        run(&e.repo, &["worktree", "add", "-q", "-b", "other", other.to_str().unwrap()]);
        assert!(remove(&e.home, &e.repo, "other", true).is_err());
        assert!(other.is_dir());
        assert!(open(&e.home, &e.dir, None, None).unwrap_err().contains("not in a git repository"));
    }

    #[test]
    fn removal_refuses_to_lose_work() {
        let e = env("remove");
        let w = open(&e.home, &e.repo, Some("w"), None).unwrap();
        put(&w.path, "new.txt", "n\n");
        assert!(remove(&e.home, &e.repo, "w", false).unwrap_err().contains("uncommitted"));
        run(&w.path, &["add", "."]);
        run(&w.path, &["commit", "-qm", "work"]);
        assert!(remove(&e.home, &e.repo, "w", false).unwrap_err().contains("not in main"));
        // also from a detached HEAD the branch does not know about
        run(&w.path, &["checkout", "-q", "--detach", "main"]);
        assert!(remove(&e.home, &e.repo, "w", false).is_err());
        let out = remove(&e.home, &e.repo, "w", true).unwrap();
        assert!(out.contains("unmerged commits were at"), "{out}");
        assert!(!w.path.exists() && commit_of(&e.repo, "refs/heads/miso/w").is_err());
        // a folder deleted by hand can still be forgotten
        let w = open(&e.home, &e.repo, Some("gone"), None).unwrap();
        std::fs::remove_dir_all(&w.path).unwrap();
        assert!(open(&e.home, &e.repo, Some("gone"), None).unwrap_err().contains("gone"));
        remove(&e.home, &e.repo, "gone", false).unwrap();
        assert!(open(&e.home, &e.repo, Some("gone"), None).unwrap().created);
    }

    #[test]
    fn diff_shows_commits_edits_and_new_files_and_merge_brings_them_back() {
        let e = env("merge");
        let w = open(&e.home, &e.repo, Some("m"), None).unwrap();
        put(&w.path, "c.txt", "committed\n");
        run(&w.path, &["add", "."]);
        run(&w.path, &["commit", "-qm", "c"]);
        put(&w.path, "a.txt", "edited\n");
        put(&w.path, "new.txt", "untracked\n");
        let d = String::from_utf8(diff(&e.home, &e.repo, "m", false).unwrap()).unwrap();
        assert!(d.contains("+committed") && d.contains("+edited") && d.contains("+untracked"), "{d}");
        assert!(merge(&e.home, &e.repo, "m", None).unwrap_err().contains("--commit"));
        put(&e.repo, "dirty", "x\n");
        assert!(merge(&e.home, &e.repo, "m", Some("rest")).unwrap_err().contains("commit or stash"));
        std::fs::remove_file(e.repo.join("dirty")).unwrap();
        run(&e.repo, &["checkout", "-q", "-b", "elsewhere"]);
        assert!(merge(&e.home, &e.repo, "m", Some("rest")).unwrap_err().contains("check out main"));
        run(&e.repo, &["checkout", "-q", "main"]);
        merge(&e.home, &e.repo, "m", Some("rest")).unwrap();
        assert_eq!(std::fs::read_to_string(e.repo.join("new.txt")).unwrap(), "untracked\n");
        assert_eq!(git(&e.repo, &["rev-list", "--count", "--merges", "HEAD"]).unwrap(), "1");
        assert!(merge(&e.home, &e.repo, "m", None).unwrap().contains("nothing to merge"));
        remove(&e.home, &e.repo, "m", false).unwrap();
        assert!(list(&e.home, &e.repo).unwrap().is_empty());
    }

    #[test]
    fn a_conflict_is_aborted_and_an_ignored_file_is_not_overwritten() {
        let e = env("conflict");
        let w = open(&e.home, &e.repo, Some("c"), None).unwrap();
        put(&w.path, "a.txt", "theirs\n");
        put(&e.repo, "a.txt", "ours\n");
        run(&e.repo, &["commit", "-qam", "ours"]);
        let before = commit_of(&e.repo, "HEAD").unwrap();
        let err = merge(&e.home, &e.repo, "c", Some("theirs")).unwrap_err();
        assert!(err.contains("conflicts in a.txt") && err.contains("nothing was merged"), "{err}");
        assert_eq!(commit_of(&e.repo, "HEAD").unwrap(), before);
        assert!(status(&e.repo, false).unwrap().is_empty());

        let w = open(&e.home, &e.repo, Some("i"), None).unwrap();
        put(&w.path, ".env", "from the agent\n");
        run(&w.path, &["add", "-f", ".env"]);
        put(&e.repo, ".env", "the user's\n");
        assert!(merge(&e.home, &e.repo, "i", Some("env")).unwrap_err().contains("overwrite"));
        assert_eq!(std::fs::read_to_string(e.repo.join(".env")).unwrap(), "the user's\n");
    }

    #[test]
    fn a_merge_never_touches_what_git_does_not_track() {
        let e = env("ignored");
        // tracked at the base and edited on the branch, untracked since and holding the user's secrets
        put(&e.repo, "secret.env", "A=template\n");
        run(&e.repo, &["add", "-f", "secret.env"]);
        run(&e.repo, &["commit", "-qm", "template"]);
        let w = open(&e.home, &e.repo, Some("s"), None).unwrap();
        put(&w.path, "secret.env", "A=changed\n");
        run(&e.repo, &["rm", "-q", "--cached", "secret.env"]);
        put(&e.repo, ".git/info/exclude", "secret.env\ndata\n");
        run(&e.repo, &["commit", "-qm", "untrack"]);
        put(&e.repo, "secret.env", "A=mine\n");
        assert!(status(&e.repo, false).unwrap().is_empty());
        assert!(merge(&e.home, &e.repo, "s", Some("edit")).is_err());
        assert_eq!(std::fs::read_to_string(e.repo.join("secret.env")).unwrap(), "A=mine\n");

        // an ignored file, then an ignored link, where the branch has a folder
        let w = open(&e.home, &e.repo, Some("d"), None).unwrap();
        put(&w.path, "data/x", "x\n");
        run(&w.path, &["add", "-f", "data/x"]);
        put(&e.repo, "data", "the user's\n");
        assert!(merge(&e.home, &e.repo, "d", Some("data")).unwrap_err().contains("overwrite"));
        assert_eq!(std::fs::read_to_string(e.repo.join("data")).unwrap(), "the user's\n");
        std::fs::remove_file(e.repo.join("data")).unwrap();
        std::fs::create_dir(e.dir.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(e.dir.join("elsewhere"), e.repo.join("data")).unwrap();
        assert!(merge(&e.home, &e.repo, "d", None).unwrap_err().contains("overwrite"));
        assert!(e.repo.join("data").symlink_metadata().unwrap().is_symlink());
        std::fs::remove_file(e.repo.join("data")).unwrap();
        merge(&e.home, &e.repo, "d", None).unwrap();
        assert!(e.repo.join("data/x").is_file());
    }

    #[test]
    fn a_merge_the_user_has_in_progress_is_left_alone() {
        let e = env("progress");
        let base = current_branch(&e.repo).unwrap();
        run(&e.repo, &["checkout", "-qb", "side"]);
        put(&e.repo, "a.txt", "side\n");
        run(&e.repo, &["commit", "-qam", "side"]);
        run(&e.repo, &["checkout", "-q", &base]);
        let w = open(&e.home, &e.repo, Some("p"), None).unwrap();
        put(&w.path, "new.txt", "n\n");
        run(&e.repo, &["merge", "-q", "--no-ff", "--no-commit", "-s", "ours", "side"]);
        assert!(status(&e.repo, false).unwrap().is_empty());
        assert!(merge(&e.home, &e.repo, "p", Some("n")).unwrap_err().contains("in progress"));
        assert!(git_ok(&e.repo, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]));
    }

    #[test]
    fn a_worktree_an_agent_works_in_is_neither_removed_nor_merged() {
        let e = env("busy");
        let w = open(&e.home, &e.repo, Some("b"), None).unwrap();
        let held = (hold(&e.home, &w.cwd).unwrap().unwrap(), hold(&e.home, &w.cwd).unwrap().unwrap());
        assert!(remove(&e.home, &e.repo, "b", true).unwrap_err().contains("working in b"));
        assert!(merge(&e.home, &e.repo, "b", None).unwrap_err().contains("working in b"));
        drop(held);
        remove(&e.home, &e.repo, "b", false).unwrap();
        assert!(hold(&e.home, &w.cwd).is_err(), "gone");
        assert!(hold(&e.home, &e.repo).unwrap().is_none());
    }

    #[test]
    fn cleanup_only_takes_an_untouched_worktree_of_that_thread() {
        let e = env("cleanup");
        put(&e.repo, ".env", "K\n");
        put(&e.repo, INCLUDE, ".env\n");
        let gone = |w: &Opened, thread: &str| {
            cleanup(&e.home, &w.cwd, thread);
            !w.path.exists()
        };
        let w = open(&e.home, &e.repo, None, Some("t1")).unwrap();
        assert!(!gone(&w, "t2"), "another thread's");
        assert!(gone(&w, "t1"));
        assert!(commit_of(&e.repo, &format!("refs/heads/{}", w.branch)).is_err());
        let w = open(&e.home, &e.repo, None, Some("t")).unwrap();
        put(&w.path, "n", "n\n");
        assert!(!gone(&w, "t"), "a new file");
        let w = open(&e.home, &e.repo, None, Some("t")).unwrap();
        put(&w.path, "target/x", "x\n");
        assert!(!gone(&w, "t"), "an ignored file that was not copied");
        let w = open(&e.home, &e.repo, None, Some("t")).unwrap();
        run(&w.path, &["commit", "-qm", "c", "--allow-empty"]);
        assert!(!gone(&w, "t"), "a commit");
        let w = open(&e.home, &e.repo, None, Some("t")).unwrap();
        open(&e.home, &e.repo, Some(&w.name), None).unwrap();
        assert!(!gone(&w, "t"), "reopened by name");
        let w = open(&e.home, &e.repo, Some("named"), None).unwrap();
        assert!(!gone(&w, "t"), "named");
    }

    #[test]
    fn a_thread_gets_its_own_worktree_except_in_a_named_one_or_outside_git() {
        let e = env("thread");
        let (a, note) = for_thread(&e.home, &e.repo, "t1");
        assert!(a.starts_with(&e.home) && note.unwrap().contains("miso/"));
        let (b, _) = for_thread(&e.home, &a, "t2");
        assert!(b.starts_with(&e.home) && b != a, "a /new from the first one's folder");
        let named = open(&e.home, &e.repo, Some("n"), None).unwrap();
        assert_eq!(for_thread(&e.home, &named.path, "t3"), (named.path.clone(), None));
        assert_eq!(for_thread(&e.home, &e.dir, "t4"), (e.dir.clone(), None));
    }

    #[test]
    fn two_at_once_do_not_collide() {
        let e = env("race");
        let made: Vec<Opened> = std::thread::scope(|s| {
            let jobs: Vec<_> = (0..6).map(|_| s.spawn(|| open(&e.home, &e.repo, None, None).unwrap())).collect();
            jobs.into_iter().map(|j| j.join().unwrap()).collect()
        });
        let distinct: std::collections::HashSet<_> = made.iter().map(|w| w.name.clone()).collect();
        assert_eq!(distinct.len(), 6);
        std::thread::scope(|s| {
            let jobs: Vec<_> = (0..4).map(|_| s.spawn(|| open(&e.home, &e.repo, Some("same"), None).unwrap().created)).collect();
            assert_eq!(jobs.into_iter().filter_map(|j| j.join().ok()).filter(|c| *c).count(), 1);
        });
    }
}
