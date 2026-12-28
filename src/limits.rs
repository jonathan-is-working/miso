//! Quota-aware routing: remaining quota of each agent, attached to each profile.
//!
//! Sources are the same read-only ones as the dashboard (`quotas.rs`): `claude -p /usage`
//! and `agy -p /quota` (answered locally, no model turn) and the Codex session journal.
//! They are queried in parallel, only for agents that have candidates.

use crate::quotas::{self, AgentQuota, QuotaRow, Window};
use crate::registry::{self, AgentKind, Config, Profile};
use crate::sessions::now;

/// Remaining quota as seen for one profile.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileQuota {
    /// Lowest remaining fraction over the windows that apply (0.0–1.0).
    pub min_remaining: f64,
    /// Compact description, e.g. "5h 88% left (resets in 3 h) · week 64% left (resets in 2 d)".
    pub text: String,
}

/// Query the quota sources of the given agents in parallel.
pub fn gather(cfg: &Config, agents: &[AgentKind]) -> Vec<AgentQuota> {
    // unit tests never call the machine's CLIs nor read its session files: no reading = plenty
    if cfg!(test) {
        return vec![];
    }
    let mut handles = vec![];
    for &a in agents {
        // ACP agents report no quota
        if a == AgentKind::Acp {
            continue;
        }
        let Some(exe) = registry::resolve_exe(cfg.cli.for_agent(a)) else { continue };
        handles.push(std::thread::spawn(move || match a {
            AgentKind::Claude => quotas::claude_live(&exe),
            AgentKind::Antigravity => quotas::agy_quota_live(&exe),
            AgentKind::Codex => quotas::codex_live(&exe),
            AgentKind::Acp => unreachable!("skipped above"),
        }));
    }
    handles.into_iter().filter_map(|h| h.join().ok()).collect()
}

/// How long a quota reading is reused (routing decisions follow each other closely).
pub const CACHE_TTL_SECS: u64 = 45;

#[derive(Default)]
struct Cache {
    /// agent name -> (read at, reading)
    entries: std::collections::HashMap<&'static str, (u64, AgentQuota)>,
}

impl Cache {
    /// Quotas of `agents`, re-read through `fetch` only for those whose reading is older than
    /// the TTL at `at` (seconds).
    fn get(&mut self, agents: &[AgentKind], at: u64, fetch: &dyn Fn(&[AgentKind]) -> Vec<AgentQuota>) -> Vec<AgentQuota> {
        let stale: Vec<AgentKind> = agents
            .iter()
            .copied()
            .filter(|&a| self.entries.get(agent_name(a)).is_none_or(|(t, _)| at.saturating_sub(*t) >= CACHE_TTL_SECS))
            .collect();
        if !stale.is_empty() {
            for q in fetch(&stale) {
                if let Some(name) =
                    [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity].map(agent_name).into_iter().find(|n| *n == q.agent)
                {
                    self.entries.insert(name, (at, q));
                }
            }
        }
        agents.iter().filter_map(|&a| self.entries.get(agent_name(a)).map(|(_, q)| q.clone())).collect()
    }
}

static CACHE: std::sync::Mutex<Option<Cache>> = std::sync::Mutex::new(None);

/// `gather`, reusing readings younger than `CACHE_TTL_SECS` (for routing decisions).
pub fn gather_cached(cfg: &Config, agents: &[AgentKind]) -> Vec<AgentQuota> {
    let Ok(mut g) = CACHE.lock() else { return gather(cfg, agents) };
    g.get_or_insert_with(Cache::default).get(agents, now(), &|a| gather(cfg, a))
}

/// Forget the cached readings: an agent just reported fresh rate limits.
pub fn invalidate() {
    if let Ok(mut g) = CACHE.lock() {
        *g = None;
    }
}

fn agent_name(a: AgentKind) -> &'static str {
    match a {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Antigravity => "antigravity",
        AgentKind::Acp => "acp",
    }
}

/// Rows of `q` that limit this (agent, model).
pub(crate) fn applicable<'a>(agent: AgentKind, model: Option<&str>, q: &'a AgentQuota) -> Vec<&'a QuotaRow> {
    let m = model.unwrap_or("").to_lowercase();
    match agent {
        AgentKind::Claude => q
            .rows
            .iter()
            .filter(|r| {
                let s = r.scope.to_lowercase();
                s.is_empty()
                    || s.contains("all models")
                    || ["opus", "sonnet", "haiku", "fable"].iter().any(|f| s.contains(f) && m.contains(f))
            })
            .collect(),
        AgentKind::Antigravity => {
            // agy groups quotas by model family ("Gemini Models", "Claude and GPT models")
            let family = if m.contains("gemini") || m.is_empty() { "gemini" } else { "claude" };
            let rows: Vec<&QuotaRow> = q.rows.iter().filter(|r| r.scope.to_lowercase().contains(family)).collect();
            if rows.is_empty() {
                q.rows.iter().collect()
            } else {
                rows
            }
        }
        AgentKind::Codex | AgentKind::Acp => q.rows.iter().collect(),
    }
}

fn window_label(w: &Window) -> String {
    match w {
        Window::Session | Window::FiveHour => "5h".into(),
        Window::Day => "day".into(),
        Window::Week => "week".into(),
        Window::Other(s) => s.clone(),
    }
}

fn in_human(secs: u64) -> String {
    match secs {
        s if s < 3600 => format!("{} min", s / 60),
        s if s < 86400 => format!("{} h", s / 3600),
        s => format!("{} d", s / 86400),
    }
}

