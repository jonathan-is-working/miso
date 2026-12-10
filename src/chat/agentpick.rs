//! The startup agent picker (and `/agent`): Auto, or one of the installed agents. Choosing an
//! agent leads to the model menu (`modelpick`), or straight to the last model used with it in
//! this project. The last choice is kept per project and preselected next time.

use super::{agents_text, Switch};
use crate::catalog::Catalog;
use crate::limits;
use crate::quotas::AgentQuota;
use crate::registry::AgentKind;
use crate::theme as th;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The agents, in display order.
const AGENTS: [AgentKind; 3] = [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity];

/// A choice remembered for a project (no entry: Auto).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Last {
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// ACP agents: the `[[acp]]` name (files written before ACP support have none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp: Option<String>,
}

impl Last {
    pub fn agent(&self) -> Option<AgentKind> {
        AgentKind::parse(&self.agent)
    }
}

pub struct Row {
    /// None: automatic routing
    pub agent: Option<AgentKind>,
    /// ACP agents: the `[[acp]]` name
    pub acp: Option<String>,
    pub installed: bool,
    /// ACP agents: what miso last learned about it (models, modes)
    pub detail: String,
}

/// An `[[acp]]` agent as the picker shows it: name, executable found, cached summary.
pub struct AcpRow {
    pub name: String,
    pub installed: bool,
    pub detail: String,
}

pub struct AgentPick {
    pub rows: Vec<Row>,
    pub sel: usize,
    pub last: Option<Last>,
}

/// What the user decided.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Auto,
    /// the model menu of this agent
    Models(AgentKind),
    /// the model menu of this ACP agent
    AcpModels(String),
    /// an ACP agent, with the model used last time (None: its default)
    Acp(String, Option<String>),
    /// the agent with the model and effort used last time
    Use(AgentKind, String, Option<String>),
}

impl Outcome {
    /// The model override this choice sets (the one `/model` sets), or clears for Auto.
    pub fn switch(&self) -> Option<Switch> {
        match self {
            Outcome::Auto => Some(Switch::Auto),
            Outcome::Use(a, m, e) => Some(Switch::Triplet(*a, m.clone(), e.clone(), String::new())),
            Outcome::Acp(n, m) => Some(Switch::Acp(n.clone(), m.clone())),
            Outcome::Models(_) | Outcome::AcpModels(_) => None,
        }
    }
}

/// Auto, then one row per agent; `installed` tells which CLIs exist. The selection starts on
/// the last choice when that agent is still installed, else on Auto.
pub fn build(installed: impl Fn(AgentKind) -> bool, acp: &[AcpRow], last: Option<Last>) -> AgentPick {
    let mut rows = vec![Row { agent: None, acp: None, installed: true, detail: String::new() }];
    rows.extend(AGENTS.iter().map(|&a| Row { agent: Some(a), acp: None, installed: installed(a), detail: String::new() }));
    rows.extend(acp.iter().map(|a| Row {
        agent: Some(AgentKind::Acp),
        acp: Some(a.name.clone()),
        installed: a.installed,
        detail: a.detail.clone(),
    }));
    let sel = last
        .as_ref()
        .and_then(|l| l.agent().map(|a| (a, &l.acp)))
        .and_then(|(a, n)| rows.iter().position(|r| r.agent == Some(a) && &r.acp == n && r.installed))
        .unwrap_or(0);
    AgentPick { rows, sel, last }
}

impl AgentPick {
    fn step(&mut self, down: bool) {
        let n = self.rows.len();
        for k in 1..=n {
            let i = if down { (self.sel + k) % n } else { (self.sel + n - k % n) % n };
            if self.rows[i].installed {
                self.sel = i;
                return;
            }
        }
    }

    /// The model menu of the selected agent (None on Auto).
    fn models(&self) -> Option<Outcome> {
        let r = &self.rows[self.sel];
        match &r.acp {
            Some(n) => Some(Outcome::AcpModels(n.clone())),
            None => r.agent.map(Outcome::Models),
        }
    }

