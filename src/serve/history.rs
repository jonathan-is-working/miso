//! The threads of `miso serve`, kept on disk (`<state>/serve/threads/<id>.json`) so that the
//! client's resume picker (`codex resume`, `/resume`) lists the past conversations and reopens
//! them with their items, and so that a follow-up resumes the agent's native session.

use crate::registry::AgentKind;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// What an agent's native session holds, as its CLI last told.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct AgentContext {
    #[serde(default)]
    pub used: Option<u64>,
    #[serde(default)]
    pub window: Option<u64>,
}

/// What is kept of one thread.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Stored {
    pub id: String,
    pub cwd: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub created: u64,
    pub updated: u64,
    /// The first message of the user.
    pub preview: String,
    /// Native session id per agent (claude, codex, antigravity, acp order of `AgentKind`).
    pub sessions: Vec<Option<String>>,
    pub holder: Option<AgentKind>,
    /// Id of the configuration that answered last and the tokens of that turn: what the continuity
    /// step needs to keep the holder after a restart.
    #[serde(default)]
    pub last_profile: Option<String>,
    #[serde(default)]
    pub ctx_tokens: Option<u64>,
    /// How many of `turns` each agent's native session knows, in the order of `sessions`.
    #[serde(default)]
    pub seen: Vec<usize>,
    /// The size of each agent's context, in the order of `sessions`.
    #[serde(default)]
    pub contexts: Vec<Option<AgentContext>>,
    /// When the last answer ended (0: not known).
    #[serde(default)]
    pub answered: u64,
    /// Turns as the client shows them, items included.
    pub turns: Vec<Value>,
}

