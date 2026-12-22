//! Native model catalogue: every model each CLI offers and the reasoning efforts it accepts,
//! so that `miso` offers exactly the choices of the native CLIs.
//!
//! - codex: `codex app-server` `model/list` (models, supported efforts, default effort,
//!   description) — no model turn;
//! - agy: `agy models` (the effort is part of the model id, e.g. `gemini-3.8-flash-low`;
//!   agy refuses `--effort` with an explicit model — verified);
//! - claude: the aliases documented by `claude --help` (fable, opus, sonnet, haiku) with
//!   `--effort low|medium|high|xhigh|max` (Claude Code does not list its models).
//!
//! Cached 24 h in `<state>/catalog.json`.

use crate::registry::{self, AgentKind, Config, Profile};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub agent: AgentKind,
    pub id: String,
    pub label: String,
    /// Accepted reasoning efforts (empty: no separate effort, e.g. agy).
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    pub description: String,
    /// The CLI's default model.
    #[serde(default)]
    pub default: bool,
    /// An older model: offered under "More models", never routed to automatically.
    #[serde(default)]
    pub legacy: bool,
    /// ACP agents: the `[[acp]]` name (rows built for the model menu, never cached).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Catalog {
    pub fetched_at: u64,
    pub models: Vec<ModelInfo>,
    #[serde(default)]
    pub errors: Vec<String>,
}

const MAX_AGE: u64 = 24 * 3600;

fn cache_path() -> std::path::PathBuf {
    crate::sessions::default_dir().join("catalog.json")
}

/// Claude Code's own model menu: the latest of each family through its alias, then the older
/// models by full name (Claude Code does not list its models; kept in step by hand).
fn claude_models() -> Vec<ModelInfo> {
    let efforts: Vec<String> = AgentKind::Claude.known_efforts().unwrap_or(&[]).iter().map(|s| s.to_string()).collect();
    [
        ("opus", "Opus 5.5", "For complex work and everyday tasks", false),
        ("sonnet", "Sonnet 5.5", "Most efficient for simpler tasks", false),
        ("fable", "Fable 5.2", "For your toughest challenges", false),
        ("haiku", "Haiku 5.5", "Fastest for quick answers", false),
        ("claude-fable-5-1", "Fable 5.1", "Most capable for your hardest and longest-running tasks", true),
        ("claude-haiku-4-5", "Haiku 4.5", "Fastest for quick answers", true),
        ("claude-sonnet-5", "Sonnet 5", "Efficient for routine tasks", true),
        ("claude-opus-5", "Opus 5", "Best for everyday, complex tasks", true),
        ("claude-fable-5", "Fable 5", "Most capable for your hardest and longest-running tasks", true),
    ]
    .iter()
    .map(|(id, label, d, legacy)| ModelInfo {
        agent: AgentKind::Claude,
        id: id.to_string(),
        label: label.to_string(),
        // Haiku 4.5 takes no effort
        efforts: if *id == "claude-haiku-4-5" { vec![] } else { efforts.clone() },
        default_effort: None,
        description: d.to_string(),
        default: false,
        legacy: *legacy,
        acp: None,
    })
    .collect()
}

fn codex_models(exe: &std::path::Path) -> Result<Vec<ModelInfo>, String> {
    // every page, hidden models included (they land under "More models")
    let mut all = vec![];
    let mut cursor = serde_json::Value::Null;
    for _ in 0..10 {
        let params = serde_json::json!({"includeHidden": true, "limit": 200, "cursor": cursor});
        let r = crate::quotas::codex_rpc_params(exe, "model/list", params, Duration::from_secs(10))?;
        all.extend(r["data"].as_array().cloned().unwrap_or_default());
        match r["nextCursor"].as_str() {
            Some(c) => cursor = c.into(),
            None => break,
        }
    }
    Ok(parse_codex_models(&serde_json::json!({ "data": all })))
}

pub fn parse_codex_models(r: &serde_json::Value) -> Vec<ModelInfo> {
    r["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let hidden = m["hidden"] == true;
            let id = m["model"].as_str().or(m["id"].as_str())?.to_string();
            Some(ModelInfo {
                agent: AgentKind::Codex,
                label: m["displayName"].as_str().unwrap_or(&id).to_string(),
                efforts: m["supportedReasoningEfforts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e["reasoningEffort"].as_str().map(String::from))
                    .collect(),
                default_effort: m["defaultReasoningEffort"].as_str().map(String::from),
                description: m["description"].as_str().unwrap_or("").to_string(),
                default: m["isDefault"] == true,
                legacy: hidden,
                acp: None,
                id,
            })
        })
        .collect()
}

fn agy_models(exe: &std::path::Path) -> Result<Vec<ModelInfo>, String> {
    let out = std::process::Command::new(exe).arg("models").stdin(std::process::Stdio::null()).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("`agy models` exited with {}", out.status.code().unwrap_or(-1)));
    }
    Ok(parse_agy_models(&String::from_utf8_lossy(&out.stdout)))
}

