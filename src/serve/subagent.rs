//! The subagents a Claude turn spawns (`Agent` / `Task` tool calls), shown to the client as
//! threads of their own: each one gets a deterministic UUID, a record on disk
//! (`<state>/subagents/<uuid>.json`) and, when read, turns built from Claude's own transcript
//! (`projects/<cwd>/<session>/subagents/agent-<id>.jsonl`) by the same translator as a live turn.

use super::live::{claude_home, claude_transcript};
use super::translate::{NoDiff, Translator};
use crate::adapters::claude::Claude;
use crate::adapters::{short, Adapter};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// What is kept of one subagent: enough to find its transcript and to draw its thread.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Child {
    pub id: String,
    /// The thread that spawned it.
    pub parent: String,
    pub tool_use_id: String,
    /// The Claude session whose `subagents/` folder holds the transcript.
    pub session: Option<String>,
    pub cwd: String,
    pub description: String,
    pub agent_type: String,
    pub prompt: String,
    pub model: Option<String>,
    pub created: u64,
}

fn fnv(seed: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(seed, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

/// The thread id of the subagent a tool call launched: a UUID (the client only accepts those)
/// derived from the tool call id, so the same call always has the same thread.
pub fn child_uuid(tool_use_id: &str) -> String {
    let b = tool_use_id.as_bytes();
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&fnv(0xcbf2_9ce4_8422_2325, b).to_be_bytes());
    bytes[8..].copy_from_slice(&fnv(0x8422_2325_cbf2_9ce4, b).to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h: String = bytes.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

fn dir(state: &Path) -> PathBuf {
    state.join("subagents")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

pub fn save(state: &Path, c: &Child) -> Result<(), String> {
    if !valid_id(&c.id) {
        return Err("invalid subagent id".into());
    }
    let d = dir(state);
    std::fs::create_dir_all(&d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    let (path, tmp) = (d.join(format!("{}.json", c.id)), d.join(format!("{}.json.tmp", c.id)));
    let body = serde_json::to_string(c).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

pub fn load(state: &Path, id: &str) -> Option<Child> {
    if !valid_id(id) {
        return None;
    }
    serde_json::from_str(&std::fs::read_to_string(dir(state).join(format!("{id}.json"))).ok()?).ok()
}

/// The subagents spawned by `parent` (every one when `None`), the newest first.
pub fn children(state: &Path, parent: Option<&str>) -> Vec<Child> {
    let mut v: Vec<Child> = std::fs::read_dir(dir(state))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_str::<Child>(&std::fs::read_to_string(e.path()).ok()?).ok())
        .filter(|c| parent.is_none_or(|p| c.parent == p))
        .collect();
    v.sort_by(|a, b| b.created.cmp(&a.created).then(b.id.cmp(&a.id)));
    v
}

/// The thread as the client reads it: a `threadSpawn` sub-agent of `c.parent` that takes no input.
pub fn thread_value(c: &Child, turns: Vec<Value>) -> Value {
    let label = short(if c.description.is_empty() { &c.agent_type } else { &c.description }, 40);
    json!({
        "id": c.id,
        "environments": [{"environmentId": "local", "cwd": c.cwd, "runtimeWorkspaceRoots": [c.cwd]}],
        "extra": null, "sessionId": c.id, "forkedFromId": null, "attachedToThreadId": null, "parentThreadId": c.parent,
        "preview": short(&c.prompt, 160), "ephemeral": false, "section": null, "sectionEnteredAt": null, "projectId": null,
        "historyMode": "legacy", "modelProvider": "miso",
        "model": c.model.clone().unwrap_or_else(|| "miso".into()), "reasoningEffort": "medium",
        "createdAt": c.created, "updatedAt": c.created, "recencyAt": c.created,
        "status": {"type": "idle"}, "path": null, "cwd": c.cwd, "cliVersion": env!("CARGO_PKG_VERSION"),
        "originator": "miso",
        "source": {"subAgent": {"thread_spawn": {
            "parent_thread_id": c.parent, "depth": 1, "agent_path": null, "agent_nickname": label, "agent_role": c.agent_type,
        }}},
        "canAcceptDirectInput": false, "threadSource": "subagent",
        "agentNickname": label, "agentRole": c.agent_type, "gitInfo": null, "name": label,
        "daybreakEnabled": null, "daybreakProgramPropagationEnrolled": false, "turns": turns,
    })
}

/// The text of a user line that is a prompt (not the result of a tool call).
fn prompt_of(v: &Value) -> Option<String> {
    if v["type"] != "user" {
        return None;
    }
    match &v["message"]["content"] {
        Value::String(s) => Some(s.clone()),
        Value::Array(a) if !a.iter().any(|b| b["type"] == "tool_result") => {
            let t: Vec<&str> = a.iter().filter_map(|b| b["text"].as_str()).collect();
            Some(t.join("\n")).filter(|t| !t.is_empty())
        }
        _ => None,
    }
}

/// The turns of a subagent: one per prompt of its transcript, built by the translator the live
/// turns go through. Without a transcript (not written yet) the turn is the prompt alone.
pub fn turns(c: &Child, transcript: Option<&Path>) -> Vec<Value> {
    let text = transcript.and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let mut done: Vec<Value> = vec![];
    let mut open: Option<Translator> = None;
    let cwd = Path::new(&c.cwd);
    let start = |prompt: &str, done: &mut Vec<Value>, open: &mut Option<Translator>| {
        if let Some(mut t) = open.take() {
            t.finish("completed", None);
            done.push(t.history_turn());
        }
        let mut t = Translator::new(&c.id, &format!("t{:03}-{}", done.len() + 1, c.id), cwd, Box::new(NoDiff)).standalone();
        t.begin(None, &[json!({"type": "text", "text": prompt, "text_elements": []})]);
        *open = Some(t);
    };
    let first = !text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).any(|v| prompt_of(&v).is_some());
    if first {
        start(&c.prompt, &mut done, &mut open);
    }
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if let Some(p) = prompt_of(&v) {
            start(&p, &mut done, &mut open);
        } else if let Some(t) = open.as_mut() {
            for ev in Claude.parse_line(line) {
                t.event(ev);
            }
        }
    }
    if let Some(mut t) = open.take() {
        t.finish("completed", None);
        done.push(t.history_turn());
    }
    done
}

/// The transcript Claude wrote for this subagent, when it exists yet.
pub fn transcript(c: &Child) -> Option<PathBuf> {
    claude_transcript(&claude_home()?, c.session.as_deref()?, &c.tool_use_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_thread_id_is_a_stable_uuid_of_the_tool_call() {
        let a = child_uuid("toolu_01ABC");
        assert_eq!(a, child_uuid("toolu_01ABC"));
        assert_ne!(a, child_uuid("toolu_01ABD"));
        let p: Vec<&str> = a.split('-').collect();
        assert_eq!(p.iter().map(|s| s.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
        assert!(p[2].starts_with('5') && "89ab".contains(&p[3][..1]), "{a}");
    }

    #[test]
    fn the_transcript_becomes_turns_with_the_prompt_the_tools_and_the_answer() {
        let c = Child {
            id: child_uuid("toolu_X"),
            parent: "p".into(),
            tool_use_id: "toolu_X".into(),
            session: None,
            cwd: "/tmp".into(),
            description: "count".into(),
            agent_type: "Explore".into(),
            prompt: "Count the files".into(),
            model: None,
            created: 1,
        };
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude/subagent_transcript.jsonl");
        let t = turns(&c, Some(&path));
        assert_eq!(t.len(), 1);
        let kinds: Vec<&str> = t[0]["items"].as_array().unwrap().iter().filter_map(|i| i["type"].as_str()).collect();
        assert_eq!(kinds.first(), Some(&"userMessage"), "{kinds:?}");
        assert!(kinds.contains(&"commandExecution") && kinds.last() == Some(&"agentMessage"), "{kinds:?}");
        // no transcript yet: the prompt alone
        let t = turns(&c, None);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0]["items"][0]["content"][0]["text"], "Count the files");
    }
}
