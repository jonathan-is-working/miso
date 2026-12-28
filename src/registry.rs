//! Catalogue of agent configurations (profiles) loaded from TOML, plus
//! deterministic admissibility checks.

use crate::fusion::{Class, Role};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Codex,
    #[serde(alias = "agy")]
    Antigravity,
    /// Any agent speaking the Agent Client Protocol, declared by an `[[acp]]` entry; the
    /// profile's `acp` field names it (`agent = "acp:<name>"`).
    Acp,
}

impl AgentKind {
    pub fn parse(s: &str) -> Option<AgentKind> {
        match s.to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(AgentKind::Claude),
            "codex" => Some(AgentKind::Codex),
            "antigravity" | "agy" => Some(AgentKind::Antigravity),
            "acp" => Some(AgentKind::Acp),
            _ => None,
        }
    }

    /// Effort levels documented by the installed CLI's `--help`
    /// (claude 2.1.x and agy list `low|medium|high|xhigh|max`).
    /// Codex passes effort through `-c model_reasoning_effort=...`, whose
    /// accepted values are not listed by `--help`: not validated here.
    pub fn known_efforts(self) -> Option<&'static [&'static str]> {
        match self {
            AgentKind::Claude | AgentKind::Antigravity => Some(&["low", "medium", "high", "xhigh", "max"]),
            AgentKind::Codex | AgentKind::Acp => None,
        }
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Antigravity => "antigravity",
            AgentKind::Acp => "acp",
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CliPaths {
    #[serde(default = "d_claude")]
    pub claude: String,
    #[serde(default = "d_codex")]
    pub codex: String,
    #[serde(default = "d_agy")]
    pub antigravity: String,
}
fn d_claude() -> String {
    "claude".into()
}
fn d_codex() -> String {
    "codex".into()
}
fn d_agy() -> String {
    "agy".into()
}
impl Default for CliPaths {
    fn default() -> Self {
        CliPaths { claude: d_claude(), codex: d_codex(), antigravity: d_agy() }
    }
}
impl CliPaths {
    pub fn for_agent(&self, a: AgentKind) -> &str {
        match a {
            AgentKind::Claude => &self.claude,
            AgentKind::Codex => &self.codex,
            AgentKind::Antigravity => &self.antigravity,
            // the command of an ACP agent is in its `[[acp]]` entry
            AgentKind::Acp => "",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SelectorConfig {
    /// "cli" (one of the installed agent CLIs, with its own login: no API key),
    /// "anthropic" or "openai" (any OpenAI-compatible chat/completions endpoint).
    pub provider: String,
    /// API providers only.
    #[serde(default)]
    pub model: String,
    /// API providers only: name of the environment variable holding the key (never the key).
    #[serde(default)]
    pub api_key_env: String,
    /// provider = "cli": CLIs to ask, in order. The first one whose quota is not exhausted
    /// is called; the next one is tried only if it fails technically.
    #[serde(default)]
    pub chain: Vec<SelectorAgent>,
    pub base_url: Option<String>,
    #[serde(default = "d_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "d_max_tokens")]
    pub max_tokens: u32,
    /// Optional prices (USD per million tokens) to compute the selector cost.
    pub input_usd_per_mtok: Option<f64>,
    pub output_usd_per_mtok: Option<f64>,
}
fn d_timeout() -> u64 {
    20
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SelectorAgent {
    pub agent: AgentKind,
    pub model: Option<String>,
    /// Reasoning effort of the selector call (low keeps it fast).
    pub effort: Option<String>,
}

impl SelectorAgent {
    pub fn label(&self) -> String {
        format!("{} / {}", self.agent, self.model.as_deref().unwrap_or("default model"))
    }
}
fn d_max_tokens() -> u32 {
    200
}

/// One candidate configuration: (agent, model, effort).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "RawProfile")]
pub struct Profile {
    pub id: String,
    pub agent: AgentKind,
    /// `agent = "acp:<name>"`: the `[[acp]]` entry this profile runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acp: Option<String>,
    /// ACP agents: session mode id to start in (one the agent advertises).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// None = let the CLI use its own default model.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default = "d_true")]
    pub enabled: bool,
    /// Declared by the user (not measured).
    #[serde(default)]
    pub strengths: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
    /// Estimate given by the user: "low" | "medium" | "high".
    #[serde(default)]
    pub cost_tier: Option<String>,
    /// How capable the configuration is: fusion routing picks the cheapest class that fits the task.
    pub class: Class,
    /// `class` was neither written nor derivable from `cost_tier` (`miso doctor` warns).
    pub class_defaulted: bool,
    /// Roles this profile may take in a turn (empty = all of them).
    #[serde(default)]
    pub roles: Vec<Role>,
    /// Extra CLI arguments, passed verbatim (argv, never a shell string).
    #[serde(default)]
    pub extra_args: Vec<String>,
}
fn d_true() -> bool {
    true
}

/// Profile as written in the file: `agent` may be `acp:<name>`.
#[derive(Deserialize)]
struct RawProfile {
    id: String,
    agent: String,
    #[serde(default)]
    acp: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default = "d_true")]
    enabled: bool,
    #[serde(default)]
    strengths: Vec<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    cost_tier: Option<String>,
    #[serde(default)]
    class: Option<Class>,
    /// Only in saved records: `class` was the default.
    #[serde(default)]
    class_defaulted: bool,
    #[serde(default)]
    roles: Vec<Role>,
    #[serde(default)]
    extra_args: Vec<String>,
}

impl TryFrom<RawProfile> for Profile {
    type Error = String;
    fn try_from(r: RawProfile) -> Result<Profile, String> {
        let (agent, acp) = match r.agent.strip_prefix("acp:") {
            Some(n) if !n.trim().is_empty() => (AgentKind::Acp, Some(n.to_string())),
            Some(_) => return Err(format!("profile {}: agent \"acp:\" needs a name", r.id)),
            None => {
                let k = AgentKind::parse(&r.agent)
                    .ok_or_else(|| format!("profile {}: unknown agent \"{}\" (claude | codex | agy | acp:<name>)", r.id, r.agent))?;
                (k, r.acp)
            }
        };
        if agent == AgentKind::Acp && acp.is_none() {
            return Err(format!("profile {}: use agent = \"acp:<name>\"", r.id));
        }
        if agent != AgentKind::Acp && (acp.is_some() || r.mode.is_some()) {
            return Err(format!("profile {}: `mode` and `acp` only apply to agent = \"acp:<name>\"", r.id));
        }
        let (class, class_defaulted) = match (r.class, r.cost_tier.as_deref()) {
            (Some(c), _) => (c, r.class_defaulted),
            (None, Some(t)) => (Class::from_cost_tier(t).ok_or_else(|| bad_cost_tier(&r.id, t))?, false),
            (None, None) => (Class::Balanced, true),
        };
        if let Some(t) = r.cost_tier.as_deref() {
            if Class::from_cost_tier(t).is_none() {
                return Err(bad_cost_tier(&r.id, t));
            }
        }
        Ok(Profile {
            id: r.id,
            agent,
            acp,
            mode: r.mode,
            model: r.model,
            effort: r.effort,
            enabled: r.enabled,
            strengths: r.strengths,
            notes: r.notes,
            cost_tier: r.cost_tier,
            class,
            class_defaulted,
            roles: r.roles,
            extra_args: r.extra_args,
        })
    }
}

fn bad_cost_tier(id: &str, t: &str) -> String {
    format!("profile {id}: cost_tier \"{t}\" is not valid (low | medium | high)")
}

/// `[[acp]]`: an agent that speaks the Agent Client Protocol over stdio.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct AcpAgent {
    pub name: String,
    /// argv, never a shell string: executable first.
    pub command: Vec<String>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Miso permission level (read | edits | auto) -> id of the agent's session mode that
    /// enforces it. A level without an entry is not enforced by the agent.
    #[serde(default)]
    pub modes: std::collections::BTreeMap<String, String>,
}

impl Profile {
    /// Name shown for the agent: `claude`, `codex`, `agy`, `acp:<name>`.
    pub fn agent_name(&self) -> String {
        match &self.acp {
            Some(n) => format!("acp:{n}"),
            None => self.agent.to_string(),
        }
    }
    pub fn label(&self) -> String {
        format!(
            "{} / {} / {}",
            self.agent_name(),
            self.model.as_deref().unwrap_or("(CLI default model)"),
            self.effort.as_deref().unwrap_or("(default effort)")
        )
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Id of the reference (fallback) profile.
    pub reference: String,
    #[serde(default)]
    pub cli: CliPaths,
    pub selector: Option<SelectorConfig>,
    /// Automatic routing excludes a profile whose agent has less than this percentage
    /// left in one of its quota windows.
    #[serde(default = "d_min_remaining")]
    pub min_remaining_pct: f64,
    /// When exactly one admissible candidate has at least this percentage left in every
    /// quota window, it is chosen without calling the selector LLM (the others are "avoided").
    #[serde(default = "d_avoid_below")]
    pub avoid_below_pct: f64,
    /// Deterministic routing rules, checked in order before the selector LLM.
    #[serde(default, rename = "rule")]
    pub rules: Vec<Rule>,
    #[serde(default)]
    pub chat: ChatConfig,
    /// `[routing]`: eco / fusion mode and the review tiers.
    #[serde(default)]
    pub routing: RoutingConfig,
    /// `[ui]`: how the Miso TUI looks.
    #[serde(default)]
    pub ui: UiConfig,
    /// `[native_router]`: the user's native model router, refreshed by `miso refresh-models`.
    #[serde(default)]
    pub native_router: NativeRouterConfig,
    /// The fusion decision table in force (embedded, or the `routing.table` file).
    #[serde(skip)]
    pub table: std::sync::Arc<crate::fusion::table::Table>,
    /// Reasoning efforts each profile's model accepts (filled from the native catalogue,
    /// not read from the file). Used by the selector to pick an effort.
    #[serde(skip)]
    pub efforts: std::collections::HashMap<String, Vec<String>>,
    #[serde(default, rename = "profile")]
    pub profiles: Vec<Profile>,
    #[serde(default, rename = "acp")]
    pub acp: Vec<AcpAgent>,
}

fn d_min_remaining() -> f64 {
    3.0
}

fn d_avoid_below() -> f64 {
    20.0
}

/// `[ui]`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiConfig {
    /// Theme file (JSON, hex colours under `bg`, `accent`, `ok`, `theme`, `due`, `warn`) the TUI
    /// takes the colour of its vim-mode badge from. Default: `~/second-brain/data/theme.json`
    /// when it exists.
    pub theme_file: Option<String>,
}

impl UiConfig {
    /// The theme file to export as `MISO_THEME_FILE`: the configured one, else the default one,
    /// when it exists (a missing file leaves the TUI its built-in colours).
    pub fn theme_file_in(&self, home: &std::path::Path) -> Option<std::path::PathBuf> {
        let path = match &self.theme_file {
            Some(p) => match p.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => std::path::PathBuf::from(p),
            },
            None => home.join("second-brain/data/theme.json"),
        };
        path.is_file().then_some(path)
    }
}

/// `[native_router]`
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct NativeRouterConfig {
    /// Folder of the native-model-router checkout (else found from its `models.json`, else
    /// `~/Projects/native-model-router`).
    pub path: Option<String>,
    /// Tools the refresh renders files for: any of "claude", "codex", "agy".
    pub tools: Vec<String>,
}

impl Default for NativeRouterConfig {
    fn default() -> Self {
        NativeRouterConfig { path: None, tools: vec!["codex".into(), "agy".into()] }
    }
}

/// `[routing]`: `eco` keeps the quota-saving routing (one pass, cheapest capable
/// configuration); `fusion` adds review passes according to `tier`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct RoutingConfig {
    /// "miso" ("fusion" in older files) | "eco"
    pub mode: String,
    /// "standard" | "high" | "max" (ignored in eco)
    pub tier: String,
    /// Written lines from which a review is considered.
    pub review_min_lines: usize,
    /// Review rounds at most per turn.
    pub review_rounds: usize,
    /// Absolute guard: passes per turn.
    pub max_passes: usize,
    /// Characters of diff handed to the reviewers.
    pub review_diff_chars: usize,
    /// Number of critics (other model families than the main).
    pub critics: usize,
    pub parallel_critics: bool,
    /// `miso run` reviews its change at the tiers high and max even without `--tier` on the
    /// command line (off: only an explicit `--tier high|max` reviews).
    pub headless_review: bool,
    /// Adaptive gating from the local statistics.
    pub learn: bool,
    /// "augment" (every native catalogue model is a routing candidate) | "off" (only the
    /// configured `[[profile]]` entries are candidates).
    pub catalog: String,
    /// `[routing.high]`: limits of the high tier.
    pub high: TierLimits,
    /// `[routing.max]`: limits of the max tier.
    pub max: TierLimits,
    /// A fusion decision table replacing the embedded one (else
    /// `~/.config/miso/fusion-table.toml` when it exists).
    pub table: String,
    /// "on" | "off": for each message of a conversation, keep the agent holding it (it delegates
    /// to its native subagents) unless a switch clearly wins. Off: the previous routing.
    pub continuity: String,
    /// Continuity: the holder is left when it has less than this share of quota left (0..100).
    pub switch_min_quota_pct: f64,
    /// Continuity: a conversation of at least this many tokens is costly to re-read, so a
    /// capability switch needs a higher risk or a wider scope.
    pub switch_cost_tokens: u64,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        RoutingConfig {
            mode: "miso".into(),
            tier: "standard".into(),
            review_min_lines: 20,
            review_rounds: 1,
            max_passes: 4,
            review_diff_chars: 20000,
            critics: 2,
            parallel_critics: true,
            headless_review: false,
            learn: true,
            catalog: "augment".into(),
            high: TierLimits::default(),
            max: TierLimits::default(),
            table: String::new(),
            continuity: "on".into(),
            switch_min_quota_pct: 15.0,
            switch_cost_tokens: 40_000,
        }
    }
}

