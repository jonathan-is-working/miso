//! Small features of the conversation that do not depend on its state: the input history kept
//! across runs, prompt commands (`.miso/commands/*.md`, formerly `.sr/commands`), Markdown export, desktop notifications,
//! pasted images and trusted folders.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn state() -> PathBuf {
    crate::sessions::default_dir()
}

// ── input history ──

const HISTORY_MAX: usize = 2000;

#[derive(Serialize, Deserialize)]
struct HistLine {
    project: String,
    text: String,
}

fn history_file() -> PathBuf {
    state().join("input_history.jsonl")
}

/// Messages typed before, oldest first: this project's last, then the others (as in the
/// native CLIs, the history is shared but the project's own messages come first with ↑).
pub fn load_history(project: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(history_file()) else { return vec![] };
    let all: Vec<HistLine> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let (mine, others): (Vec<_>, Vec<_>) = all.into_iter().partition(|h| h.project == project);
    let mut out: Vec<String> = others.into_iter().chain(mine).map(|h| h.text).collect();
    // keep the latest occurrence of each message
    let mut seen = std::collections::HashSet::new();
    out.reverse();
    out.retain(|t| seen.insert(t.clone()));
    out.reverse();
    out
}

/// Append a message to the history file (trimmed to its last lines now and then).
pub fn save_history(project: &str, text: &str) {
    let path = history_file();
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let line = serde_json::to_string(&HistLine { project: project.into(), text: text.into() }).unwrap_or_default();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
    if let Ok(t) = std::fs::read_to_string(&path) {
        let n = t.lines().count();
        if n > HISTORY_MAX + 200 {
            let keep: Vec<&str> = t.lines().skip(n - HISTORY_MAX).collect();
            let _ = std::fs::write(&path, keep.join("\n") + "\n");
        }
    }
}

/// Reverse search (Ctrl-R): the latest history entry before `before` containing `query`.
pub fn search(history: &[String], query: &str, before: usize) -> Option<usize> {
    let q = query.to_lowercase();
    (0..before.min(history.len())).rev().find(|&i| history[i].to_lowercase().contains(&q))
}

// ── prompt commands ──

/// A reusable prompt: `/name args` sends its text with `$ARGUMENTS` replaced (any agent).
#[derive(Clone, Debug, PartialEq)]
pub struct PromptCommand {
    pub name: String,
    pub description: String,
    pub body: String,
}

impl PromptCommand {
    pub fn expand(&self, args: &str) -> String {
        if self.body.contains("$ARGUMENTS") {
            self.body.replace("$ARGUMENTS", args)
        } else if args.is_empty() {
            self.body.clone()
        } else {
            format!("{}\n\n{args}", self.body)
        }
    }
}

/// `.miso/commands/*.md` then `.sr/commands/*.md` (former name) of the project, `~/.config/miso/commands/*.md` and Codex's
/// `~/.codex/prompts/*.md` (plain prompts, usable by any agent). Front matter `description:`.
pub fn discover_commands(root: &Path) -> Vec<PromptCommand> {
    let cfg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"));
    let mut out: Vec<PromptCommand> = vec![];
    for dir in [root.join(".miso/commands"), root.join(".sr/commands"), cfg.join("miso/commands"), home().join(".codex/prompts")] {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "md")).collect();
        files.sort();
        for p in files {
            let Some(name) = p.file_stem().map(|s| s.to_string_lossy().to_string()) else { continue };
            if out.iter().any(|c| c.name == name) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&p) else { continue };
            let (description, body) = front_matter(&text);
            out.push(PromptCommand { name, description, body });
        }
    }
    out
}

fn front_matter(text: &str) -> (String, String) {
    if let Some(rest) = text.strip_prefix("---\n") {
        if let Some((fm, body)) = rest.split_once("\n---") {
            let desc =
                fm.lines().find_map(|l| l.strip_prefix("description:")).map(|d| d.trim().trim_matches('"').to_string()).unwrap_or_default();
            return (desc, body.trim_start_matches('\n').trim().to_string());
        }
    }
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim_start_matches('#').trim();
    (crate::adapters::short(first, 80), text.trim().to_string())
}

// ── export ──

/// One exchange of the conversation, for the Markdown export.
pub struct ExportTurn {
    pub user: String,
    pub agent: Option<String>,
    pub text: String,
    pub tools: Vec<String>,
}

