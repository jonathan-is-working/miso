//! Session browser (`/sessions`, `/resume`, `miso sessions`): every saved conversation on one
//! full screen, grouped by day, with a preview of the selected one, a search over titles and
//! messages, rename and delete. Enter resumes the conversation.

use super::store::{self, SavedChat, SavedEntry, SavedPart};
use crate::theme as th;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

/// What the browser was closed with.
#[derive(Default)]
pub struct Outcome {
    /// conversation to resume
    pub resume: Option<String>,
    /// new title of the conversation open in `miso` (renamed in the browser)
    pub renamed_current: Option<String>,
    /// the conversation open in `miso` was deleted
    pub deleted_current: bool,
}

enum Edit {
    None,
    Search,
    Rename(String),
}

struct Browser {
    project: String,
    current: Option<String>,
    all: bool,
    chats: Vec<SavedChat>,
    /// indexes into `chats` matching the search
    shown: Vec<usize>,
    sel: usize,
    query: String,
    edit: Edit,
    /// `d` pressed once: id waiting for the second `d`
    confirm_delete: Option<String>,
    flash: Option<(String, bool)>,
    out: Outcome,
}

fn dim() -> Style {
    Style::default().fg(th::muted())
}

fn tilde(p: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match p.strip_prefix(&home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
        _ => p.to_string(),
    }
}

fn trunc(s: &str, w: usize) -> String {
    if s.width() <= w {
        return s.to_string();
    }
    let mut out = String::new();
    for ch in s.chars() {
        if out.width() + unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) + 1 > w {
            break;
        }
        out.push(ch);
    }
    out + "…"
}

/// Keep the end of a long path: "…/Code/app".
fn trunc_left(s: &str, w: usize) -> String {
    if s.width() <= w {
        return s.to_string();
    }
    let mut out: Vec<char> = vec![];
    let mut x = 1;
    for ch in s.chars().rev() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if x + cw > w {
            break;
        }
        x += cw;
        out.push(ch);
    }
    out.reverse();
    format!("…{}", out.into_iter().collect::<String>())
}

/// "Today", "Yesterday", "This week", "This month", "Earlier".
fn day_group(ts: u64, now: u64) -> &'static str {
    let day = |t: u64| t / 86_400;
    // local midnight is close enough with the offset of the machine
    let off = local_offset();
    let (d, n) = (day(ts.saturating_add_signed(off)), day(now.saturating_add_signed(off)));
    match n.saturating_sub(d) {
        0 => "Today",
        1 => "Yesterday",
        2..=6 => "This week",
        7..=30 => "This month",
        _ => "Earlier",
    }
}

fn local_offset() -> i64 {
    // `date +%z` once; no timezone crate for this
    static OFF: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| {
        let o = std::process::Command::new("date").arg("+%z").output().ok();
        let s = o.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        if s.len() == 5 {
            let sign = if s.starts_with('-') { -1 } else { 1 };
            let h: i64 = s[1..3].parse().unwrap_or(0);
            let m: i64 = s[3..5].parse().unwrap_or(0);
            sign * (h * 3600 + m * 60)
        } else {
            0
        }
    })
}

fn agent_color(a: &str) -> ratatui::style::Color {
    th::agent(a)
}

/// Whether the conversation matches every word of the query (title, messages, folder).
pub fn matches(c: &SavedChat, query: &str) -> bool {
    let q = query.to_lowercase();
    let words: Vec<&str> = q.split_whitespace().collect();
    if words.is_empty() {
        return true;
    }
    let mut hay = format!("{} {} {}", c.title, c.project, c.id).to_lowercase();
    for e in &c.entries {
        if let SavedEntry::Turn { user, .. } = e {
            hay.push(' ');
            hay.push_str(&user.to_lowercase());
        }
    }
    words.iter().all(|w| hay.contains(w))
}

impl Browser {
    fn reload(&mut self) {
        let keep = self.selected().map(|c| c.id.clone());
        self.chats = store::list(if self.all { None } else { Some(&self.project) });
        self.filter();
        if let Some(id) = keep {
            if let Some(i) = self.shown.iter().position(|&k| self.chats[k].id == id) {
                self.sel = i;
            }
        }
    }

    fn filter(&mut self) {
        self.shown = (0..self.chats.len()).filter(|&i| matches(&self.chats[i], &self.query)).collect();
        self.sel = self.sel.min(self.shown.len().saturating_sub(1));
    }