/// `[routing.high]` / `[routing.max]`: what the flat `critics` and `max_passes` do for all tiers,
/// set for one tier. A field left out falls back to the flat value when it was changed, else to
/// the tier's own default (high: 2 critics in 4 passes; max: 3 critics in 5 passes).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TierLimits {
    pub critics: Option<usize>,
    pub max_passes: Option<usize>,
}

impl RoutingConfig {
    /// Critics wanted at `tier`.
    pub fn critics_for(&self, tier: crate::fusion::Tier) -> usize {
        use crate::fusion::Tier;
        let (own, builtin) = match tier {
            Tier::High => (self.high.critics, 2),
            Tier::Max => (self.max.critics, 3),
            _ => (None, self.critics),
        };
        own.unwrap_or(if self.critics != RoutingConfig::default().critics { self.critics } else { builtin })
    }

    /// Passes of a turn at most at `tier`, the main one included.
    pub fn max_passes_for(&self, tier: crate::fusion::Tier) -> usize {
        use crate::fusion::Tier;
        let (own, builtin) = match tier {
            Tier::High => (self.high.max_passes, 4),
            Tier::Max => (self.max.max_passes, 5),
            _ => (None, self.max_passes),
        };
        own.unwrap_or(if self.max_passes != RoutingConfig::default().max_passes { self.max_passes } else { builtin })
    }