pub fn markdown(title: &str, project: &str, turns: &[ExportTurn]) -> String {
    let mut s = format!("# {title}\n\n_{project} · exported by miso on {}_\n", crate::sessions::fmt_ts(crate::sessions::now()));
    for t in turns {
        s.push_str(&format!("\n## › {}\n\n", t.user.replace('\n', "\n> ")));
        if let Some(a) = &t.agent {
            s.push_str(&format!("**{a}**\n\n"));
        }
        for tool in &t.tools {
            s.push_str(&format!("- `{}`\n", tool.replace('`', "'")));
        }
        if !t.tools.is_empty() {
            s.push('\n');
        }
        s.push_str(t.text.trim());
        s.push('\n');
    }
    s
}

// ── notifications ──

/// Desktop notification through the terminal (kitty: OSC 99; others: OSC 9 and OSC 777).
pub fn notify(title: &str, body: &str) {
    let clean = |s: &str| s.chars().filter(|c| !c.is_control() && *c != ';').collect::<String>();
    let (t, b) = (clean(title), clean(body));
    let kitty = std::env::var_os("KITTY_WINDOW_ID").is_some();
    let mut out = std::io::stdout();
    if kitty {
        let _ = write!(out, "\x1b]99;i=sr:d=0;{t}\x1b\\\x1b]99;i=sr:d=1:p=body;{b}\x1b\\");
    } else {
        let _ = write!(out, "\x1b]777;notify;{t};{b}\x1b\\\x1b]9;{t}: {b}\x07");
    }
    let _ = out.flush();
}

// ── images ──

pub const IMAGE_EXT: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

/// A pasted or dropped path that is an image file (terminals paste dropped files as paths,
/// sometimes quoted or as `file://` URLs).
pub fn image_path(pasted: &str, cwd: &Path) -> Option<PathBuf> {
    let s = pasted.trim().trim_matches(['\'', '"']);
    let s = s.strip_prefix("file://").unwrap_or(s).replace("\\ ", " ");
    if s.contains('\n') {
        return None;
    }
    let p = if s.starts_with('~') { home().join(s.trim_start_matches("~/")) } else { cwd.join(&s) };
    let ext = p.extension()?.to_string_lossy().to_lowercase();
    (IMAGE_EXT.contains(&ext.as_str()) && p.is_file()).then_some(p)
}

/// The clipboard's image saved as a PNG file (wl-paste on Wayland, xclip on X11).
pub fn clipboard_image() -> Result<PathBuf, String> {
    let tries: [(&str, &[&str]); 2] =
        [("wl-paste", &["--no-newline", "--type", "image/png"]), ("xclip", &["-selection", "clipboard", "-t", "image/png", "-o"])];
    let mut why = String::from("no clipboard tool (install wl-clipboard or xclip)");
    for (exe, args) in tries {
        match std::process::Command::new(exe).args(args).output() {
            Ok(o) if o.status.success() && o.stdout.starts_with(b"\x89PNG") => {
                let dir = state().join("images");
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let p = dir.join(format!("paste-{}-{}.png", crate::sessions::now(), std::process::id()));
                std::fs::write(&p, &o.stdout).map_err(|e| e.to_string())?;
                return Ok(p);
            }
            Ok(_) => why = "no image in the clipboard".into(),
            Err(_) => {}
        }
    }
    Err(why)
}

/// Media type of an image file, from its extension.
pub fn media_type(p: &Path) -> &'static str {
    match p.extension().map(|e| e.to_string_lossy().to_lowercase()).as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "image/png",
    }
}

// ── clipboard feedback ──

/// A command that prints the clipboard's text without side effects: xclip on X11 or
/// XWayland (GNOME has no Wayland data-control, and wl-paste would grab the focus there),
/// wl-paste on other Wayland compositors, pbpaste on macOS.
fn clipboard_reader() -> Option<(&'static str, &'static [&'static str])> {
    let has = |exe: &str| std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(exe).is_file()));
    let gnome = std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_lowercase().contains("gnome"));
    if cfg!(target_os = "macos") && has("pbpaste") {
        Some(("pbpaste", &[]))
    } else if std::env::var_os("DISPLAY").is_some() && has("xclip") {
        Some(("xclip", &["-selection", "clipboard", "-o", "-t", "UTF8_STRING"]))
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() && !gnome && has("wl-paste") {
        Some(("wl-paste", &["--no-newline", "--type", "text"]))
    } else {
        None
    }
}