    /// Some(outcome) when the picker is done.
    pub fn key(&mut self, k: &KeyEvent) -> Option<Outcome> {
        match k.code {
            KeyCode::Esc => Some(Outcome::Auto),
            KeyCode::Up => {
                self.step(false);
                None
            }
            KeyCode::Down | KeyCode::Tab => {
                self.step(true);
                None
            }
            KeyCode::Right | KeyCode::Char('m') => self.models(),
            KeyCode::Enter => match self.rows[self.sel].agent {
                None => Some(Outcome::Auto),
                Some(_) if self.rows[self.sel].acp.is_some() => {
                    let n = self.rows[self.sel].acp.clone().unwrap_or_default();
                    match &self.last {
                        Some(l) if l.agent() == Some(AgentKind::Acp) && l.acp.as_deref() == Some(n.as_str()) => {
                            Some(Outcome::Acp(n, l.model.clone()))
                        }
                        _ => Some(Outcome::AcpModels(n)),
                    }
                }
                Some(a) => match &self.last {
                    Some(l) if l.agent() == Some(a) && l.model.is_some() => {
                        Some(Outcome::Use(a, l.model.clone().unwrap_or_default(), l.effort.clone()))
                    }
                    _ => Some(Outcome::Models(a)),
                },
            },
            _ => None,
        }
    }
}

/// "5 models · low-xhigh" for an agent, from the native catalogue.
fn models_text(cat: Option<&Catalog>, a: AgentKind) -> String {
    let Some(cat) = cat else { return "models loading…".into() };
    let ms: Vec<_> = cat.models.iter().filter(|m| m.agent == a && !m.legacy).collect();
    if ms.is_empty() {
        return "CLI default model".into();
    }
    let mut efforts: Vec<&str> = vec![];
    for e in ms.iter().flat_map(|m| m.efforts.iter()) {
        if !efforts.contains(&e.as_str()) {
            efforts.push(e);
        }
    }
    let n = format!("{} model{}", ms.len(), if ms.len() == 1 { "" } else { "s" });
    match (efforts.first(), efforts.last()) {
        (Some(f), Some(l)) if f != l => format!("{n} · efforts {f} to {l}"),
        (Some(f), _) => format!("{n} · effort {f}"),
        _ => n,
    }
}

pub fn lines(ap: &AgentPick, cat: Option<&Catalog>, qs: Option<&[AgentQuota]>, width: usize) -> Vec<Line<'static>> {
    let mut out = vec![Line::from(vec![
        Span::styled(" Start with ", Style::default().fg(th::text()).add_modifier(Modifier::BOLD)),
        Span::styled("(Esc: auto)", Style::default().fg(th::muted())),
    ])];
    for (i, r) in ap.rows.iter().enumerate() {
        let sel = i == ap.sel;
        let (name, detail) = match r.agent {
            None => ("Auto".to_string(), "the router picks the agent and model for each message".to_string()),
            Some(_) if !r.installed => (
                r.acp.as_ref().map_or_else(|| agents_text(&[r.agent.unwrap_or(AgentKind::Claude)]), |n| format!("acp:{n}")),
                "not installed".to_string(),
            ),
            Some(_) if r.acp.is_some() => {
                let n = r.acp.clone().unwrap_or_default();
                let mut d = r.detail.clone();
                if let Some(l) = ap.last.as_ref().filter(|l| l.acp.as_deref() == Some(n.as_str())) {
                    d.push_str(&format!(" · last: {}", l.model.as_deref().unwrap_or("default")));
                }
                (format!("acp:{n}"), d)
            }
            Some(a) => {
                let mut d = models_text(cat, a);
                if let Some(q) = qs.and_then(|qs| limits::for_agent_model(a, None, qs)) {
                    d.push_str(&format!(" · {:.0}% left", q.min_remaining * 100.0));
                }
                if let Some(l) = ap.last.as_ref().filter(|l| l.agent() == Some(a) && l.acp.is_none()) {
                    let m = l.model.as_deref().unwrap_or("default");
                    d.push_str(&format!(" · last: {m}{}", l.effort.as_deref().map(|e| format!(" · {e}")).unwrap_or_default()));
                }
                (agents_text(&[a]), d)
            }
        };
        let mark = if sel { "❯" } else { " " };
        let st = if !r.installed {
            Style::default().fg(th::faint())
        } else if sel {
            Style::default().fg(th::text()).bg(th::sel()).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(th::accent())
        };
        let detail_w = width.saturating_sub(name.chars().count().max(8) + 6);
        let detail: String = detail.chars().take(detail_w).collect();
        let dst = if sel { Style::default() } else { Style::default().fg(if r.installed { th::muted() } else { th::faint() }) };
        out.push(Line::from(vec![Span::styled(format!(" {mark} {name:<8} "), st), Span::styled(format!(" {detail}"), dst)]));
    }
    out.push(Line::styled(" ↑↓ choose · Enter select · → models · Esc auto", Style::default().fg(th::muted())));
    out
}

