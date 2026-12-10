//! One native CLI running in a pseudo-terminal, its screen kept by a `vt100` parser.
//!
//! The key encoding (`key_bytes`) and the vt100 → ratatui colour mapping are adapted
//! from Agentdeck (https://github.com/alexander-matthew/agentdeck, src/keymap.rs and
//! src/ui.rs), MIT License, Copyright (c) 2026 Alexander Matthew.
//!
//! A reader thread pumps PTY bytes onto a channel; the main loop feeds them to the
//! parser (never touched from the thread). Terminal queries that a real terminal would
//! answer (cursor position, device attributes) are answered here, since the CLI talks
//! to our PTY and not to the user's terminal.

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc::Sender;

pub const SCROLLBACK: usize = 10_000;

pub enum PtyEvent {
    Output(Vec<u8>),
    Closed,
}

pub struct Pty {
    pub parser: vt100::Parser,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    /// Unfinished escape sequence carried over from the previous chunk.
    pending: Vec<u8>,
}

impl Pty {
    pub fn spawn(exe: &Path, args: &[String], cwd: &Path, rows: u16, cols: u16, tx: Sender<PtyEvent>) -> Result<Pty, String> {
        let size = PtySize { rows, cols, pixel_width: 0, pixel_height: 0 };
        let pair = native_pty_system().openpty(size).map_err(|e| format!("cannot open a PTY: {e}"))?;
        let mut cmd = CommandBuilder::new(exe);
        cmd.args(args);
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        if std::env::var_os("COLORTERM").is_none() {
            cmd.env("COLORTERM", "truecolor");
        }
        let child = pair.slave.spawn_command(cmd).map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 16384];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(PtyEvent::Closed);
                        break;
                    }
                    Ok(n) => {
                        if tx.send(PtyEvent::Output(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Pty { parser: vt100::Parser::new(rows, cols, SCROLLBACK), master: pair.master, writer, child, pending: vec![] })
    }

    pub fn write(&mut self, bytes: &[u8]) {
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    /// Feed output to the screen, answering terminal queries in stream order.
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(bytes);
        let mut start = 0;
        let mut i = 0;
        while i < data.len() {
            if data[i] != 0x1b {
                i += 1;
                continue;
            }
            match query_at(&data[i..]) {
                Query::Incomplete => {
                    self.parser.process(&data[start..i]);
                    self.pending = data[i..].to_vec();
                    return;
                }
                Query::None => i += 1,
                Query::Found(len, q) => {
                    self.parser.process(&data[start..i]);
                    let reply = match q {
                        Q::CursorPos => {
                            let (r, c) = self.parser.screen().cursor_position();
                            format!("\x1b[{};{}R", r + 1, c + 1)
                        }
                        Q::PrimaryDa => "\x1b[?62;22c".to_string(),
                        Q::SecondaryDa => "\x1b[>1;10;0c".to_string(),
                        Q::Status => "\x1b[0n".to_string(),
                    };
                    self.write(reply.as_bytes());
                    i += len;
                    start = i;
                }
            }
        }
        self.parser.process(&data[start..]);
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        if self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }).is_ok() {
            self.parser.set_size(rows, cols);
        }
    }

    /// Exit code once the process has ended.
    pub fn try_exit(&mut self) -> Option<i32> {
        self.child.try_wait().ok().flatten().map(|s| s.exit_code() as i32)
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.process_id()
    }

    /// Paste, bracketed when the CLI asked for it.
    pub fn paste(&mut self, text: &str) {
        if self.parser.screen().bracketed_paste() {
            let mut b = b"\x1b[200~".to_vec();
            b.extend_from_slice(text.as_bytes());
            b.extend_from_slice(b"\x1b[201~");
            self.write(&b);
        } else {
            self.write(text.as_bytes());
        }
    }

    pub fn key(&mut self, ev: &KeyEvent) {
        let app_cursor = self.parser.screen().application_cursor();
        if let Some(b) = key_bytes(ev, app_cursor) {
            self.write(&b);
        }
    }

    /// Whether the CLI asked for mouse reports.
    pub fn wants_mouse(&self) -> bool {
        self.parser.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None
    }

    /// Forward a mouse event (coordinates relative to the agent area) if the CLI wants it.
    pub fn mouse(&mut self, m: &MouseEvent, col: u16, row: u16) {
        use vt100::MouseProtocolMode as M;
        let mode = self.parser.screen().mouse_protocol_mode();
        let (code, release) = match m.kind {
            MouseEventKind::Down(b) => (button(b), false),
            MouseEventKind::Up(b) => (button(b), true),
            MouseEventKind::Drag(b) if matches!(mode, M::ButtonMotion | M::AnyMotion) => (button(b) + 32, false),
            MouseEventKind::Moved if mode == M::AnyMotion => (35, false),
            MouseEventKind::ScrollUp => (64, false),
            MouseEventKind::ScrollDown => (65, false),
            _ => return,
        };
        if mode == M::None || (mode == M::Press && release) {
            return;
        }
        let mut code = code;
        if m.modifiers.contains(KeyModifiers::SHIFT) {
            code += 4;
        }
        if m.modifiers.contains(KeyModifiers::ALT) {
            code += 8;
        }
        if m.modifiers.contains(KeyModifiers::CONTROL) {
            code += 16;
        }
        let bytes = if self.parser.screen().mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr {
            format!("\x1b[<{code};{};{}{}", col + 1, row + 1, if release { 'm' } else { 'M' }).into_bytes()
        } else {
            let c = if release { 3 } else { code };
            let enc = |v: u16| (v.min(222) as u8) + 33;
            vec![0x1b, b'[', b'M', 32 + c as u8, enc(col), enc(row)]
        };
        self.write(&bytes);
    }

    /// Visible lines, `offset` rows up into the scrollback.
    pub fn lines(&mut self, offset: usize, rows: u16, cols: u16) -> (Vec<Line<'static>>, usize) {
        self.parser.set_scrollback(offset);
        let screen = self.parser.screen();
        let applied = screen.scrollback();
        let mut out = Vec::with_capacity(rows as usize);
        for r in 0..rows {
            out.push(row_line(screen, r, cols));
        }
        self.parser.set_scrollback(0);
        (out, applied)
    }
}

