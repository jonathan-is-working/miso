//! A conversation in its own git worktree (`chat.worktree`, `miso --worktree`, `/worktree`).
//!
//! The worktree lives under `<state>/worktrees/<project>/<id>` on the branch `miso/<id>`, cut
//! from the project's HEAD. Agents, `!` commands, snapshots and the saved `cwd` all use it, so
//! the main tree is left alone. Nothing is ever deleted on its own: `/worktree remove` is
//! explicit and refuses to lose work. Git is always called with an explicit argv.

use super::*;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

/// What `run` prints after the terminal is restored (the worktree still holds changes).
static QUIT_NOTE: Mutex<Option<String>> = Mutex::new(None);

pub fn take_quit_note() -> Option<String> {
    QUIT_NOTE.lock().ok().and_then(|mut g| g.take())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Wt {
    /// top of the worktree
    pub root: PathBuf,
    /// where agents run: `root`, or the same sub-folder as the launch folder in the main tree
    pub dir: PathBuf,
    pub branch: String,
    /// top of the main work tree
    pub main: PathBuf,
    /// commit the branch was cut from
    pub base: String,
}

fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    run_as(dir, args, false)
}

/// `ident`: give git an author when none is configured (commits, merges).
fn run_as(dir: &Path, args: &[&str], ident: bool) -> Result<String, String> {
    let mut c = Command::new("git");
    c.args(args).current_dir(dir).env("GIT_TERMINAL_PROMPT", "0");
    if ident {
        let set = Command::new("git")
            .args(["config", "user.email"])
            .current_dir(dir)
            .output()
            .map(|o| o.status.success() && !o.stdout.trim_ascii().is_empty())
            .unwrap_or(false);
        if !set {
            c.env("GIT_AUTHOR_NAME", "miso")
                .env("GIT_AUTHOR_EMAIL", "miso@localhost")
                .env("GIT_COMMITTER_NAME", "miso")
                .env("GIT_COMMITTER_EMAIL", "miso@localhost");
        }
    }
    let o = c.output().map_err(|e| e.to_string())?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
        Err(if err.is_empty() { String::from_utf8_lossy(&o.stdout).trim().to_string() } else { err })
    }
}

pub fn worktrees_dir() -> PathBuf {
    sessions::default_dir().join("worktrees")
}

