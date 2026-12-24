//! The client's model list (`model/list`): Miso's tiers, then the models by family (Claude,
//! Codex, Agy) with the reasoning levels each accepts, then the configured profiles no native
//! model covers. Every entry routes: the ids are the ones `exec::pick_of_model` resolves.

use crate::catalog::{Catalog, ModelInfo};
use crate::registry::{AgentKind, Config};
use serde_json::{json, Value};

/// The efforts an agy model name can end with (agy takes the effort inside the model id).
const AGY_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

fn effort_text(e: &str) -> &str {
    match e {
        "none" | "minimal" => "Minimal",
        "low" => "Fast",
        "medium" => "Balanced",
        "high" => "Thorough",
        "xhigh" => "Extra thorough",
        "max" => "Maximum",
        other => other,
    }
}

fn entry(id: &str, name: &str, desc: &str, default: &str, efforts: &[String], default_id: &str, hidden: bool) -> Value {
    let efforts: Vec<Value> = efforts.iter().map(|e| json!({"reasoningEffort": e, "description": effort_text(e)})).collect();
    json!({
        "id": id, "model": id, "displayName": name, "description": desc, "hidden": hidden,
        "defaultReasoningEffort": default,
        "supportedReasoningEfforts": efforts,
        "inputModalities": ["text"], "supportsPersonality": false, "additionalSpeedTiers": [], "serviceTiers": [],
        "isDefault": id == default_id,
        "upgrade": null, "upgradeInfo": null, "availabilityNux": null, "modelSpecialty": null, "multiAgentVersion": null,
    })
}

/// "Opus 5.5" -> "Opus": an alias always means the latest, a version number is noise.
fn without_version(label: &str) -> String {
    label.split_whitespace().filter(|w| !w.chars().any(|c| c.is_ascii_digit())).collect::<Vec<_>>().join(" ")
}

/// ("gemini-4-neon", "high") of "gemini-4-neon-high".
fn agy_split(id: &str) -> Option<(&str, &str)> {
    let (base, e) = id.rsplit_once('-')?;
    AGY_EFFORTS.contains(&e).then_some((base, e))
}

/// "Gemini Neon (High)" -> "Gemini Neon".
fn agy_label(label: &str) -> String {
    match label.rsplit_once(" (") {
        Some((base, tail)) if AGY_EFFORTS.contains(&tail.trim_end_matches(')').to_lowercase().as_str()) => base.to_string(),
        _ => label.to_string(),
    }
}

/// The agy model to run for a picked variant and a chosen effort (`gemini-4-neon-medium` + `high`).
pub fn agy_with_effort(model: &str, effort: Option<&str>) -> String {
    match (agy_split(model), effort) {
        (Some((base, _)), Some(e)) if AGY_EFFORTS.contains(&e) => format!("{base}-{e}"),
        _ => model.to_string(),
    }
}

/// The routed model as the client's status line shows it: "Opus · high", "GPT-6.2-Sol · low".
pub fn route_label(cat: Option<&Catalog>, p: &crate::registry::Profile) -> String {
    let info = cat.and_then(|c| c.find(p.agent, p.model.as_deref()));
    let name = match (info, &p.model) {
        (Some(m), _) if m.agent == AgentKind::Claude => without_version(&m.label),
        (Some(m), _) if m.agent == AgentKind::Antigravity => agy_label(&m.label),
        (Some(m), _) => m.label.clone(),
        (None, Some(m)) => m.clone(),
        (None, None) => p.agent_name(),
    };
    let effort = p.effort.clone().or_else(|| info.and_then(|m| m.default_effort.clone()));
    match effort {
        Some(e) if !e.is_empty() => format!("{name} · {e}"),
        _ => name,
    }
}

/// `route_label` followed by the continuity outcome: "Opus · high (kept)", "Opus (switched: quota)".
pub fn route_label_with(cat: Option<&Catalog>, p: &crate::registry::Profile, cont: Option<&crate::fusion::continuity::Record>) -> String {
    let label = route_label(cat, p);
    match cont {
        Some(c) => format!("{label} ({})", c.marker()),
        None => label,
    }
}

fn claude_entry(m: &ModelInfo) -> Value {
    let id = format!("claude:{}", m.id);
    let name = if m.legacy { format!("Claude · {}", m.label) } else { format!("Claude · {}", without_version(&m.label)) };
    entry(&id, &name, &m.description, m.default_effort.as_deref().unwrap_or("medium"), &m.efforts, "", m.legacy)
}