fn button(b: MouseButton) -> u16 {
    match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    }
}

#[derive(Debug, PartialEq)]
enum Q {
    CursorPos,
    PrimaryDa,
    SecondaryDa,
    Status,
}

#[derive(Debug, PartialEq)]
enum Query {
    None,
    Incomplete,
    Found(usize, Q),
}

/// Recognise the queries we answer at the start of `s` (which begins with ESC).
fn query_at(s: &[u8]) -> Query {
    const PATS: [(&[u8], Q); 6] = [
        (b"\x1b[6n", Q::CursorPos),
        (b"\x1b[?6n", Q::CursorPos),
        (b"\x1b[5n", Q::Status),
        (b"\x1b[c", Q::PrimaryDa),
        (b"\x1b[0c", Q::PrimaryDa),
        (b"\x1b[>c", Q::SecondaryDa),
    ];
    let mut incomplete = false;
    for (p, q) in PATS {
        if s.starts_with(p) {
            return Query::Found(p.len(), q);
        }
        if s.len() < p.len() && p.starts_with(s) {
            incomplete = true;
        }
    }
    if s.starts_with(b"\x1b[>0c") {
        return Query::Found(5, Q::SecondaryDa);
    }
    if incomplete {
        Query::Incomplete
    } else {
        Query::None
    }
}

fn row_line(screen: &vt100::Screen, row: u16, cols: u16) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec![];
    let mut text = String::new();
    let mut cur: Option<Style> = None;
    for c in 0..cols {
        let Some(cell) = screen.cell(row, c) else { break };
        if cell.is_wide_continuation() {
            continue;
        }
        let style = cell_style(cell);
        if cur != Some(style) {
            if !text.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut text), cur.unwrap_or_default()));
            }
            cur = Some(style);
        }
        let s = cell.contents();
        if s.is_empty() {
            text.push(' ');
        } else {
            text.push_str(&s);
        }
    }
    if !text.is_empty() {
        spans.push(Span::styled(text, cur.unwrap_or_default()));
    }
    Line::from(spans)
}

fn cell_style(cell: &vt100::Cell) -> Style {
    let mut s = Style::default();
    if let Some(c) = color(cell.fgcolor()) {
        s = s.fg(c);
    }
    if let Some(c) = color(cell.bgcolor()) {
        s = s.bg(c);
    }
    if cell.bold() {
        s = s.add_modifier(Modifier::BOLD);
    }
    if cell.italic() {
        s = s.add_modifier(Modifier::ITALIC);
    }
    if cell.underline() {
        s = s.add_modifier(Modifier::UNDERLINED);
    }
    if cell.inverse() {
        s = s.add_modifier(Modifier::REVERSED);
    }
    s
}

fn color(c: vt100::Color) -> Option<Color> {
    match c {
        vt100::Color::Default => None,
        vt100::Color::Idx(i) => Some(match i {
            0 => Color::Black,
            1 => Color::Red,
            2 => Color::Green,
            3 => Color::Yellow,
            4 => Color::Blue,
            5 => Color::Magenta,
            6 => Color::Cyan,
            7 => Color::Gray,
            8 => Color::DarkGray,
            9 => Color::LightRed,
            10 => Color::LightGreen,
            11 => Color::LightYellow,
            12 => Color::LightBlue,
            13 => Color::LightMagenta,
            14 => Color::LightCyan,
            15 => Color::White,
            n => Color::Indexed(n),
        }),
        vt100::Color::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
    }
}

