//! One adapter per native CLI. An adapter only knows how to build the argv
//! for its CLI and how to read its structured output. Process supervision
//! (spawn, stream, cancel, status) is shared in `supervisor.rs`.

pub mod antigravity;
pub mod claude;
pub mod codex;
#[cfg(test)]
mod replay;

use crate::registry::{AgentKind, Profile};
use std::process::Command;

/// Normalized events extracted from a CLI's output.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Native session/conversation id (for resume).
    Session(String),
    /// Model actually used, as reported by the CLI (resolves aliases like "sonnet").
    Model(String),
    /// Quota windows reported natively by the CLI in its event stream. Only Claude Code does
    /// (checked against recorded output): `codex exec --json` and `agy` stream-json carry none,
    /// Codex quotas come from `codex app-server` (see `quotas.rs`).
    RateLimits(Vec<LimitWindow>),
    /// Complete assistant message.
    Text(String),
    /// Streamed fragment of an assistant message.
    TextDelta(String),
    /// Tool call / action performed by the agent (short description).
    Tool(String),
    /// Tool call with an id, so that its result can be attached to it.
    ToolCall { id: String, title: String, input: serde_json::Value },
    /// Result of the tool call `id`: success and its output (or error message).
    ToolResult { id: String, ok: bool, output: String },
    /// Number of tool calls denied because nobody could approve them.
    Denials(usize),
    /// Non-fatal problem reported by the agent (failed tool, warning).
    Warning(String),
    /// Something requiring user intervention (e.g. permission denied).
    Blocked(String),
    Usage { input_tokens: Option<u64>, output_tokens: Option<u64>, cost_usd: Option<f64> },
    /// The agent's plan / to-do list, replaced as a whole at each update: (status, step), status
    /// being pending | in_progress | completed.
    Plan(Vec<(String, String)>),
    /// Context window: tokens in the context after the latest model call, and the window size
    /// when the CLI reports it.
    Context { used: Option<u64>, window: Option<u64> },
    /// End of turn as reported by the agent. `ok=false` → technical failure.
    Result { ok: bool, detail: Option<String>, final_text: Option<String> },
}

/// One quota window as reported in the CLI's own event stream.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LimitWindow {
    /// CLI-provided window name, e.g. "five_hour", "seven_day".
    pub window: String,
    /// 0.0–1.0 when reported.
    pub utilization: Option<f64>,
    /// Unix seconds.
    pub resets_at: Option<u64>,
    pub status: Option<String>,
}

pub struct Launch<'a> {
    pub exe: &'a str,
    pub profile: &'a Profile,
    pub prompt: &'a str,
    /// Native session id to resume, if this is a continuation.
    pub resume: Option<&'a str>,
}

pub trait Adapter {
    /// Build the process (argv only, no shell). cwd is set by the supervisor.
    fn command(&self, l: &Launch) -> Command;
    /// Whether the prompt is written to stdin (else it is in argv).
    fn prompt_on_stdin(&self) -> bool;
    /// Parse one stdout line. Unknown lines → empty vec.
    fn parse_line(&self, line: &str) -> Vec<Event>;
    /// Command the user can type to continue interactively (e.g. to grant permissions).
    fn interactive_resume_hint(&self, exe: &str, session: &str) -> String;
    /// Arguments (after the executable) that open the native *interactive* UI with
    /// `l.prompt` as first message. `new_session` is a UUID the CLI may adopt as its
    /// session id (only claude supports choosing it). Used by the embedded terminal.
    fn interactive_args(&self, l: &Launch, new_session: &str) -> Vec<String>;
    /// Whether `interactive_args` makes the CLI use `new_session` as its session id.
    fn adopts_session_id(&self) -> bool {
        false
    }
}

pub fn for_agent(kind: AgentKind) -> Box<dyn Adapter> {
    match kind {
        AgentKind::Claude => Box::new(claude::Claude),
        AgentKind::Codex => Box::new(codex::Codex),
        AgentKind::Antigravity => Box::new(antigravity::Antigravity),
    }
}

