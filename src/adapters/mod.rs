//! One adapter per native CLI. An adapter only knows how to build the argv
//! for its CLI and how to read its structured output. Process supervision
//! (spawn, stream, cancel, status) is shared in `supervisor.rs`.

pub mod acp;
pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod codex_app;
pub mod codex_rollout;
pub mod image;
#[cfg(test)]
mod replay;

use crate::registry::{AgentKind, Config, Profile};
use serde_json::Value;
use std::process::Command;

/// `SubagentEnd` id for a CLI that does not say which subagent came back: every running one ends.
pub const ALL_SUBAGENTS: &str = "*";
/// `SubagentEnd` id for a CLI that reports a handback without saying whose: the one running the
/// longest ends (agy's `system_message` step), the others keep working.
pub const OLDEST_SUBAGENT: &str = "<oldest>";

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
    ToolCall {
        id: String,
        title: String,
        input: serde_json::Value,
    },
    /// Result of the tool call `id`: success and its output (or error message).
    ToolResult {
        id: String,
        ok: bool,
        output: String,
    },
    /// Number of tool calls denied because nobody could approve them.
    Denials(usize),
    /// Non-fatal problem reported by the agent (failed tool, warning).
    Warning(String),
    /// Something requiring user intervention (e.g. permission denied).
    Blocked(String),
    Usage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cost_usd: Option<f64>,
    },
    /// How much of the input of the last [`Event::Usage`] was read from the prompt cache.
    CachedInput(u64),
    /// The agent's plan / to-do list, replaced as a whole at each update: (status, step), status
    /// being pending | in_progress | completed.
    Plan(Vec<(String, String)>),
    /// Context window: tokens in the context after the latest model call, and the window size
    /// when the CLI reports it.
    Context {
        used: Option<u64>,
        window: Option<u64>,
    },
    /// A subagent the CLI spawned itself starts (Claude Agent/Task tool, Codex spawn_agent, Agy
    /// invoke_subagent): `id` keys the later events, `name` is its type, `task` what it was asked.
    SubagentStart {
        id: String,
        name: String,
        task: String,
    },
    /// What a running subagent does now (its latest tool) and its tokens: `tokens_add` is added
    /// to its total, `tokens` replaces the total when the CLI reports one.
    SubagentProgress {
        id: String,
        activity: Option<String>,
        tokens_add: u64,
        tokens: Option<u64>,
    },
    /// Nothing arrived for a moment (serve only): lets a throttled update go out late.
    Tick,
    /// A message of the user the agent took in while it worked (a steer), echoed by the CLI once
    /// it reached the conversation: its text and the id the message was sent with, when the CLI
    /// gives it back.
    UserText {
        text: String,
        id: Option<String>,
    },
    /// A steer reached the conversation (serve only: made from [`Event::UserText`] with the
    /// message the client sent).
    Steered {
        client_id: Option<String>,
        items: Vec<serde_json::Value>,
    },
    /// A subagent ended.
    SubagentEnd {
        id: String,
        ok: bool,
    },
    /// The agent waits for the user's permission (`chat.permissions = "ask"`).
    Approval(Box<Approval>),
    /// The agent no longer waits for its request `id`.
    ApprovalCancelled {
        id: Value,
    },
    /// The request to the client `request` is over (serve only): answered, or dropped.
    ApprovalResolved {
        request: String,
        call: String,
        allowed: bool,
    },
    /// End of turn as reported by the agent. `ok=false` → technical failure.
    Result {
        ok: bool,
        detail: Option<String>,
        final_text: Option<String>,
    },
}

/// A permission an agent asks for while it works.
#[derive(Debug, Clone, PartialEq)]
pub struct Approval {
    /// The agent's own id of the request: its answer carries it back.
    pub id: Value,
    /// Id of the tool call it is about.
    pub call: String,
    pub ask: Asked,
    /// Id of the request sent to the client (serve only, empty until then).
    pub request: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Asked {
    /// Claude: a tool and its input.
    Tool { name: String, input: Value, note: Option<String> },
    /// Codex: the parameters of its command approval request.
    Command { params: Value },
    /// Codex: the parameters of its file approval request, with the patch it is about.
    Files { params: Value, changes: Vec<Value> },
    /// Anything Miso cannot put to the user: refused.
    Unsupported,
}

/// The user's answer. Whatever is not clearly a yes is [`Answer::Decline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Accept,
    AcceptForSession,
    /// Refused: the agent goes on.
    Decline,
    /// Refused, and the turn stops.
    Cancel,
}