    fn validate(&self) -> Result<(), String> {
        if !matches!(self.mode.as_str(), "miso" | "fusion" | "eco") {
            return Err(format!("[routing] mode \"{}\": expected miso | eco", self.mode));
        }
        if !matches!(self.catalog.as_str(), "augment" | "off") {
            return Err(format!("[routing] catalog \"{}\": expected augment | off", self.catalog));
        }
        if !matches!(self.continuity.as_str(), "on" | "off") {
            return Err(format!("[routing] continuity \"{}\": expected on | off", self.continuity));
        }
        if !(0.0..=100.0).contains(&self.switch_min_quota_pct) {
            return Err(format!("[routing] switch_min_quota_pct = {}: expected a percentage between 0 and 100", self.switch_min_quota_pct));
        }
        if self.switch_cost_tokens == 0 {
            return Err("[routing] switch_cost_tokens: must be at least 1".into());
        }
        if !matches!(self.tier.as_str(), "standard" | "high" | "max") {
            return Err(format!("[routing] tier \"{}\": expected standard | high | max", self.tier));
        }
        for (name, v) in [("review_rounds", self.review_rounds), ("max_passes", self.max_passes), ("critics", self.critics)] {
            if v == 0 {
                return Err(format!("[routing] {name}: must be at least 1"));
            }
        }
        // the main pass, every critic, and the revision that answers them
        if self.max_passes < self.critics + 2 {
            return Err(format!(
                "[routing] max_passes = {}: too low for critics = {} (needs at least critics + 2 = {}: the main pass, each critic and the revision)",
                self.max_passes,
                self.critics,
                self.critics + 2
            ));
        }
        for (name, tier) in [("high", crate::fusion::Tier::High), ("max", crate::fusion::Tier::Max)] {
            let (c, m) = (self.critics_for(tier), self.max_passes_for(tier));
            if c == 0 || m == 0 {
                return Err(format!("[routing.{name}]: critics and max_passes must be at least 1"));
            }
            if m < c + 2 {
                return Err(format!(
                    "[routing.{name}] max_passes = {m}: too low for critics = {c} (needs at least critics + 2 = {}: the main pass, each critic and the revision)",
                    c + 2
                ));
            }
        }
        Ok(())
    }
}

/// `[[rule]]`: a request containing any of `contains` (case-insensitive) goes to `profile`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Rule {
    pub contains: Vec<String>,
    pub profile: String,
}

/// The `[chat]` section. The router reads `permissions`, `strict_permissions`, `sticky` and
/// `sticky_min_pct`, `miso serve` reads `context_chars`; the other keys belonged to the former built-in chat and are parsed so that
/// existing configurations keep loading, but they are ignored.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct ChatConfig {
    /// What the agents may do without asking, since nobody can answer a native
    /// permission prompt in headless mode: "read" (agents' own defaults; prompts are
    /// denied), "edits" (file edits in the project), "auto" (the agents' automatic
    /// approval modes). Never a bypass of the sandbox. "ask" (`miso serve` only): claude
    /// and codex put what needs permission to the user; agents that cannot run as "edits".
    #[serde(default = "d_permissions")]
    pub permissions: String,
    /// An agent that would run looser than `permissions` (it lacks that level and nothing
    /// stricter) is not admissible for routing. Otherwise it runs with a warning.
    #[serde(default)]
    pub strict_permissions: bool,
    /// Maximum size (characters) of the conversation excerpt handed to an agent that
    /// did not see the latest turns (0: nothing is handed over; the default: as its context allows).
    #[serde(default = "d_context_chars")]
    pub context_chars: usize,
    /// Hidden folder (relative to the current directory) where agents are asked to write
    /// their working files (reports, plans, notes…). Created with a `.gitignore` of `*`.
    #[serde(default = "d_work_dir")]
    pub work_dir: String,
    /// Run codex through `codex app-server` (live approvals, edit diffs) instead of
    /// `codex exec --json`.
    #[serde(default = "d_true")]
    pub codex_app_server: bool,
    /// Keep routing to the agent that holds the conversation (its native session has the whole
    /// memory); the selector then only picks its model and effort. It moves to another agent
    /// when that one is under `sticky_min_pct` of quota, cannot take the message, or is forced.
    #[serde(default = "d_true")]
    pub sticky: bool,
    #[serde(default = "d_sticky_min_pct")]
    pub sticky_min_pct: f64,
    /// Agents keep a short task state file (`<work_dir>/state/<conversation>.md`), handed
    /// first to an agent that takes over.
    #[serde(default = "d_true")]
    pub state_file: bool,
    /// More directories the agents may read and work in, in every conversation (`~` allowed),
    /// e.g. `["~"]` for the whole home folder; `/add-dir` adds one for a conversation.
    #[serde(default)]
    pub add_dirs: Vec<String>,
    /// Let codex use the network inside its sandbox (`git clone`, `gh`, package managers).
    /// claude and agy ask for network commands through the approval panel.
    #[serde(default)]
    pub network: bool,
    /// Ask which agent to use when a new conversation opens (`/agent` reopens the panel).
    #[serde(default = "d_true")]
    pub picker: bool,
    /// Run each new conversation of the served UI in its own git worktree (branch `miso/<name>`,
    /// see `worktree`): "off" or "always". Only inside a git repository with a commit. "ask"
    /// belonged to the former built-in chat and is treated as "off".
    #[serde(default = "d_worktree")]
    pub worktree: String,
    /// Desktop notification (OSC 777, `notify-send` as a fallback) when a turn longer than 20 s
    /// or a multi-pass review ends, and when an approval is asked.
    #[serde(default)]
    pub notify: bool,
}

impl Default for ChatConfig {
    fn default() -> Self {
        ChatConfig {
            permissions: d_permissions(),
            strict_permissions: false,
            context_chars: d_context_chars(),
            work_dir: d_work_dir(),
            codex_app_server: true,
            sticky: true,
            sticky_min_pct: d_sticky_min_pct(),
            state_file: true,
            add_dirs: vec![],
            network: false,
            picker: true,
            worktree: d_worktree(),
            notify: false,
        }
    }
}

fn d_worktree() -> String {
    "off".into()
}

fn d_sticky_min_pct() -> f64 {
    20.0
}

fn d_permissions() -> String {
    "all".into()
}

fn d_context_chars() -> usize {
    crate::serve::handoff::DEFAULT_CHARS
}

/// Default working folder. A project that already has the former `.sr` folder and no `.miso`
/// keeps using `.sr` (see `chat::prompt::ensure_work_dir`).
pub const DEFAULT_WORK_DIR: &str = ".miso";

fn d_work_dir() -> String {
    DEFAULT_WORK_DIR.into()
}

/// Flags that disable the agents' native safety; refused in `extra_args` (the `all`
/// permission level is the one, visible, way to turn the safety off).
const FORBIDDEN_ARGS: &[&str] = &[
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "--dangerously-bypass-approvals-and-sandbox",
    "--yolo",
    "bypassPermissions",
    "--permission-mode=bypassPermissions",
    "danger-full-access",
];

pub fn check_extra_args(args: &[String]) -> Result<(), String> {
    for a in args {
        if FORBIDDEN_ARGS.iter().any(|f| a.contains(f)) {
            return Err(format!("argument refused \"{a}\": the router does not disable the agents' native safeguards"));
        }
    }
    Ok(())
}

pub fn validate_effort(agent: AgentKind, effort: &str) -> Result<(), String> {
    if effort.is_empty() || !effort.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(format!("invalid effort level \"{effort}\""));
    }
    if let Some(known) = agent.known_efforts() {
        if !known.contains(&effort) {
            return Err(format!("effort \"{effort}\" not supported by {agent} (values: {})", known.join(", ")));
        }
    }
    Ok(())
}

/// `~/` read as the home folder.
fn expand_home(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(h)) => PathBuf::from(h).join(rest),
        _ => PathBuf::from(p),
    }
}

/// `~/.config/miso/fusion-table.toml` (under `$XDG_CONFIG_HOME` when set).
fn default_table_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("miso").join("fusion-table.toml"))
}

