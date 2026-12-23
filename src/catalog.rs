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
    /// The Claude list was read from the installed Claude Code (`claude -p /model`), not the fixed one.
    #[serde(default)]
    pub claude_discovered: bool,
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

/// What Claude Code says about its models without a model turn.
#[derive(Debug, Default, PartialEq)]
pub struct ClaudeFound {
    /// Family aliases `/model` offers (opus, sonnet, haiku, fable), in its order.
    pub aliases: Vec<String>,
    /// Newest version of each family: (major, minor).
    pub usable: std::collections::HashMap<String, (u32, u32)>,
}

/// The aliases of `claude -p /model` ("... Available: sonnet, opus, haiku, ..., or a full model ID.").
pub fn parse_claude_model_line(text: &str) -> Vec<String> {
    let Some(rest) = text.lines().find_map(|l| l.split_once("Available:").map(|(_, r)| r)) else { return vec![] };
    rest.split(',')
        .map(|a| a.trim().trim_end_matches('.').trim())
        .filter(|a| matches!(*a, "opus" | "sonnet" | "haiku" | "fable"))
        .map(String::from)
        .collect()
}

/// `claude-opus-5-6` → ("opus", (5, 6)); `claude-opus-5` → (5, 0); dated ids (`-20251001`) → None.
fn parse_model_id(id: &str) -> Option<(String, (u32, u32))> {
    let rest = id.strip_prefix("claude-")?;
    let mut parts = rest.split('-');
    let family = parts.next()?.to_string();
    let major: u32 = parts.next()?.parse().ok()?;
    let minor = match parts.next() {
        None => 0,
        Some(m) if m.len() <= 2 => m.parse().ok()?,
        Some(_) => return None,
    };
    parts.next().is_none().then_some((family, (major, minor)))
}

/// From `additionalModelCostsCache` of `~/.claude.json` (its keys are concrete model ids): the
/// newest version of each family. (`additionalModelOptionsCache` flags models as "disabled, update
/// Claude Code" long after the update: stale, so it is not read.)
pub fn parse_claude_json(v: &serde_json::Value, found: &mut ClaudeFound) {
    for id in v["additionalModelCostsCache"].as_object().into_iter().flat_map(|m| m.keys()) {
        if let Some((family, ver)) = parse_model_id(id) {
            let e = found.usable.entry(family).or_insert(ver);
            *e = (*e).max(ver);
        }
    }
}

/// Runs `claude -p /model` (a local command: no model turn) and reads `~/.claude.json`.
pub fn claude_discover(exe: &std::path::Path, claude_json: &std::path::Path) -> Result<ClaudeFound, String> {
    let mut child = std::process::Command::new(exe)
        .args(["-p", "/model"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut out = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = out.as_mut() {
            let _ = std::io::Read::read_to_string(o, &mut s);
        }
        s
    });
    let end = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() > end => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("`claude -p /model` did not answer in 20s".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    }
    let text = reader.join().unwrap_or_default();
    let mut found = ClaudeFound { aliases: parse_claude_model_line(&text), ..Default::default() };
    if found.aliases.is_empty() {
        return Err("`claude -p /model` lists no model alias".into());
    }
    // only the two keys are read; the file holds account data
    if let Some(v) = std::fs::read_to_string(claude_json).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) {
        parse_claude_json(&v, &mut found);
    }
    Ok(found)
}

/// The Claude list from what the CLI offers: only its aliases, each described with the newest
/// version it can use; the older models stay those of the fixed list.
pub fn claude_models_from(found: &ClaudeFound) -> Vec<ModelInfo> {
    let fixed = claude_models();
    let mut out: Vec<ModelInfo> = vec![];
    for family in ["opus", "sonnet", "fable", "haiku"] {
        if !found.aliases.iter().any(|a| a == family) {
            continue;
        }
        let Some(base) = fixed.iter().find(|m| m.id == family) else { continue };
        let name = format!("{}{}", &family[..1].to_uppercase(), &family[1..]);
        let mut m = base.clone();
        if let Some((maj, min)) = found.usable.get(family) {
            m.label = format!("{name} {maj}.{min}");
            m.description = format!("{name} · {maj}.{min} — {}", base.description);
        }
        out.push(m);
    }
    out.extend(fixed.into_iter().filter(|m| m.legacy));
    out
}

/// `2026-12-23T12:08:29Z` → Unix seconds.
fn epoch_of_iso(s: &str) -> Option<u64> {
    let (date, time) = s.trim_end_matches('Z').split_once('T')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let mut t = time.split(':').map(|x| x.split('.').next().and_then(|x| x.parse::<i64>().ok()));
    let (hh, mm, ss) = (t.next()??, t.next()??, t.next().flatten().unwrap_or(0));
    // days since 1970-01-01 (civil-from-days, Howard Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + hh * 3600 + mm * 60 + ss).ok()
}

