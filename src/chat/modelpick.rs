//! `/model`: the model menu, laid out like Claude Code's — one tab per agent (Tab), numbered
//! models, ✔ on the current one, the reasoning effort adjusted with ←/→, and "More models" for
//! the older ones.

use crate::catalog::Catalog;
use crate::registry::{AgentKind, Profile};
use crate::theme as th;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

/// agy puts the effort in the model id (`gemini-4-neon-high`): one row per family.
const AGY_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

pub struct Row {
    /// None: automatic routing
    pub agent: Option<AgentKind>,
    /// ACP agents: the `[[acp]]` name
    pub acp: Option<String>,
    /// the model id (agy: the family, without its effort suffix)
    pub model: String,
    pub label: String,
    pub desc: String,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    /// agy: (effort, full model id)
    pub ids: Vec<(String, String)>,
    pub primary: bool,
}

impl Row {
    /// The model id to run with the effort at `eff` (agy: the id of that effort).
    pub fn model_id(&self, eff: Option<usize>) -> String {
        match (self.agent, eff) {
            (Some(AgentKind::Antigravity), Some(i)) if !self.ids.is_empty() => self.ids[i.min(self.ids.len() - 1)].1.clone(),
            (Some(AgentKind::Antigravity), None) if !self.ids.is_empty() => self.ids[0].1.clone(),
            _ => self.model.clone(),
        }
    }

    /// The effort passed to the CLI (agy: none, it is in the id).
    pub fn effort(&self, eff: Option<usize>) -> Option<String> {
        if self.agent == Some(AgentKind::Antigravity) {
            return None;
        }
        eff.and_then(|i| self.efforts.get(i).cloned())
    }

    /// agy rows always run one of their efforts; the others may leave it to the CLI.
    fn needs_effort(&self) -> bool {
        self.agent == Some(AgentKind::Antigravity) && !self.efforts.is_empty()
    }
}

pub struct ModelPick {
    pub rows: Vec<Row>,
    /// the agents with models, in tab order
    pub tabs: Vec<(AgentKind, Option<String>)>,
    pub tab: usize,
    /// "More models" opened (in the current tab)
    pub expanded: bool,
    /// position in `visible()`
    pub sel: usize,
    /// per row: the chosen effort (None = the CLI's default)
    pub eff: Vec<Option<usize>>,
    /// the row in use now
    pub current: usize,
}

/// What the user picked.
pub enum Pick {
    Auto,
    /// use it for this conversation: (agent, model id, effort)
    Use(AgentKind, String, Option<String>),
    /// `/lock` it: (agent, model id); the router picks the effort
    Lock(AgentKind, String),
    /// an ACP agent by name, with a model id (None: the agent's default)
    Acp(String, Option<String>),
}

/// The current choice: Some((agent, model, effort)) forced or locked, None = auto.
pub struct Current {
    pub agent: AgentKind,
    pub acp: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

fn agent_name(a: AgentKind) -> &'static str {
    match a {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Antigravity => "agy",
        AgentKind::Acp => "acp",
    }
}

fn split_agy(id: &str) -> (&str, Option<&'static str>) {
    for e in AGY_EFFORTS {
        if let Some(base) = id.strip_suffix(&format!("-{e}")) {
            return (base, Some(e));
        }
    }
    (id, None)
}

fn strip_effort_label(l: &str) -> String {
    for e in ["(Low)", "(Medium)", "(High)", "(XHigh)"] {
        if let Some(b) = l.strip_suffix(e) {
            return b.trim_end().to_string();
        }
    }
    l.to_string()
}