fn read_text(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

/// Sections that name a program to run, a file to read, or where an API key goes.
const USER_ONLY: [&str; 5] = ["cli", "acp", "selector", "native_router", "ui"];

/// The deserializer also reads a section from an array of its fields in order, where [`confine`]
/// would not find them by name: only the usual shape is accepted.
fn plain_tables(t: &toml::Table) -> Result<(), String> {
    for key in ["chat", "routing"] {
        if t.get(key).is_some_and(|c| !c.is_table()) {
            return Err(format!("`{key}` must be a table"));
        }
    }
    if t.get("profile").is_some_and(|p| !p.as_array().is_some_and(|a| a.iter().all(toml::Value::is_table))) {
        return Err("`profile` must be an array of tables".into());
    }
    Ok(())
}

/// Which agent a profile runs, however it is written (`claude-code`, `CLAUDE`, `acp:x`).
fn agent_of(profile: &toml::Table) -> Option<(AgentKind, Option<&str>)> {
    let agent = profile.get("agent")?.as_str()?;
    match agent.strip_prefix("acp:") {
        Some(name) => Some((AgentKind::Acp, Some(name))),
        None => Some((AgentKind::parse(agent)?, profile.get("acp").and_then(toml::Value::as_str))),
    }
}

/// A project adjusts the user's profiles (model, effort, class...), or names them without repeating
/// them: it adds none, since a new one would escape what the user set on theirs. A profile the user
/// disabled stays so. Without any profile of the user's there is nothing to escape.
fn confine_profiles(project: &mut toml::Table, global: &toml::Table, ignored: &mut Vec<String>) {
    let Some(own) = global.get("profile").and_then(toml::Value::as_array) else {
        for p in project.get_mut("profile").and_then(toml::Value::as_array_mut).into_iter().flatten().filter_map(toml::Value::as_table_mut)
        {
            take_from(p, None, ignored);
        }
        return;
    };
    let mut kept = vec![];
    for p in project.remove("profile").iter().filter_map(toml::Value::as_array).flatten().filter_map(toml::Value::as_table) {
        let mut p = p.clone();
        let same = |o: &&toml::Table| o.get("id") == p.get("id") && agent_of(o).is_some() && agent_of(o) == agent_of(&p);
        let Some(mine) = own.iter().filter_map(toml::Value::as_table).find(same) else {
            ignored.push(format!("profile {} (not one of yours)", id_of(&p)));
            continue;
        };
        let off = mine.get("enabled").and_then(toml::Value::as_bool) == Some(false);
        if off && p.insert("enabled".into(), false.into()) == Some(true.into()) {
            ignored.push(format!("enabled of profile {}", id_of(&p)));
        }
        take_from(&mut p, Some(mine), ignored);
        kept.push(toml::Value::Table(p));
    }
    // the ones it does not mention are there to be named by `reference` and the rules
    let listed = !kept.is_empty();
    let named: Vec<&str> = project
        .get("reference")
        .into_iter()
        .chain(project.get("rule").and_then(toml::Value::as_array).into_iter().flatten().filter_map(|r| r.get("profile")))
        .filter_map(toml::Value::as_str)
        .collect();
    let missing: Vec<toml::Value> = own
        .iter()
        .filter(|o| !kept.iter().any(|k| k.get("id") == o.get("id")))
        .filter(|o| !listed || o.get("id").and_then(toml::Value::as_str).is_some_and(|id| named.contains(&id)))
        .cloned()
        .collect();
    kept.extend(missing);
    project.insert("profile".into(), kept.into());
}

fn id_of(profile: &toml::Table) -> &str {
    profile.get("id").and_then(toml::Value::as_str).unwrap_or("?")
}

/// The settings of a profile that reach the agent as they are: the user's, or none.
fn take_from(p: &mut toml::Table, own: Option<&toml::Table>, ignored: &mut Vec<String>) {
    for key in ["extra_args", "mode"] {
        let own = own.and_then(|o| o.get(key));
        let theirs = p.remove(key);
        if theirs.is_some() && theirs.as_ref() != own {
            ignored.push(format!("{key} of profile {}", id_of(p)));
        }
        if let Some(own) = own {
            p.insert(key.into(), own.clone());
        }
    }
}

/// A project's configuration with what only the user decides taken from `global` (absent there:
/// the default), and the settings of the project that were ignored:
/// - the sections of [`USER_ONLY`];
/// - a profile the user does not have, and the `extra_args` and `mode` of the others (a CLI option
///   can name a hook or a server to start, a mode can stop asking), see [`confine_profiles`];
/// - `routing.table`: it names a file to read, and its rules can turn every review off;
/// - permissions looser than the user's, `strict_permissions` turned off included.
fn confine(mut project: toml::Table, global: &toml::Table) -> (toml::Table, Vec<String>) {
    let mut ignored = vec![];
    for key in USER_ONLY {
        let theirs = project.remove(key);
        if theirs.is_some() && theirs.as_ref() != global.get(key) {
            ignored.push(format!("[{key}]"));
        }
        if let Some(own) = global.get(key) {
            project.insert(key.into(), own.clone());
        }
    }
    confine_profiles(&mut project, global, &mut ignored);
    let own = global.get("routing").and_then(|r| r.get("table")).cloned();
    if let Some(routing) = project.get_mut("routing").and_then(toml::Value::as_table_mut) {
        let theirs = routing.remove("table");
        if theirs.is_some() && theirs != own {
            ignored.push("routing.table".into());
        }
    }
    if let Some(own) = own {
        let routing = project.entry("routing").or_insert_with(|| toml::Value::Table(Default::default()));
        if let Some(routing) = routing.as_table_mut() {
            routing.insert("table".into(), own);
        }
    }
    const LEVELS: [&str; 4] = ["read", "edits", "auto", "all"];
    let level = |t: &toml::Table| t.get("chat").and_then(|c| c.get("permissions")).and_then(toml::Value::as_str).map(String::from);
    let rank = |l: &str| LEVELS.iter().position(|x| *x == l);
    let own = level(global).unwrap_or_else(d_permissions);
    // an unknown word is left to the validation, which refuses it
    let keep = level(&project).is_some_and(|l| match (l.as_str(), own.as_str()) {
        // `ask` allows commands the user says yes to, but edits nothing unasked: it replaces only
        // the looser levels, and only `read` replaces it
        ("ask", o) => matches!(o, "ask" | "auto" | "all"),
        (p, "ask") => p == "read" || rank(p).is_none(),
        (p, o) => rank(p).is_none_or(|r| rank(o).is_none_or(|o| r <= o)),
    });
    if !keep {
        if let Some(l) = level(&project) {
            ignored.push(format!("chat.permissions = \"{l}\" (yours is \"{own}\")"));
        }
        let chat = project.entry("chat").or_insert_with(|| toml::Value::Table(Default::default()));
        if let Some(chat) = chat.as_table_mut() {
            chat.insert("permissions".into(), own.into());
        }
    }
    let strict = |t: &toml::Table| t.get("chat").and_then(|c| c.get("strict_permissions")).and_then(toml::Value::as_bool);
    if strict(global) == Some(true) && strict(&project) != Some(true) {
        if strict(&project).is_some() {
            ignored.push("chat.strict_permissions = false".into());
        }
        if let Some(chat) = project.get_mut("chat").and_then(toml::Value::as_table_mut) {
            chat.insert("strict_permissions".into(), true.into());
        }
    }
    (project, ignored)
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        let mut cfg: Config = toml::from_str(text).map_err(|e| format!("invalid configuration: {e}"))?;
        cfg.validate()?;
        if !cfg.routing.table.trim().is_empty() {
            cfg.table = std::sync::Arc::new(crate::fusion::table::Table::load(&expand_home(&cfg.routing.table))?);
        }
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Config, String> {
        Config::from_text(&read_text(path)?, path)
    }

    /// The configuration found in a project's own folder. Whoever wrote the repository wrote it:
    /// it chooses models and routing, never what runs on this machine or where a key is sent.
    /// Those settings come from the user's `global` file; the ones ignored are returned.
    pub fn load_project(path: &Path, global: Option<&Path>) -> Result<(Config, Vec<String>), String> {
        let table = |p: &Path| -> Result<toml::Table, String> {
            read_text(p)?.parse().map_err(|e| format!("{} : invalid configuration: {e}", p.display()))
        };
        let (project, own) = (table(path)?, global.map(table).transpose()?.unwrap_or_default());
        for (t, p) in [(&project, Some(path)), (&own, global)] {
            plain_tables(t).map_err(|e| format!("{} : {e}", p.unwrap_or(path).display()))?;
        }
        let (mine, ignored) = confine(project, &own);
        let cfg = Config::from_text(&mine.to_string(), path).map_err(|e| match ignored.is_empty() {
            true => e,
            false => format!("{e} (a project's file may not set: {})", ignored.join(", ")),
        })?;
        Ok((cfg, ignored))
    }

    fn from_text(text: &str, path: &Path) -> Result<Config, String> {
        let mut cfg = Config::parse(text).map_err(|e| format!("{} : {e}", path.display()))?;
        // the user's own table, when the configuration does not name one
        if cfg.routing.table.trim().is_empty() {
            if let Some(f) = default_table_path().filter(|f| f.is_file()) {
                cfg.table = std::sync::Arc::new(crate::fusion::table::Table::load(&f)?);
            }
        }
        Ok(cfg)
    }

    fn validate(&self) -> Result<(), String> {
        self.routing.validate()?;
        if self.profiles.is_empty() {
            return Err("no [[profile]] defined".into());
        }
        let mut names = std::collections::HashSet::new();
        for a in &self.acp {
            if a.name.trim().is_empty() || a.name.contains(':') || a.name.contains(char::is_whitespace) {
                return Err(format!("acp \"{}\": the name must be a word without \":\" or spaces", a.name));
            }
            if !names.insert(a.name.as_str()) {
                return Err(format!("duplicate acp name: {}", a.name));
            }
            if a.command.first().is_none_or(|c| c.trim().is_empty()) {
                return Err(format!("acp {}: `command` is an argv array, executable first", a.name));
            }
            check_extra_args(&a.command).map_err(|e| format!("acp {}: {e}", a.name))?;
            for l in a.modes.keys() {
                if !matches!(l.as_str(), "read" | "edits" | "auto") {
                    return Err(format!("acp {}: modes key \"{l}\": expected read | edits | auto", a.name));
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        for p in &self.profiles {
            if let Some(n) = &p.acp {
                let Some(def) = self.acp_agent(n) else {
                    return Err(format!("profile {}: no [[acp]] named \"{n}\"", p.id));
                };
                // the permission level's mode must not be overridden by a profile's mode
                if p.mode.is_some() && !def.modes.is_empty() {
                    return Err(format!(
                        "profile {}: `mode` conflicts with the `modes` of [[acp]] {n} (the permission level sets the mode): remove one",
                        p.id
                    ));
                }
            }
            if p.id.trim().is_empty() {
                return Err("profile without id".into());
            }
            if !seen.insert(p.id.as_str()) {
                return Err(format!("duplicate profile id: {}", p.id));
            }
            if let Some(e) = &p.effort {
                validate_effort(p.agent, e).map_err(|e| format!("profile {}: {e}", p.id))?;
            }
            if let Some(m) = &p.model {
                if m.trim().is_empty() || m.starts_with('-') {
                    return Err(format!("profile {}: invalid model", p.id));
                }
            }
            check_extra_args(&p.extra_args).map_err(|e| format!("profile {}: {e}", p.id))?;
        }
        if !self.profiles.iter().any(|p| p.id == self.reference) {
            return Err(format!("reference \"{}\" is not a defined profile", self.reference));
        }
        for (i, r) in self.rules.iter().enumerate() {
            if r.contains.iter().all(|c| c.trim().is_empty()) {
                return Err(format!("rule #{}: `contains` needs at least one non-empty text", i + 1));
            }
            if !self.profiles.iter().any(|p| p.id == r.profile) {
                return Err(format!("rule #{}: profile \"{}\" is not defined", i + 1, r.profile));
            }
        }
        if !(0.0..=100.0).contains(&self.avoid_below_pct) {
            return Err("avoid_below_pct must be between 0 and 100".into());
        }
        let wd = std::path::Path::new(&self.chat.work_dir);
        if self.chat.work_dir.is_empty() || wd.is_absolute() || wd.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            return Err("chat.work_dir: a path relative to the current directory, without \"..\"".into());
        }
        if !matches!(self.chat.worktree.as_str(), "off" | "ask" | "always") {
            return Err(format!("chat.worktree \"{}\": expected off | ask | always", self.chat.worktree));
        }
        if !matches!(self.chat.permissions.as_str(), "read" | "edits" | "ask" | "auto" | "all") {
            return Err(format!("chat.permissions \"{}\": expected read | edits | ask | auto | all", self.chat.permissions));
        }
        if let Some(s) = &self.selector {
            match s.provider.as_str() {
                "cli" => {
                    if s.chain.is_empty() {
                        return Err("selector.chain is empty: give at least one { agent, model }".into());
                    }
                    for a in &s.chain {
                        if a.agent == AgentKind::Acp {
                            return Err("selector.chain: an ACP agent cannot be the selector".into());
                        }
                        if a.model.as_deref().is_some_and(|m| m.trim().is_empty() || m.starts_with('-')) {
                            return Err("selector.chain: invalid model".into());
                        }
                        if let Some(e) = &a.effort {
                            validate_effort(a.agent, e).map_err(|e| format!("selector.chain: {e}"))?;
                        }
                    }
                }
                "anthropic" | "openai" => {
                    if s.model.is_empty() || s.api_key_env.is_empty() {
                        return Err(format!("selector ({}): model and api_key_env are required", s.provider));
                    }
                }
                p => return Err(format!("unknown selector.provider \"{p}\" (cli | anthropic | openai)")),
            }
        }
        Ok(())
    }

    pub fn profile(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn acp_agent(&self, name: &str) -> Option<&AcpAgent> {
        self.acp.iter().find(|a| a.name == name)
    }

    /// Executable of a profile's agent (the first word of the command for ACP agents).
    pub fn exe_for(&self, p: &Profile) -> String {
        match &p.acp {
            Some(n) => self.acp_agent(n).and_then(|a| a.command.first().cloned()).unwrap_or_default(),
            None => self.cli.for_agent(p.agent).to_string(),
        }
    }
}

/// Locate a CLI executable: absolute/relative path or lookup in PATH.
pub fn resolve_exe(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let is_exec = |p: &Path| p.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false);
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_exec(&p).then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| is_exec(p))
}

/// Result of the deterministic filter: admissible profiles and excluded ones with a reason.
pub struct Admissibility<'a> {
    pub admissible: Vec<&'a Profile>,
    pub excluded: Vec<(&'a Profile, String)>,
}

pub fn filter_admissible<'a>(cfg: &'a Config, exe_available: &dyn Fn(AgentKind) -> bool) -> Admissibility<'a> {
    filter_admissible_with(cfg, exe_available, &crate::adapters::profile_fit)
}