pub fn parse_agy_models(text: &str) -> Vec<ModelInfo> {
    text.lines()
        .filter_map(|l| {
            let (id, label) = l.split_once('\t')?;
            let id = id.trim();
            if id.is_empty() || id.contains(' ') {
                return None;
            }
            Some(ModelInfo {
                agent: AgentKind::Antigravity,
                id: id.to_string(),
                label: label.trim().to_string(),
                efforts: vec![],
                default_effort: None,
                description: label.trim().to_string(),
                default: false,
                legacy: false,
                acp: None,
            })
        })
        .collect()
}

/// Query the installed CLIs (in parallel).
pub fn fetch(cfg: &Config) -> Catalog {
    let mut cat = Catalog { fetched_at: crate::sessions::now(), models: claude_models(), errors: vec![] };
    let codex = registry::resolve_exe(cfg.cli.for_agent(AgentKind::Codex)).map(|exe| std::thread::spawn(move || codex_models(&exe)));
    let agy = registry::resolve_exe(cfg.cli.for_agent(AgentKind::Antigravity)).map(|exe| std::thread::spawn(move || agy_models(&exe)));
    for (name, h) in [("codex", codex), ("agy", agy)] {
        match h.map(|h| h.join()) {
            Some(Ok(Ok(v))) => cat.models.extend(v),
            Some(Ok(Err(e))) => cat.errors.push(format!("{name}: {e}")),
            Some(Err(_)) => cat.errors.push(format!("{name}: query panicked")),
            None => {}
        }
    }
    cat
}

/// Cached catalogue (refreshed after 24 h, or when `refresh`).
pub fn load(cfg: &Config, refresh: bool) -> Catalog {
    if !refresh {
        if let Some(c) = std::fs::read_to_string(cache_path()).ok().and_then(|t| serde_json::from_str::<Catalog>(&t).ok()) {
            if crate::sessions::now().saturating_sub(c.fetched_at) < MAX_AGE && !c.models.is_empty() {
                return with_claude(c);
            }
        }
    }
    let c = fetch(cfg);
    if c.models.iter().any(|m| m.agent != AgentKind::Claude) {
        if let Ok(t) = serde_json::to_string(&c) {
            let _ = std::fs::create_dir_all(crate::sessions::default_dir());
            let _ = std::fs::write(cache_path(), t);
        }
    }
    c
}

/// The Claude list is not fetched: always the one of this build, even from an older cache.
fn with_claude(mut c: Catalog) -> Catalog {
    c.models.retain(|m| m.agent != AgentKind::Claude);
    let mut all = claude_models();
    all.append(&mut c.models);
    c.models = all;
    c
}

impl Catalog {
    pub fn find(&self, agent: AgentKind, model: Option<&str>) -> Option<&ModelInfo> {
        match model {
            Some(m) => self.models.iter().find(|x| x.agent == agent && x.id == m),
            None => self.models.iter().find(|x| x.agent == agent && x.default),
        }
    }
}

/// Make every native model routable and record the efforts each profile may use:
/// models without a configured profile get one (`<agent>-<model>`, CLI default effort), and
/// `cfg.efforts` maps each profile id to its model's accepted efforts.
///
/// With `routing.catalog = "off"` nothing is added: only the configured profiles are candidates
/// (their accepted efforts are still recorded).
pub fn augment(cfg: &mut Config, cat: &Catalog) {
    let add = cfg.routing.catalog != "off";
    // no profile enabled at all (a fresh configuration): every agent is on, else nothing could route
    let none_enabled = !cfg.profiles.iter().any(|p| p.enabled);
    for m in cat.models.iter().filter(|m| add && !m.legacy) {
        // only for agents the user routes to (an agent whose profiles are all disabled stays off)
        if none_enabled || cfg.profiles.iter().any(|p| p.enabled && p.agent == m.agent) {
            add_model(cfg, m);
        }
    }
    // the reference of a fresh configuration is disabled: the fallback is a model that runs
    if none_enabled && add && !cfg.profiles.iter().any(|p| p.enabled && p.id == cfg.reference) {
        let pick = ["claude-sonnet", "claude-opus"].iter().find_map(|id| cfg.profiles.iter().find(|p| p.enabled && p.id == *id));
        if let Some(p) = pick.or_else(|| cfg.profiles.iter().find(|p| p.enabled)) {
            cfg.reference = p.id.clone();
        }
    }
    for p in &cfg.profiles {
        if let Some(m) = cat.find(p.agent, p.model.as_deref()) {
            if !m.efforts.is_empty() {
                cfg.efforts.insert(p.id.clone(), m.efforts.clone());
            }
        }
    }
}