fn codex_entry(m: &ModelInfo) -> Value {
    let id = format!("codex:{}", m.id);
    entry(&id, &format!("Codex · {}", m.label), &m.description, m.default_effort.as_deref().unwrap_or("medium"), &m.efforts, "", m.legacy)
}

/// One entry per agy model, its `-low/-medium/-high/-xhigh` variants as reasoning levels.
fn agy_entries(models: &[&ModelInfo]) -> Vec<Value> {
    let mut out: Vec<Value> = vec![];
    let mut bases: Vec<(String, Vec<&ModelInfo>)> = vec![];
    for m in models {
        match agy_split(&m.id) {
            Some((base, _)) => match bases.iter_mut().find(|(b, _)| b == base) {
                Some((_, v)) => v.push(m),
                None => bases.push((base.to_string(), vec![m])),
            },
            None => out.push(entry(
                &format!("antigravity:{}", m.id),
                &format!("Agy · {}", m.label),
                &m.description,
                "medium",
                &[],
                "",
                m.legacy,
            )),
        }
    }
    for (_, mut variants) in bases {
        variants.sort_by_key(|m| AGY_EFFORTS.iter().position(|e| agy_split(&m.id).is_some_and(|(_, x)| x == *e)));
        let efforts: Vec<String> = variants.iter().filter_map(|m| agy_split(&m.id).map(|(_, e)| e.to_string())).collect();
        let rep = variants.iter().find(|m| m.id.ends_with("-medium")).unwrap_or(&variants[0]);
        let default = agy_split(&rep.id).map_or("medium", |(_, e)| e).to_string();
        out.push(entry(
            &format!("antigravity:{}", rep.id),
            &format!("Agy · {}", agy_label(&rep.label)),
            &agy_label(&rep.description),
            &default,
            &efforts,
            "",
            rep.legacy,
        ));
    }
    out
}

/// Whether the entry takes images: a tier (the routing leaves out an agent that cannot see them),
/// a native model or a profile of an agent that reads them.
fn sees_images(cfg: &Config, id: &str) -> bool {
    if id.starts_with("miso-") {
        return true;
    }
    if let Some((agent, _)) = id.split_once(':') {
        return AgentKind::parse(agent).is_some_and(super::exec::sees_images);
    }
    cfg.profiles.iter().find(|p| p.id == id).is_some_and(|p| super::exec::sees_images(p.agent))
}