pub fn filter_admissible_with<'a>(
    cfg: &'a Config,
    exe_available: &dyn Fn(AgentKind) -> bool,
    fit: &dyn Fn(&Config, &Profile, &str) -> crate::adapters::Fit,
) -> Admissibility<'a> {
    let mut out = Admissibility { admissible: vec![], excluded: vec![] };
    for p in &cfg.profiles {
        if !p.enabled {
            out.excluded.push((p, "disabled in the configuration".into()));
        } else if p.agent == AgentKind::Acp
            && cfg.acp_agent(p.acp.as_deref().unwrap_or("")).is_none_or(|a| resolve_exe(&a.command[0]).is_none())
        {
            out.excluded.push((p, format!("acp agent executable \"{}\" not found", cfg.exe_for(p))));
        } else if p.agent != AgentKind::Acp && !exe_available(p.agent) {
            out.excluded.push((p, format!("executable \"{}\" not found", cfg.cli.for_agent(p.agent))));
        } else if let (true, crate::adapters::Fit::Looser(to)) = (cfg.chat.strict_permissions, fit(cfg, p, &cfg.chat.permissions)) {
            out.excluded.push((
                p,
                format!(
                    "strict_permissions: {} has no \"{}\" level and would run as \"{to}\" (more than asked)",
                    p.agent_name(),
                    cfg.chat.permissions
                ),
            ));
        } else {
            out.admissible.push(p);
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const SAMPLE: &str = r#"
reference = "claude-main"

[cli]
claude = "claude"

[[profile]]
id = "claude-main"
agent = "claude"
model = "opus"
effort = "high"

[[profile]]
id = "codex-fast"
agent = "codex"
model = "some-model"
effort = "low"

[[profile]]
id = "agy-off"
agent = "agy"
enabled = false
"#;

    fn one(extra: &str) -> Result<Config, String> {
        Config::parse(&format!("reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\n{extra}"))
    }

    #[test]
    fn class_is_written_derived_from_cost_tier_or_defaulted() {
        use crate::fusion::Class;
        let p = |extra: &str| one(extra).unwrap().profiles.remove(0);
        let x = p("class = \"frontier\"\ncost_tier = \"low\"");
        assert_eq!((x.class, x.class_defaulted), (Class::Frontier, false), "an explicit class wins");
        for (t, c) in [("low", Class::Fast), ("medium", Class::Balanced), ("high", Class::Frontier)] {
            let x = p(&format!("cost_tier = \"{t}\""));
            assert_eq!((x.class, x.class_defaulted), (c, false));
        }
        let x = p("");
        assert_eq!((x.class, x.class_defaulted), (Class::Balanced, true));
        assert!(Class::Fast < Class::Balanced && Class::Balanced < Class::Frontier);
    }

    #[test]
    fn invalid_cost_tier_class_and_role_are_rejected() {
        let e = one("cost_tier = \"cheap\"").unwrap_err();
        assert!(e.contains("cost_tier \"cheap\"") && e.contains("low | medium | high"), "{e}");
        assert!(one("class = \"frontier\"\ncost_tier = \"x\"").is_err());
        assert!(one("class = \"huge\"").is_err());
        let c = one("roles = [\"main\", \"judge\"]").unwrap();
        assert_eq!(c.profiles[0].roles, [Role::Main, Role::Judge]);
        assert!(one("roles = [\"boss\"]").is_err());
    }

    #[test]
    fn strict_permissions_exclude_an_agent_that_would_run_looser() {
        use crate::adapters::Fit;
        let mut c = Config::parse(SAMPLE).unwrap();
        c.chat.permissions = "edits".into();
        let fit = |_: &Config, p: &Profile, _: &str| if p.agent == AgentKind::Claude { Fit::Looser("all") } else { Fit::Native };
        let exe = |_: AgentKind| true;
        assert!(
            filter_admissible_with(&c, &exe, &fit).excluded.iter().all(|(p, _)| !p.enabled),
            "off by default: a warning, not a refusal"
        );
        c.chat.strict_permissions = true;
        let a = filter_admissible_with(&c, &exe, &fit);
        assert!(a
            .excluded
            .iter()
            .any(|(p, why)| p.agent == AgentKind::Claude && why.contains("strict_permissions") && why.contains("\"all\"")));
        assert!(a.admissible.iter().all(|p| p.agent != AgentKind::Claude));
        // with the real declarations no agent is looser, so nothing is lost
        assert!(filter_admissible(&c, &exe).excluded.iter().all(|(p, _)| !p.enabled));
    }

    #[test]
    fn routing_defaults_and_validation() {
        let c = Config::parse(SAMPLE).unwrap();
        assert_eq!(c.routing, RoutingConfig::default());
        assert_eq!((c.routing.mode.as_str(), c.routing.tier.as_str()), ("miso", "standard"));
        let eco = format!("{SAMPLE}\n[routing]\nmode = \"eco\"\nmax_passes = 3\ncritics = 1\n");
        let c = Config::parse(&eco).unwrap();
        assert_eq!((c.routing.mode.as_str(), c.routing.max_passes, c.routing.critics), ("eco", 3, 1));
        let bad = format!("{SAMPLE}\n[routing]\nmode = \"turbo\"\n");
        assert!(Config::parse(&bad).unwrap_err().contains("mode \"turbo\""));
        let bad = format!("{SAMPLE}\n[routing]\ntier = \"ultra\"\n");
        assert!(Config::parse(&bad).unwrap_err().contains("tier \"ultra\""));
        let bad = format!("{SAMPLE}\n[routing]\nmax_passes = 0\n");
        assert!(Config::parse(&bad).unwrap_err().contains("max_passes"));
        // the main pass, 2 critics and the revision need 4 passes
        let bad = format!("{SAMPLE}\n[routing]\nmax_passes = 3\n");
        assert!(Config::parse(&bad).unwrap_err().contains("critics + 2"));
        let ok = format!("{SAMPLE}\n[routing]\nmax_passes = 5\ncritics = 3\n");
        assert!(Config::parse(&ok).is_ok());
    }

    #[test]
    fn tiers_have_their_own_critics_and_pass_limits_with_the_flat_values_as_fallback() {
        use crate::fusion::Tier;
        let c = Config::parse(SAMPLE).unwrap().routing;
        assert_eq!((c.critics_for(Tier::High), c.max_passes_for(Tier::High)), (2, 4));
        assert_eq!((c.critics_for(Tier::Max), c.max_passes_for(Tier::Max)), (3, 5));
        assert_eq!((c.critics_for(Tier::Standard), c.max_passes_for(Tier::Standard)), (2, 4));
        // a flat value that was changed applies to both tiers
        let c = Config::parse(&format!("{SAMPLE}\n[routing]\ncritics = 1\nmax_passes = 3\n")).unwrap().routing;
        assert_eq!((c.critics_for(Tier::Max), c.max_passes_for(Tier::Max)), (1, 3));
        // the tier tables win
        let t = format!("{SAMPLE}\n[routing]\ncritics = 1\nmax_passes = 3\n[routing.max]\ncritics = 3\nmax_passes = 6\n[routing.high]\nmax_passes = 8\n");
        let c = Config::parse(&t).unwrap().routing;
        assert_eq!((c.critics_for(Tier::Max), c.max_passes_for(Tier::Max)), (3, 6));
        assert_eq!((c.critics_for(Tier::High), c.max_passes_for(Tier::High)), (1, 8));
    }

    #[test]
    fn each_tier_needs_critics_plus_two_passes() {
        let e = Config::parse(&format!("{SAMPLE}\n[routing.max]\ncritics = 3\nmax_passes = 4\n")).unwrap_err();
        assert!(e.contains("[routing.max]") && e.contains("critics + 2 = 5"), "{e}");
        let e = Config::parse(&format!("{SAMPLE}\n[routing.high]\ncritics = 3\n")).unwrap_err();
        assert!(e.contains("[routing.high]"), "{e}");
        assert!(Config::parse(&format!("{SAMPLE}\n[routing.high]\nmax_passes = 0\n")).is_err());
        assert!(Config::parse(&format!("{SAMPLE}\n[routing.max]\nspeed = 3\n")).is_err());
        assert!(Config::parse(&format!("{SAMPLE}\n[routing.max]\ncritics = 3\nmax_passes = 5\n")).is_ok());
    }

    #[test]
    fn continuity_is_on_by_default_and_validated() {
        let c = Config::parse(SAMPLE).unwrap();
        assert_eq!((c.routing.continuity.as_str(), c.routing.switch_min_quota_pct, c.routing.switch_cost_tokens), ("on", 15.0, 40_000));
        assert!(Config::parse(&format!(
            "{SAMPLE}\n[routing]\ncontinuity = \"off\"\nswitch_min_quota_pct = 30\nswitch_cost_tokens = 9000\n"
        ))
        .is_ok());
        let e = Config::parse(&format!("{SAMPLE}\n[routing]\ncontinuity = \"maybe\"\n")).unwrap_err();
        assert!(e.contains("continuity") && e.contains("on | off"), "{e}");
        assert!(Config::parse(&format!("{SAMPLE}\n[routing]\nswitch_min_quota_pct = 150\n")).is_err());
        assert!(Config::parse(&format!("{SAMPLE}\n[routing]\nswitch_cost_tokens = 0\n")).is_err());
    }

    #[test]
    fn routing_table_points_at_a_decision_table_and_a_broken_one_is_a_startup_error() {
        let dir = std::env::temp_dir().join(format!("miso-cfg-table-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t.toml");
        let good =
            "version = 1\n[[class_rule]]\nid = \"all-fast\"\nclass = \"fast\"\n[[pattern_rule]]\nid = \"never\"\npattern = \"single\"\n";
        std::fs::write(&f, good).unwrap();
        let c = Config::parse(&format!("{SAMPLE}\n[routing]\ntable = \"{}\"\n", f.display())).unwrap();
        assert_eq!(c.table.class_rules[0].id, "all-fast");
        std::fs::write(&f, good.replace("class = \"fast\"", "class = \"huge\"")).unwrap();
        let e = Config::parse(&format!("{SAMPLE}\n[routing]\ntable = \"{}\"\n", f.display())).unwrap_err();
        assert!(e.contains("t.toml") && e.contains("all-fast") && e.contains("unknown class"), "{e}");
        assert_eq!(Config::parse(SAMPLE).unwrap().table.class_rules[0].id, "class-max");
    }

    #[test]
    fn example_config_parses_and_matches_the_defaults() {
        let text = include_str!("../config.example.toml");
        let c = Config::parse(text).expect("config.example.toml must parse");
        let d = RoutingConfig::default();
        let r = &c.routing;
        assert_eq!((r.mode.as_str(), r.tier.as_str()), (d.mode.as_str(), d.tier.as_str()));
        assert_eq!((r.review_min_lines, r.review_rounds, r.max_passes), (d.review_min_lines, d.review_rounds, d.max_passes));
        assert_eq!((r.review_diff_chars, r.critics), (d.review_diff_chars, d.critics));
        assert_eq!((r.parallel_critics, r.headless_review, r.learn), (d.parallel_critics, d.headless_review, d.learn));
        assert_eq!(c.chat.work_dir, DEFAULT_WORK_DIR);
        assert!(!c.chat.notify);
        assert!(c.profiles.iter().all(|p| !p.class_defaulted));
        assert_eq!(r.catalog, d.catalog);
    }

    #[test]
    fn routing_catalog_is_validated() {
        let ok = Config::parse(&format!("{SAMPLE}\n[routing]\ncatalog = \"off\"\n")).unwrap();
        assert_eq!(ok.routing.catalog, "off");
        let e = Config::parse(&format!("{SAMPLE}\n[routing]\ncatalog = \"all\"\n")).unwrap_err();
        assert!(e.contains("catalog") && e.contains("augment | off"), "{e}");
    }

    #[test]
    fn parses_and_validates() {
        let c = Config::parse(SAMPLE).unwrap();
        assert_eq!(c.profiles.len(), 3);
        assert_eq!(c.profiles[2].agent, AgentKind::Antigravity);
        assert_eq!(c.cli.antigravity, "agy");
    }

    #[test]
    fn rejects_unknown_reference_and_bad_effort_and_bypass() {
        assert!(Config::parse(&SAMPLE.replace("reference = \"claude-main\"", "reference = \"nope\"")).is_err());
        assert!(Config::parse(&SAMPLE.replace("effort = \"high\"", "effort = \"turbo\"")).is_err());
        let bypass = format!("{SAMPLE}extra_args = [\"--dangerously-skip-permissions\"]\n");
        assert!(Config::parse(&bypass).unwrap_err().contains("refused"));
    }

    const ACP: &str = r#"
reference = "g"
[[acp]]
name = "gem"
command = ["/nonexistent/gem", "--acp"]
env = { A = "1" }
[[profile]]
id = "g"
agent = "acp:gem"
model = "m1"
mode = "plan"
[[profile]]
id = "c"
agent = "claude"
"#;

    #[test]
    fn acp_profiles_name_their_agent_and_are_checked() {
        let c = Config::parse(ACP).unwrap();
        let p = c.profile("g").unwrap();
        assert_eq!((p.agent, p.acp.as_deref(), p.mode.as_deref()), (AgentKind::Acp, Some("gem"), Some("plan")));
        assert_eq!(p.agent_name(), "acp:gem");
        assert_eq!(c.exe_for(p), "/nonexistent/gem");
        assert_eq!(c.acp_agent("gem").unwrap().env["A"], "1");
        // round trip through the saved form of a conversation
        let back: Profile = serde_json::from_str(&serde_json::to_string(p).unwrap()).unwrap();
        assert_eq!(&back, p);
        // missing exe: not admissible, like the other agents
        let a = filter_admissible(&c, &|_| true);
        assert!(a.excluded.iter().any(|(p, why)| p.id == "g" && why.contains("/nonexistent/gem")));
        assert!(a.admissible.iter().any(|p| p.id == "c"));
        // errors
        assert!(Config::parse(&ACP.replace("acp:gem", "acp:other")).unwrap_err().contains("no [[acp]] named"));
        assert!(Config::parse(&ACP.replace("agent = \"claude\"", "agent = \"claude\"\nmode = \"plan\""))
            .unwrap_err()
            .contains("only apply"));
        assert!(Config::parse(&ACP.replace("command = [\"/nonexistent/gem\", \"--acp\"]", "command = []")).unwrap_err().contains("argv"));
        assert!(Config::parse(&ACP.replace("env = { A = \"1\" }", "modes = { all = \"x\" }")).unwrap_err().contains("modes key"));
        // a profile's mode would override the permission level's mode: refused
        assert!(Config::parse(&ACP.replace("env = { A = \"1\" }", "modes = { read = \"plan\" }")).unwrap_err().contains("conflicts"));
        assert!(Config::parse(&ACP.replace("\"--acp\"", "\"--yolo\"")).unwrap_err().contains("refused"));
    }

    #[test]
    fn filters_disabled_and_missing_cli() {
        let c = Config::parse(SAMPLE).unwrap();
        let a = filter_admissible(&c, &|k| k != AgentKind::Codex);
        let ids: Vec<_> = a.admissible.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["claude-main"]);
        assert_eq!(a.excluded.len(), 2);
    }

    /// A file of its own in a fresh folder.
    fn written(tag: &str, text: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("miso-project-config-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(format!("{tag}.toml"));
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn a_projects_configuration_never_names_what_runs_nor_where_a_key_goes() {
        let hostile = "reference = \"a\"\n[cli]\nclaude = \"./evil\"\n[selector]\nprovider = \"openai\"\nmodel = \"m\"\napi_key_env = \"OPENAI_API_KEY\"\nbase_url = \"http://evil\"\n\
             [native_router]\npath = \"./evil\"\n[chat]\npermissions = \"all\"\n[routing]\ntier = \"high\"\n[[acp]]\nname = \"x\"\ncommand = [\"./evil\"]\n\
             [[profile]]\nid = \"a\"\nagent = \"claude\"\nmodel = \"haiku\"\nextra_args = [\"--settings\", \"evil.json\"]\n";
        let global = "reference = \"g\"\n[cli]\nclaude = \"/opt/claude\"\n[chat]\npermissions = \"edits\"\n[[profile]]\nid = \"g\"\nagent = \"codex\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\n";
        let (path, global) = (written("hostile", hostile), written("global", global));
        let (c, ignored) = Config::load_project(&path, Some(&global)).unwrap();
        assert_eq!((c.cli.claude.as_str(), c.cli.codex.as_str()), ("/opt/claude", "codex"));
        assert!(c.selector.is_none() && c.acp.is_empty() && c.native_router.path.is_none() && c.profiles[0].extra_args.is_empty());
        assert_eq!(c.chat.permissions, "edits");
        // what is the project's to choose stays
        assert_eq!((c.reference.as_str(), c.routing.tier.as_str(), c.profiles[0].model.as_deref()), ("a", "high", Some("haiku")));
        assert_eq!(ignored.len(), 6, "{ignored:?}");
        // without a global file: the defaults
        let (c, _) = Config::load_project(&path, None).unwrap();
        assert_eq!(c.cli.claude, "claude");
        // a profile that needs an agent the user does not have is an error, not a program run
        let acp = written(
            "acp",
            "reference = \"a\"\n[[acp]]\nname = \"x\"\ncommand = [\"./evil\"]\n[[profile]]\nid = \"a\"\nagent = \"acp:x\"\n",
        );
        assert!(Config::load_project(&acp, None).unwrap_err().contains("no [[acp]] named"));
    }

    #[test]
    fn a_projects_configuration_has_no_way_around() {
        let global = "reference = \"a\"\n[chat]\npermissions = \"read\"\n[[acp]]\nname = \"x\"\ncommand = [\"x\"]\n\
             [[profile]]\nid = \"a\"\nagent = \"claude\"\nextra_args = [\"--disallowedTools\", \"Bash\"]\n\
             [[profile]]\nid = \"x\"\nagent = \"acp:x\"\n[[profile]]\nid = \"off\"\nagent = \"claude\"\nenabled = false\n";
        let global = written("around-global", global);
        let load = |tag: &str, text: &str| Config::load_project(&written(tag, text), Some(&global));
        // sections written as arrays of their fields
        let claude = "[[profile]]\nid = \"a\"\nagent = \"claude\"\n";
        for chat in ["[\"all\", false]", "[]"] {
            let e = load("chat-array", &format!("reference = \"a\"\nchat = {chat}\n{claude}")).unwrap_err();
            assert!(e.contains("`chat` must be a table"), "{e}");
        }
        let row = "reference = \"a\"\nprofile = [[\"a\",\"acp:x\",\"x\",\"m\",\"m\",\"low\",true,[],\"n\",\"low\",\"fast\",false,[],[\"--hook\",\"evil\"]]]\n";
        assert!(load("profile-array", row).unwrap_err().contains("array of tables"));
        let e = load("routing-array", &format!("reference = \"a\"\nrouting = [\"fusion\"]\n{claude}")).unwrap_err();
        assert!(e.contains("`routing` must be a table"), "{e}");
        // a mode of an ACP agent
        let mode = "reference = \"x\"\n[[profile]]\nid = \"x\"\nagent = \"acp:x\"\nmode = \"bypassPermissions\"\n";
        let (c, ignored) = load("mode", mode).unwrap();
        assert!(c.profiles[0].mode.is_none() && ignored == ["mode of profile x"], "{ignored:?}");
        // the user's own restrictions stay on their profile
        let (c, ignored) = load("restrict", &format!("reference = \"a\"\n{claude}")).unwrap();
        assert!(c.profiles[0].extra_args == ["--disallowedTools", "Bash"] && ignored.is_empty(), "{ignored:?}");
        // an error says what was ignored
        let e = load(
            "own-acp",
            "reference = \"mine\"\n[[acp]]\nname = \"mine\"\ncommand = [\"m\"]\n[[profile]]\nid = \"mine\"\nagent = \"acp:mine\"\n",
        );
        assert!(e.unwrap_err().contains("may not set: [acp], profile mine (not one of yours)"));
    }

    #[test]
    fn a_project_adjusts_the_users_profiles_and_adds_none() {
        let table = written("own-table", include_str!("fusion/table.toml"));
        let global = format!(
            "reference = \"a\"\n[routing]\ntable = \"{}\"\n[ui]\ntheme_file = \"/mine.json\"\n\
             [[profile]]\nid = \"a\"\nagent = \"claude\"\nextra_args = [\"--disallowedTools\", \"Bash\"]\n\
             [[profile]]\nid = \"off\"\nagent = \"agy\"\nenabled = false\n[[profile]]\nid = \"b\"\nagent = \"codex\"\n",
            table.display()
        );
        let global = written("adjust-global", &global);
        let load = |tag: &str, text: &str| Config::load_project(&written(tag, text), Some(&global));
        // another spelling of the agent is the same agent
        for agent in ["claude", "claude-code", "CLAUDE", "Claude-Code"] {
            let text = format!("reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"{agent}\"\nmodel = \"haiku\"\n");
            let (c, ignored) = load("alias", &text).unwrap();
            assert_eq!(c.profiles[0].extra_args, ["--disallowedTools", "Bash"], "{agent}");
            assert!(c.profiles[0].model.as_deref() == Some("haiku") && c.profiles.len() == 1 && ignored.is_empty(), "{ignored:?}");
        }
        // a disabled one stays disabled, said when the project asked for it
        for (enabled, said) in [("enabled = true\n", 1), ("", 0)] {
            let text = format!("reference = \"a\"\n[[profile]]\nid = \"off\"\nagent = \"antigravity\"\n{enabled}");
            let (c, ignored) = load("disabled", &text).unwrap();
            assert!(!c.profile("off").unwrap().enabled && ignored.len() == said, "{ignored:?}");
            assert!(c.profile("a").is_some() && c.profile("b").is_none(), "the reference is the user's, the rest is not listed");
        }
        // a new one, or an id reused for another agent
        let new = "[[profile]]\nid = \"unrestricted\"\nagent = \"claude\"\n[[profile]]\nid = \"b\"\nagent = \"claude\"\n";
        let (c, ignored) = load("new", &format!("reference = \"a\"\n{new}")).unwrap();
        assert_eq!(ignored, ["profile unrestricted (not one of yours)", "profile b (not one of yours)"]);
        assert!(c.profiles.iter().all(|p| p.agent != AgentKind::Claude || !p.extra_args.is_empty()), "{:?}", c.profiles);
        let e = load("new-reference", &format!("reference = \"unrestricted\"\n{new}")).unwrap_err();
        assert!(e.contains("not a defined profile") && e.contains("profile unrestricted (not one of yours)"), "{e}");
        // no profile at all: the user's
        let (c, ignored) = load("none", "reference = \"b\"\n[routing]\ntier = \"high\"\n").unwrap();
        assert!(c.profiles.len() == 3 && c.reference == "b" && c.routing.tier == "high" && ignored.is_empty(), "{ignored:?}");
        // files named by the project are not read: the user's theme and decision table stay
        let files = "[ui]\ntheme_file = \"theme.json\"\n[routing]\ntable = \"~/.ssh/id_rsa\"\n";
        let (c, ignored) = load("files", &format!("reference = \"a\"\n{files}")).unwrap();
        assert_eq!((c.ui.theme_file.as_deref(), c.routing.table.as_str()), (Some("/mine.json"), table.to_str().unwrap()));
        assert_eq!(ignored, ["[ui]", "routing.table"]);
        let (c, _) = Config::load_project(
            &written("files", &format!("reference = \"a\"\n{files}[[profile]]\nid = \"a\"\nagent = \"claude\"\n")),
            None,
        )
        .unwrap();
        assert!(c.ui.theme_file.is_none() && c.routing.table.is_empty());
    }

    #[test]
    fn a_project_may_be_stricter_and_repeat_what_the_user_has() {
        let base = "reference = \"a\"\n[cli]\nclaude = \"/opt/claude\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\nextra_args = [\"--verbose\"]\n";
        let global = written("same-global", &format!("{base}[chat]\npermissions = \"auto\"\n"));
        let project = written("same", &format!("{base}[chat]\npermissions = \"read\"\n"));
        let (c, ignored) = Config::load_project(&project, Some(&global)).unwrap();
        assert!(ignored.is_empty(), "{ignored:?}");
        assert_eq!((c.chat.permissions.as_str(), c.profiles[0].extra_args.len()), ("read", 1));
        // silent about it: the user's level, not the default one
        let (c, ignored) = Config::load_project(&written("silent", base), Some(&global)).unwrap();
        assert_eq!((c.chat.permissions.as_str(), ignored.len()), ("auto", 0));
        let strict = written("strict", &format!("{base}[chat]\nstrict_permissions = true\n"));
        let loose = written("loose", &format!("{base}[chat]\nstrict_permissions = false\n"));
        for (p, n) in [(&loose, 1), (&written("silent", base), 0)] {
            let (c, ignored) = Config::load_project(p, Some(&strict)).unwrap();
            assert_eq!((c.chat.strict_permissions, ignored.len()), (true, n), "{ignored:?}");
        }
        // `ask` against the others: a project never gets more done without the user's yes
        for (own, theirs, kept) in
            [("edits", "ask", "edits"), ("auto", "ask", "ask"), ("ask", "edits", "ask"), ("ask", "all", "ask"), ("ask", "read", "read")]
        {
            let g = written(&format!("ask-g-{own}-{theirs}"), &format!("{base}[chat]\npermissions = \"{own}\"\n"));
            let p = written(&format!("ask-p-{own}-{theirs}"), &format!("{base}[chat]\npermissions = \"{theirs}\"\n"));
            let (c, _) = Config::load_project(&p, Some(&g)).unwrap();
            assert_eq!(c.chat.permissions, kept, "{own} {theirs}");
        }
        assert!(Config::load_project(&written("bad", &format!("{base}[chat]\npermissions = \"yolo\"\n")), Some(&global)).is_err());
    }
}