/// A profile for one native model, unless one already runs it (`<agent>-<model>`, CLI default
/// effort). Also used for an older model the user locks on.
pub fn add_model(cfg: &mut Config, m: &ModelInfo) {
    if cfg.routing.catalog == "off" {
        return;
    }
    let covered =
        cfg.profiles.iter().any(|p| p.agent == m.agent && (p.model.as_deref() == Some(m.id.as_str()) || (p.model.is_none() && m.default)));
    if covered {
        return;
    }
    let short = match m.agent {
        AgentKind::Antigravity => "agy",
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Acp => "acp",
    };
    let id = if m.id.starts_with(&format!("{short}-")) { m.id.clone() } else { format!("{short}-{}", m.id) };
    if cfg.profiles.iter().any(|p| p.id == id) {
        return;
    }
    if !m.efforts.is_empty() {
        cfg.efforts.insert(id.clone(), m.efforts.clone());
    }
    let class = class_of(&m.id);
    cfg.profiles.push(Profile {
        id,
        agent: m.agent,
        acp: None,
        mode: None,
        model: Some(m.id.clone()),
        effort: None,
        enabled: true,
        strengths: if m.description.is_empty() { vec![] } else { vec![m.description.clone()] },
        notes: Some("native model without a configured profile".into()),
        cost_tier: None,
        class: class.unwrap_or(crate::fusion::Class::Balanced),
        class_defaulted: class.is_none(),
        roles: vec![],
        extra_args: vec![],
    });
}

/// Class of a native model from its name (`None` = unknown, balanced).
fn class_of(model: &str) -> Option<crate::fusion::Class> {
    use crate::fusion::Class;
    let m = model.to_lowercase();
    if ["haiku", "mini", "flash", "lite", "nano", "oss"].iter().any(|k| m.contains(k)) {
        Some(Class::Fast)
    } else if ["opus", "fable"].iter().any(|k| m.contains(k)) {
        Some(Class::Frontier)
    } else if m.contains("sonnet") {
        Some(Class::Balanced)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_fresh_configuration_routes_over_every_agent_with_a_working_reference() {
        let mut cfg =
            Config::parse("reference = \"gone\"\n[[profile]]\nid = \"gone\"\nagent = \"claude\"\nmodel = \"x\"\nenabled = false\n")
                .unwrap();
        let cat = Catalog { fetched_at: 0, errors: vec![], models: claude_models() };
        augment(&mut cfg, &cat);
        assert!(cfg.profiles.iter().any(|p| p.enabled && p.id == "claude-sonnet"));
        assert_eq!(cfg.reference, "claude-sonnet");
    }

    use super::*;

    #[test]
    fn parses_native_lists_and_augments() {
        let r: serde_json::Value = serde_json::from_str(r#"{"data":[{"id":"gpt-6.2-sol","model":"gpt-6.2-sol","displayName":"GPT-6.2-Sol","description":"Fast model","hidden":false,"supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"ultra"}],"defaultReasoningEffort":"low","isDefault":true},{"id":"x","model":"x","hidden":true}]}"#).unwrap();
        let codex = parse_codex_models(&r);
        assert_eq!(codex.len(), 2);
        assert!(codex[1].legacy && !codex[0].legacy);
        assert_eq!((codex[0].efforts.clone(), codex[0].default), (vec!["low".to_string(), "ultra".to_string()], true));
        let agy = parse_agy_models("Fetching available models...\ngemini-3.8-flash-low\tGemini 3.8 Flash (Low)\n");
        assert_eq!(agy.len(), 1);
        assert!(agy[0].efforts.is_empty());

        let mut cfg = Config::parse(
            "reference = \"c\"\n[[profile]]\nid = \"c\"\nagent = \"claude\"\nmodel = \"opus\"\neffort = \"high\"\n[[profile]]\nid = \"cx\"\nagent = \"codex\"\n",
        )
        .unwrap();
        let mut cat = Catalog { fetched_at: 0, models: claude_models(), errors: vec![] };
        cat.models.extend(codex);
        cat.models.extend(agy);
        augment(&mut cfg, &cat);
        let ids: Vec<&str> = cfg.profiles.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"claude-fable"), "{ids:?}");
        assert!(!ids.contains(&"codex-gpt-6.2-sol"), "the codex profile without model already uses the default model");
        assert!(!ids.contains(&"agy-gemini-3.8-flash-low"), "no enabled agy profile: agy stays off");
        assert!(!ids.contains(&"claude-opus"), "opus already has a profile");
        assert_eq!(cfg.efforts["c"].len(), 5);
        assert_eq!(cfg.efforts["cx"], ["low", "ultra"], "codex default model's efforts");

        // catalog = "off": only the configured profiles stay candidates
        let mut off = Config::parse(
            "reference = \"c\"\n[routing]\ncatalog = \"off\"\n[[profile]]\nid = \"c\"\nagent = \"claude\"\nmodel = \"haiku\"\neffort = \"low\"\n",
        )
        .unwrap();
        augment(&mut off, &cat);
        add_model(&mut off, &cat.models[0]);
        assert_eq!(off.profiles.len(), 1);
        assert_eq!(off.efforts["c"].len(), 5);
    }
}