    fn selected(&self) -> Option<&SavedChat> {
        self.shown.get(self.sel).map(|&i| &self.chats[i])
    }

    /// Returns true to close.
    fn key(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(k.code, KeyCode::Char('c')) {
            return true;
        }
        self.flash = None;
        if !(ctrl && k.code == KeyCode::Char('d')) {
            self.confirm_delete = None;
        }
        match &mut self.edit {
            Edit::Search => {
                match k.code {
                    KeyCode::Esc => {
                        self.query.clear();
                        self.edit = Edit::None;
                    }
                    KeyCode::Enter => {
                        self.edit = Edit::None;
                        return self.open();
                    }
                    KeyCode::Up => self.sel = self.sel.saturating_sub(1),
                    KeyCode::Down => self.sel = (self.sel + 1).min(self.shown.len().saturating_sub(1)),
                    KeyCode::Backspace => {
                        if self.query.pop().is_none() {
                            self.edit = Edit::None;
                        }
                    }
                    KeyCode::Char('u') if ctrl => self.query.clear(),
                    KeyCode::Char(c) if !ctrl => self.query.push(c),
                    _ => return self.action(k),
                }
                self.filter();
                return false;
            }
            Edit::Rename(t) => {
                match k.code {
                    KeyCode::Esc => self.edit = Edit::None,
                    KeyCode::Enter => {
                        let title = t.trim().to_string();
                        self.edit = Edit::None;
                        if let Some(&i) = self.shown.get(self.sel) {
                            if !title.is_empty() {
                                let c = &mut self.chats[i];
                                c.title = title.clone();
                                match store::save(c) {
                                    Ok(()) => {
                                        if self.current.as_deref() == Some(c.id.as_str()) {
                                            self.out.renamed_current = Some(title);
                                        }
                                        self.flash = Some(("renamed".into(), false));
                                    }
                                    Err(e) => self.flash = Some((e, true)),
                                }
                            }
                        }
                    }
                    KeyCode::Backspace => {
                        t.pop();
                    }
                    KeyCode::Char('u') if ctrl => t.clear(),
                    KeyCode::Char(c) => t.push(c),
                    _ => {}
                }
                return false;
            }
            Edit::None => {}
        }
        self.action(k)
    }

    /// Keys outside the text fields. Typing always searches (as in Claude Code's /resume):
    /// the actions are on Ctrl.
    fn action(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let n = self.shown.len();
        match k.code {
            KeyCode::Esc => {
                if !self.query.is_empty() {
                    self.query.clear();
                    self.edit = Edit::None;
                    self.filter();
                } else {
                    return true;
                }
            }
            KeyCode::Enter | KeyCode::Right => return self.open(),
            KeyCode::Up => self.sel = self.sel.saturating_sub(1),
            KeyCode::Down => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Char('p') if ctrl => self.sel = self.sel.saturating_sub(1),
            KeyCode::Char('n') if ctrl => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            KeyCode::PageUp => self.sel = self.sel.saturating_sub(10),
            KeyCode::PageDown => self.sel = (self.sel + 10).min(n.saturating_sub(1)),
            KeyCode::Home => self.sel = 0,
            KeyCode::End => self.sel = n.saturating_sub(1),
            KeyCode::Tab | KeyCode::BackTab => {
                self.all = !self.all;
                self.reload();
            }
            KeyCode::Char('r') if ctrl => {
                if let Some(c) = self.selected() {
                    self.edit = Edit::Rename(c.title.clone());
                }
            }
            KeyCode::Char('d') if ctrl => {
                let Some(c) = self.selected() else { return false };
                let id = c.id.clone();
                if self.confirm_delete.as_deref() == Some(id.as_str()) {
                    self.confirm_delete = None;
                    match store::delete(&id) {
                        Ok(()) => {
                            if self.current.as_deref() == Some(id.as_str()) {
                                self.out.deleted_current = true;
                            }
                            self.flash = Some(("deleted".into(), false));
                            self.reload();
                        }
                        Err(e) => self.flash = Some((e, true)),
                    }
                } else {
                    self.flash = Some((format!("Ctrl-D again to delete \"{}\"", trunc(&c.title, 40)), true));
                    self.confirm_delete = Some(id);
                }
            }
            KeyCode::Char('/') if self.query.is_empty() => self.edit = Edit::Search,
            KeyCode::Char(c) if !ctrl => {
                self.edit = Edit::Search;
                self.query.push(c);
                self.filter();
            }
            _ => {}
        }
        false
    }