impl Answer {
    pub fn allows(self) -> bool {
        matches!(self, Answer::Accept | Answer::AcceptForSession)
    }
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
    /// Images attached to the prompt, read and checked already (empty for most launches).
    pub images: &'a [image::Image],
    /// Native session id to resume, if this is a continuation.
    pub resume: Option<&'a str>,
}

/// What a CLI can do, declared by its adapter. The rest of the code reads this instead of
/// testing the agent's name. Argv building and output parsing stay per agent.
#[derive(Debug, Clone, PartialEq)]
pub struct Capabilities {
    /// Levels of `chat.permissions` the CLI enforces natively in headless mode (see
    /// `resolve_level` for the others).
    pub permission_levels: &'static [&'static str],
    /// A tool approval can be asked to the user during a chat turn (claude: `miso __approve`
    /// MCP permission tool; codex: `codex app-server`).
    pub live_approvals: bool,
    /// Runs through a JSON-RPC app server (`codex app-server`) when `chat.codex_app_server` is on.
    pub app_server: bool,
    /// A message can be injected into the running turn.
    pub steer: bool,
    /// The running turn can be stopped cleanly (the CLI reports it as interrupted).
    pub interrupt: bool,
    /// A native session can be resumed headless.
    pub resume: bool,
    /// The CLI accepts a session id chosen by miso (interactive mode).
    pub choose_session_id: bool,
    /// `--effort` / reasoning effort is a setting of the CLI.
    pub efforts: bool,
    /// Quota windows come in the CLI's own event stream.
    pub reports_limits_in_stream: bool,
    /// Pictures can be handed to the CLI (the others get file paths in the prompt).
    pub images: bool,
    /// A session can be compacted headless.
    pub compact: bool,
}

pub trait Adapter {
    /// What this CLI can do.
    fn capabilities(&self) -> Capabilities;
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
    /// Whether this launch keeps the agent's stdin open to feed it messages while it works (the
    /// served turn of an agent that takes input mid-turn). The first message is the prompt.
    fn live_input(&self, _l: &Launch) -> bool {
        false
    }
    /// What a launch that does not keep its stdin open writes on it.
    fn stdin_text(&self, l: &Launch) -> String {
        l.prompt.to_string()
    }
    /// One message as the agent reads it on a live stdin (without the newline), with its own id.
    fn input_line(&self, text: &str, _id: &str) -> String {
        text.to_string()
    }
    /// The same with images, for an agent that takes them natively on its stdin.
    fn input_line_with_images(&self, text: &str, id: &str, _images: &[image::Image]) -> String {
        self.input_line(text, id)
    }
}

/// The flag that makes a Claude launch read its messages as stream-json: added to the served
/// turns only, the adapter reads it back to know the stdin stays open.
pub const CLAUDE_LIVE_FLAG: &str = "--replay-user-messages";

/// The session id miso picks for an interactive launch, when the CLI lets it choose one.
pub fn session_to_adopt(adapter: &dyn Adapter, new_session: &str) -> Option<String> {
    adapter.capabilities().choose_session_id.then(|| new_session.to_string())
}

pub fn for_agent(kind: AgentKind) -> Box<dyn Adapter> {
    match kind {
        AgentKind::Claude => Box::new(claude::Claude),
        AgentKind::Codex => Box::new(codex::Codex),
        AgentKind::Antigravity => Box::new(antigravity::Antigravity),
        AgentKind::Acp => Box::new(acp::Acp::default()),
    }
}

/// The adapter of a profile: for an ACP agent it knows the `[[acp]]` entry.
pub fn for_profile(cfg: &Config, p: &Profile) -> Box<dyn Adapter> {
    match (&p.acp, p.agent) {
        (Some(n), AgentKind::Acp) => Box::new(acp::Acp { def: cfg.acp_agent(n).cloned() }),
        _ => for_agent(p.agent),
    }
}