fn path() -> PathBuf {
    crate::sessions::default_dir().join("picker.json")
}

fn load_from(p: &Path, project: &str) -> Option<Last> {
    let m: HashMap<String, Last> = serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()?;
    m.get(project).cloned()
}

fn save_to(p: &Path, project: &str, last: Option<&Last>) {
    let mut m: HashMap<String, Last> = std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    match last {
        Some(l) => m.insert(project.to_string(), l.clone()),
        None => m.remove(project),
    };
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(s) = serde_json::to_string_pretty(&m) {
        let _ = std::fs::write(p, s);
    }
}

/// The last choice made in this project (None: Auto).
pub fn load_last(project: &str) -> Option<Last> {
    load_from(&path(), project)
}

pub fn save_last(project: &str, last: Option<&Last>) {
    save_to(&path(), project, last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyEventKind, KeyModifiers};

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent {
            code: c,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: ratatui::crossterm::event::KeyEventState::NONE,
        }
    }

    fn last(a: &str, m: Option<&str>) -> Last {
        Last { agent: a.into(), model: m.map(Into::into), effort: Some("high".into()), acp: None }
    }

    #[test]
    fn rows_list_auto_then_every_agent_with_its_install_state() {
        let ap = build(|a| a != AgentKind::Antigravity, &[], None);
        let r: Vec<_> = ap.rows.iter().map(|r| (r.agent, r.installed)).collect();
        assert_eq!(
            r,
            [(None, true), (Some(AgentKind::Claude), true), (Some(AgentKind::Codex), true), (Some(AgentKind::Antigravity), false)]
        );
        assert_eq!(ap.sel, 0, "Auto without a last choice");
    }

    #[test]
    fn selection_starts_on_the_last_choice_when_installed() {
        assert_eq!(build(|_| true, &[], Some(last("codex", None))).sel, 2);
        assert_eq!(build(|a| a != AgentKind::Codex, &[], Some(last("codex", None))).sel, 0, "agent gone: Auto");
    }

    #[test]
    fn missing_agents_are_skipped_and_cannot_be_chosen() {
        let mut ap = build(|a| a != AgentKind::Codex, &[], None);
        ap.key(&key(KeyCode::Down));
        ap.key(&key(KeyCode::Down));
        assert_eq!(ap.rows[ap.sel].agent, Some(AgentKind::Antigravity), "codex skipped");
        ap.key(&key(KeyCode::Down));
        assert_eq!(ap.sel, 0, "wraps to Auto");
        ap.key(&key(KeyCode::Up));
        assert_eq!(ap.rows[ap.sel].agent, Some(AgentKind::Antigravity));
    }

    #[test]
    fn esc_and_enter_on_auto_choose_auto() {
        let mut ap = build(|_| true, &[], Some(last("claude", None)));
        assert_eq!(ap.key(&key(KeyCode::Esc)), Some(Outcome::Auto));
        ap.sel = 0;
        assert_eq!(ap.key(&key(KeyCode::Enter)), Some(Outcome::Auto));
    }

    #[test]
    fn enter_reuses_the_last_model_or_opens_the_model_menu() {
        let mut ap = build(|_| true, &[], Some(last("codex", Some("gpt-x"))));
        assert_eq!(ap.key(&key(KeyCode::Enter)), Some(Outcome::Use(AgentKind::Codex, "gpt-x".into(), Some("high".into()))));
        assert_eq!(ap.key(&key(KeyCode::Right)), Some(Outcome::Models(AgentKind::Codex)));
        let mut ap = build(|_| true, &[], Some(last("codex", None)));
        assert_eq!(ap.key(&key(KeyCode::Enter)), Some(Outcome::Models(AgentKind::Codex)));
    }

    #[test]
    fn the_override_is_set_for_a_model_and_cleared_for_auto() {
        let s = Outcome::Use(AgentKind::Codex, "gpt-x".into(), None).switch();
        assert!(matches!(s, Some(Switch::Triplet(AgentKind::Codex, ref m, None, _)) if m == "gpt-x"));
        assert!(matches!(Outcome::Auto.switch(), Some(Switch::Auto)));
        assert!(Outcome::Models(AgentKind::Claude).switch().is_none());
    }

    #[test]
    fn the_last_choice_is_kept_per_project() {
        let d = std::env::temp_dir().join(format!("sr-pick-{}", std::process::id()));
        let p = d.join("picker.json");
        assert_eq!(load_from(&p, "/a"), None);
        save_to(&p, "/a", Some(&last("claude", Some("m"))));
        save_to(&p, "/b", Some(&last("codex", None)));
        assert_eq!(load_from(&p, "/a"), Some(last("claude", Some("m"))));
        save_to(&p, "/a", None);
        assert_eq!(load_from(&p, "/a"), None);
        assert_eq!(load_from(&p, "/b"), Some(last("codex", None)));
        let _ = std::fs::remove_dir_all(&d);
    }

    fn acp_rows() -> Vec<AcpRow> {
        vec![
            AcpRow { name: "agy".into(), installed: true, detail: "20 models · modes plan, auto".into() },
            AcpRow { name: "ghost".into(), installed: false, detail: String::new() },
        ]
    }

    fn acp_last(name: &str, model: Option<&str>) -> Last {
        Last { agent: "acp".into(), model: model.map(Into::into), effort: None, acp: Some(name.into()) }
    }

    #[test]
    fn acp_agents_are_listed_after_the_native_ones_with_their_state() {
        let ap = build(|_| true, &acp_rows(), None);
        let r: Vec<_> = ap.rows.iter().map(|r| (r.agent, r.acp.as_deref(), r.installed)).collect();
        assert_eq!(&r[4..], [(Some(AgentKind::Acp), Some("agy"), true), (Some(AgentKind::Acp), Some("ghost"), false)]);
        let text: Vec<String> = lines(&ap, None, None, 100).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert!(text[5].contains("acp:agy") && text[5].contains("20 models") && text[5].contains("plan, auto"), "{text:?}");
        assert!(text[6].contains("acp:ghost") && text[6].contains("not installed"), "{text:?}");
        // the missing one is skipped by the arrow keys
        let mut ap = build(|_| true, &acp_rows(), Some(acp_last("agy", None)));
        assert_eq!(ap.rows[ap.sel].acp.as_deref(), Some("agy"), "starts on the last choice");
        ap.key(&key(KeyCode::Down));
        assert_eq!(ap.sel, 0, "wraps to Auto past the missing agent");
    }

    #[test]
    fn choosing_an_acp_agent_sets_the_same_override_as_agent_acp_name() {
        let mut ap = build(|_| true, &acp_rows(), Some(acp_last("agy", Some("m1"))));
        let done = ap.key(&key(KeyCode::Enter));
        assert_eq!(done, Some(Outcome::Acp("agy".into(), Some("m1".into()))));
        assert!(matches!(done.and_then(|d| d.switch()), Some(Switch::Acp(ref n, Some(ref m))) if n == "agy" && m == "m1"));
        // no last model: the model menu of that agent; the arrow does the same
        let mut ap = build(|_| true, &acp_rows(), None);
        ap.sel = 4;
        assert_eq!(ap.key(&key(KeyCode::Enter)), Some(Outcome::AcpModels("agy".into())));
        assert_eq!(ap.key(&key(KeyCode::Right)), Some(Outcome::AcpModels("agy".into())));
        assert!(Outcome::AcpModels("agy".into()).switch().is_none());
        // a last choice made on another ACP agent does not apply
        let mut ap = build(|_| true, &acp_rows(), Some(acp_last("other", Some("m1"))));
        ap.sel = 4;
        assert_eq!(ap.key(&key(KeyCode::Enter)), Some(Outcome::AcpModels("agy".into())));
    }

    #[test]
    fn the_last_acp_choice_keeps_its_name_and_old_files_still_load() {
        let d = std::env::temp_dir().join(format!("sr-pick-acp-{}", std::process::id()));
        let p = d.join("picker.json");
        save_to(&p, "/a", Some(&acp_last("agy", Some("m1"))));
        assert_eq!(load_from(&p, "/a"), Some(acp_last("agy", Some("m1"))));
        // written before ACP support: no `acp` key
        std::fs::write(&p, r#"{"/old": {"agent": "codex", "model": "gpt-x", "effort": "high"}}"#).unwrap();
        let l = load_from(&p, "/old").unwrap();
        assert_eq!((l.agent(), l.acp, l.model.as_deref()), (Some(AgentKind::Codex), None, Some("gpt-x")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn panel_dims_missing_agents() {
        let ap = build(|a| a != AgentKind::Antigravity, &[], None);
        let text: Vec<String> = lines(&ap, None, None, 80).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert!(text[1].contains("Auto") && text[4].contains("not installed"), "{text:?}");
    }
}
