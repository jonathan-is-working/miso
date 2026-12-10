//! Catalogue of agent configurations (profiles) loaded from TOML, plus
//! deterministic admissibility checks.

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
}

impl AgentKind {
    pub fn parse(s: &str) -> Option<AgentKind> {
        match s.to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(AgentKind::Claude),
            "codex" => Some(AgentKind::Codex),
            "antigravity" | "agy" => Some(AgentKind::Antigravity),
            _ => None,
        }
    }

    /// Effort levels documented by the installed CLI's `--help`
    /// (claude 2.1.x and agy list `low|medium|high|xhigh|max`).
    /// Codex passes effort through `-c model_reasoning_effort=...`, whose
    /// accepted values are not listed by `--help`: not validated here.
    pub fn known_efforts(self) -> Option<&'static [&'static str]> {
        match self {
            AgentKind::Claude | AgentKind::Antigravity => {
                Some(&["low", "medium", "high", "xhigh", "max"])
            }
            AgentKind::Codex => None,
        }
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Antigravity => "antigravity",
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
pub struct Profile {
    pub id: String,
    pub agent: AgentKind,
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
    /// Extra CLI arguments, passed verbatim (argv, never a shell string).
    #[serde(default)]
    pub extra_args: Vec<String>,
}
fn d_true() -> bool {
    true
}

impl Profile {
    pub fn label(&self) -> String {
        format!(
            "{} / {} / {}",
            self.agent,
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
    /// Reasoning efforts each profile's model accepts (filled from the native catalogue,
    /// not read from the file). Used by the selector to pick an effort.
    #[serde(skip)]
    pub efforts: std::collections::HashMap<String, Vec<String>>,
    #[serde(default, rename = "profile")]
    pub profiles: Vec<Profile>,
}

fn d_min_remaining() -> f64 {
    3.0
}

fn d_avoid_below() -> f64 {
    20.0
}

/// `[[rule]]`: a request containing any of `contains` (case-insensitive) goes to `profile`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Rule {
    pub contains: Vec<String>,
    pub profile: String,
}

/// Unified conversation (`miso` without sub-command).
#[derive(Debug, Clone, Deserialize)]
pub struct ChatConfig {
    /// What the agents may do without asking, since nobody can answer a native
    /// permission prompt in headless mode: "read" (agents' own defaults; prompts are
    /// denied), "edits" (file edits in the project), "auto" (the agents' automatic
    /// approval modes). Never a bypass of the sandbox.
    #[serde(default = "d_permissions")]
    pub permissions: String,
    /// An agent that would run looser than `permissions` (it lacks that level and nothing
    /// stricter) is not admissible for routing. Otherwise it runs with a warning.
    #[serde(default)]
    pub strict_permissions: bool,
    /// Maximum size (characters) of the conversation excerpt handed to an agent that
    /// did not see the latest turns.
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
    /// Run each new conversation in its own git worktree (branch `miso/<id>`): "off", "ask"
    /// (a yes/no at start) or "always". Only inside a git repository.
    #[serde(default = "d_worktree")]
    pub worktree: String,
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
    24000
}

fn d_work_dir() -> String {
    ".sr".into()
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
            return Err(format!(
                "argument refused \"{a}\": the router does not disable the agents' native safeguards"
            ));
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
            return Err(format!(
                "effort \"{effort}\" not supported by {agent} (values: {})",
                known.join(", ")
            ));
        }
    }
    Ok(())
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        let cfg: Config = toml::from_str(text).map_err(|e| format!("invalid configuration: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Config::parse(&text).map_err(|e| format!("{} : {e}", path.display()))
    }

    fn validate(&self) -> Result<(), String> {
        if self.profiles.is_empty() {
            return Err("no [[profile]] defined".into());
        }
        let mut seen = std::collections::HashSet::new();
        for p in &self.profiles {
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
        if !matches!(self.chat.permissions.as_str(), "read" | "edits" | "auto" | "all") {
            return Err(format!("chat.permissions \"{}\": expected read | edits | auto | all", self.chat.permissions));
        }
        if let Some(s) = &self.selector {
            match s.provider.as_str() {
                "cli" => {
                    if s.chain.is_empty() {
                        return Err("selector.chain is empty: give at least one { agent, model }".into());
                    }
                    for a in &s.chain {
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
}

/// Locate a CLI executable: absolute/relative path or lookup in PATH.
pub fn resolve_exe(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let is_exec = |p: &Path| {
        p.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    };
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

pub fn filter_admissible<'a>(
    cfg: &'a Config,
    exe_available: &dyn Fn(AgentKind) -> bool,
) -> Admissibility<'a> {
    filter_admissible_with(cfg, exe_available, &crate::adapters::permission_fit)
}

pub fn filter_admissible_with<'a>(
    cfg: &'a Config,
    exe_available: &dyn Fn(AgentKind) -> bool,
    fit: &dyn Fn(AgentKind, &str) -> crate::adapters::Fit,
) -> Admissibility<'a> {
    let mut out = Admissibility { admissible: vec![], excluded: vec![] };
    for p in &cfg.profiles {
        if !p.enabled {
            out.excluded.push((p, "disabled in the configuration".into()));
        } else if !exe_available(p.agent) {
            out.excluded.push((
                p,
                format!("executable \"{}\" not found", cfg.cli.for_agent(p.agent)),
            ));
        } else if let (true, crate::adapters::Fit::Looser(to)) = (cfg.chat.strict_permissions, fit(p.agent, &cfg.chat.permissions)) {
            out.excluded.push((
                p,
                format!("strict_permissions: {} has no \"{}\" level and would run as \"{to}\" (more than asked)", p.agent, cfg.chat.permissions),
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

    #[test]
    fn strict_permissions_exclude_an_agent_that_would_run_looser() {
        use crate::adapters::Fit;
        let mut c = Config::parse(SAMPLE).unwrap();
        c.chat.permissions = "edits".into();
        let fit = |k: AgentKind, _: &str| if k == AgentKind::Claude { Fit::Looser("all") } else { Fit::Native };
        let exe = |_: AgentKind| true;
        assert!(filter_admissible_with(&c, &exe, &fit).excluded.iter().all(|(p, _)| !p.enabled), "off by default: a warning, not a refusal");
        c.chat.strict_permissions = true;
        let a = filter_admissible_with(&c, &exe, &fit);
        assert!(a.excluded.iter().any(|(p, why)| p.agent == AgentKind::Claude && why.contains("strict_permissions") && why.contains("\"all\"")));
        assert!(a.admissible.iter().all(|p| p.agent != AgentKind::Claude));
        // with the real declarations no agent is looser, so nothing is lost
        assert!(filter_admissible(&c, &exe).excluded.iter().all(|(p, _)| !p.enabled));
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

    #[test]
    fn filters_disabled_and_missing_cli() {
        let c = Config::parse(SAMPLE).unwrap();
        let a = filter_admissible(&c, &|k| k != AgentKind::Codex);
        let ids: Vec<_> = a.admissible.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["claude-main"]);
        assert_eq!(a.excluded.len(), 2);
    }
}
