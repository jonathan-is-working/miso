//! The subagents a Claude turn spawns (`Agent` / `Task` tool calls), shown to the client as
//! threads of their own: each one gets a deterministic UUID, a record on disk
//! (`<state>/subagents/<uuid>.json`) and, when read, turns built from Claude's own transcript
//! (`projects/<cwd>/<session>/subagents/agent-<id>.jsonl`) by the same translator as a live turn.

use super::live::{claude_home, claude_transcript};
use super::translate::{cut, NoDiff, Translator, OUTPUT_MAX};
use crate::adapters::claude::Claude;
use crate::adapters::{short, Adapter};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::BufRead;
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
    crate::private::dir(&d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    let (path, tmp) = (d.join(format!("{}.json", c.id)), d.join(format!("{}.json.tmp", c.id)));
    let body = serde_json::to_string(c).map_err(|e| e.to_string())?;
    crate::private::write_via(&tmp, &path, body.as_bytes()).map_err(|e| format!("cannot write {}: {e}", path.display()))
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

/// The turns of a subagent, one per prompt, built line by line from its transcript by the
/// translator the live turns go through: the same for a whole file and for one being written.
pub struct Builder {
    thread: String,
    cwd: PathBuf,
    prompt: String,
    done: Vec<Value>,
    open: Option<Translator>,
    /// The first turn was opened from the record: the transcript's first prompt repeats it.
    echo: bool,
}

impl Builder {
    fn empty(c: &Child) -> Builder {
        Builder { thread: c.id.clone(), cwd: c.cwd.clone().into(), prompt: c.prompt.clone(), done: vec![], open: None, echo: false }
    }

    /// The builder of a running child, and the notifications that open its first turn: the prompt
    /// is known before Claude writes anything.
    pub fn new(c: &Child) -> (Builder, Vec<Value>) {
        let mut b = Builder::empty(c);
        b.echo = !c.prompt.is_empty();
        let out = if b.echo { b.start(&c.prompt) } else { vec![] };
        (b, out)
    }

    fn start(&mut self, prompt: &str) -> Vec<Value> {
        let mut out = self.finish("completed");
        let turn = format!("t{:03}-{}", self.done.len() + 1, self.thread);
        let mut t = Translator::new(&self.thread, &turn, &self.cwd, Box::new(NoDiff)).standalone();
        out.extend(t.begin(None, &[json!({"type": "text", "text": cut(prompt, OUTPUT_MAX), "text_elements": []})]));
        self.open = Some(t);
        out
    }

    /// The notifications one transcript line makes.
    pub fn line(&mut self, line: &str) -> Vec<Value> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![] };
        if let Some(p) = prompt_of(&v) {
            return if std::mem::take(&mut self.echo) { vec![] } else { own(self.start(&p)) };
        }
        let events = Claude.parse_line(line);
        if events.is_empty() {
            return vec![];
        }
        self.echo = false;
        let mut out = if self.open.is_none() { self.start(&self.prompt.clone()) } else { vec![] };
        if let Some(t) = self.open.as_mut() {
            for ev in events {
                out.extend(t.event(ev));
            }
        }
        own(out)
    }

    /// Ends the open turn: completed | failed | interrupted.
    pub fn finish(&mut self, status: &str) -> Vec<Value> {
        let Some(mut t) = self.open.take() else { return vec![] };
        let out = t.finish(status, None);
        self.done.push(t.history_turn());
        own(out)
    }

    /// The turns so far, the open one in progress.
    pub fn turns(&self) -> Vec<Value> {
        self.done.iter().cloned().chain(self.open.as_ref().map(Translator::live_turn)).collect()
    }
}

/// Without what only the parent thread tells the client (the agent list, a diff nobody computed).
fn own(mut notes: Vec<Value>) -> Vec<Value> {
    notes.retain(|n| !matches!(n["method"].as_str(), Some("model/rerouted" | "turn/diff/updated")));
    notes
}

/// The turns of a subagent that is over. Without a transcript the turn is the prompt alone.
pub fn turns(c: &Child, transcript: Option<&Path>) -> Vec<Value> {
    let mut b = Builder::empty(c);
    if let Some(f) = transcript.and_then(|p| std::fs::File::open(p).ok()) {
        for line in std::io::BufReader::new(f).split(b'\n').map_while(Result::ok) {
            b.line(&String::from_utf8_lossy(&line));
        }
    }
    if b.open.is_none() && b.done.is_empty() {
        b.start(&c.prompt);
    }
    b.finish("completed");
    b.turns()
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
        let c = child();
        let path = fixture();
        let t = turns(&c, Some(&path));
        assert_eq!(t.len(), 1);
        let kinds: Vec<&str> = t[0]["items"].as_array().unwrap().iter().filter_map(|i| i["type"].as_str()).collect();
        assert_eq!(kinds.first(), Some(&"userMessage"), "{kinds:?}");
        assert!(kinds.contains(&"commandExecution") && kinds.last() == Some(&"agentMessage"), "{kinds:?}");
        // no transcript yet: the prompt alone
        let t = turns(&c, None);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0]["items"][0]["content"][0]["text"], c.prompt.as_str());
    }

    fn child() -> Child {
        Child {
            id: child_uuid("toolu_X"),
            parent: "p".into(),
            tool_use_id: "toolu_X".into(),
            session: None,
            cwd: "/tmp".into(),
            description: "count".into(),
            agent_type: "Explore".into(),
            prompt: "Count the files in /tmp/work".into(),
            model: None,
            created: 1,
        }
    }

    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude/subagent_transcript.jsonl")
    }

    fn ids(turns: &[Value]) -> Vec<(String, String)> {
        turns.iter().flat_map(|t| t["items"].as_array().unwrap().iter().map(|i| (t["id"].to_string(), i["id"].to_string()))).collect()
    }

    #[test]
    fn line_by_line_gives_the_turns_and_the_item_ids_of_a_whole_read() {
        let c = child();
        let text = std::fs::read_to_string(fixture()).unwrap();
        let (mut b, mut notes) = Builder::new(&c);
        for line in text.lines() {
            notes.extend(b.line(line));
        }
        notes.extend(b.finish("completed"));
        let whole = turns(&c, Some(&fixture()));
        assert_eq!(ids(&b.turns()), ids(&whole));
        // every item is announced completed once, under the id the read gives it
        let sent: Vec<String> =
            notes.iter().filter(|n| n["method"] == "item/completed").map(|n| n["params"]["item"]["id"].to_string()).collect();
        assert_eq!(sent, ids(&whole).into_iter().map(|(_, i)| i).collect::<Vec<_>>());
        assert!(notes.iter().all(|n| n["params"]["threadId"] == c.id.as_str() && n["method"] != "model/rerouted"));
        assert_eq!(notes.last().unwrap()["method"], "turn/completed");
    }

    #[test]
    fn a_running_snapshot_shows_the_open_tool_call_in_progress() {
        let (mut b, opened) = Builder::new(&child());
        assert_eq!(opened[1]["method"], "turn/started");
        assert_eq!(b.turns()[0]["status"], "inProgress");
        let call =
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}]}}"#;
        let started = b.line(call);
        let t = &b.turns()[0];
        let item = &t["items"][1];
        assert_eq!((t["status"].as_str(), item["status"].as_str()), (Some("inProgress"), Some("inProgress")));
        assert_eq!(item["id"], started.last().unwrap()["params"]["item"]["id"]);
        let ended = b.finish("interrupted");
        assert_eq!(ended.last().unwrap()["params"]["turn"]["status"], "interrupted");
        assert_eq!(b.turns()[0]["items"][1]["status"], "failed");
    }
}