pub fn entries(cfg: &Config, default: &str, cat: Option<&Catalog>) -> Value {
    let one = |e: &str| vec![e.to_string()];
    let mut data = vec![
        entry("miso-standard", "Miso · standard", "Miso picks the agent; one pass", "medium", &one("medium"), default, false),
        entry("miso-high", "Miso · high", "Miso picks a stronger agent, reviewed", "high", &one("high"), default, false),
        entry("miso-max", "Miso · max", "Miso picks the strongest agent, reviewed", "high", &one("high"), default, false),
        entry("miso-eco", "Miso · eco", "Quota-saving routing", "low", &one("low"), default, false),
    ];
    let native: Vec<&ModelInfo> = cat.map(|c| c.models.iter().filter(|m| m.acp.is_none()).collect()).unwrap_or_default();
    for kind in [AgentKind::Claude, AgentKind::Codex] {
        for m in native.iter().filter(|m| m.agent == kind) {
            data.push(if kind == AgentKind::Claude { claude_entry(m) } else { codex_entry(m) });
        }
    }
    data.extend(agy_entries(&native.iter().copied().filter(|m| m.agent == AgentKind::Antigravity).collect::<Vec<_>>()));
    for p in cfg.profiles.iter().filter(|p| p.enabled) {
        // a profile on a model the catalogue lists is that model with its effort chosen in the menu
        if native.iter().any(|m| m.agent == p.agent && Some(&m.id) == p.model.as_ref()) {
            continue;
        }
        let effort = p.effort.clone().unwrap_or_else(|| "medium".into());
        data.push(entry(
            &p.id,
            &format!("Profile · {}", p.id),
            &format!("Manual: {}", p.label()),
            &effort,
            std::slice::from_ref(&effort),
            default,
            false,
        ));
    }
    for v in data.iter_mut() {
        v["isDefault"] = json!(v["id"] == default);
        // the client refuses an image for a model that says it takes text only
        if sees_images(cfg, v["id"].as_str().unwrap_or("")) {
            v["inputModalities"] = json!(["text", "image"]);
        }
    }
    json!({"data": data, "nextCursor": null})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(agent: AgentKind, id: &str, label: &str, efforts: &[&str]) -> ModelInfo {
        ModelInfo {
            agent,
            id: id.into(),
            label: label.into(),
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            default_effort: None,
            description: String::new(),
            default: false,
            legacy: false,
            acp: None,
        }
    }

    #[test]
    fn versions_and_effort_suffixes_are_dropped_from_the_names() {
        assert_eq!(without_version("Opus 5.5"), "Opus");
        assert_eq!(agy_label("Gemini Neon (XHigh)"), "Gemini Neon");
        assert_eq!(agy_label("Orchestrator (Neon)"), "Orchestrator (Neon)");
        assert_eq!(agy_with_effort("gemini-4-neon-medium", Some("high")), "gemini-4-neon-high");
        assert_eq!(agy_with_effort("gemini-pro-orchestrator", Some("high")), "gemini-pro-orchestrator");
        assert_eq!(agy_with_effort("gemini-4-neon-medium", Some("max")), "gemini-4-neon-medium");
    }

    #[test]
    fn the_routed_model_is_named_like_the_picker_with_its_effort() {
        let cfg = Config::parse(
            "reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"codex\"\nmodel = \"gpt-6\"\neffort = \"low\"\n\
             [[profile]]\nid = \"b\"\nagent = \"claude\"\nmodel = \"opus\"\n[[profile]]\nid = \"c\"\nagent = \"claude\"\nmodel = \"zzz\"\n",
        )
        .unwrap();
        let cat = Catalog {
            fetched_at: 0,
            errors: vec![],
            claude_discovered: false,
            models: vec![
                info(AgentKind::Codex, "gpt-6", "GPT-6", &["low", "high"]),
                info(AgentKind::Claude, "opus", "Opus 5.5", &["low", "high"]),
            ],
        };
        let p = |id: &str| cfg.profile(id).unwrap().clone();
        assert_eq!(route_label(Some(&cat), &p("a")), "GPT-6 · low");
        assert_eq!(route_label(Some(&cat), &p("b")), "Opus");
        assert_eq!(route_label(Some(&cat), &p("c")), "zzz");
        assert_eq!(route_label(None, &p("a")), "gpt-6 · low");
        use crate::fusion::continuity::{Outcome, Record};
        let rec = |outcome| Record { outcome, rule: "r".into(), switch_cost_tokens: None, selector_saved: false };
        assert_eq!(route_label_with(Some(&cat), &p("a"), Some(&rec(Outcome::Keep))), "GPT-6 · low (kept)");
        assert_eq!(route_label_with(Some(&cat), &p("b"), Some(&rec(Outcome::SwitchQuota))), "Opus (switched: quota)");
        assert_eq!(route_label_with(Some(&cat), &p("b"), None), "Opus");
    }

    #[test]
    fn families_come_in_order_with_their_efforts_and_agy_variants_merge() {
        let cfg = Config::parse("reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\nmodel = \"opus\"\n").unwrap();
        let cat = Catalog {
            fetched_at: 0,
            errors: vec![],
            claude_discovered: false,
            models: vec![
                info(AgentKind::Antigravity, "gemini-4-neon-low", "Gemini Neon (Low)", &[]),
                info(AgentKind::Antigravity, "gemini-4-neon-medium", "Gemini Neon (Medium)", &[]),
                info(AgentKind::Codex, "gpt-6", "GPT-6", &["low", "high"]),
                info(AgentKind::Claude, "opus", "Opus 5.5", &["low", "medium", "high", "xhigh", "max"]),
            ],
        };
        let v = entries(&cfg, "miso-standard", Some(&cat));
        let names: Vec<&str> = v["data"].as_array().unwrap().iter().map(|m| m["displayName"].as_str().unwrap()).collect();
        assert_eq!(names[4..], ["Claude · Opus", "Codex · GPT-6", "Agy · Gemini Neon"], "profile `a` runs a listed model: not repeated");
        let agy = &v["data"][6];
        assert_eq!(agy["id"], "antigravity:gemini-4-neon-medium");
        assert_eq!(agy["supportedReasoningEfforts"].as_array().unwrap().len(), 2);
        assert_eq!(v["data"][4]["supportedReasoningEfforts"].as_array().unwrap().len(), 5);
        assert_eq!(v["data"][0]["isDefault"], true);
    }
}