/// The rows: Auto, then each native model (agy grouped by family). Primary: the models of
/// the user's profiles, each CLI's default, and the first two of each CLI's list; the rest
/// is behind "More models".
pub fn build(cat: &Catalog, profiles: &[Profile], cur: Option<&Current>) -> ModelPick {
    let mut rows: Vec<Row> = vec![Row {
        agent: None,
        acp: None,
        model: String::new(),
        label: "Auto (recommended)".into(),
        desc: "the router picks the model and effort for each message".into(),
        efforts: vec![],
        default_effort: None,
        ids: vec![],
        primary: true,
    }];
    for m in &cat.models {
        if m.agent == AgentKind::Antigravity {
            let (base, e) = split_agy(&m.id);
            if let Some(r) = rows.iter_mut().find(|r| r.agent == Some(m.agent) && r.model == base) {
                if let Some(e) = e {
                    r.ids.push((e.to_string(), m.id.clone()));
                }
                continue;
            }
            rows.push(Row {
                agent: Some(m.agent),
                acp: None,
                model: base.to_string(),
                label: strip_effort_label(&m.label),
                desc: String::new(),
                efforts: vec![],
                default_effort: None,
                ids: e.map(|e| vec![(e.to_string(), m.id.clone())]).unwrap_or_default(),
                primary: !m.legacy,
            });
        } else {
            let desc = if m.description == m.label { String::new() } else { m.description.clone() };
            rows.push(Row {
                agent: Some(m.agent),
                acp: m.acp.clone(),
                model: m.id.clone(),
                label: m.label.clone(),
                desc: if m.default { format!("CLI default · {desc}") } else { desc },
                efforts: m.efforts.clone(),
                default_effort: m.default_effort.clone(),
                ids: vec![],
                // codex says which of its models are older
                primary: !(m.legacy || m.description.starts_with("Legacy") || m.description.starts_with("Previous generation")),
            });
        }
    }
    // agy families: efforts in order, medium by default
    for r in rows.iter_mut().filter(|r| r.agent == Some(AgentKind::Antigravity)) {
        r.ids.sort_by_key(|(e, _)| AGY_EFFORTS.iter().position(|x| x == e));
        r.efforts = r.ids.iter().map(|(e, _)| e.clone()).collect();
        r.default_effort = r.efforts.iter().find(|e| *e == "medium").or(r.efforts.first()).cloned();
        if r.efforts.len() > 1 {
            r.desc = format!("{} efforts", r.efforts.len());
        }
    }
    for p in profiles.iter().filter(|p| p.enabled) {
        if let Some(m) = &p.model {
            let m = if p.agent == AgentKind::Antigravity { split_agy(m).0 } else { m.as_str() };
            for r in rows.iter_mut().filter(|r| r.agent == Some(p.agent) && r.acp == p.acp && r.model == m) {
                r.primary = true;
            }
        }
    }
    // primary rows first, each group in the CLIs' order
    let auto = rows.remove(0);
    let (mut first, rest): (Vec<Row>, Vec<Row>) = rows.into_iter().partition(|r| r.primary);
    first.insert(0, auto);
    first.extend(rest);
    let rows = first;

    let mut eff: Vec<Option<usize>> = rows
        .iter()
        .map(|r| {
            let d = r.default_effort.as_ref().and_then(|d| r.efforts.iter().position(|e| e == d));
            if r.needs_effort() {
                d.or(Some(0))
            } else {
                d
            }
        })
        .collect();
    let mut current = 0;
    if let Some(c) = cur {
        let (base, e) = match (c.agent, c.model.as_deref()) {
            (AgentKind::Antigravity, Some(m)) => {
                let (b, e) = split_agy(m);
                (Some(b.to_string()), e.map(String::from))
            }
            (_, m) => (m.map(String::from), c.effort.clone()),
        };
        let found = rows.iter().position(|r| r.agent == Some(c.agent) && r.acp == c.acp && Some(&r.model) == base.as_ref()).or_else(|| {
            // the CLI's default model (profile without a model)
            base.is_none()
                .then(|| rows.iter().position(|r| r.agent == Some(c.agent) && r.acp == c.acp && r.desc.starts_with("CLI default")))
                .flatten()
        });
        if let Some(i) = found {
            current = i;
            if let Some(e) = e {
                if let Some(k) = rows[i].efforts.iter().position(|x| *x == e) {
                    eff[i] = Some(k);
                }
            }
        }
    }
    let expanded = !rows[current].primary;
    let mut tabs: Vec<(AgentKind, Option<String>)> = vec![];
    for r in rows.iter().filter(|r| r.agent.is_some()) {
        let t = (r.agent.unwrap_or(AgentKind::Claude), r.acp.clone());
        if !tabs.contains(&t) {
            tabs.push(t);
        }
    }
    let tab = rows[current].agent.and_then(|a| tabs.iter().position(|t| t.0 == a && t.1 == rows[current].acp)).unwrap_or(0);
    let mut mp = ModelPick { rows, tabs, tab, expanded, sel: 0, eff, current };
    mp.sel = mp.visible().iter().position(|v| *v == Some(current)).unwrap_or(0);
    mp
}