/// Watch the clipboard while the window has the focus (the terminal copies the selection
/// itself, e.g. kitty's `copy_on_select`): `on_copy(characters)` at each change.
/// Returns false when no clipboard reader is available.
pub fn watch_clipboard(focused: std::sync::Arc<std::sync::atomic::AtomicBool>, on_copy: impl Fn(usize) + Send + 'static) -> bool {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::Ordering;
    let Some((exe, args)) = clipboard_reader() else { return false };
    let read = move || -> Option<(u64, usize)> {
        let o = std::process::Command::new(exe)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !o.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&o.stdout);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        Some((h.finish(), text.chars().count()))
    };
    std::thread::spawn(move || {
        // what is in the clipboard at start is not a copy
        let mut last = read().map(|r| r.0);
        loop {
            std::thread::sleep(std::time::Duration::from_millis(400));
            if !focused.load(Ordering::Relaxed) {
                continue;
            }
            if let Some((h, n)) = read() {
                if last.is_some_and(|l| l != h) && n > 0 {
                    on_copy(n);
                }
                last = Some(h);
            }
        }
    });
    true
}

// ── trusted folders ──

fn trust_file() -> PathBuf {
    state().join("trusted.json")
}

fn trusted() -> Vec<String> {
    std::fs::read_to_string(trust_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// The folder (or one of its parents) was trusted with `/trust`.
pub fn is_trusted(dir: &Path) -> bool {
    let list = trusted();
    dir.ancestors().any(|a| list.iter().any(|t| Path::new(t) == a))
}

pub fn trust(dir: &Path) -> Result<(), String> {
    let mut list = trusted();
    let d = dir.display().to_string();
    if !list.contains(&d) {
        list.push(d);
    }
    let p = trust_file();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&p, serde_json::to_string_pretty(&list).unwrap_or_default()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_commands_and_search() {
        let (d, b) = front_matter("---\ndescription: \"Fix a bug\"\n---\nFix $ARGUMENTS please");
        assert_eq!(d, "Fix a bug");
        let c = PromptCommand { name: "fix".into(), description: d, body: b };
        assert_eq!(c.expand("the login"), "Fix the login please");
        let plain = PromptCommand { name: "x".into(), description: String::new(), body: "Review".into() };
        assert_eq!(plain.expand("src/"), "Review\n\nsrc/");
        let h: Vec<String> = ["cargo test", "fix login", "cargo build"].iter().map(|s| s.to_string()).collect();
        assert_eq!(search(&h, "cargo", 3), Some(2));
        assert_eq!(search(&h, "cargo", 2), Some(0));
        assert_eq!(search(&h, "nope", 3), None);
    }

    #[test]
    fn pasted_image_paths() {
        let dir = std::env::temp_dir().join(format!("sr-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("shot 1.png"), b"\x89PNG").unwrap();
        assert_eq!(image_path("'shot 1.png'", &dir), Some(dir.join("shot 1.png")));
        assert_eq!(image_path(&format!("file://{}/shot\\ 1.png", dir.display()), &dir), Some(dir.join("shot 1.png")));
        assert_eq!(image_path("notes.txt", &dir), None);
        assert_eq!(media_type(Path::new("a.JPG")), "image/jpeg");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ── context windows of the models ──

fn windows_file() -> PathBuf {
    state().join("windows.json")
}

/// "claude/opus", "codex/default": a model family, whatever its reasoning effort.
pub fn model_key(agent: crate::registry::AgentKind, model: Option<&str>) -> String {
    let a = match agent {
        crate::registry::AgentKind::Claude => "claude",
        crate::registry::AgentKind::Codex => "codex",
        crate::registry::AgentKind::Antigravity => "agy",
        crate::registry::AgentKind::Acp => "acp",
    };
    format!("{a}/{}", model.unwrap_or("default"))
}

fn learned_windows() -> std::collections::BTreeMap<String, u64> {
    std::fs::read_to_string(windows_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Remember the context window an agent reported for a model (claude and codex report it).
pub fn learn_window(agent: crate::registry::AgentKind, model: Option<&str>, window: u64) {
    let mut all = learned_windows();
    let k = model_key(agent, model);
    if all.get(&k) == Some(&window) {
        return;
    }
    all.insert(k, window);
    if let Ok(t) = serde_json::to_string_pretty(&all) {
        let _ = std::fs::create_dir_all(state());
        let _ = std::fs::write(windows_file(), t);
    }
}

/// The context window of a model, in tokens: as last reported by its agent, else what is
/// known of the family (codex models 272k, Gemini 1M, claude `[1m]` models 1M).
pub fn known_window(agent: crate::registry::AgentKind, model: Option<&str>) -> Option<u64> {
    use crate::registry::AgentKind;
    if let Some(w) = learned_windows().get(&model_key(agent, model)) {
        return Some(*w);
    }
    let m = model.unwrap_or("").to_lowercase();
    match agent {
        AgentKind::Claude if m.contains("[1m]") => Some(1_000_000),
        AgentKind::Codex => Some(272_000),
        AgentKind::Antigravity if m.is_empty() || m.contains("gemini") => Some(1_048_576),
        _ => None,
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;
    use crate::registry::AgentKind;

    #[test]
    fn model_keys_and_known_families() {
        assert_eq!(model_key(AgentKind::Antigravity, None), "agy/default");
        assert_eq!(model_key(AgentKind::Claude, Some("opus")), "claude/opus");
        // fallbacks only (the learned file may hold other values for real models)
        assert_eq!(known_window(AgentKind::Claude, Some("zz-test[1m]")), Some(1_000_000));
        assert_eq!(known_window(AgentKind::Claude, Some("zz-test-unknown")), None);
        assert_eq!(known_window(AgentKind::Antigravity, Some("gemini-zz-test")), Some(1_048_576));
    }
}

// ── large pastes ──

/// A paste longer than this (characters or lines) is collapsed in the input box into a
/// `[Pasted text #id +N lines]` marker, as in Claude Code and Codex: the box stays readable,
/// and the full text is put back when the message is sent.
pub const PASTE_CHARS: usize = 800;
pub const PASTE_LINES: usize = 10;
const PASTE_KEEP_DAYS: u64 = 30;

fn paste_dir() -> PathBuf {
    state().join("pastes")
}

pub fn is_large_paste(s: &str) -> bool {
    s.chars().count() > PASTE_CHARS || s.lines().count() > PASTE_LINES
}

/// FNV-1a: a stable id for a paste (the same text always gets the same file).
fn paste_id(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (h >> 32) as u32 ^ h as u32)
}

/// Keep a paste in `<state>/pastes/<id>.txt` (kept 30 days, so a message recalled with ↑
/// still expands) and return its marker.
pub fn store_paste(s: &str) -> String {
    let id = paste_id(s);
    let dir = paste_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{id}.txt"));
    if !path.exists() {
        let _ = std::fs::write(&path, s);
        // forget the old ones now and then
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(PASTE_KEEP_DAYS * 86400);
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < old) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    } else {
        // recently used again: keep it longer
        let _ = std::fs::File::options().append(true).open(&path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    }
    let lines = s.lines().count();
    if lines > 1 {
        format!("[Pasted text #{id} +{lines} lines]")
    } else {
        format!("[Pasted text #{id} {} chars]", s.chars().count())
    }
}

/// The markers in `text`: (start, end, id), byte offsets.
pub fn paste_markers(text: &str) -> Vec<(usize, usize, String)> {
    let mut out = vec![];
    let mut from = 0;
    while let Some(i) = text[from..].find("[Pasted text #") {
        let start = from + i;
        let rest = &text[start + 14..];
        let id: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        let Some(close) = rest.find(']') else { break };
        let inner = &rest[id.len()..close];
        let ok = id.len() == 8 && (inner.ends_with(" lines") || inner.ends_with(" chars")) && !inner.contains('[');
        if ok {
            out.push((start, start + 14 + close + 1, id));
        }
        from = start + 14;
    }
    out
}

/// The text with every marker replaced by its paste (a marker whose file is gone stays).
pub fn expand_pastes(text: &str) -> String {
    let marks = paste_markers(text);
    if marks.is_empty() {
        return text.to_string();
    }
    let mut out = String::new();
    let mut at = 0;
    for (s, e, id) in marks {
        out.push_str(&text[at..s]);
        match std::fs::read_to_string(paste_dir().join(format!("{id}.txt"))) {
            Ok(p) => out.push_str(&p),
            Err(_) => out.push_str(&text[s..e]),
        }
        at = e;
    }
    out.push_str(&text[at..]);
    out
}

#[cfg(test)]
mod paste_tests {
    use super::*;

    #[test]
    fn markers_round_trip() {
        let big: String = (0..30).map(|i| format!("line {i}\n")).collect();
        assert!(is_large_paste(&big) && !is_large_paste("short\ntext"));
        let m = store_paste(&big);
        assert!(m.starts_with("[Pasted text #") && m.ends_with("+30 lines]"), "{m}");
        let msg = format!("look at this: {m} and fix it");
        assert_eq!(paste_markers(&msg).len(), 1);
        assert_eq!(expand_pastes(&msg), format!("look at this: {big} and fix it"));
        // the same text, the same marker
        assert_eq!(store_paste(&big), m);
        // a broken marker stays as typed
        assert_eq!(expand_pastes("[Pasted text #zz +3 lines]"), "[Pasted text #zz +3 lines]");
    }
}