fn dir(state: &Path) -> PathBuf {
    state.join("threads")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

pub fn save(state: &Path, t: &Stored) -> Result<(), String> {
    if !valid_id(&t.id) {
        return Err("invalid thread id".into());
    }
    let d = dir(state);
    crate::private::dir(&d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    let body = serde_json::to_string(t).map_err(|e| e.to_string())?;
    write_private(&d.join(format!("{}.json", t.id)), &body)
}

fn write_private(path: &Path, body: &str) -> Result<(), String> {
    let tmp = path.with_extension(format!("{}.tmp", path.extension().unwrap_or_default().to_string_lossy()));
    crate::private::write_via(&tmp, path, body.as_bytes()).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Writes the readable record of a thread (see `handoff`) next to it.
pub fn save_transcript(state: &Path, id: &str, text: &str) -> Result<PathBuf, String> {
    if !valid_id(id) {
        return Err("invalid thread id".into());
    }
    let d = dir(state);
    crate::private::dir(&d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    let path = d.join(format!("{id}.md"));
    write_private(&path, text)?;
    Ok(path)
}

pub fn load(state: &Path, id: &str) -> Option<Stored> {
    if !valid_id(id) {
        return None;
    }
    let mut t: Stored = serde_json::from_str(&std::fs::read_to_string(dir(state).join(format!("{id}.json"))).ok()?).ok()?;
    // a thread written before images were kept as files
    t.turns.iter_mut().for_each(|turn| keep_images(state, id, turn));
    Some(t)
}

/// Moves the images of a turn's user messages into files of the thread
/// (`<state>/attachments/<thread>/<hash>.<ext>`). The client sends a pasted image as a data URL:
/// as a file it can be previewed and opened when the thread is reopened, and it is not carried
/// again in every answer. An image that cannot be decoded or written stays as it is.
pub fn keep_images(state: &Path, id: &str, turn: &mut Value) {
    if !valid_id(id) {
        return;
    }
    let folder = state.join("attachments").join(id);
    let Some(items) = turn["items"].as_array_mut() else { return };
    for item in items.iter_mut().filter(|i| i["type"] == "userMessage") {
        for c in item["content"].as_array_mut().into_iter().flatten().filter(|c| c["type"] == "image") {
            let kept = c["url"].as_str().and_then(|u| crate::adapters::image::store_data_url(u, &folder));
            if let Some(path) = kept {
                *c = json!({"type": "localImage", "path": path.display().to_string(), "detail": c["detail"]});
            }
        }
    }
}

/// Every stored thread, the most recently updated first. Unreadable files are skipped.
pub fn all(state: &Path) -> Vec<Stored> {
    let mut v: Vec<Stored> = std::fs::read_dir(dir(state))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok())
        .collect();
    v.sort_by(|a, b| b.updated.cmp(&a.updated).then(b.id.cmp(&a.id)));
    v
}

/// The text of the first user message of a turn (its preview).
pub fn user_text(turn: &Value) -> Option<String> {
    let item = turn["items"].as_array()?.iter().find(|i| i["type"] == "userMessage")?;
    let text: Vec<&str> = item["content"].as_array()?.iter().filter_map(|c| c["text"].as_str()).collect();
    Some(text.join("\n")).filter(|t| !t.trim().is_empty())
}

/// Whether a folder is a scratch one (the system temporary folder, `/tmp`, `/var/tmp`).
pub fn is_temp(cwd: &str) -> bool {
    let p = real(Path::new(cwd));
    [std::env::temp_dir().as_path(), Path::new("/tmp"), Path::new("/var/tmp")].iter().any(|t| p.starts_with(t) || p.starts_with(real(t)))
}

/// A folder with its symbolic links resolved, or as it is when it no longer exists.
fn real(p: &Path) -> std::path::PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// The folder a thread belongs to: its own, or for one in a Miso worktree (under `worktrees`)
/// the folder of the user's checkout it stands for.
pub fn folder_of(worktrees: &Path, cwd: &str) -> String {
    let folder = crate::worktree::origin(worktrees, Path::new(cwd)).unwrap_or_else(|| cwd.into());
    real(&folder).display().to_string()
}

/// Drops the threads of scratch folders, unless the server itself runs in one.
pub fn hide_temp(all: &mut Vec<Stored>, server_cwd: &Path, worktrees: &Path) {
    let temp = |cwd: &str| is_temp(&folder_of(worktrees, cwd));
    if !temp(&server_cwd.display().to_string()) {
        all.retain(|t| !temp(&t.cwd));
    }
}

/// A page of threads: filtered by folder and search term, `limit` per page, the cursor being
/// the offset of the next one. A folder includes the threads of its worktrees.
pub fn page(
    all: &[Stored],
    worktrees: &Path,
    cwds: &[String],
    search: Option<&str>,
    cursor: Option<&str>,
    limit: usize,
) -> (Vec<Stored>, Option<String>) {
    let cwds: Vec<String> = cwds.iter().map(|c| folder_of(worktrees, c)).collect();
    let q = search.map(str::to_lowercase).filter(|s| !s.is_empty());
    let hits: Vec<&Stored> = all
        .iter()
        .filter(|t| !t.turns.is_empty())
        .filter(|t| cwds.is_empty() || cwds.contains(&folder_of(worktrees, &t.cwd)))
        .filter(|t| {
            q.as_ref().is_none_or(|q| t.preview.to_lowercase().contains(q) || t.name.as_deref().unwrap_or("").to_lowercase().contains(q))
        })
        .collect();
    let from = cursor.and_then(|c| c.parse::<usize>().ok()).unwrap_or(0).min(hits.len());
    let to = (from + limit.max(1)).min(hits.len());
    let next = (to < hits.len()).then(|| to.to_string());
    (hits[from..to].iter().map(|t| (*t).clone()).collect(), next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn thread(id: &str, cwd: &str, updated: u64, preview: &str) -> Stored {
        Stored {
            id: id.into(),
            cwd: cwd.into(),
            name: None,
            model: None,
            created: updated,
            updated,
            preview: preview.into(),
            sessions: vec![Some("s".into()), None, None, None],
            holder: Some(AgentKind::Claude),
            last_profile: None,
            ctx_tokens: None,
            seen: vec![1, 0, 0, 0],
            contexts: vec![],
            answered: 0,
            turns: vec![json!({"id": "t", "items": [{"type": "userMessage", "content": [{"type": "text", "text": preview}]}]})],
        }
    }

    #[test]
    fn threads_survive_on_disk_newest_first() {
        let d = std::env::temp_dir().join(format!("miso-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (a, b) = (thread("aaa", "/x", 10, "first"), thread("bbb", "/y", 20, "second"));
        save(&d, &a).unwrap();
        save(&d, &b).unwrap();
        assert_eq!(load(&d, "aaa"), Some(a.clone()));
        assert_eq!(all(&d).iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["bbb", "aaa"]);
        assert!(load(&d, "../etc").is_none());
        assert!(save(&d, &thread("a/b", "/x", 1, "x")).is_err());
        assert_eq!(user_text(&a.turns[0]).as_deref(), Some("first"));
    }

    #[test]
    fn a_thread_is_readable_by_its_owner_only_an_old_one_too() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("miso-history-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let path = dir(&d).join("aaa.json");
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        save(&d, &thread("aaa", "/x", 1, "p")).unwrap();
        assert_eq!(mode(), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        crate::private::tighten(&d);
        assert_eq!(mode(), 0o600);
        // the readable record is not taken for a thread
        save_transcript(&d, "aaa", "# x").unwrap();
        assert_eq!(all(&d).len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_pasted_image_becomes_a_file_of_the_thread_also_for_an_old_thread() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        let state = std::env::temp_dir().join(format!("miso-history-images-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let png = b"\x89PNG\r\n\x1a\nrest";
        let url = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png));
        let mut t = thread("img-1", "/w", 1, "look");
        let image = json!({"type": "image", "url": url, "detail": null});
        let bad = json!({"type": "image", "url": "data:image/png;base64,AAAA", "detail": null});
        let remote = json!({"type": "image", "url": "https://example.com/x.png", "detail": null});
        t.turns[0]["items"][0]["content"] = json!([image.clone(), {"type": "text", "text": "look"}, image, bad.clone(), remote.clone()]);
        save(&state, &t).unwrap();
        let back = load(&state, "img-1").unwrap();
        let content = &back.turns[0]["items"][0]["content"];
        assert_eq!(content[0]["type"], "localImage");
        assert_eq!(content[0], content[2], "the same picture is kept once");
        let path = Path::new(content[0]["path"].as_str().unwrap());
        assert!(path.starts_with(state.join("attachments/img-1")) && path.extension().unwrap() == "png");
        assert_eq!(std::fs::read(path).unwrap(), png);
        assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(content[1]["text"], "look");
        assert_eq!((&content[3], &content[4]), (&bad, &remote), "what cannot be kept is left alone");
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn scratch_folders_are_hidden_unless_the_server_runs_in_one() {
        let mk = || {
            vec![thread("a", "/home/me/proj", 1, "x"), thread("b", "/tmp/claude-1000/s/work", 2, "y"), thread("c", "/var/tmp/z", 3, "z")]
        };
        let mut v = mk();
        hide_temp(&mut v, Path::new("/home/me/proj"), Path::new("/nowhere"));
        assert_eq!(v.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["a"]);
        let mut v = mk();
        hide_temp(&mut v, Path::new("/tmp/claude-1000/s/work"), Path::new("/nowhere"));
        assert_eq!(v.len(), 3);
    }

    #[test]
    fn pages_filter_by_folder_and_search_and_continue_by_cursor() {
        let no = Path::new("/nowhere");
        let all: Vec<Stored> =
            (0..5).map(|i| thread(&format!("t{i}"), if i % 2 == 0 { "/x" } else { "/y" }, 100 - i, &format!("fix bug {i}"))).collect();
        let (p, next) = page(&all, no, &[], None, None, 2);
        assert_eq!((p.len(), next.as_deref()), (2, Some("2")));
        let (p, next) = page(&all, no, &[], None, next.as_deref(), 10);
        assert_eq!((p.len(), next), (3, None));
        let (p, _) = page(&all, no, &["/x".to_string()], None, None, 10);
        assert_eq!(p.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["t0", "t2", "t4"]);
        let (p, _) = page(&all, no, &[], Some("BUG 3"), None, 10);
        assert_eq!(p.len(), 1);
        // a thread without a turn is not worth resuming
        let mut empty = thread("e", "/x", 1, "");
        empty.turns.clear();
        assert!(page(&[empty], no, &[], None, None, 10).0.is_empty());
    }

    #[test]
    fn a_folder_lists_the_threads_of_its_worktrees_and_keeps_them() {
        let d = std::env::temp_dir().join(format!("miso-history-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("k")).unwrap();
        std::fs::write(d.join("k/.repo.json"), r#"{"root":"/home/me/proj"}"#).unwrap();
        let inside = d.join("k/w1").display().to_string();
        let mut all = vec![thread("a", &inside, 2, "x"), thread("b", "/home/me/other", 1, "y")];
        hide_temp(&mut all, Path::new("/home/me/proj"), &d);
        assert_eq!(all.len(), 2, "a worktree under a scratch state folder is not scratch");
        for cwd in ["/home/me/proj", inside.as_str()] {
            let (p, _) = page(&all, &d, &[cwd.to_string()], None, None, 10);
            assert_eq!(p.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["a"], "{cwd}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