/// The model catalogue the native model router wrote to its `models.json` (`tools.<tool>.catalog`:
/// a list of `{id, label, description, efforts, default_effort, default, legacy}` entries; `legacy`
/// or `hidden` or `more` puts one under "More models"). Only when the file is fresh (written in the
/// last 24 h); a tool without `catalog` is left to Miso's own discovery.
pub fn router_catalog(models: &serde_json::Value, now: u64) -> Vec<(AgentKind, Vec<ModelInfo>)> {
    let fresh = models["updated"].as_str().and_then(epoch_of_iso).is_some_and(|t| now.saturating_sub(t) < MAX_AGE);
    if !fresh {
        return vec![];
    }
    let mut out = vec![];
    for (tool, agent) in [("claude", AgentKind::Claude), ("codex", AgentKind::Codex), ("agy", AgentKind::Antigravity)] {
        let Some(entries) = models["tools"][tool]["catalog"].as_array() else { continue };
        let list: Vec<ModelInfo> = entries
            .iter()
            .filter_map(|e| {
                let id = e["id"].as_str().or(e["model"].as_str())?.to_string();
                let label = e["label"].as_str().or(e["display_name"].as_str()).unwrap_or(&id).to_string();
                let efforts = e["efforts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x.as_str().or(x["effort"].as_str()).map(String::from))
                    .collect();
                Some(ModelInfo {
                    agent,
                    label,
                    efforts,
                    default_effort: e["default_effort"].as_str().map(String::from),
                    description: e["description"].as_str().unwrap_or("").to_string(),
                    default: e["default"] == true,
                    legacy: ["legacy", "hidden", "more"].iter().any(|k| e[*k] == true),
                    acp: None,
                    id,
                })
            })
            .collect();
        if !list.is_empty() {
            out.push((agent, list));
        }
    }
    out
}

/// Replaces each agent's list by the router's when it has one; an entry that names no efforts
/// keeps those of the same model in the list it replaces (Claude: the usual ones).
fn apply_router(cat: &mut Catalog, router: Vec<(AgentKind, Vec<ModelInfo>)>) {
    for (agent, mut list) in router {
        for m in &mut list {
            if m.efforts.is_empty() && agent != AgentKind::Antigravity {
                if let Some(own) = cat.models.iter().find(|o| o.agent == agent && o.id == m.id) {
                    m.efforts = own.efforts.clone();
                    m.default_effort = m.default_effort.take().or(own.default_effort.clone());
                } else if agent == AgentKind::Claude && !m.id.contains("haiku-4") {
                    m.efforts = AgentKind::Claude.known_efforts().unwrap_or(&[]).iter().map(|s| s.to_string()).collect();
                }
            }
        }
        cat.models.retain(|m| m.agent != agent);
        cat.models.extend(list);
        if agent == AgentKind::Claude {
            cat.claude_discovered = true;
        }
    }
}

fn claude_json_path() -> std::path::PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(d) => std::path::PathBuf::from(d).join(".claude.json"),
        None => std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".claude.json"),
    }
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
    let mut cat = Catalog { fetched_at: crate::sessions::now(), models: claude_models(), ..Default::default() };
    // Claude Code lists its models through a local command: discovered, the fixed list when it fails
    if let Some(exe) = registry::resolve_exe(cfg.cli.for_agent(AgentKind::Claude)) {
        match claude_discover(&exe, &claude_json_path()) {
            Ok(found) => {
                cat.models = claude_models_from(&found);
                cat.claude_discovered = true;
            }
            Err(e) => cat.errors.push(format!("claude: {e} (the built-in list is used)")),
        }
    }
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
    // the native model router's own catalogue wins when it wrote a fresh one
    if let Some(m) =
        std::fs::read_to_string(crate::refresh::models_dir().join("models.json")).ok().and_then(|t| serde_json::from_str(&t).ok())
    {
        apply_router(&mut cat, router_catalog(&m, crate::sessions::now()));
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
    if c.claude_discovered || c.models.iter().any(|m| m.agent != AgentKind::Claude) {
        if let Ok(t) = serde_json::to_string(&c) {
            let _ = std::fs::create_dir_all(crate::sessions::default_dir());
            let _ = std::fs::write(cache_path(), t);
        }
    }
    c
}

