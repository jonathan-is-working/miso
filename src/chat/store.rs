//! Saved conversations: one JSON file per conversation in `<state>/chats/`, written after
//! every finished message. Listed by `/sessions` and `miso sessions`, reopened by `/resume`
//! and `miso --resume`. The native sessions of the agents are saved with them, so a resumed
//! conversation continues each agent's own session.

use crate::registry::{AgentKind, Profile};
use crate::selector::Decision;
use crate::sessions;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v", rename_all = "snake_case")]
pub enum SavedPart {
    Text(String),
    Tool(String),
    Warn(String),
    Blocked(String),
    Steer(String),
}

/// What a fusion tier recorded on an entry: the plan of the turn, its outcome, and for a pass
/// of a reviewed turn its role and verdict. Absent on a plain turn (and in older files).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedFusion {
    /// Pattern, reason and reviewers chosen for the turn (main entry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// How the chain ended, one line (main entry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// main, judge, critic, escalate, revise (a pass of a reviewed turn).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// accept, revise, reject or unknown (a reviewer pass), with the number of issues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    #[serde(default)]
    pub issues: usize,
    /// The verdict as it was shown, line by line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedEntry {
    Turn {
        user: String,
        skill: Option<String>,
        decision: Option<Decision>,
        #[serde(default)]
        notes: Vec<String>,
        parts: Vec<SavedPart>,
        /// done | failed | interrupted
        state: String,
        error: Option<String>,
        model: Option<String>,
        elapsed_ms: u64,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        #[serde(default)]
        handed: usize,
        session: Option<String>,
        /// snapshot of the files before the turn (`/undo`)
        #[serde(default)]
        snap: Option<String>,
        /// snapshot taken when the turn ended
        #[serde(default)]
        snap_end: Option<String>,
        /// Saved by a version that records end snapshots: a missing `snap_end` then means it
        /// was never stored, not that the conversation is old (absent = false = legacy).
        #[serde(default)]
        snap_v2: bool,
        #[serde(default)]
        undone: bool,
        #[serde(default)]
        aside: bool,
        /// a failed attempt that was retried on another agent: not handed to the next agent
        #[serde(default)]
        superseded: bool,
        /// one line about a finished review, handed to later agents instead of its text
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review_note: Option<String>,
        /// the reviewed turn this entry belongs to
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chain_id: Option<String>,
        /// the task record of the run, so that undo and verdicts can still be marked after a resume
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        /// the message as typed (large pastes as markers), when it differs from `user`
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
        /// fusion plan, outcome and pass verdict
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fusion: Option<SavedFusion>,
    },
    Shell {
        cmd: String,
        output: String,
        code: Option<i32>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    pub agent: AgentKind,
    pub id: String,
    pub profile: Profile,
    pub seen: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedChat {
    pub id: String,
    pub project: String,
    pub cwd: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub title: String,
    pub entries: Vec<SavedEntry>,
    pub sessions: Vec<SavedSession>,
}

impl SavedChat {
    pub fn messages(&self) -> usize {
        self.entries.iter().filter(|e| matches!(e, SavedEntry::Turn { .. })).count()
    }

    /// Agents that answered in this conversation, in order of first appearance.
    pub fn agents(&self) -> Vec<String> {
        let mut v: Vec<String> = vec![];
        for e in &self.entries {
            if let SavedEntry::Turn { decision: Some(d), .. } = e {
                let a = match d.profile.agent {
                    AgentKind::Antigravity => "agy".to_string(),
                    _ => d.profile.agent_name(),
                };
                if !v.contains(&a) {
                    v.push(a);
                }
            }
        }
        v
    }
}

pub fn dir() -> PathBuf {
    sessions::default_dir().join("chats")
}

pub fn new_id() -> String {
    let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    format!("c{millis:x}")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

pub fn save(c: &SavedChat) -> Result<(), String> {
    save_in(&dir(), c)
}

fn save_in(d: &std::path::Path, c: &SavedChat) -> Result<(), String> {
    std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    let path = d.join(format!("{}.json", c.id));
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string(c).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

pub fn load(id: &str) -> Result<SavedChat, String> {
    load_in(&dir(), id)
}

fn load_in(d: &std::path::Path, id: &str) -> Result<SavedChat, String> {
    if !valid_id(id) {
        return Err(format!("invalid session id: {id}"));
    }
    let path = d.join(format!("{id}.json"));
    let text = std::fs::read_to_string(&path).map_err(|_| format!("session not found: {id}"))?;
    serde_json::from_str(&text).map_err(|e| format!("session {id} is unreadable: {e}"))
}

pub fn delete(id: &str) -> Result<(), String> {
    if !valid_id(id) {
        return Err(format!("invalid session id: {id}"));
    }
    let p = dir().join(format!("{id}.json"));
    std::fs::remove_file(&p).map_err(|e| format!("cannot delete {}: {e}", p.display()))
}

/// Saved conversations, most recent first; only those of `project` when given.
pub fn list(project: Option<&str>) -> Vec<SavedChat> {
    list_in(&dir(), project)
}

fn list_in(d: &std::path::Path, project: Option<&str>) -> Vec<SavedChat> {
    let Ok(rd) = std::fs::read_dir(d) else { return vec![] };
    let mut v: Vec<SavedChat> = rd
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|t| serde_json::from_str::<SavedChat>(&t).ok())
        .filter(|c| project.is_none_or(|p| c.project == p))
        .collect();
    v.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    v
}

/// "5 min ago", "3 h ago", or the date.
pub fn ago(ts: u64) -> String {
    let d = sessions::now().saturating_sub(ts);
    match d {
        d if d < 60 => "just now".into(),
        d if d < 3600 => format!("{} min ago", d / 60),
        d if d < 86_400 => format!("{} h ago", d / 3600),
        d if d < 7 * 86_400 => format!("{} d ago", d / 86_400),
        _ => sessions::fmt_ts(ts),
    }
}

/// Plain-text listing for `miso sessions`.
pub fn print_list(project: &str, all: bool) {
    let v = list(if all { None } else { Some(project) });
    if v.is_empty() {
        if all {
            println!("No saved session.");
        } else {
            println!("No session for {project} (`miso sessions --all` for every project).");
        }
        return;
    }
    for c in &v {
        let place = if all { format!("  {}", c.project) } else { String::new() };
        println!(
            "{}  {:<14} {:>3} msg  {:<16} {}{place}",
            c.id,
            ago(c.updated_at),
            c.messages(),
            c.agents().join(", "),
            crate::adapters::short(&c.title, 60)
        );
    }
    println!("\nResume: miso --resume <id>   (or /resume inside miso; `miso --resume` alone: the project's most recent)");
}

/// A conversation in which some turn stored an end snapshot was saved by code that tracked
/// them (`snap_end` is older than `snap_v2`): a missing one elsewhere is a loss, not legacy.
pub fn any_end_snap(entries: &[SavedEntry]) -> bool {
    entries.iter().any(|e| matches!(e, SavedEntry::Turn { snap_end: Some(_), .. }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_listing() {
        let tmp = std::env::temp_dir().join(format!("sr-chats-{}", std::process::id()));
        let c = SavedChat {
            id: new_id(),
            project: "/p".into(),
            cwd: "/p".into(),
            created_at: 1,
            updated_at: sessions::now(),
            title: "salut".into(),
            entries: vec![
                SavedEntry::Shell { cmd: "ls".into(), output: "a".into(), code: Some(0) },
                SavedEntry::Turn {
                    user: "salut".into(),
                    skill: None,
                    decision: None,
                    notes: vec![],
                    parts: vec![SavedPart::Text("Salut !".into())],
                    state: "done".into(),
                    error: None,
                    model: None,
                    elapsed_ms: 10,
                    input_tokens: None,
                    output_tokens: None,
                    handed: 0,
                    session: None,
                    snap: Some("abc".into()),
                    snap_end: None,
                    snap_v2: false,
                    undone: false,
                    aside: false,
                    superseded: false,
                    review_note: None,
                    chain_id: None,
                    task_id: None,
                    display: None,
                    fusion: None,
                },
            ],
            sessions: vec![],
        };
        save_in(&tmp, &c).unwrap();
        let back = load_in(&tmp, &c.id).unwrap();
        assert_eq!(back.title, "salut");
        assert_eq!(back.messages(), 1);
        assert_eq!(list_in(&tmp, Some("/p")).len(), 1);
        assert!(list_in(&tmp, Some("/autre")).is_empty());
        assert!(load_in(&tmp, "../x").is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn replies_saved_before_end_snapshots_are_legacy_and_new_ones_are_not() {
        let old = r#"{"kind":"turn","user":"u","skill":null,"decision":null,"parts":[],"state":"done","error":null,"model":null,
            "elapsed_ms":1,"input_tokens":null,"output_tokens":null,"handed":0,"session":null,"snap":"abc"}"#;
        let SavedEntry::Turn { snap_v2, snap_end, .. } = serde_json::from_str(old).unwrap() else { panic!() };
        assert!(!snap_v2 && snap_end.is_none());
        let new = old.replace("\"snap\":\"abc\"", "\"snap\":\"abc\",\"snap_v2\":true");
        let SavedEntry::Turn { snap_v2, .. } = serde_json::from_str(&new).unwrap() else { panic!() };
        assert!(snap_v2);
        assert!(crate::chat::state::Reply::new().snap_v2);
    }

    #[test]
    fn the_task_id_survives_a_save_and_old_files_load_without_it() {
        let old = r#"{"kind":"turn","user":"u","skill":null,"decision":null,"parts":[],"state":"done","error":null,"model":null,
            "elapsed_ms":1,"input_tokens":null,"output_tokens":null,"handed":0,"session":null,"snap":"abc"}"#;
        let SavedEntry::Turn { task_id, .. } = serde_json::from_str(old).unwrap() else { panic!() };
        assert!(task_id.is_none());
        let new = old.replace("\"snap\":\"abc\"", "\"snap\":\"abc\",\"task_id\":\"t-1\"");
        let SavedEntry::Turn { task_id, .. } = serde_json::from_str(&new).unwrap() else { panic!() };
        assert_eq!(task_id.as_deref(), Some("t-1"));
    }

    #[test]
    fn the_fusion_summary_survives_a_save_and_old_files_load_without_it() {
        use crate::chat::state::Reply;
        let mut r = Reply::new();
        r.fusion_note = Some("fusion·high · cascade — why".into());
        r.fusion_summary = Some("◆ fusion·high · cascade · a → judge b ✓ accept".into());
        r.role = Some(crate::fusion::Role::Judge);
        r.verdict = Some(("revise".into(), 2));
        r.verdict_lines = vec!["◆ judge b: revise · 2 issues".into()];
        r.usage.cost_usd = Some(0.02);
        let json = serde_json::to_string(&r.save_fusion().unwrap()).unwrap();
        let mut back = Reply::new();
        back.load_fusion(&serde_json::from_str(&json).unwrap());
        assert_eq!(back.fusion_summary, r.fusion_summary);
        assert_eq!(back.role, Some(crate::fusion::Role::Judge));
        assert_eq!(back.verdict, Some(("revise".into(), 2)));
        assert_eq!(back.verdict_lines, r.verdict_lines);
        assert_eq!(back.usage.cost_usd, Some(0.02));
        assert!(Reply::new().save_fusion().is_none(), "a plain turn saves nothing");
        let old = r#"{"kind":"turn","user":"u","skill":null,"decision":null,"parts":[],"state":"done","error":null,"model":null,
            "elapsed_ms":1,"input_tokens":null,"output_tokens":null,"handed":0,"session":null}"#;
        let SavedEntry::Turn { fusion, .. } = serde_json::from_str(old).unwrap() else { panic!() };
        assert!(fusion.is_none());
    }

    #[test]
    fn a_conversation_with_any_stored_end_snapshot_is_not_legacy() {
        let turn = |end: &str| {
            let j = format!(
                r#"{{"kind":"turn","user":"u","skill":null,"decision":null,"parts":[],"state":"done","error":null,"model":null,
                "elapsed_ms":1,"input_tokens":null,"output_tokens":null,"handed":0,"session":null,"snap":"a"{end}}}"#
            );
            serde_json::from_str::<SavedEntry>(&j).unwrap()
        };
        assert!(!any_end_snap(&[turn(""), turn("")]));
        assert!(any_end_snap(&[turn(""), turn(r#","snap_end":"e""#)]));
    }
}