/// How the profile's agent honours the permission level.
pub fn profile_fit(cfg: &Config, p: &Profile, level: &str) -> Fit {
    agent_fit(p.agent, for_profile(cfg, p).capabilities().permission_levels, level)
}

/// `ask` is not a step of [`LEVELS`] (no other level may fall back to it): only claude and codex
/// can put their requests to the user, the others run as `edits`.
fn agent_fit(kind: AgentKind, native: &[&'static str], level: &str) -> Fit {
    match level {
        ASK if matches!(kind, AgentKind::Claude | AgentKind::Codex) => Fit::Native,
        ASK => resolve_level(native, "edits").or_stricter("edits"),
        _ => resolve_level(native, level),
    }
}

/// The session mode of an ACP profile that enforces `level`: the level is resolved first (a
/// level the agent lacks runs as the nearest one it has), then looked up in the `[[acp]]`
/// `modes`. None when the level that runs has no mode (`all`).
pub fn acp_level_mode(cfg: &Config, p: &Profile, level: &str) -> Option<String> {
    let run = match profile_fit(cfg, p, level) {
        Fit::Native => level,
        Fit::Stricter(l) | Fit::Looser(l) => l,
    };
    cfg.acp_agent(p.acp.as_deref()?)?.modes.get(run).cloned()
}

/// Visible warning when the profile's agent would run looser than `level`.
pub fn profile_permission_warning(cfg: &Config, p: &Profile, level: &str) -> Option<String> {
    match profile_fit(cfg, p, level) {
        Fit::Looser(to) => Some(format!(
            "{} has no '{level}' mode: it runs as '{to}' and may do more than asked (for instance run commands)",
            p.agent_name()
        )),
        Fit::Stricter(to) if level == ASK => {
            Some(format!("{} cannot ask for approval: it runs as '{to}' (edits files without asking, commands are denied)", p.agent_name()))
        }
        _ => None,
    }
}

/// The permission level that puts the agents' requests to the user (`miso serve`).
pub const ASK: &str = "ask";

/// The permission level of review passes: stricter than `read` where `read` is only a promise
/// (claude runs plan mode, codex its read-only sandbox, agy plan mode). Miso also checks the
/// working tree afterwards (`chat::review::enforce_read_only`).
pub const REVIEW: &str = "review";

/// Whether the profile can run a verified read-only review pass: the CLI agents always can; an
/// ACP agent only when its `[[acp]]` entry maps `read` to a session mode.
pub fn review_capable(cfg: &Config, p: &Profile) -> bool {
    match p.agent {
        AgentKind::Acp => p.acp.as_deref().and_then(|n| cfg.acp_agent(n)).is_some_and(|a| a.modes.contains_key("read")),
        _ => true,
    }
}

/// Permission levels, from the strictest to the loosest.
pub const LEVELS: [&str; 4] = ["read", "edits", "auto", "all"];

/// How an agent honours a requested permission level.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fit {
    /// Enforced natively.
    Native,
    /// Not available: the nearest stricter level runs instead.
    Stricter(&'static str),
    /// Not available and nothing stricter exists: the nearest looser level runs (more than asked).
    Looser(&'static str),
}

impl Fit {
    /// A level the agent has, asked in place of one it lacks, is still a stricter fit.
    fn or_stricter(self, level: &'static str) -> Fit {
        match self {
            Fit::Native => Fit::Stricter(level),
            other => other,
        }
    }
}

/// Resolve `level` against the natively supported `native` levels.
pub fn resolve_level(native: &[&'static str], level: &str) -> Fit {
    let rank = |l: &str| LEVELS.iter().position(|x| *x == l);
    let Some(want) = rank(level) else { return Fit::Native };
    if native.contains(&level) {
        return Fit::Native;
    }
    let pick = |below: bool| {
        let mut c: Vec<(usize, &'static str)> =
            native.iter().filter_map(|l| rank(l).map(|r| (r, *l))).filter(|(r, _)| (*r < want) == below).collect();
        c.sort();
        if below {
            c.last().copied()
        } else {
            c.first().copied()
        }
    };
    match (pick(true), pick(false)) {
        (Some((_, l)), _) => Fit::Stricter(l),
        (None, Some((_, l))) => Fit::Looser(l),
        (None, None) => Fit::Native,
    }
}

pub fn permission_fit(kind: AgentKind, level: &str) -> Fit {
    agent_fit(kind, for_agent(kind).capabilities().permission_levels, level)
}

/// Visible warning when `kind` would run looser than `level`.
#[cfg(test)]
pub fn permission_warning(kind: AgentKind, level: &str) -> Option<String> {
    let name = if kind == AgentKind::Antigravity { "agy".to_string() } else { kind.to_string() };
    match permission_fit(kind, level) {
        Fit::Looser(to) => {
            Some(format!("{name} has no '{level}' mode: it runs as '{to}' and may do more than asked (for instance run commands)"))
        }
        _ => None,
    }
}

/// Extra arguments for a headless turn, by permission level (`chat.permissions`).
/// Nobody can answer a native permission prompt in headless mode, so the level says
/// what the agent may do on its own. Flags verified with each CLI's `--help`; only `all`
/// bypasses the sandbox and the approvals. Codex: `-c` because `exec resume` has no `-s`.
/// A level the agent lacks runs as the nearest stricter one, else as the nearest looser one
/// (`permission_warning` tells the user).
pub fn headless_permission_args(kind: AgentKind, level: &str) -> Vec<String> {
    if level == REVIEW {
        // the strictest read-only mode of each agent (claude's `read` only means "your settings")
        let v: &[&str] = match kind {
            AgentKind::Claude => &["--permission-mode", "plan"],
            AgentKind::Codex => &["-c", "sandbox_mode=\"read-only\""],
            AgentKind::Antigravity => &["--mode=plan"],
            AgentKind::Acp => &[],
        };
        return v.iter().map(|s| s.to_string()).collect();
    }
    if level == ASK && permission_fit(kind, level) == Fit::Native {
        let v: &[&str] = match kind {
            // every request comes on stdout and is answered on stdin (stream-json)
            AgentKind::Claude => &["--permission-mode", "default", "--permission-prompt-tool", "stdio"],
            // `never` is for `codex exec`, which cannot ask: the app-server turns it to `on-request`
            AgentKind::Codex => &["-c", "sandbox_mode=\"workspace-write\"", "-c", "approval_policy=\"never\""],
            _ => &[],
        };
        return v.iter().map(|s| s.to_string()).collect();
    }
    let level = match permission_fit(kind, level) {
        Fit::Native => level,
        Fit::Stricter(l) | Fit::Looser(l) => l,
    };
    let v: &[&str] = match (kind, level) {
        (AgentKind::Claude, "edits") => &["--permission-mode", "acceptEdits"],
        (AgentKind::Claude, "auto") => &["--permission-mode", "auto"],
        (AgentKind::Claude, "all") => &["--dangerously-skip-permissions"],
        (AgentKind::Codex, "read") => &["-c", "sandbox_mode=\"read-only\""],
        (AgentKind::Codex, "all") => &["-c", "sandbox_mode=\"danger-full-access\"", "-c", "approval_policy=\"never\""],
        (AgentKind::Codex, _) => &["-c", "sandbox_mode=\"workspace-write\""],
        // agy: `--mode=plan` writes nothing in the project, `--mode=accept-edits` edits files
        // and denies commands, its default print mode edits and runs commands (per the user's
        // agy settings). `--mode=auto` is not available on every account: not relied on.
        (AgentKind::Antigravity, "read") => &["--mode=plan"],
        (AgentKind::Antigravity, "edits") => &["--mode=accept-edits"],
        // ACP: the level is applied by the client (session mode, answers to permission requests)
        _ => &[],
    };
    v.iter().map(|s| s.to_string()).collect()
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
            acp: None,
            mode: None,
            model: Some("m1".into()),
            effort: Some("high".into()),
            enabled: true,
            strengths: vec![],
            notes: None,
            cost_tier: None,
            class: crate::fusion::Class::Balanced,
            class_defaulted: false,
            roles: vec![],
            extra_args: extra.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn args(kind: AgentKind, prompt: &str, resume: Option<&str>) -> Vec<String> {
        let p = prof(kind, &["--extra"]);
        for_agent(kind).interactive_args(&Launch { exe: "x", profile: &p, prompt, images: &[], resume }, "uuid-1")
    }

    /// The main pass keeps the native router: nothing Miso adds takes the subagents away from
    /// the agent it launches (the read-only review level only restricts what they may write).
    #[test]
    fn the_main_pass_never_disables_native_subagents() {
        let banned = [
            "--bare",
            "--tools",
            "--disallowedTools",
            "--disallowed-tools",
            "--allowedTools",
            "--agents",
            "--no-subagents",
            "--disable",
            "--agent",
        ];
        for kind in [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity] {
            for level in ["read", "edits", "auto", "all"] {
                let p = prof(kind, &[]);
                let mut p = p;
                p.extra_args = headless_permission_args(kind, level);
                let c = for_agent(kind).command(&Launch { exe: "x", profile: &p, prompt: "p", images: &[], resume: Some("r") });
                for a in c.get_args().map(|a| a.to_string_lossy().to_string()) {
                    assert!(!banned.iter().any(|b| a == *b || a.starts_with(&format!("{b}="))), "{kind:?}/{level}: {a}");
                }
            }
        }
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
        assert_eq!(
            args(AgentKind::Codex, "t", Some("s1")),
            ["resume", "-m", "m1", "-c", "model_reasoning_effort=\"high\"", "--extra", "--", "s1", "t"]
        );
        assert_eq!(
            args(AgentKind::Antigravity, "-p task", None),
            ["--prompt-interactive=-p task", "--model=m1", "--effort=high", "--extra"]
        );
    }

    const ALL_KINDS: [AgentKind; 3] = [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity];

    #[test]
    fn capabilities_are_declared_per_adapter() {
        let c = for_agent(AgentKind::Claude).capabilities();
        assert_eq!(c.permission_levels, ["read", "edits", "auto", "all"]);
        assert!(c.live_approvals && c.choose_session_id && c.reports_limits_in_stream && c.efforts && c.resume && c.compact);
        assert!(c.steer && !c.interrupt && !c.app_server);
        let c = for_agent(AgentKind::Codex).capabilities();
        assert_eq!(c.permission_levels, ["read", "edits", "all"]);
        assert!(c.live_approvals && c.app_server && c.steer && c.interrupt && c.resume && c.compact);
        assert!(!c.choose_session_id && !c.reports_limits_in_stream);
        let c = for_agent(AgentKind::Antigravity).capabilities();
        assert_eq!(c.permission_levels, ["read", "edits", "all"]);
        assert!(!c.live_approvals && !c.steer && !c.interrupt && !c.choose_session_id && !c.compact && !c.images && c.resume);
    }

    #[test]
    fn behaviour_follows_the_declared_capability_not_the_name() {
        struct Fake(bool);
        impl Adapter for Fake {
            fn capabilities(&self) -> Capabilities {
                Capabilities { choose_session_id: self.0, ..for_agent(AgentKind::Codex).capabilities() }
            }
            fn command(&self, _: &Launch) -> Command {
                Command::new("x")
            }
            fn prompt_on_stdin(&self) -> bool {
                false
            }
            fn parse_line(&self, _: &str) -> Vec<Event> {
                vec![]
            }
            fn interactive_resume_hint(&self, _: &str, _: &str) -> String {
                String::new()
            }
            fn interactive_args(&self, _: &Launch, _: &str) -> Vec<String> {
                vec![]
            }
        }
        assert_eq!(session_to_adopt(&Fake(true), "u1").as_deref(), Some("u1"));
        assert_eq!(session_to_adopt(&Fake(false), "u1"), None);
        assert_eq!(session_to_adopt(for_agent(AgentKind::Claude).as_ref(), "u1").as_deref(), Some("u1"));
    }

    #[test]
    fn acp_enforces_only_the_levels_with_a_configured_mode() {
        let cfg = crate::registry::Config::parse(
            r#"reference = "a"
[[acp]]
name = "x"
command = ["x"]
modes = { read = "plan", edits = "accept-edits" }
[[acp]]
name = "bare"
command = ["bare"]
[[profile]]
id = "a"
agent = "acp:x"
[[profile]]
id = "b"
agent = "acp:bare"
"#,
        )
        .unwrap();
        let (a, b) = (cfg.profile("a").unwrap(), cfg.profile("b").unwrap());
        assert_eq!(for_profile(&cfg, a).capabilities().permission_levels, ["read", "edits", "all"]);
        // the mode that runs is the one of the resolved level: auto runs as edits
        assert_eq!(acp_level_mode(&cfg, a, "read").as_deref(), Some("plan"));
        assert_eq!(acp_level_mode(&cfg, a, "auto").as_deref(), Some("accept-edits"));
        assert_eq!(acp_level_mode(&cfg, a, "all"), None);
        assert_eq!(acp_level_mode(&cfg, cfg.profile("b").unwrap(), "read"), None);
        assert_eq!(profile_fit(&cfg, a, "auto"), Fit::Stricter("edits"));
        // without modes only `all` is claimed: asking for less warns instead of pretending
        assert_eq!(for_profile(&cfg, b).capabilities().permission_levels, ["all"]);
        assert_eq!(profile_fit(&cfg, b, "read"), Fit::Looser("all"));
        assert!(profile_permission_warning(&cfg, b, "read").unwrap().contains("acp:bare"));
        assert!(profile_permission_warning(&cfg, a, "read").is_none());
        let c = for_profile(&cfg, a).capabilities();
        assert!(c.live_approvals && c.interrupt && !c.steer && !c.app_server && !c.choose_session_id && !c.compact);
    }

    #[test]
    fn declared_levels_are_known_and_ordered() {
        for k in ALL_KINDS {
            let l = for_agent(k).capabilities().permission_levels;
            assert!(l.iter().all(|x| LEVELS.contains(x)), "{k}");
            assert!(l.windows(2).all(|w| LEVELS.iter().position(|x| *x == w[0]) < LEVELS.iter().position(|x| *x == w[1])), "{k}");
        }
    }

    #[test]
    fn level_resolution_for_every_agent_and_level() {
        use Fit::*;
        let want = |k, row: [Fit; 4]| {
            for (lvl, f) in LEVELS.iter().zip(row) {
                assert_eq!(permission_fit(k, lvl), f, "{k} {lvl}");
            }
        };
        want(AgentKind::Claude, [Native; 4]);
        want(AgentKind::Codex, [Native, Native, Stricter("edits"), Native]);
        want(AgentKind::Antigravity, [Native, Native, Stricter("edits"), Native]);
        // nothing stricter available: the nearest looser level, with a warning
        assert_eq!(resolve_level(&["auto", "all"], "edits"), Looser("auto"));
        assert_eq!(resolve_level(&["read", "all"], "auto"), Stricter("read"));
        assert_eq!(resolve_level(&["all"], "read"), Looser("all"));
    }

    #[test]
    fn ask_is_native_for_claude_and_codex_and_edits_for_the_others() {
        assert_eq!(permission_fit(AgentKind::Claude, ASK), Fit::Native);
        assert_eq!(permission_fit(AgentKind::Codex, ASK), Fit::Native);
        assert_eq!(permission_fit(AgentKind::Antigravity, ASK), Fit::Stricter("edits"));
        assert_eq!(headless_permission_args(AgentKind::Antigravity, ASK), ["--mode=accept-edits"]);
        for k in ALL_KINDS {
            assert!(!headless_permission_args(k, ASK).iter().any(|a| a.contains("dangerously") || a.contains("danger-full")));
        }
    }

    #[test]
    fn unsupported_levels_run_as_the_resolved_one() {
        assert_eq!(headless_permission_args(AgentKind::Antigravity, "auto"), headless_permission_args(AgentKind::Antigravity, "edits"));
        assert_eq!(headless_permission_args(AgentKind::Antigravity, "edits"), ["--mode=accept-edits"]);
        assert_eq!(headless_permission_args(AgentKind::Codex, "auto"), headless_permission_args(AgentKind::Codex, "edits"));
        assert!(permission_warning(AgentKind::Antigravity, "edits").is_none());
    }
}