/// A Claude list that was not discovered is not trusted from the cache: the one of this build.
fn with_claude(mut c: Catalog) -> Catalog {
    if c.claude_discovered {
        return c;
    }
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
        let cat = Catalog { fetched_at: 0, errors: vec![], models: claude_models(), ..Default::default() };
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
        let mut cat = Catalog { fetched_at: 0, models: claude_models(), ..Default::default() };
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

    const CLAUDE_JSON: &str = r#"{"oauthAccount":{"secret":"never read"},
        "additionalModelCostsCache":{"claude-opus-5":{},"claude-opus-5-5":{},"claude-opus-5-6":{},"claude-sonnet-5-5":{},"claude-sonnet-5-6":{},"claude-haiku-5-5":{},"claude-haiku-4-5-20251001":{},"claude-fable-5-2":{}}}"#;

    #[test]
    fn reads_the_aliases_and_the_newest_usable_versions() {
        let line = "Warning: this sign-in ends soon\nCurrent model: `Opus 5.5`\nUsage: /model <name>. Available: sonnet, opus, haiku, fable, best, sonnet[1m], opusplan, default, or a full model ID.\n";
        assert_eq!(parse_claude_model_line(line), ["sonnet", "opus", "haiku", "fable"]);
        assert!(parse_claude_model_line("nothing here").is_empty());
        let mut found = ClaudeFound::default();
        parse_claude_json(&serde_json::from_str(CLAUDE_JSON).unwrap(), &mut found);
        assert_eq!(found.usable["opus"], (5, 6));
        assert_eq!(found.usable["sonnet"], (5, 6));
        assert_eq!(found.usable["haiku"], (5, 5), "a dated id never counts");
        assert_eq!(found.usable["fable"], (5, 2));
        found.aliases = vec!["sonnet".into(), "opus".into(), "haiku".into()];
        let ms = claude_models_from(&found);
        let ids: Vec<&str> = ms.iter().filter(|m| !m.legacy).map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["opus", "sonnet", "haiku"], "only the aliases the CLI offers (no fable here)");
        assert_eq!(ms[0].label, "Opus 5.6");
        assert!(ms[0].description.starts_with("Opus · 5.6 — "), "{}", ms[0].description);
        assert!(ms.iter().any(|m| m.legacy));
    }

    #[test]
    fn discovery_runs_the_local_model_command_and_fails_when_it_lists_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("miso-claude-disc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = |name: &str, body: &str| {
            let p = dir.join(name);
            std::fs::write(&p, format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let json = dir.join("claude.json");
        std::fs::write(&json, CLAUDE_JSON).unwrap();
        let good = fake("good", "[ \"$*\" = \"-p /model\" ] || exit 9\necho 'Usage: /model <name>. Available: sonnet, opus, haiku, fable, best, or a full model ID.'");
        let found = claude_discover(&good, &json).unwrap();
        assert_eq!(found.aliases.len(), 4);
        assert_eq!(found.usable["opus"], (5, 6));
        let bad = fake("bad", "echo 'something else'");
        assert!(claude_discover(&bad, &json).unwrap_err().contains("no model alias"));
        // no ~/.claude.json: the aliases alone still make a list
        let none = claude_discover(&good, &dir.join("absent.json")).unwrap();
        assert!(none.usable.is_empty() && claude_models_from(&none)[0].id == "opus");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_router_catalogue_wins_when_fresh_and_keeps_known_efforts() {
        let now = epoch_of_iso("2026-12-23T13:00:00Z").unwrap();
        assert_eq!(epoch_of_iso("1970-01-02T00:00:01Z"), Some(86401));
        let models = serde_json::json!({"updated": "2026-12-23T12:08:29Z", "tools": {
            "codex": {"catalog": [
                {"id": "gpt-6-luna", "label": "GPT-6-Luna", "description": "fast", "efforts": ["low", "medium"], "default": true},
                {"id": "gpt-5", "label": "GPT-5", "legacy": true}]},
            "claude": {"catalog": [
                {"id": "opus", "label": "Opus 5.6", "description": "Opus · 5.6"},
                {"id": "claude-opus-4-8", "label": "Opus 4.8", "more": true},
                {"id": "claude-haiku-4-5", "label": "Haiku 4.5", "hidden": true}]},
            "agy": {"stale": false}}});
        let router = router_catalog(&models, now);
        assert_eq!(router.len(), 2, "agy has no catalog: its own discovery stays");
        let mut cat = Catalog { models: claude_models(), ..Default::default() };
        cat.models.push(ModelInfo {
            agent: AgentKind::Antigravity,
            id: "gemini-helium-low".into(),
            label: "x".into(),
            efforts: vec![],
            default_effort: None,
            description: String::new(),
            default: false,
            legacy: false,
            acp: None,
        });
        apply_router(&mut cat, router);
        let of = |a: AgentKind| cat.models.iter().filter(|m| m.agent == a).collect::<Vec<_>>();
        assert_eq!(of(AgentKind::Antigravity).len(), 1);
        let codex = of(AgentKind::Codex);
        assert_eq!((codex[0].id.as_str(), codex[0].default, codex[0].legacy, codex[0].efforts.len()), ("gpt-6-luna", true, false, 2));
        assert!(codex[1].legacy);
        let claude = of(AgentKind::Claude);
        assert_eq!(claude.len(), 3);
        assert_eq!(claude[0].efforts.len(), 5, "the usual Claude efforts when the router names none");
        assert!(claude[1].legacy && claude[2].legacy && claude[2].efforts.is_empty());
        assert!(cat.claude_discovered);
        // a catalogue older than a day is ignored
        assert!(router_catalog(&models, now + MAX_AGE + 1).is_empty());
    }
}