/// Bytes a terminal would send for this key (xterm conventions).
pub fn key_bytes(ev: &KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let m = ev.modifiers;
    let mod_code = 1
        + (m.contains(KeyModifiers::SHIFT) as u8)
        + 2 * (m.contains(KeyModifiers::ALT) as u8)
        + 4 * (m.contains(KeyModifiers::CONTROL) as u8);
    let csi = |final_: char| -> Vec<u8> {
        if mod_code == 1 {
            if app_cursor { format!("\x1bO{final_}") } else { format!("\x1b[{final_}") }.into_bytes()
        } else {
            format!("\x1b[1;{mod_code}{final_}").into_bytes()
        }
    };
    let tilde = |n: u8| -> Vec<u8> { if mod_code == 1 { format!("\x1b[{n}~") } else { format!("\x1b[{n};{mod_code}~") }.into_bytes() };
    let alt = m.contains(KeyModifiers::ALT);
    let with_alt = |mut b: Vec<u8>| {
        if alt {
            b.insert(0, 0x1b);
        }
        b
    };
    Some(match ev.code {
        KeyCode::Char(c) => {
            let mut out = vec![];
            if alt {
                out.push(0x1b);
            }
            if m.contains(KeyModifiers::CONTROL) {
                let l = c.to_ascii_lowercase();
                match l {
                    'a'..='z' => out.push(l as u8 - b'a' + 1),
                    ' ' | '@' | '2' => out.push(0),
                    '[' | '3' => out.push(0x1b),
                    '\\' | '4' => out.push(0x1c),
                    ']' | '5' => out.push(0x1d),
                    '^' | '6' => out.push(0x1e),
                    '_' | '/' | '7' => out.push(0x1f),
                    _ => out.extend_from_slice(c.to_string().as_bytes()),
                }
            } else {
                out.extend_from_slice(c.to_string().as_bytes());
            }
            out
        }
        KeyCode::Enter => with_alt(vec![b'\r']),
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace => with_alt(if m.contains(KeyModifiers::CONTROL) { vec![0x08] } else { vec![0x7f] }),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => csi('A'),
        KeyCode::Down => csi('B'),
        KeyCode::Right => csi('C'),
        KeyCode::Left => csi('D'),
        KeyCode::Home => csi('H'),
        KeyCode::End => csi('F'),
        KeyCode::Insert => tilde(2),
        KeyCode::Delete => tilde(3),
        KeyCode::PageUp => tilde(5),
        KeyCode::PageDown => tilde(6),
        KeyCode::F(n @ 1..=4) => {
            let f = (*b"PQRS")[n as usize - 1];
            if mod_code == 1 {
                vec![0x1b, b'O', f]
            } else {
                format!("\x1b[1;{mod_code}{}", f as char).into_bytes()
            }
        }
        KeyCode::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][n as usize - 5]),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode, m: KeyModifiers) -> Vec<u8> {
        key_bytes(&KeyEvent::new(code, m), false).unwrap()
    }

    #[test]
    fn keys() {
        assert_eq!(k(KeyCode::Char('a'), KeyModifiers::NONE), b"a");
        assert_eq!(k(KeyCode::Char('c'), KeyModifiers::CONTROL), [3]);
        assert_eq!(k(KeyCode::Char('x'), KeyModifiers::ALT), b"\x1bx");
        assert_eq!(k(KeyCode::Enter, KeyModifiers::NONE), b"\r");
        assert_eq!(k(KeyCode::Up, KeyModifiers::NONE), b"\x1b[A");
        assert_eq!(k(KeyCode::Up, KeyModifiers::SHIFT), b"\x1b[1;2A");
        assert_eq!(k(KeyCode::PageDown, KeyModifiers::NONE), b"\x1b[6~");
        assert_eq!(k(KeyCode::Char('é'), KeyModifiers::NONE), "é".as_bytes());
        assert_eq!(key_bytes(&KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), true).unwrap(), b"\x1bOA");
    }

    #[test]
    fn queries() {
        assert_eq!(query_at(b"\x1b[6nrest"), Query::Found(4, Q::CursorPos));
        assert_eq!(query_at(b"\x1b[c"), Query::Found(3, Q::PrimaryDa));
        assert_eq!(query_at(b"\x1b["), Query::Incomplete);
        assert_eq!(query_at(b"\x1b[31m"), Query::None);
        assert_eq!(query_at(b"\x1b[?1049h"), Query::None);
    }
}