/// Quota for (agent, model), or None when nothing is known.
pub fn for_agent_model(agent: AgentKind, model: Option<&str>, qs: &[AgentQuota]) -> Option<ProfileQuota> {
    let q = qs.iter().find(|q| q.agent == agent_name(agent))?;
    let t = now();
    let mut min: Option<f64> = None;
    let mut parts = vec![];
    for r in applicable(agent, model, q) {
        let Some(used) = r.used else { continue };
        // a window whose reset time has passed is full again
        let reset_passed = r.resets_at.is_some_and(|at| at <= t);
        let rem = if reset_passed { 1.0 } else { (1.0 - used).clamp(0.0, 1.0) };
        min = Some(min.map_or(rem, |m: f64| m.min(rem)));
        let reset = match (r.resets_at, &r.reset_text) {
            (Some(at), _) if at > t => format!(" (resets in {})", in_human(at - t)),
            (_, Some(txt)) if !reset_passed => format!(" (resets {txt})"),
            _ => String::new(),
        };
        let scope = if r.scope.is_empty() || r.scope.to_lowercase().contains("all models") || agent == AgentKind::Codex {
            String::new()
        } else {
            format!("{} ", r.scope)
        };
        parts.push(format!("{scope}{} {:.0}% left{reset}", window_label(&r.window), rem * 100.0));
    }
    let min = min?;
    let mut text = parts.join(" · ");
    if agent == AgentKind::Codex && q.observed_at > 0 && t.saturating_sub(q.observed_at) > 600 {
        text.push_str(&format!(" [read {} ago]", in_human(t - q.observed_at)));
    }
    Some(ProfileQuota { min_remaining: min, text })
}

pub fn for_profile(p: &Profile, qs: &[AgentQuota]) -> Option<ProfileQuota> {
    for_agent_model(p.agent, p.model.as_deref(), qs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quotas::SourceKind;

    fn q(agent: &str, rows: Vec<(&str, Window, f64, Option<u64>)>) -> AgentQuota {
        AgentQuota {
            agent: agent.into(),
            source: SourceKind::ClaudeUsage,
            observed_at: now(),
            rows: rows
                .into_iter()
                .map(|(s, w, used, at)| QuotaRow { scope: s.into(), window: w, used: Some(used), resets_at: at, reset_text: None })
                .collect(),
            extra: vec![],
            error: None,
        }
    }

    #[test]
    fn picks_matching_windows_and_lowest_remaining() {
        let later = now() + 7200;
        let qs = vec![
            q(
                "claude",
                vec![
                    ("", Window::Session, 0.12, Some(later)),
                    ("all models", Window::Week, 0.36, None),
                    ("Sonnet only", Window::Week, 0.9, None),
                ],
            ),
            q("antigravity", vec![("Gemini Models", Window::FiveHour, 0.0, None), ("Claude and GPT models", Window::Week, 0.97, None)]),
            q("codex", vec![("codex", Window::FiveHour, 0.5, Some(now() - 10))]),
        ];
        let opus = for_agent_model(AgentKind::Claude, Some("opus"), &qs).unwrap();
        assert!((opus.min_remaining - 0.64).abs() < 1e-9);
        assert!(opus.text.contains("5h 88% left (resets in 2 h)"), "{}", opus.text);
        let sonnet = for_agent_model(AgentKind::Claude, Some("sonnet"), &qs).unwrap();
        assert!((sonnet.min_remaining - 0.1).abs() < 1e-9);
        let flash = for_agent_model(AgentKind::Antigravity, Some("gemini-3.8-flash-high"), &qs).unwrap();
        assert_eq!(flash.min_remaining, 1.0);
        let agy_opus = for_agent_model(AgentKind::Antigravity, Some("claude-opus-4-6-thinking"), &qs).unwrap();
        assert!((agy_opus.min_remaining - 0.03).abs() < 1e-9);
        // reset time passed → window counts as full
        assert_eq!(for_agent_model(AgentKind::Codex, None, &qs).unwrap().min_remaining, 1.0);
        assert!(for_agent_model(AgentKind::Codex, None, &[]).is_none());
    }

    #[test]
    fn cache_reuses_readings_for_45_seconds_per_agent() {
        use std::cell::RefCell;
        let calls: RefCell<Vec<Vec<AgentKind>>> = RefCell::new(vec![]);
        let fetch = |a: &[AgentKind]| {
            calls.borrow_mut().push(a.to_vec());
            a.iter().map(|k| q(agent_name(*k), vec![("", Window::Week, 0.5, None)])).collect()
        };
        let mut c = Cache::default();
        let both = [AgentKind::Claude, AgentKind::Codex];
        assert_eq!(c.get(&both, 1000, &fetch).len(), 2);
        assert_eq!(c.get(&both, 1044, &fetch).len(), 2);
        assert_eq!(calls.borrow().len(), 1, "still fresh at 44 s");
        // a new agent is read alone; the others stay cached
        c.get(&[AgentKind::Claude, AgentKind::Antigravity], 1044, &fetch);
        assert_eq!(calls.borrow().last().unwrap(), &vec![AgentKind::Antigravity]);
        // expired: read again
        c.get(&both, 1045, &fetch);
        assert_eq!(calls.borrow().last().unwrap(), &vec![AgentKind::Claude, AgentKind::Codex]);
        assert_eq!(calls.borrow().len(), 3);
    }
}