/// Short, stable folder name of a project: its name plus a hash of its path.
fn project_slug(top: &Path) -> String {
    let name: String = top
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in top.to_string_lossy().bytes() {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{}-{:06x}", if name.is_empty() { "project" } else { &name }, h & 0xff_ffff)
}

fn short_id(id: &str) -> String {
    let n = id.chars().count();
    id.chars().skip(n.saturating_sub(8)).collect()
}

/// `git worktree add -b miso/<id> <base>/<project>/<id> HEAD` for the repository holding `cwd`.
pub fn create(cwd: &Path, base: &Path, id: &str) -> Result<Wt, String> {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let top = PathBuf::from(run(&cwd, &["rev-parse", "--show-toplevel"]).map_err(|_| "not a git repository".to_string())?);
    let head = run(&top, &["rev-parse", "--verify", "HEAD"]).map_err(|_| "the repository has no commit yet".to_string())?;
    let short = short_id(id);
    let branch = format!("miso/{short}");
    let root = base.join(project_slug(&top)).join(&short);
    if let Some(p) = root.parent() {
        std::fs::create_dir_all(p).map_err(|e| format!("cannot create {}: {e}", p.display()))?;
    }
    run(&top, &["worktree", "add", "-b", &branch, &root.to_string_lossy(), "HEAD"])?;
    let _ = run(&top, &["config", &format!("branch.{branch}.misobase"), &head]);
    let rel = cwd.strip_prefix(&top).map(Path::to_path_buf).unwrap_or_default();
    let dir = if root.join(&rel).is_dir() { root.join(&rel) } else { root.clone() };
    Ok(Wt { root, dir, branch, main: top, base: head })
}

/// Where the unmerged work of a worktree is, when it has any.
pub fn changes_note(w: &Wt) -> Option<String> {
    has_changes(w).then(|| {
        format!(
            "miso: this conversation's changes are in the worktree {} (branch {}); /worktree merge, or git merge {} in {}",
            w.dir.display(),
            w.branch,
            w.branch,
            w.main.display()
        )
    })
}

/// The worktree miso made at `dir` (None for any other folder).
pub fn open(dir: &Path) -> Option<Wt> {
    let canon = dir.canonicalize().ok()?;
    let root = PathBuf::from(run(&canon, &["rev-parse", "--show-toplevel"]).ok()?);
    let branch = run(&root, &["symbolic-ref", "--short", "HEAD"]).ok().filter(|b| b.starts_with("miso/"))?;
    let list = run(&root, &["worktree", "list", "--porcelain"]).ok()?;
    let main = PathBuf::from(list.lines().find_map(|l| l.strip_prefix("worktree "))?);
    if main == root {
        return None;
    }
    let base = run(&root, &["config", "--get", &format!("branch.{branch}.misobase")])
        .or_else(|_| run(&main, &["merge-base", &branch, "HEAD"]))
        .ok()?;
    Some(Wt { root, dir: canon, branch, main, base })
}

/// Where a saved conversation reopens.
#[derive(Debug, PartialEq)]
pub enum Reopen {
    /// the launch folder (or any folder that is not a miso worktree)
    Here,
    Worktree(PathBuf),
    /// it was in a worktree that no longer exists
    Missing(PathBuf),
}

/// `p` with its symlinks resolved as far as it exists (a removed worktree has no path to resolve:
/// its nearest existing parent is, the rest is kept as written).
fn resolved(p: &Path) -> PathBuf {
    resolved_in(p, 0)
}

fn resolved_in(p: &Path, depth: u32) -> PathBuf {
    let mut rest = vec![];
    let mut cur = p;
    loop {
        if let Ok(c) = cur.canonicalize() {
            return rest.iter().rev().fold(c, |acc, part| acc.join(part));
        }
        // a symlink whose target is gone: follow it by hand
        if let (Ok(t), true) = (std::fs::read_link(cur), depth < 8) {
            let t = if t.is_absolute() { t } else { cur.parent().unwrap_or(Path::new("/")).join(t) };
            return rest.iter().rev().fold(resolved_in(&t, depth + 1), |acc, part| acc.join(part));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return p.to_path_buf(),
        }
    }
}

pub fn reopen(saved_cwd: &str, here: &Path, worktrees: &Path) -> Reopen {
    let s = Path::new(saved_cwd);
    // `open` records canonical paths: compare canonical paths, whatever the state folder's symlinks
    let (rs, rh, rw) = (resolved(s), resolved(here), resolved(worktrees));
    if s == here || rs == rh || !(s.starts_with(worktrees) || rs.starts_with(&rw)) {
        Reopen::Here
    } else if s.is_dir() && open(s).is_some() {
        Reopen::Worktree(rs)
    } else {
        // it was a miso worktree path, gone or no longer a worktree: never the main tree silently
        Reopen::Missing(s.to_path_buf())
    }
}

pub fn dirty(dir: &Path) -> Result<bool, String> {
    run(dir, &["status", "--porcelain"]).map(|s| !s.is_empty())
}

fn count(dir: &Path, args: &[&str]) -> usize {
    run(dir, args).ok().and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// Commits on the branch since it was cut.
pub fn ahead(w: &Wt) -> usize {
    count(&w.root, &["rev-list", "--count", &format!("{}..HEAD", w.base)])
}

/// Commits of the branch that the main tree's HEAD does not have.
pub fn unmerged(w: &Wt) -> usize {
    count(&w.main, &["rev-list", "--count", &w.branch, "--not", "HEAD"])
}

pub fn has_changes(w: &Wt) -> bool {
    dirty(&w.root).unwrap_or(false) || ahead(w) > 0
}

/// `git diff --stat` against the base commit, plus the untracked files.
pub fn stat(w: &Wt) -> String {
    let mut s = run(&w.root, &["diff", "--stat", &w.base]).unwrap_or_default();
    let untracked = run(&w.root, &["ls-files", "--others", "--exclude-standard"]).unwrap_or_default();
    let n = untracked.lines().count();
    if n > 0 {
        if !s.is_empty() {
            s.push('\n');
        }
        s.push_str(&format!("{n} untracked file(s): {}", adapters::short(&untracked.lines().take(5).collect::<Vec<_>>().join(", "), 150)));
    }
    s
}

pub fn commit_all(w: &Wt) -> Result<(), String> {
    run(&w.root, &["add", "-A"])?;
    run_as(&w.root, &["commit", "-q", "-m", &format!("miso: changes of conversation {}", w.branch.trim_start_matches("miso/"))], true)
        .map(|_| ())
}

/// `git merge --no-ff` of the branch into the main tree, which must be clean. A conflict is
/// aborted and reported.
pub fn merge(w: &Wt, commit: bool) -> Result<String, String> {
    if dirty(&w.root)? {
        if !commit {
            return Err("the worktree has uncommitted changes: commit them there, or /worktree merge --commit".into());
        }
        commit_all(w)?;
    }
    if dirty(&w.main)? {
        return Err("the main tree has uncommitted changes: commit or stash them first".into());
    }
    if unmerged(w) == 0 {
        return Ok("nothing to merge: the branch has no commit the main tree lacks".into());
    }
    match run_as(&w.main, &["merge", "--no-ff", "-m", &format!("Merge {}", w.branch), &w.branch], true) {
        Ok(_) => Ok(format!("merged {} into the main tree", w.branch)),
        Err(e) => {
            let files = run(&w.main, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
            let _ = run(&w.main, &["merge", "--abort"]);
            let files = files.lines().collect::<Vec<_>>().join(", ");
            Err(format!(
                "conflict{}: merge aborted, the main tree is untouched ({})",
                if files.is_empty() { String::new() } else { format!(" in {files}") },
                adapters::short(e.lines().next().unwrap_or(""), 120)
            ))
        }
    }
}

/// `git worktree remove`; refused when it holds uncommitted or unmerged work unless `force`.
/// The branch is kept.
pub fn remove(w: &Wt, force: bool) -> Result<String, String> {
    if !force {
        if dirty(&w.root)? {
            return Err("the worktree has uncommitted changes (/worktree remove --force discards them)".into());
        }
        let n = unmerged(w);
        if n > 0 {
            return Err(format!("{} has {n} commit(s) not merged (/worktree merge, or /worktree remove --force)", w.branch));
        }
    }
    let root = w.root.to_string_lossy().to_string();
    let args: Vec<&str> = if force { vec!["worktree", "remove", "--force", &root] } else { vec!["worktree", "remove", &root] };
    run(&w.main, &args)?;
    Ok(format!("worktree removed; branch {} kept (git branch -d {} when done)", w.branch, w.branch))
}

pub(super) fn ask_lines(sel: usize, w: usize) -> Vec<Line<'static>> {
    let mut out = vec![
        Line::styled(truncate_w(" Agents work on a copy of the project on a branch miso/…; your files stay as they are.", w), dim()),
        Line::raw(""),
    ];
    for (k, o) in ["Yes, use a git worktree", "No, work in the project folder"].iter().enumerate() {
        let (mark, st) = if k == sel {
            ("›", Style::default().fg(th::accent()).add_modifier(Modifier::BOLD))
        } else {
            (" ", Style::default().fg(th::text()))
        };
        out.push(Line::styled(format!(" {mark} {}. {o}", k + 1), st));
    }
    out.push(Line::styled(" ↑↓ choose · Enter confirm · y n · Esc no", dim()));
    out
}

impl Chat {
    /// Folder of the conversation: its worktree, else the launch folder.
    pub(super) fn cwd(&self, env: &Env) -> PathBuf {
        self.work.as_ref().map(|w| w.dir.clone()).unwrap_or_else(|| env.cwd.clone())
    }

    /// Switch to (or leave) a worktree: everything that depends on the folder follows.
    pub(super) fn set_work(&mut self, env: &Env, wt: Option<Wt>) {
        self.work = wt;
        let dir = self.cwd(env);
        self.root = dir.display().to_string();
        self.files = FileIndex::new(&dir);
        self.branch = git_branch(&dir);
    }

    /// A new conversation begins: create the worktree, ask, or do nothing, as configured.
    pub(super) fn worktree_start(&mut self, env: &Env) {
        match if env.worktree { "always" } else { env.cfg.chat.worktree.as_str() } {
            "always" => self.worktree_on(env),
            "ask" => self.wt_pending = true,
            _ => {}
        }
    }

    fn note(&mut self, text: String, ok: bool) {
        let st = if ok { Style::default().fg(th::ok()) } else { Style::default().fg(th::due()) };
        let w = self.w();
        self.info(wrap_line(&format!("  {text}"), w, st));
    }

    pub(super) fn worktree_on(&mut self, env: &Env) {
        if self.work.is_some() {
            return self.note("this conversation already has a worktree".into(), false);
        }
        let id = self.chat_id.get_or_insert_with(store::new_id).clone();
        match create(&env.cwd, &worktrees_dir(), &id) {
            Ok(wt) => {
                let mut l =
                    vec![Line::styled(format!("  worktree {} · branch {}", tilde(&wt.dir), wt.branch), Style::default().fg(th::ok()))];
                if dirty(&wt.main).unwrap_or(false) {
                    l.push(Line::styled(
                        "  the main tree has uncommitted changes: they are not in the worktree",
                        Style::default().fg(th::warn()),
                    ));
                }
                self.set_work(env, Some(wt));
                self.info(l);
            }
            Err(e) if e == "not a git repository" => {
                self.chat_id = None;
                self.info(vec![Line::styled("  not a git repository: no worktree, working in place", dim())]);
            }
            Err(e) => {
                self.chat_id = None;
                self.note(format!("cannot create the worktree ({e}): working in place"), false);
            }
        }
    }

    pub(super) fn wt_key(&mut self, k: &KeyEvent, env: &Env) {
        let Some(sel) = self.wt_ask else { return };
        let choice = match k.code {
            KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('j') | KeyCode::Char('k') => {
                self.wt_ask = Some(1 - sel);
                return;
            }
            KeyCode::Enter => sel,
            KeyCode::Char('1') | KeyCode::Char('y') => 0,
            KeyCode::Char('2') | KeyCode::Char('n') | KeyCode::Esc => 1,
            _ => return,
        };
        self.wt_ask = None;
        if choice == 0 {
            self.worktree_on(env);
        }
    }

    /// `/worktree [merge [--commit] | remove [--force] | path | on]`.
    pub(super) fn worktree_cmd(&mut self, env: &Env, arg: &str) {
        let mut words = arg.split_whitespace();
        let (sub, flag) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
        let Some(wt) = self.work.clone() else {
            if sub == "on" && self.entries.is_empty() {
                return self.worktree_on(env);
            }
            let hint = if self.entries.is_empty() { "/worktree on creates one" } else { "set chat.worktree or start miso --worktree" };
            return self.info(vec![Line::styled(format!("  this conversation runs in place ({hint})"), dim())]);
        };
        match sub {
            "" => {
                let mut l = vec![
                    kv("path", &wt.dir.display().to_string()),
                    kv("branch", &wt.branch),
                    kv("base", &wt.base.chars().take(10).collect::<String>()),
                    kv("main tree", &wt.main.display().to_string()),
                ];
                let n = ahead(&wt);
                if n > 0 {
                    l.push(kv("commits", &format!("{n} on the branch")));
                }
                let s = stat(&wt);
                if s.is_empty() {
                    l.push(Line::styled("  no change against the base commit", dim()));
                } else {
                    l.extend(s.lines().map(|x| Line::styled(format!("  {x}"), dim())));
                }
                l.push(Line::styled("  /worktree merge [--commit] · remove [--force] · path", dim()));
                self.info(l);
            }
            "path" => self.info(vec![Line::raw(format!("  {}", wt.dir.display()))]),
            "merge" => {
                if self.busy() {
                    self.flash = Some(("Wait for the reply to finish to merge.".into(), true));
                    return;
                }
                match merge(&wt, flag == "--commit") {
                    Ok(m) => self.note(m, true),
                    Err(e) => self.note(format!("/worktree merge: {e}"), false),
                }
            }
            "remove" => {
                if self.busy() {
                    self.flash = Some(("Wait for the reply to finish to remove the worktree.".into(), true));
                    return;
                }
                match remove(&wt, flag == "--force") {
                    Ok(m) => {
                        // native sessions belonged to the removed folder
                        self.sessions = [None, None, None, None];
                        self.set_work(env, None);
                        self.note(format!("{m}; back in {}", tilde(&env.cwd)), true);
                    }
                    Err(e) => self.note(format!("/worktree remove: {e}"), false),
                }
            }
            _ => self.note(format!("unknown /worktree option: {sub} (merge | remove | path)"), false),
        }
    }

    /// On quit: tell where unmerged work is.
    pub(super) fn record_quit_note(&self) {
        if let Some(n) = self.work.as_ref().and_then(changes_note) {
            if let Ok(mut g) = QUIT_NOTE.lock() {
                *g = Some(n);
            }
        }
    }

    /// Leaving the worktree behind (`/new`): same note, shown in the conversation.
    pub(super) fn note_changes_left(&mut self) {
        if let Some(n) = self.work.as_ref().and_then(changes_note) {
            self.note(n.replacen("miso: this", "the previous", 1), false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("miso-wt-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn repo(tag: &str) -> (PathBuf, PathBuf) {
        let base = tmp(tag);
        let r = base.join("proj");
        std::fs::create_dir_all(&r).unwrap();
        git(&r, &["init", "-q", "-b", "main"]);
        git(&r, &["config", "user.email", "t@t"]);
        git(&r, &["config", "user.name", "t"]);
        std::fs::write(r.join("a.txt"), "one\n").unwrap();
        git(&r, &["add", "."]);
        git(&r, &["commit", "-q", "-m", "init"]);
        (r, base.join("wts"))
    }

    #[test]
    fn creates_a_worktree_on_a_branch() {
        let (r, wts) = repo("create");
        let w = create(&r, &wts, "c19abcdef0123").unwrap();
        assert_eq!(w.branch, "miso/cdef0123");
        assert!(w.root.starts_with(&wts) && w.root.join("a.txt").is_file());
        assert_eq!(git(&w.root, &["symbolic-ref", "--short", "HEAD"]), w.branch);
        assert_eq!(w.base, git(&r, &["rev-parse", "HEAD"]));
        assert_eq!(open(&w.root).unwrap().main, r);
        assert!(open(&r).is_none());
        assert!(!has_changes(&w));
        std::fs::write(w.root.join("new.txt"), "x").unwrap();
        assert!(has_changes(&w) && stat(&w).contains("new.txt"));
    }

    #[test]
    fn not_a_repository_is_reported() {
        let d = tmp("norepo");
        assert_eq!(create(&d, &d.join("w"), "c1").unwrap_err(), "not a git repository");
    }

    #[test]
    fn a_worktree_with_changes_says_where_they_are() {
        let (r, wts) = repo("note");
        let w = create(&r, &wts, "c1cccc").unwrap();
        assert_eq!(changes_note(&w), None);
        std::fs::write(w.root.join("new.txt"), "x").unwrap();
        let n = changes_note(&w).unwrap();
        assert!(n.contains(&w.dir.display().to_string()) && n.contains(&w.branch), "{n}");
    }

    #[test]
    fn resume_finds_the_worktree_through_a_symlinked_state_folder() {
        let (r, real) = repo("symlink");
        std::fs::create_dir_all(&real).unwrap();
        let link = real.parent().unwrap().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // the worktree is made through the link, the conversation saves the canonical folder
        let w = create(&r, &link, "c1bbbb").unwrap();
        let saved = open(&w.root).unwrap().dir.display().to_string();
        assert!(!saved.contains("/link/"), "{saved}");
        assert_eq!(reopen(&saved, &r, &link), Reopen::Worktree(PathBuf::from(&saved)));
        // a worktree that is gone, in a state folder that is still there or not: Missing, never Here
        remove(&w, false).unwrap();
        assert_eq!(reopen(&saved, &r, &link), Reopen::Missing(PathBuf::from(&saved)));
        std::fs::remove_dir_all(&real).unwrap();
        assert_eq!(reopen(&saved, &r, &link), Reopen::Missing(PathBuf::from(&saved)));
        // the launch folder through a symlink is still "here"
        let here = link.parent().unwrap().join("proj-link");
        std::os::unix::fs::symlink(&r, &here).unwrap();
        assert_eq!(reopen(&r.display().to_string(), &here, &link), Reopen::Here);
    }

    #[test]
    fn resume_picks_the_worktree_when_it_exists() {
        let (r, wts) = repo("resume");
        let w = create(&r, &wts, "c1aaaa").unwrap();
        let saved = w.dir.display().to_string();
        assert_eq!(reopen(&saved, &r, &wts), Reopen::Worktree(w.dir.clone()));
        assert_eq!(reopen(&r.display().to_string(), &r, &wts), Reopen::Here);
        assert_eq!(reopen("/elsewhere", &r, &wts), Reopen::Here);
        remove(&w, false).unwrap();
        assert_eq!(reopen(&saved, &r, &wts), Reopen::Missing(w.dir.clone()));
    }

    #[test]
    fn remove_is_refused_when_dirty_or_unmerged() {
        let (r, wts) = repo("remove");
        let w = create(&r, &wts, "c2bbbb").unwrap();
        std::fs::write(w.root.join("a.txt"), "changed\n").unwrap();
        assert!(remove(&w, false).unwrap_err().contains("uncommitted"));
        commit_all(&w).unwrap();
        assert!(remove(&w, false).unwrap_err().contains("not merged"));
        assert!(w.root.is_dir());
        remove(&w, true).unwrap();
        assert!(!w.root.exists());
        // the branch is kept
        assert!(git(&r, &["branch", "--list", &w.branch]).contains(&w.branch));
    }

    #[test]
    fn merge_happy_path() {
        let (r, wts) = repo("merge");
        let w = create(&r, &wts, "c3cccc").unwrap();
        std::fs::write(w.root.join("b.txt"), "from worktree\n").unwrap();
        assert!(merge(&w, false).unwrap_err().contains("uncommitted"));
        merge(&w, true).unwrap();
        assert_eq!(std::fs::read_to_string(r.join("b.txt")).unwrap(), "from worktree\n");
        assert!(git(&r, &["log", "--merges", "--oneline"]).contains("Merge miso/"));
        assert_eq!(unmerged(&w), 0);
        remove(&w, false).unwrap();
    }

    #[test]
    fn merge_refused_when_main_is_dirty() {
        let (r, wts) = repo("maindirty");
        let w = create(&r, &wts, "c4dddd").unwrap();
        std::fs::write(w.root.join("b.txt"), "x").unwrap();
        commit_all(&w).unwrap();
        std::fs::write(r.join("a.txt"), "dirty\n").unwrap();
        assert!(merge(&w, false).unwrap_err().contains("main tree"));
    }

    #[test]
    fn merge_conflict_is_aborted() {
        let (r, wts) = repo("conflict");
        let w = create(&r, &wts, "c5eeee").unwrap();
        std::fs::write(w.root.join("a.txt"), "worktree side\n").unwrap();
        commit_all(&w).unwrap();
        std::fs::write(r.join("a.txt"), "main side\n").unwrap();
        git(&r, &["commit", "-q", "-am", "main change"]);
        let e = merge(&w, false).unwrap_err();
        assert!(e.contains("conflict") && e.contains("a.txt"), "{e}");
        assert_eq!(std::fs::read_to_string(r.join("a.txt")).unwrap(), "main side\n");
        assert!(!dirty(&r).unwrap());
        assert!(!r.join(".git/MERGE_HEAD").exists());
    }
}