impl ModelPick {
    /// The rows shown, in order: Auto, then the current tab's models; None is "More models".
    pub fn visible(&self) -> Vec<Option<usize>> {
        let mine = |i: usize| self.in_tab(i);
        let mut v: Vec<Option<usize>> = (0..self.rows.len())
            .filter(|&i| self.rows[i].agent.is_none() || (mine(i) && (self.expanded || self.rows[i].primary)))
            .map(Some)
            .collect();
        if !self.expanded && (0..self.rows.len()).any(|i| mine(i) && !self.rows[i].primary) {
            v.push(None);
        }
        v
    }

    /// Whether row `i` belongs to the current tab.
    fn in_tab(&self, i: usize) -> bool {
        let r = &self.rows[i];
        self.tabs.get(self.tab).is_some_and(|t| r.agent == Some(t.0) && r.acp == t.1)
    }

    fn switch_tab(&mut self, d: i32) {
        let n = self.tabs.len().max(1) as i32;
        self.tab = ((self.tab as i32 + d).rem_euclid(n)) as usize;
        self.expanded = !self.rows[self.current].primary && self.in_tab(self.current);
        let vis = self.visible();
        // land on the model in use when it is in this tab, else on the first model
        self.sel = vis.iter().position(|v| *v == Some(self.current)).filter(|&k| k > 0).unwrap_or(if vis.len() > 1 { 1 } else { 0 });
    }

    /// A key: Some(result) closes the menu (None inside: cancelled).
    pub fn key(&mut self, k: &KeyEvent) -> Option<Option<Pick>> {
        let vis = self.visible();
        let n = vis.len();
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.sel = (self.sel + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + 1) % n,
            KeyCode::Tab => self.switch_tab(1),
            KeyCode::BackTab => self.switch_tab(-1),
            KeyCode::Left | KeyCode::Char('h') => self.step(vis[self.sel], -1),
            KeyCode::Right => self.step(vis[self.sel], 1),
            KeyCode::Esc | KeyCode::Char('q') => return Some(None),
            KeyCode::Enter => return self.choose(vis[self.sel], false),
            KeyCode::Char('L') | KeyCode::Char('l') => return self.choose(vis[self.sel], true),
            KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                let i = c as usize - '1' as usize;
                if i < n {
                    self.sel = i;
                    return self.choose(vis[i], false);
                }
            }
            _ => {}
        }
        None
    }

    fn step(&mut self, row: Option<usize>, d: i32) {
        let Some(i) = row else { return };
        let r = &self.rows[i];
        if r.efforts.is_empty() {
            return;
        }
        // positions: [CLI default,] each effort
        let n = r.efforts.len() as i32;
        let lo = if r.needs_effort() { 0 } else { -1 };
        let now = self.eff[i].map_or(-1, |x| x as i32);
        let next = (now + d).clamp(lo, n - 1);
        self.eff[i] = (next >= 0).then_some(next as usize);
    }

    fn choose(&mut self, row: Option<usize>, lock: bool) -> Option<Option<Pick>> {
        let Some(i) = row else {
            // "More models"
            let at = self.rows.iter().position(|r| !r.primary);
            self.expanded = true;
            if let Some(at) = at {
                self.sel = self.visible().iter().position(|v| *v == Some(at)).unwrap_or(0);
            }
            return None;
        };
        let r = &self.rows[i];
        let Some(a) = r.agent else { return Some(Some(Pick::Auto)) };
        if let (AgentKind::Acp, Some(n)) = (a, &r.acp) {
            // an ACP agent is forced, not locked
            return Some(Some(Pick::Acp(n.clone(), Some(r.model.clone()).filter(|m| !m.is_empty()))));
        }
        Some(Some(if lock {
            // agy: the effort is part of the id, so the lock keeps it
            Pick::Lock(a, if a == AgentKind::Antigravity { r.model_id(self.eff[i]) } else { r.model.clone() })
        } else {
            Pick::Use(a, r.model_id(self.eff[i]), r.effort(self.eff[i]))
        }))
    }
}