    fn open(&mut self) -> bool {
        let Some(c) = self.selected() else { return false };
        if self.current.as_deref() == Some(c.id.as_str()) {
            // already open: just close
            return true;
        }
        self.out.resume = Some(c.id.clone());
        true
    }
}

fn draw(f: &mut Frame, b: &Browser) {
    let area = f.area();
    f.render_widget(Block::default().style(Style::default().bg(th::bg()).fg(th::text())), area);
    let [top, body, foot] = Layout::vertical([Constraint::Length(2), Constraint::Fill(1), Constraint::Length(1)]).areas(area);

    // title bar
    let scope = if b.all { "all projects".to_string() } else { tilde(&b.project) };
    let mut head = vec![
        Span::styled(" Sessions", Style::default().fg(th::text()).add_modifier(Modifier::BOLD)),
        Span::styled(format!("  {scope} · {} of {}", b.shown.len(), b.chats.len()), dim()),
    ];
    match &b.edit {
        Edit::Search => {
            head.push(Span::styled("   search: ", Style::default().fg(th::accent())));
            head.push(Span::styled(format!("{}▏", b.query), Style::default().fg(th::text())));
        }
        _ if !b.query.is_empty() => {
            head.push(Span::styled(format!("   search: {}", b.query), Style::default().fg(th::accent())));
        }
        _ => {}
    }
    f.render_widget(Paragraph::new(vec![Line::from(head), Line::raw("")]), top);

    // list and preview side by side when there is room
    let wide = body.width >= 100;
    let (list_area, prev_area) = if wide {
        let [l, p] = Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(body);
        (l, Some(p))
    } else {
        (body, None)
    };
    draw_list(f, b, list_area);
    if let Some(p) = prev_area {
        draw_preview(f, b, p);
    }

    // footer: edit prompt, flash or keys
    let line = match (&b.edit, &b.flash) {
        (Edit::Rename(t), _) => Line::from(vec![
            Span::styled(" new title: ", Style::default().fg(th::accent())),
            Span::styled(format!("{t}▏"), Style::default().fg(th::text())),
            Span::styled("   Enter save · Esc cancel", dim()),
        ]),
        (_, Some((m, err))) => Line::styled(format!(" {m}"), Style::default().fg(if *err { th::warn() } else { th::ok() })),
        (Edit::Search, _) => Line::styled(" type to filter · ↑↓ move · Enter resume · Esc clear", dim()),
        _ => Line::styled(
            " ↑↓ move · Enter resume · type to search · Tab this project/all · Ctrl-R rename · Ctrl-D delete · Esc close",
            dim(),
        ),
    };
    f.render_widget(Paragraph::new(line).style(Style::default().bg(th::panel())), foot);
}

