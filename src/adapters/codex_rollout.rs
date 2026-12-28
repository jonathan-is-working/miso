//! What a Codex subagent does, read from its own rollout file.
//!
//! `codex exec --json` only reports the spawn of a subagent (its thread id, no type, no tokens,
//! no activity, no end). Codex also writes each subagent thread to
//! `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<time>-<thread id>.jsonl`, whose first line
//! (`session_meta`) names its role and nickname, and which keeps the model, the running token
//! total and the calls it makes. The file is only ever opened by the thread id the stream gave,
//! read-only, and nothing of its content but those few facts is kept.

use serde_json::Value;
use std::path::{Path, PathBuf};

/// The largest rollout read (a subagent's thread is small; a runaway one is skipped).
const MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct SubInfo {
    /// `fast_explorer`, `balanced_worker`... (the agent role).
    pub role: Option<String>,
    pub nickname: Option<String>,
    pub model: Option<String>,
    /// Running token total of the thread.
    pub tokens: Option<u64>,
    /// Its latest call, shortened.
    pub activity: Option<String>,
}

impl SubInfo {
    /// `fast_explorer Ohm`, or what is known of it.
    pub fn name(&self) -> Option<String> {
        match (&self.role, &self.nickname) {
            (Some(r), Some(n)) => Some(format!("{r} {n}")),
            (Some(r), None) => Some(r.clone()),
            (None, Some(n)) => Some(n.clone()),
            _ => None,
        }
    }
}

/// `$CODEX_HOME/sessions`, else `~/.codex/sessions`.
pub fn sessions_dir() -> Option<PathBuf> {
    let home =
        std::env::var_os("CODEX_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))?;
    Some(home.join("sessions"))
}

/// The rollout of a thread: the file named `...-<id>.jsonl`, newest day first. Only a plain
/// thread id (hex and dashes) is looked for.
pub fn find(sessions: &Path, id: &str) -> Option<PathBuf> {
    if id.len() < 8 || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return None;
    }
    let suffix = format!("-{id}.jsonl");
    let newest_first = |dir: &Path| -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        v.sort();
        v.reverse();
        v
    };
    for year in newest_first(sessions).into_iter().take(2) {
        for month in newest_first(&year).into_iter().take(2) {
            for day in newest_first(&month).into_iter().take(3) {
                if let Some(f) =
                    newest_first(&day).into_iter().find(|f| f.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(&suffix)))
                {
                    return Some(f);
                }
            }
        }
    }
    None
}

/// The facts of a rollout's text.
pub fn parse(text: &str) -> SubInfo {
    let mut info = SubInfo::default();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let p = &v["payload"];
        match (v["type"].as_str(), p["type"].as_str()) {
            (Some("session_meta"), _) => {
                // the role and nickname are on the payload and, as well, under `source.subagent.thread_spawn`
                let spawn = &p["source"]["subagent"]["thread_spawn"];
                info.role = p["agent_role"].as_str().or(spawn["agent_role"].as_str()).map(String::from);
                info.nickname = p["agent_nickname"].as_str().or(spawn["agent_nickname"].as_str()).map(String::from);
            }
            (Some("turn_context"), _) => {
                if let Some(m) = p["model"].as_str() {
                    info.model = Some(m.into());
                }
            }
            (Some("event_msg"), Some("token_count")) => {
                if let Some(t) = p["info"]["total_token_usage"]["total_tokens"].as_u64() {
                    info.tokens = Some(t);
                }
            }
            (Some("response_item"), Some("custom_tool_call")) => {
                let input = p["input"].as_str().unwrap_or("");
                info.activity = Some(format!("{} {}", p["name"].as_str().unwrap_or("tool"), call_text(input)).trim().to_string());
            }
            (Some("response_item"), Some("function_call")) => {
                info.activity = Some(p["name"].as_str().unwrap_or("tool").to_string());
            }
            _ => {}
        }
    }
    info
}

/// The command of a code-mode call (`tools.exec_command({cmd:"ls"})`), else its first line.
pub fn call_text(input: &str) -> String {
    let cmd = input.split_once("cmd:").map(|(_, rest)| rest.trim_start()).and_then(|rest| {
        let q = rest.chars().next().filter(|c| matches!(c, '"' | '\'' | '`'))?;
        let body = &rest[1..];
        Some(body.split(q).next().unwrap_or(body).to_string())
    });
    let t = cmd.unwrap_or_else(|| input.lines().next().unwrap_or("").to_string());
    super::short(&t, 100)
}

/// Reads a subagent's thread, if its rollout exists and is not huge.
pub fn read(sessions: &Path, id: &str) -> Option<SubInfo> {
    let path = find(sessions, id)?;
    if std::fs::metadata(&path).ok()?.len() > MAX_BYTES {
        return None;
    }
    Some(parse(&std::fs::read_to_string(path).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLLOUT: &str = r#"{"type":"session_meta","payload":{"id":"01a2a2df-8d86","agent_role":"fast_explorer","agent_nickname":"Ohm","agent_path":"/root/count_files"}}
{"type":"turn_context","payload":{"turn_id":"t","model":"gpt-6-luna"}}
{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"text(await tools.exec_command({cmd:\"rg --files | wc -l\"}))\n"}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":16313}}}}
{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{}"}}
not json
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":17000}}}}"#;

    #[test]
    fn a_rollout_gives_role_model_tokens_and_the_latest_call() {
        let i = parse(ROLLOUT);
        assert_eq!(i.name().as_deref(), Some("fast_explorer Ohm"));
        assert_eq!((i.model.as_deref(), i.tokens, i.activity.as_deref()), (Some("gpt-6-luna"), Some(17000), Some("shell")));
        let c = parse(ROLLOUT.lines().take(3).collect::<Vec<_>>().join("\n").as_str());
        assert_eq!(c.activity.as_deref(), Some("exec rg --files | wc -l"));
    }

    #[test]
    fn the_real_shape_of_a_rollout_is_read() {
        let i = parse(include_str!("../../tests/fixtures/codex/subagent_rollout.jsonl"));
        assert_eq!(i.name().as_deref(), Some("fast_explorer Ohm"));
        assert_eq!((i.model.as_deref(), i.tokens), (Some("gpt-6-luna"), Some(17000)));
        assert_eq!(i.activity.as_deref(), Some("exec_command"));
        // only the nested `source.subagent.thread_spawn` names the role
        let nested =
            r#"{"type":"session_meta","payload":{"source":{"subagent":{"thread_spawn":{"agent_role":"r","agent_nickname":"N"}}}}}"#;
        assert_eq!(parse(nested).name().as_deref(), Some("r N"));
    }

    #[test]
    fn a_thread_is_found_by_its_id_under_the_dated_folders_only() {
        let dir = std::env::temp_dir().join(format!("miso-rollout-{}", std::process::id()));
        let day = dir.join("2026/12/23");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-2026-12-23T13-28-09-01a2a2df-8d86.jsonl"), ROLLOUT).unwrap();
        assert!(find(&dir, "01a2a2df-8d86").is_some());
        assert!(read(&dir, "01a2a2df-8d86").is_some_and(|i| i.tokens == Some(17000)));
        assert!(find(&dir, "01a2a2df-0000").is_none());
        assert!(find(&dir, "../../etc/passwd").is_none(), "ids are hex and dashes only");
        assert!(find(&dir, "").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