fn effort_icon(e: &str) -> &'static str {
    match e {
        "low" | "minimal" | "none" => "○",
        "medium" => "◐",
        "high" => "●",
        _ => "◉",
    }
}

fn trunc(s: &str, w: usize) -> String {
    if s.width() <= w {
        return s.to_string();
    }
    let mut out = String::new();
    for ch in s.chars() {
        if out.width() + 2 > w {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

/// The menu, `height` rows at most.
pub fn lines(mp: &ModelPick, height: usize, width: usize) -> Vec<Line<'static>> {
    let dim = Style::default().fg(th::muted());
    let vis = mp.visible();
    let n = vis.len();
    // title, effort and hint lines around the list
    let list_h = height.saturating_sub(3).max(3).min(n);
    let first = mp.sel.saturating_sub(list_h.saturating_sub(1)).min(n - list_h);
    let mut title = vec![Span::styled(" Select model  ", Style::default().fg(th::text()).add_modifier(Modifier::BOLD))];
    for (k, (a, acp)) in mp.tabs.iter().enumerate() {
        let name = agent_name(*a);
        let label = acp.as_ref().map_or(name.to_string(), |n| format!("acp:{n}"));
        let st = Style::default().fg(th::agent(name));
        title.push(if k == mp.tab {
            Span::styled(format!(" {label} "), st.add_modifier(Modifier::BOLD | Modifier::REVERSED))
        } else {
            Span::styled(format!(" {label} "), st)
        });
        title.push(Span::raw(" "));
    }
    let more = if list_h < n { format!("  {}/{n}", mp.sel + 1) } else { String::new() };
    title.push(Span::styled(format!("Tab: agent{more}"), dim));
    let mut out = vec![Line::from(title)];
    let name_w = vis.iter().flatten().map(|&i| mp.rows[i].label.width() + if i == mp.current { 2 } else { 0 }).max().unwrap_or(10).min(30);
    for (k, v) in vis.iter().enumerate().skip(first).take(list_h) {
        let on = k == mp.sel;
        let mark = if on { "❯" } else { " " };
        let st = if on { Style::default().fg(th::accent()).add_modifier(Modifier::BOLD) } else { Style::default().fg(th::text()) };
        let Some(i) = *v else {
            out.push(Line::from(vec![
                Span::styled(format!(" {mark} "), st),
                Span::styled(
                    format!("▸   More models ({})", (0..mp.rows.len()).filter(|&i| !mp.rows[i].primary && mp.in_tab(i)).count()),
                    st,
                ),
            ]));
            continue;
        };
        let r = &mp.rows[i];
        let num = format!("{}.", k + 1);
        let name = if i == mp.current { format!("{} ✔", r.label) } else { r.label.clone() };
        let used = 3 + 4 + name_w + 2;
        let mut spans =
            vec![Span::styled(format!(" {mark} {num:<3} "), st), Span::styled(format!("{:<name_w$}  ", trunc(&name, name_w)), st)];
        if !r.desc.is_empty() {
            spans.push(Span::styled(trunc(&r.desc, width.saturating_sub(used)), dim));
        }
        out.push(Line::from(spans));
    }
    let effort = match vis[mp.sel] {
        None => Line::styled(" Older models", dim),
        Some(i) => {
            let r = &mp.rows[i];
            if r.agent.is_none() {
                Line::styled(" ◌ The router picks the model and the thinking effort for each message", dim)
            } else if r.efforts.is_empty() {
                Line::styled(" ◌ No separate thinking effort for this model", dim)
            } else {
                // every level, the chosen one highlighted
                let mut sp = vec![Span::styled(" Thinking ", Style::default().fg(th::text()))];
                let mut opts: Vec<(Option<usize>, String)> = vec![];
                if !r.needs_effort() {
                    opts.push((None, "◌ default".into()));
                }
                for (k, e) in r.efforts.iter().enumerate() {
                    let def = if r.default_effort.as_ref() == Some(e) { "*" } else { "" };
                    opts.push((Some(k), format!("{} {e}{def}", effort_icon(e))));
                }
                for (k, label) in opts {
                    sp.push(if mp.eff[i] == k {
                        Span::styled(
                            format!(" {label} "),
                            Style::default().fg(th::accent()).add_modifier(Modifier::BOLD | Modifier::REVERSED),
                        )
                    } else {
                        Span::styled(format!(" {label} "), dim)
                    });
                }
                let star = if r.default_effort.is_some() { "  * CLI default" } else { "" };
                sp.push(Span::styled(format!("  ←/→{star}"), dim));
                Line::from(sp)
            }
        }
    };
    out.push(effort);
    out.push(Line::styled(" Enter: use it in this conversation · l: lock it (the router picks the effort) · Esc", dim));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ModelInfo;
    use ratatui::crossterm::event::KeyModifiers;

    fn m(agent: AgentKind, id: &str, efforts: &[&str], default: bool) -> ModelInfo {
        ModelInfo {
            agent,
            id: id.into(),
            label: id.into(),
            efforts: efforts.iter().map(|s| s.to_string()).collect(),
            default_effort: None,
            description: String::new(),
            default,
            legacy: id.starts_with("old-"),
            acp: None,
        }
    }

    impl ModelInfo {
        fn with_label(mut self, l: &str) -> ModelInfo {
            self.label = l.into();
            self
        }
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn cat() -> Catalog {
        Catalog {
            fetched_at: 0,
            errors: vec![],
            models: vec![
                m(AgentKind::Claude, "opus", &["low", "medium", "high"], false),
                m(AgentKind::Claude, "sonnet", &["low", "medium", "high"], false),
                m(AgentKind::Claude, "haiku", &["low", "medium", "high"], false),
                m(AgentKind::Claude, "old-opus", &["low", "high"], false),
                m(AgentKind::Codex, "gpt-a", &["low", "high"], true),
                m(AgentKind::Antigravity, "gem-low", &[], false),
                m(AgentKind::Antigravity, "gem-high", &[], false),
                m(AgentKind::Antigravity, "gem-medium", &[], false),
            ],
        }
    }

    #[test]
    fn groups_agy_families_and_hides_older_models() {
        let mut mp = build(&cat(), &[], None);
        assert_eq!(mp.tabs.iter().map(|t| t.0).collect::<Vec<_>>(), vec![AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity]);
        let gem = mp.rows.iter().find(|r| r.model == "gem").expect("family");
        assert_eq!(gem.efforts, vec!["low", "medium", "high"]);
        assert_eq!(gem.model_id(Some(2)), "gem-high");
        // claude tab: Auto, opus, sonnet, haiku, then "More models" for the older one
        assert_eq!(mp.visible().len(), 5);
        assert_eq!(mp.visible().last(), Some(&None));
        // Tab: the codex tab shows Auto and every codex model
        mp.key(&key(KeyCode::Tab));
        let vis = mp.visible();
        assert_eq!(vis.len(), 2);
        assert_eq!(mp.rows[vis[mp.sel].unwrap()].model, "gpt-a");
        mp.key(&key(KeyCode::Tab));
        assert!(mp.visible().iter().flatten().skip(1).all(|&i| mp.rows[i].agent == Some(AgentKind::Antigravity)));
        assert!(!lines(&mp, 10, 100).is_empty());
    }

    #[test]
    fn each_acp_agent_has_its_own_tab_and_picking_a_row_names_it() {
        let acp = |n: &str, id: &str, label: &str, default: bool| {
            ModelInfo { agent: AgentKind::Acp, acp: Some(n.into()), default, ..m(AgentKind::Acp, id, &[], default) }.with_label(label)
        };
        let mut c = cat();
        c.models.extend([acp("agy", "", "Agent default", true), acp("agy", "g-1", "G one", false), acp("zed", "", "Agent default", true)]);
        let mut mp =
            build(&c, &[], Some(&Current { agent: AgentKind::Acp, acp: Some("agy".into()), model: Some("g-1".into()), effort: None }));
        assert!(mp.tabs.contains(&(AgentKind::Acp, Some("agy".into()))) && mp.tabs.contains(&(AgentKind::Acp, Some("zed".into()))));
        assert_eq!(mp.tabs[mp.tab], (AgentKind::Acp, Some("agy".into())), "opens on the agent in use");
        assert_eq!(mp.rows[mp.current].model, "g-1");
        // Enter on the model in use
        match mp.key(&key(KeyCode::Enter)) {
            Some(Some(Pick::Acp(n, m))) => assert_eq!((n.as_str(), m.as_deref()), ("agy", Some("g-1"))),
            _ => panic!("expected an ACP pick"),
        }
        // the agent's default model is a pick without a model
        let mut mp = build(&c, &[], Some(&Current { agent: AgentKind::Acp, acp: Some("zed".into()), model: None, effort: None }));
        assert_eq!(mp.tabs[mp.tab], (AgentKind::Acp, Some("zed".into())));
        match mp.key(&key(KeyCode::Char('l'))) {
            Some(Some(Pick::Acp(n, m))) => assert_eq!((n.as_str(), m), ("zed", None), "an ACP agent is forced, not locked"),
            _ => panic!("expected an ACP pick"),
        }
    }

    #[test]
    fn effort_and_choice() {
        let cur = Current { agent: AgentKind::Claude, acp: None, model: Some("sonnet".into()), effort: Some("high".into()) };
        let mut mp = build(&cat(), &[], Some(&cur));
        assert_eq!(mp.rows[mp.current].model, "sonnet");
        mp.key(&key(KeyCode::Left));
        match mp.key(&key(KeyCode::Enter)) {
            Some(Some(Pick::Use(AgentKind::Claude, m, Some(e)))) => assert_eq!((m.as_str(), e.as_str()), ("sonnet", "medium")),
            _ => panic!("expected a pick"),
        }
        // lock keeps the family only
        let mut mp = build(&cat(), &[], Some(&cur));
        assert!(matches!(mp.key(&key(KeyCode::Char('l'))), Some(Some(Pick::Lock(AgentKind::Claude, ref m))) if m == "sonnet"));
        // "More models" opens the older ones in place
        let mut mp = build(&cat(), &[], None);
        mp.sel = mp.visible().len() - 1;
        assert!(mp.key(&key(KeyCode::Enter)).is_none());
        assert!(mp.expanded && mp.visible().iter().all(|v| v.is_some()));
        assert_eq!(mp.rows[mp.visible()[mp.sel].unwrap()].model, "old-opus");
        assert!(matches!(mp.key(&key(KeyCode::Char('1'))), Some(Some(Pick::Auto))));
        // the current older model opens its tab expanded
        let cur = Current { agent: AgentKind::Claude, acp: None, model: Some("old-opus".into()), effort: None };
        let mp = build(&cat(), &[], Some(&cur));
        assert!(mp.expanded && mp.rows[mp.visible()[mp.sel].unwrap()].model == "old-opus");
    }
}
