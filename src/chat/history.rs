//! Scrolling back through the conversation, as in Claude Code: the mouse wheel (or PgUp) opens
//! the whole conversation full screen, on the terminal's alternate screen, and the bottom line
//! says how to jump back down (ctrl+End). The conversation keeps running meanwhile; reaching the
//! bottom, Esc or any typed character closes it.

use crate::theme as th;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;

/// Lines moved by one notch of the mouse wheel.
const WHEEL: usize = 3;

pub struct History {
    /// the conversation, rendered at `width`
    pub lines: Vec<Line<'static>>,
    pub width: u16,
    /// first line shown
    pub top: usize,
    /// rows for the text (the screen minus the bottom bar)
    pub rows: usize,
    /// lines when it was opened: the ones after are new
    seen: usize,
}

/// What a key or the wheel did.
pub enum Out {
    Stay,
    /// back to the prompt
    Close,
    /// back to the prompt, and the key goes to the input box
    Type,
}

impl History {
    /// Opened `up` lines above the bottom.
    pub fn new(lines: Vec<Line<'static>>, width: u16, rows: usize, up: usize) -> History {
        let seen = lines.len();
        let mut h = History { lines, width, top: 0, rows: rows.max(1), seen };
        h.top = h.bottom().saturating_sub(up);
        h
    }

    /// First line when the end of the conversation is on the last row.
    fn bottom(&self) -> usize {
        self.lines.len().saturating_sub(self.rows)
    }

    /// New rendering (the agent wrote more, or the window changed): the same lines stay shown.
    pub fn refresh(&mut self, lines: Vec<Line<'static>>, width: u16, rows: usize) {
        if width != self.width {
            // rewrapped: keep the same place, proportionally
            let at = if self.lines.is_empty() { 1.0 } else { self.top as f64 / self.lines.len() as f64 };
            self.top = (at * lines.len() as f64) as usize;
            self.seen = lines.len();
        }
        self.lines = lines;
        self.width = width;
        self.rows = rows.max(1);
        self.top = self.top.min(self.bottom());
    }

    /// Scroll by `d` lines; going past the bottom closes the view.
    fn scroll(&mut self, d: isize) -> Out {
        if d > 0 && self.top >= self.bottom() {
            return Out::Close;
        }
        self.top = (self.top as isize + d).clamp(0, self.bottom() as isize) as usize;
        Out::Stay
    }

    pub fn key(&mut self, k: &KeyEvent) -> Out {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.rows.saturating_sub(2).max(1) as isize;
        match k.code {
            KeyCode::End | KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('G') => Out::Close,
            KeyCode::Char('c') | KeyCode::Char('d') if ctrl => Out::Close,
            KeyCode::Char('u') | KeyCode::Char('b') if ctrl => self.scroll(-page),
            KeyCode::Char('f') if ctrl => self.scroll(page),
            KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Enter => self.scroll(1),
            KeyCode::PageUp => self.scroll(-page),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll(page),
            KeyCode::Home | KeyCode::Char('g') => {
                self.top = 0;
                Out::Stay
            }
            // typing goes back to the prompt
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Tab => Out::Type,
            _ => Out::Stay,
        }
    }

    pub fn mouse(&mut self, m: &MouseEvent) -> Out {
        match m.kind {
            MouseEventKind::ScrollUp => self.scroll(-(WHEEL as isize)),
            MouseEventKind::ScrollDown => self.scroll(WHEEL as isize),
            _ => Out::Stay,
        }
    }

    pub fn draw(&self, f: &mut Frame, waiting: Option<&str>) {
        let area = f.area();
        f.render_widget(Block::default().style(Style::default().bg(th::bg()).fg(th::text())), area);
        let text = Rect { height: area.height.saturating_sub(1), ..area };
        let shown: Vec<Line> = self.lines.iter().skip(self.top).take(text.height as usize).cloned().collect();
        f.render_widget(Paragraph::new(shown), text);

        // the bottom bar: where we are, how to get back down
        let below = self.lines.len().saturating_sub(self.top + self.rows);
        let new = self.lines.len().saturating_sub(self.seen);
        let dim = Style::default().fg(th::muted()).bg(th::panel());
        let mut spans = vec![
            Span::styled(" ↓ ", Style::default().fg(th::text()).bg(th::panel()).add_modifier(Modifier::BOLD)),
            Span::styled("ctrl+End", Style::default().fg(th::text()).bg(th::panel()).add_modifier(Modifier::BOLD)),
            Span::styled(" jump to bottom", dim),
        ];
        if below > 0 {
            spans.push(Span::styled(format!(" · {below} lines below"), dim));
        }
        if new > 0 {
            spans.push(Span::styled(format!(" ({new} new)"), Style::default().fg(th::ok()).bg(th::panel())));
        }
        if let Some(w) = waiting {
            spans.push(Span::styled(format!(" · ⚠ {w}"), Style::default().fg(th::warn()).bg(th::panel()).add_modifier(Modifier::BOLD)));
        }
        spans.push(Span::styled(" · ↑↓ PgUp PgDn wheel · Esc back", dim));
        let pct = if self.lines.len() <= self.rows { 100 } else { (self.top + self.rows).min(self.lines.len()) * 100 / self.lines.len() };
        let used: usize = spans.iter().map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref())).sum();
        let tail = format!("{pct}% ");
        let pad = (area.width as usize).saturating_sub(used + tail.len());
        spans.push(Span::styled(" ".repeat(pad), dim));
        spans.push(Span::styled(tail, dim));
        let bar = Rect { y: area.y + area.height.saturating_sub(1), height: 1.min(area.height), ..area };
        f.render_widget(Paragraph::new(Line::from(spans)), bar);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyEventKind, KeyEventState};

    fn key(c: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent { code: c, modifiers: m, kind: KeyEventKind::Press, state: KeyEventState::NONE }
    }

    fn lines(n: usize) -> Vec<Line<'static>> {
        (0..n).map(|i| Line::raw(format!("line {i}"))).collect()
    }

    #[test]
    fn scrolls_and_closes_at_the_bottom() {
        let mut h = History::new(lines(100), 80, 20, 3);
        assert_eq!(h.top, 77);
        assert!(matches!(h.key(&key(KeyCode::PageUp, KeyModifiers::NONE)), Out::Stay));
        assert_eq!(h.top, 59);
        // new lines do not move what is shown
        h.refresh(lines(130), 80, 20);
        assert_eq!(h.top, 59);
        h.top = h.bottom();
        assert!(matches!(h.key(&key(KeyCode::Down, KeyModifiers::NONE)), Out::Close));
        assert!(matches!(h.key(&key(KeyCode::End, KeyModifiers::CONTROL)), Out::Close));
        assert!(matches!(h.key(&key(KeyCode::Char('x'), KeyModifiers::NONE)), Out::Type));
        // short conversation: nothing above
        let h = History::new(lines(5), 80, 20, 3);
        assert_eq!(h.top, 0);
    }
}