fn draw_list(f: &mut Frame, b: &Browser, area: Rect) {
    let w = area.width as usize;
    if b.shown.is_empty() {
        let msg = if b.chats.is_empty() {
            if b.all {
                "  no saved conversation yet"
            } else {
                "  no conversation in this project yet · Tab: all projects"
            }
        } else {
            "  nothing matches the search"
        };
        f.render_widget(Paragraph::new(Line::styled(msg, dim())), area);
        return;
    }
    let now = crate::sessions::now();
    // rows: group headers and conversations; remember the row of the selection
    let mut rows: Vec<Line> = vec![];
    let mut sel_row = 0;
    let mut last_group = "";
    for (k, &i) in b.shown.iter().enumerate() {
        let c = &b.chats[i];
        let g = day_group(c.updated_at, now);
        if g != last_group {
            if !rows.is_empty() {
                rows.push(Line::raw(""));
            }
            rows.push(Line::styled(format!("  {g}"), Style::default().fg(th::faint()).add_modifier(Modifier::BOLD)));
            last_group = g;
        }
        let selected = k == b.sel;
        if selected {
            sel_row = rows.len();
        }
        let current = b.current.as_deref() == Some(c.id.as_str());
        let base = if selected { Style::default().bg(th::sel()) } else { Style::default() };
        let mark = if selected { " › " } else { "   " };
        // line 1: title (open) ........ agents
        let agents = c.agents();
        let agents_w: usize = agents.iter().map(|a| a.width()).sum::<usize>() + agents.len().saturating_sub(1) * 2;
        let tag = if current { "  (open)" } else { "" };
        let room = w.saturating_sub(mark.width() + tag.width() + agents_w + 3);
        let title = trunc(&c.title.replace('\n', " "), room.max(8));
        let pad = w.saturating_sub(mark.width() + title.width() + tag.width() + agents_w + 1).max(1);
        let mut l1 = vec![
            Span::styled(mark, base.fg(th::accent()).add_modifier(Modifier::BOLD)),
            Span::styled(title, if selected { base.fg(th::text()).add_modifier(Modifier::BOLD) } else { base.fg(th::text()) }),
            Span::styled(tag, base.fg(th::ok())),
            Span::styled(" ".repeat(pad), base),
        ];
        for (n, a) in agents.iter().enumerate() {
            if n > 0 {
                l1.push(Span::styled(", ", base.fg(th::faint())));
            }
            l1.push(Span::styled(a.clone(), base.fg(agent_color(a))));
        }
        l1.push(Span::styled(" ", base));
        rows.push(Line::from(l1));
        // line 2: the folder of the session ........ messages · when
        let right = format!("{} msg · {:>10} ", c.messages(), store::ago(c.updated_at));
        let folder = trunc_left(&tilde(&c.cwd), w.saturating_sub(right.width() + 6).max(8));
        let pad = w.saturating_sub(3 + folder.width() + right.width()).max(1);
        rows.push(Line::from(vec![
            Span::styled("   ", base),
            Span::styled(folder, base.fg(th::muted())),
            Span::styled(" ".repeat(pad), base),
            Span::styled(right, base.fg(th::faint())),
        ]));
    }
    let h = area.height as usize;
    // keep the selection in view, with its group header when possible
    let first = (sel_row + 3).saturating_sub(h);
    let shown: Vec<Line> = rows.into_iter().skip(first).take(h).collect();
    f.render_widget(Paragraph::new(shown), area);
}

fn draw_preview(f: &mut Frame, b: &Browser, area: Rect) {
    let block = Block::default().borders(Borders::LEFT).border_style(Style::default().fg(th::faint()));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some(c) = b.selected() else { return };
    let w = inner.width.saturating_sub(2) as usize;
    let mut l: Vec<Line> = vec![
        Line::styled(format!(" {}", c.title.replace('\n', " ")), Style::default().fg(th::text()).add_modifier(Modifier::BOLD)),
        Line::styled(format!(" {}", tilde(&c.cwd)), Style::default().fg(th::accent())),
        Line::styled(
            format!(
                " {}",
                trunc(
                    &format!(
                        "{} message{} · last {} · started {}",
                        c.messages(),
                        if c.messages() == 1 { "" } else { "s" },
                        store::ago(c.updated_at),
                        crate::sessions::fmt_ts(c.created_at)
                    ),
                    w
                )
            ),
            dim(),
        ),
    ];
    if !c.sessions.is_empty() {
        let mut s = vec![Span::styled(" native: ", dim())];
        for (n, ns) in c.sessions.iter().enumerate() {
            if n > 0 {
                s.push(Span::styled(" · ", dim()));
            }
            let a = match ns.agent {
                crate::registry::AgentKind::Antigravity => "agy".to_string(),
                k => k.to_string(),
            };
            s.push(Span::styled(a.clone(), Style::default().fg(agent_color(&a))));
            s.push(Span::styled(format!(" {}", trunc(&ns.id, 10)), Style::default().fg(th::faint())));
        }
        l.push(Line::from(s));
    }
    let here = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
    if c.cwd != here {
        l.push(Line::styled(
            format!(" {}", trunc("other folder: agents get an excerpt, not their own sessions", w)),
            Style::default().fg(th::warn()),
        ));
    }
    l.push(Line::raw(""));
    // the last exchanges, newest at the bottom
    let mut ex: Vec<Line> = vec![];
    for e in &c.entries {
        match e {
            SavedEntry::Turn { user, decision, parts, state, .. } => {
                ex.push(Line::from(vec![
                    Span::styled(" › ", Style::default().fg(th::accent()).add_modifier(Modifier::BOLD)),
                    Span::styled(trunc(&user.replace('\n', " "), w.saturating_sub(3)), Style::default().fg(th::text())),
                ]));
                let who = decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default();
                let text: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        SavedPart::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                let tools = parts.iter().filter(|p| matches!(p, SavedPart::Tool(_))).count();
                let mut meta = who;
                if tools > 0 {
                    meta.push_str(&format!(" · {tools} action{}", if tools > 1 { "s" } else { "" }));
                }
                if state != "done" {
                    meta.push_str(&format!(" · {state}"));
                }
                ex.push(Line::styled(format!("   {}", trunc(&meta, w.saturating_sub(3))), Style::default().fg(th::faint())));
                if !text.is_empty() {
                    ex.push(Line::styled(format!("   {}", trunc(&text, w.saturating_sub(3))), dim()));
                }
            }
            SavedEntry::Shell { cmd, .. } => {
                ex.push(Line::from(vec![
                    Span::styled(" ! ", Style::default().fg(th::tone())),
                    Span::styled(trunc(cmd, w.saturating_sub(3)), dim()),
                ]));
            }
        }
    }
    // rows taken by the wrapped head (long title or folder)
    let iw = (inner.width as usize).max(1);
    let head_rows: usize = l.iter().map(|x| x.width().max(1).div_ceil(iw)).sum();
    let room = (inner.height as usize).saturating_sub(head_rows);
    let skip = ex.len().saturating_sub(room);
    if skip > 0 && room > 0 {
        l.push(Line::styled(format!(" … {} earlier lines", skip + 1), Style::default().fg(th::faint())));
        l.extend(ex.into_iter().skip(skip + 1));
    } else {
        l.extend(ex);
    }
    f.render_widget(Paragraph::new(l).wrap(Wrap { trim: false }), inner);
}