/// Extra arguments for a headless turn, by permission level (`chat.permissions`).
/// Nobody can answer a native permission prompt in headless mode, so the level says
/// what the agent may do on its own. Flags verified with each CLI's `--help`; only `all`
/// bypasses the sandbox and the approvals. Codex: `-c` because `exec resume` has no `-s`.
pub fn headless_permission_args(kind: AgentKind, level: &str) -> Vec<String> {
    let v: &[&str] = match (kind, level) {
        (AgentKind::Claude, "edits") => &["--permission-mode", "acceptEdits"],
        (AgentKind::Claude, "auto") => &["--permission-mode", "auto"],
        (AgentKind::Claude, "all") => &["--dangerously-skip-permissions"],
        (AgentKind::Codex, "read") => &["-c", "sandbox_mode=\"read-only\""],
        (AgentKind::Codex, "all") => &["-c", "sandbox_mode=\"danger-full-access\"", "-c", "approval_policy=\"never\""],
        (AgentKind::Codex, _) => &["-c", "sandbox_mode=\"workspace-write\""],
        // agy: its default print mode already edits and runs commands (per the user's agy
        // settings), while `--mode=accept-edits` denies commands and `--mode=auto` is not
        // available on every account. `--mode=plan` writes nothing in the project.
        (AgentKind::Antigravity, "read") => &["--mode=plan"],
        _ => &[],
    };
    v.iter().map(|s| s.to_string()).collect()
}

/// Arguments that reopen `session` in the agent's native interactive UI, same model/effort.
pub fn native_resume_args(p: &Profile, session: &str) -> Vec<String> {
    let mut a: Vec<String> = vec![];
    match p.agent {
        AgentKind::Claude => {
            if let Some(m) = &p.model {
                a.extend(["--model".into(), m.clone()]);
            }
            if let Some(e) = &p.effort {
                a.extend(["--effort".into(), e.clone()]);
            }
            a.extend(["--resume".into(), session.into()]);
        }
        AgentKind::Codex => {
            a.push("resume".into());
            if let Some(m) = &p.model {
                a.extend(["-m".into(), m.clone()]);
            }
            if let Some(e) = &p.effort {
                a.extend(["-c".into(), format!("model_reasoning_effort=\"{e}\"")]);
            }
            a.push(session.into());
        }
        AgentKind::Antigravity => {
            if let Some(m) = &p.model {
                a.push(format!("--model={m}"));
            }
            if let Some(e) = &p.effort {
                a.push(format!("--effort={e}"));
            }
            a.push(format!("--conversation={session}"));
        }
    }
    a
}

/// Shorten a value for a one-line display.
pub fn short(s: &str, max: usize) -> String {
    let s: String = s.chars().map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c }).collect();
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max).collect::<String>())
    } else {
        s
    }
}

#[cfg(test)]
mod interactive_tests {
    use super::*;

    #[test]
    fn all_level_turns_the_safety_off() {
        assert_eq!(headless_permission_args(AgentKind::Claude, "all"), vec!["--dangerously-skip-permissions"]);
        let codex = headless_permission_args(AgentKind::Codex, "all").join(" ");
        assert!(codex.contains("danger-full-access") && codex.contains("approval_policy=\"never\""));
        assert_eq!(headless_permission_args(AgentKind::Codex, "edits").join(" "), "-c sandbox_mode=\"workspace-write\"");
    }

    fn prof(agent: AgentKind, extra: &[&str]) -> Profile {
        Profile {
            id: "x".into(),
            agent,
            model: Some("m1".into()),
            effort: Some("high".into()),
            enabled: true,
            strengths: vec![],
            notes: None,
            cost_tier: None,
            extra_args: extra.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn args(kind: AgentKind, prompt: &str, resume: Option<&str>) -> Vec<String> {
        let p = prof(kind, &["--extra"]);
        for_agent(kind).interactive_args(&Launch { exe: "x", profile: &p, prompt, resume }, "uuid-1")
    }

    #[test]
    fn interactive_argv_matches_each_cli() {
        assert_eq!(
            args(AgentKind::Claude, "-p task", None),
            ["--model", "m1", "--effort", "high", "--session-id", "uuid-1", "--extra", "--", "-p task"]
        );
        assert_eq!(args(AgentKind::Claude, "t", Some("s1"))[4..6], ["--resume", "s1"]);
        assert_eq!(
            args(AgentKind::Codex, "-p task", None),
            ["-m", "m1", "-c", "model_reasoning_effort=\"high\"", "--extra", "--", "-p task"]
        );
        assert_eq!(args(AgentKind::Codex, "t", Some("s1")), ["resume", "-m", "m1", "-c", "model_reasoning_effort=\"high\"", "--extra", "--", "s1", "t"]);
        assert_eq!(
            args(AgentKind::Antigravity, "-p task", None),
            ["--prompt-interactive=-p task", "--model=m1", "--effort=high", "--extra"]
        );
        assert!(for_agent(AgentKind::Claude).adopts_session_id());
        assert!(!for_agent(AgentKind::Codex).adopts_session_id());
        assert!(!for_agent(AgentKind::Antigravity).adopts_session_id());
    }
}