/// Full-screen browser on the alternate screen. `current`: the conversation open in `miso`.
pub fn run(project: &str, current: Option<&str>) -> Result<Outcome, String> {
    let mut b = Browser {
        project: project.to_string(),
        current: current.map(String::from),
        all: false,
        chats: vec![],
        shown: vec![],
        sel: 0,
        query: String::new(),
        edit: Edit::None,
        confirm_delete: None,
        flash: None,
        out: Outcome::default(),
    };
    b.reload();
    if b.chats.is_empty() {
        // nothing here: show every project instead of an empty screen
        b.all = true;
        b.reload();
    }
    let mut terminal = ratatui::try_init().map_err(|e| e.to_string())?;
    let res = (|| -> std::io::Result<()> {
        loop {
            terminal.draw(|f| draw(f, &b))?;
            if !crate::poll_input(std::time::Duration::from_millis(250))? {
                if crate::term_gone() {
                    return Ok(());
                }
                continue;
            }
            let ev = event::read()?;
            if let Event::Key(k) = ev {
                if k.kind == KeyEventKind::Press && b.key(k) {
                    return Ok(());
                }
            }
        }
    })();
    crate::restore_term();
    res.map_err(|e| e.to_string())?;
    Ok(b.out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(title: &str, user: &str) -> SavedChat {
        SavedChat {
            id: "c1".into(),
            project: "/p/app".into(),
            cwd: "/p/app".into(),
            created_at: 0,
            updated_at: 0,
            title: title.into(),
            entries: vec![SavedEntry::Turn {
                user: user.into(),
                skill: None,
                decision: None,
                notes: vec![],
                parts: vec![],
                state: "done".into(),
                error: None,
                model: None,
                elapsed_ms: 0,
                input_tokens: None,
                output_tokens: None,
                handed: 0,
                session: None,
                snap: None,
                snap_end: None,
                snap_v2: false,
                undone: false,
                aside: false,
                superseded: false,
                review_note: None,
                chain_id: None,
                task_id: None,
                display: None,
                fusion: None,
            }],
            sessions: vec![],
        }
    }

    #[test]
    fn search_and_groups() {
        let c = chat("Fix the login", "the token expires too soon");
        assert!(matches(&c, ""));
        assert!(matches(&c, "LOGIN token"));
        assert!(matches(&c, "app"));
        assert!(!matches(&c, "login payment"));
        let now = 1_000_000_000;
        assert_eq!(day_group(now, now), "Today");
        assert_eq!(day_group(now - 40 * 86_400, now), "Earlier");
    }
}
