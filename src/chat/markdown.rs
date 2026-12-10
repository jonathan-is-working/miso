//! Markdown → ratatui lines (pre-wrapped to a width), for agent replies.
//! Headings, emphasis, inline code, links, nested lists, task lists, block quotes,
//! fenced code, rules and tables (box-drawn, columns shrunk and wrapped to fit).

use crate::theme as th;
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

type Tok = (String, Style);

/// Borders, gutters and other chrome.
fn dim() -> Style {
    Style::default().fg(th::faint())
}
fn code_style() -> Style {
    Style::default().fg(th::session())
}
fn inline_code() -> Style {
    Style::default().fg(th::tone()).bg(th::panel())
}

/// Render `text` for a display `width`. `indent` is prepended to every line; local file
/// links under `root` are shown relative to it.
pub fn render(text: &str, width: usize, indent: &str, root: &str) -> Vec<Line<'static>> {
    let mut r = Renderer {
        width: width.max(20),
        indent: indent.to_string(),
        root: root.trim_end_matches('/').to_string(),
        out: vec![],
        buf: vec![],
        styles: vec![],
        quote: 0,
        lists: vec![],
        marker: None,
        heading: None,
        code: None,
        table: None,
        link: None,
        pending_blank: false,
    };
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for ev in Parser::new_ext(text, opts) {
        r.event(ev);
    }
    r.flush();
    if let Some((lang, content)) = r.code.take() {
        r.emit_code(&lang, &content);
    }
    r.out
}

struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Vec<Tok>>>,
    head_rows: usize,
}

struct Renderer {
    width: usize,
    indent: String,
    root: String,
    out: Vec<Line<'static>>,
    buf: Vec<Tok>,
    styles: Vec<Style>,
    quote: usize,
    /// Next number for ordered lists, None for bullets.
    lists: Vec<Option<u64>>,
    marker: Option<String>,
    heading: Option<HeadingLevel>,
    code: Option<(String, String)>,
    table: Option<Table>,
    /// (destination, index in buf where the link text starts)
    link: Option<(String, usize)>,
    pending_blank: bool,
}

impl Renderer {
    fn style(&self) -> Style {
        self.styles.iter().fold(Style::default(), |a, s| a.patch(*s))
    }

    fn push(&mut self, s: &str, style: Style) {
        if let Some(t) = &mut self.table {
            if let Some(cell) = t.rows.last_mut().and_then(|r| r.last_mut()) {
                cell.push((s.to_string(), style));
            }
        } else if let Some((_, c)) = &mut self.code {
            c.push_str(s);
        } else {
            self.buf.push((s.to_string(), style));
        }
    }

    fn block_start(&mut self) {
        if self.pending_blank && !self.out.is_empty() {
            self.out.push(Line::raw(""));
        }
        self.pending_blank = false;
    }

    /// Line prefix (indent, quote bars, list indentation/marker) and its width.
    fn prefix(&self, first: bool) -> (Vec<Span<'static>>, usize) {
        let mut spans = vec![Span::raw(self.indent.clone())];
        let mut w = self.indent.width();
        for _ in 0..self.quote {
            spans.push(Span::styled("│ ", Style::default().fg(th::tone())));
            w += 2;
        }
        if !self.lists.is_empty() {
            let depth = self.lists.len();
            let pad = "  ".repeat(depth - 1);
            w += pad.width();
            spans.push(Span::raw(pad));
            let m = self.marker.clone().unwrap_or_default();
            let mw = m.width().max(2);
            if first && !m.is_empty() {
                spans.push(Span::styled(m, Style::default().fg(th::accent())));
            } else {
                spans.push(Span::raw(" ".repeat(mw)));
            }
            w += mw;
        }
        (spans, w)
    }

    fn flush(&mut self) {
        if self.buf.iter().all(|(s, _)| s.trim().is_empty()) && self.marker.is_none() {
            self.buf.clear();
            return;
        }
        let mut toks = std::mem::take(&mut self.buf);
        if let Some(level) = self.heading {
            let hs = match level {
                HeadingLevel::H1 => Style::default().fg(th::accent()).add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                HeadingLevel::H2 => Style::default().fg(th::accent()).add_modifier(Modifier::BOLD),
                _ => Style::default().fg(th::text()).add_modifier(Modifier::BOLD),
            };
            for t in &mut toks {
                t.1 = hs.patch(t.1);
            }
        }
        let (p1, w1) = self.prefix(true);
        let (p2, w2) = self.prefix(false);
        let lines = wrap_toks(&toks, self.width.saturating_sub(w1).max(8), self.width.saturating_sub(w2).max(8));
        for (i, l) in lines.into_iter().enumerate() {
            let mut spans = if i == 0 { p1.clone() } else { p2.clone() };
            spans.extend(l.into_iter().map(|(s, st)| Span::styled(s, st)));
            self.out.push(Line::from(spans));
        }
        self.marker = None;
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::Start(tag) => match tag {
                Tag::Paragraph => self.block_start(),
                Tag::Heading { level, .. } => {
                    self.flush();
                    self.block_start();
                    self.heading = Some(level);
                }
                Tag::BlockQuote(_) => {
                    self.flush();
                    self.block_start();
                    self.quote += 1;
                }
                Tag::CodeBlock(kind) => {
                    self.flush();
                    self.block_start();
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => l.split_whitespace().next().unwrap_or("").to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    self.code = Some((lang, String::new()));
                }
                Tag::List(start) => {
                    self.flush();
                    if self.lists.is_empty() {
                        self.block_start();
                    }
                    self.lists.push(start);
                }
                Tag::Item => {
                    self.flush();
                    let depth = self.lists.len();
                    let m = match self.lists.last_mut() {
                        Some(Some(n)) => {
                            let m = format!("{n}. ");
                            *n += 1;
                            m
                        }
                        _ => ["• ", "◦ ", "▪ "][(depth.max(1) - 1) % 3].to_string(),
                    };
                    self.marker = Some(m);
                }
                Tag::Table(aligns) => {
                    self.flush();
                    self.block_start();
                    self.table = Some(Table { aligns, rows: vec![], head_rows: 0 });
                }
                Tag::TableHead | Tag::TableRow => {
                    if let Some(t) = &mut self.table {
                        t.rows.push(vec![]);
                    }
                }
                Tag::TableCell => {
                    if let Some(r) = self.table.as_mut().and_then(|t| t.rows.last_mut()) {
                        r.push(vec![]);
                    }
                }
                Tag::Emphasis => self.styles.push(Style::default().add_modifier(Modifier::ITALIC)),
                Tag::Strong => self.styles.push(Style::default().add_modifier(Modifier::BOLD)),
                Tag::Strikethrough => self.styles.push(Style::default().add_modifier(Modifier::CROSSED_OUT)),
                Tag::Link { dest_url, .. } => {
                    self.styles.push(Style::default().fg(th::concept()).add_modifier(Modifier::UNDERLINED));
                    self.link = Some((dest_url.to_string(), self.buf.len()));
                }
                Tag::Image { dest_url, .. } => self.push(&format!("[image {}] ", self.short_url(&dest_url)), dim()),
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => {
                    self.flush();
                    if self.lists.is_empty() {
                        self.pending_blank = true;
                    }
                }
                TagEnd::Heading(_) => {
                    self.flush();
                    self.heading = None;
                    self.pending_blank = true;
                }
                TagEnd::BlockQuote(_) => {
                    self.flush();
                    self.quote = self.quote.saturating_sub(1);
                    self.pending_blank = true;
                }
                TagEnd::CodeBlock => {
                    if let Some((lang, content)) = self.code.take() {
                        self.emit_code(&lang, &content);
                    }
                    self.pending_blank = true;
                }
                TagEnd::List(_) => {
                    self.flush();
                    self.lists.pop();
                    if self.lists.is_empty() {
                        self.pending_blank = true;
                    }
                }
                TagEnd::Item => self.flush(),
                TagEnd::TableHead => {
                    if let Some(t) = &mut self.table {
                        t.head_rows = t.rows.len();
                    }
                }
                TagEnd::Table => {
                    if let Some(t) = self.table.take() {
                        self.emit_table(t);
                    }
                    self.pending_blank = true;
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                    self.styles.pop();
                }
                TagEnd::Link => {
                    self.styles.pop();
                    if let Some((url, start)) = self.link.take() {
                        // a link text that is itself a path under the project is shown relative
                        if !self.root.is_empty() {
                            let prefix = format!("{}/", self.root);
                            for t in self.buf.iter_mut().skip(start) {
                                if t.0.contains(&prefix) {
                                    t.0 = t.0.replace(&format!("file://{prefix}"), "").replace(&prefix, "");
                                }
                            }
                        }
                        let text: String = self.buf.get(start..).unwrap_or(&[]).iter().map(|t| t.0.as_str()).collect();
                        let shown = self.short_url(&url);
                        if !url.starts_with('#') && !shown.is_empty() && shown != text.trim() && self.table.is_none() {
                            self.push(&format!(" ‹{shown}›"), dim());
                        }
                    }
                }
                _ => {}
            },
            Event::Text(t) => {
                let st = self.style();
                self.push(&t, st);
            }
            Event::Code(t) => {
                let st = self.style().patch(inline_code());
                self.push(&t, st);
            }
            Event::SoftBreak => {
                let st = self.style();
                self.push(" ", st);
            }
            Event::HardBreak => self.push("\n", Style::default()),
            Event::Rule => {
                self.flush();
                self.block_start();
                let (mut p, w) = self.prefix(false);
                p.push(Span::styled("─".repeat(self.width.saturating_sub(w).min(80)), dim()));
                self.out.push(Line::from(p));
                self.pending_blank = true;
            }
            Event::TaskListMarker(done) => {
                self.marker = None;
                self.push(if done { "✔ " } else { "□ " }, Style::default().fg(th::accent()));
                if self.lists.last().is_some() {
                    self.marker = Some("  ".into());
                }
            }
            Event::Html(h) | Event::InlineHtml(h) => self.push(&h, dim()),
            _ => {}
        }
    }

    fn short_url(&self, url: &str) -> String {
        let u = url.strip_prefix("file://").unwrap_or(url);
        if !self.root.is_empty() {
            if let Some(rest) = u.strip_prefix(&format!("{}/", self.root)) {
                return rest.to_string();
            }
        }
        u.to_string()
    }

    /// A code block: just its lines, in the code colour, with no frame or gutter, so that a
    /// command selected in the terminal is copied as it is.
    fn emit_code(&mut self, _lang: &str, content: &str) {
        let (p, w) = self.prefix(false);
        let inner = self.width.saturating_sub(w).max(8);
        let content = content.strip_suffix('\n').unwrap_or(content).replace('\t', "    ");
        for raw in content.split('\n') {
            for chunk in hard_wrap(raw, inner) {
                let mut l = p.clone();
                l.push(Span::styled(chunk, code_style()));
                self.out.push(Line::from(l));
            }
        }
    }

    fn emit_table(&mut self, t: Table) {
        let ncols = t.rows.iter().map(|r| r.len()).max().unwrap_or(0);
        if ncols == 0 {
            return;
        }
        let cell_w = |c: &Vec<Tok>| c.iter().map(|(s, _)| s.width()).sum::<usize>();
        let mut widths = vec![1usize; ncols];
        for r in &t.rows {
            for (i, c) in r.iter().enumerate() {
                widths[i] = widths[i].max(cell_w(c));
            }
        }
        let (p, pw) = self.prefix(false);
        let avail = self.width.saturating_sub(pw + 3 * ncols + 1);
        while widths.iter().sum::<usize>() > avail {
            let (i, &m) = widths.iter().enumerate().max_by_key(|(_, w)| **w).expect("ncols > 0");
            if m <= 6 {
                break;
            }
            widths[i] -= 1;
        }
        let border = |l: &str, m: &str, r: &str| {
            let mut s = l.to_string();
            for (i, w) in widths.iter().enumerate() {
                s.push_str(&"─".repeat(w + 2));
                s.push_str(if i + 1 == ncols { r } else { m });
            }
            s
        };
        let push_border = |out: &mut Vec<Line<'static>>, s: String| {
            let mut l = p.clone();
            l.push(Span::styled(s, dim()));
            out.push(Line::from(l));
        };
        push_border(&mut self.out, border("┌", "┬", "┐"));
        for (ri, row) in t.rows.iter().enumerate() {
            let head = ri < t.head_rows;
            let cells: Vec<Vec<Vec<Tok>>> = (0..ncols)
                .map(|i| {
                    let mut c = row.get(i).cloned().unwrap_or_default();
                    if head {
                        for tok in &mut c {
                            tok.1 = tok.1.add_modifier(Modifier::BOLD);
                        }
                    }
                    wrap_toks(&c, widths[i], widths[i])
                })
                .collect();
            let height = cells.iter().map(|c| c.len()).max().unwrap_or(1);
            for li in 0..height {
                let mut l = p.clone();
                l.push(Span::styled("│", dim()));
                for (i, c) in cells.iter().enumerate() {
                    let toks = c.get(li).cloned().unwrap_or_default();
                    let used: usize = toks.iter().map(|(s, _)| s.width()).sum();
                    let free = widths[i].saturating_sub(used);
                    let (lp, rp) = match t.aligns.get(i) {
                        Some(Alignment::Right) => (free, 0),
                        Some(Alignment::Center) => (free / 2, free - free / 2),
                        _ => (0, free),
                    };
                    l.push(Span::raw(" ".repeat(lp + 1)));
                    l.extend(toks.into_iter().map(|(s, st)| Span::styled(s, st)));
                    l.push(Span::raw(" ".repeat(rp + 1)));
                    l.push(Span::styled("│", dim()));
                }
                self.out.push(Line::from(l));
            }
            if head && ri + 1 == t.head_rows {
                push_border(&mut self.out, border("├", "┼", "┤"));
            }
        }
        push_border(&mut self.out, border("└", "┴", "┘"));
    }
}

fn hard_wrap(s: &str, w: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut x = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if x + cw > w {
            out.push(String::new());
            x = 0;
        }
        out.last_mut().expect("non-empty").push(ch);
        x += cw;
    }
    out
}

/// Greedy word wrap of styled tokens; `\n` forces a break; over-long words are cut.
pub fn wrap_toks(toks: &[Tok], first_w: usize, rest_w: usize) -> Vec<Vec<Tok>> {
    // split into words (with their style) and spaces
    let mut pieces: Vec<(String, Style, bool)> = vec![]; // (text, style, is_space)
    for (s, st) in toks {
        let mut cur = String::new();
        let mut cur_space = false;
        for ch in s.chars() {
            if ch == '\n' {
                if !cur.is_empty() {
                    pieces.push((std::mem::take(&mut cur), *st, cur_space));
                }
                pieces.push(("\n".into(), *st, false));
                continue;
            }
            let sp = ch == ' ';
            if !cur.is_empty() && sp != cur_space {
                pieces.push((std::mem::take(&mut cur), *st, cur_space));
            }
            cur_space = sp;
            cur.push(ch);
        }
        if !cur.is_empty() {
            pieces.push((cur, *st, cur_space));
        }
    }
    let mut lines: Vec<Vec<Tok>> = vec![vec![]];
    let mut x = 0;
    let limit = |n: usize| if n == 0 { first_w } else { rest_w };
    // glue consecutive non-space pieces (a word split across styles stays together)
    let mut i = 0;
    while i < pieces.len() {
        let (ref text, st, space) = pieces[i];
        if text == "\n" {
            lines.push(vec![]);
            x = 0;
            i += 1;
            continue;
        }
        if space {
            if x > 0 {
                x += text.width();
                lines.last_mut().expect("line").push((text.clone(), st));
            }
            i += 1;
            continue;
        }
        let mut word: Vec<Tok> = vec![];
        let mut ww = 0;
        while i < pieces.len() && !pieces[i].2 && pieces[i].0 != "\n" {
            ww += pieces[i].0.width();
            word.push((pieces[i].0.clone(), pieces[i].1));
            i += 1;
        }
        let w = limit(lines.len() - 1);
        if x + ww > w && x > 0 {
            // drop trailing spaces before breaking
            if let Some(l) = lines.last_mut() {
                while l.last().is_some_and(|(s, _)| s.trim().is_empty()) {
                    l.pop();
                }
            }
            lines.push(vec![]);
            x = 0;
        }
        let w = limit(lines.len() - 1);
        if ww > w {
            for (s, st) in word {
                for ch in s.chars() {
                    let cw = ch.width().unwrap_or(0);
                    if x + cw > limit(lines.len() - 1) {
                        lines.push(vec![]);
                        x = 0;
                    }
                    let l = lines.last_mut().expect("line");
                    match l.last_mut() {
                        Some((t, s2)) if *s2 == st => t.push(ch),
                        _ => l.push((ch.to_string(), st)),
                    }
                    x += cw;
                }
            }
        } else {
            lines.last_mut().expect("line").extend(word);
            x += ww;
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    #[test]
    fn renders_blocks() {
        let md = "# Title\n\nSome **bold** and `code`.\n\n- one\n- two\n  1. a\n  2. b\n\n```rust\nfn main() {}\n```\n\n> quoted\n";
        let out = plain(&render(md, 60, "  ", ""));
        assert_eq!(
            out,
            [
                "  Title",
                "",
                "  Some bold and code.",
                "",
                "  • one",
                "  • two",
                "    1. a",
                "    2. b",
                "",
                "  fn main() {}",
                "",
                "  │ quoted",
            ]
        );
    }

    #[test]
    fn renders_table_fitted() {
        let md = "| Layer | Choice |\n|---|---|\n| Language | Rust 2021 |\n| TUI | ratatui |\n";
        let out = plain(&render(md, 60, "", ""));
        assert_eq!(
            out,
            [
                "┌──────────┬───────────┐",
                "│ Layer    │ Choice    │",
                "├──────────┼───────────┤",
                "│ Language │ Rust 2021 │",
                "│ TUI      │ ratatui   │",
                "└──────────┴───────────┘",
            ]
        );
        // narrow: columns shrink and cells wrap, never wider than the width
        let md = "| a | b |\n|---|---|\n| a text long enough to overflow | another long text here |\n";
        for l in render(md, 30, "", "") {
            assert!(l.width() <= 30, "{l:?}");
        }
    }

    #[test]
    fn links_and_wrap() {
        let out = plain(&render("See [fib.py](file:///p/fib.py) and [doc](https://x.y).", 80, "", "/p"));
        assert_eq!(out, ["See fib.py and doc ‹https://x.y›."]);
        let out = plain(&render("[/p/.sr/a.md](file:///p/.sr/a.md)", 80, "", "/p"));
        assert_eq!(out, [".sr/a.md"]);
        let toks = vec![("one two ".to_string(), Style::default()), ("three".to_string(), Style::default())];
        let l = wrap_toks(&toks, 7, 7);
        assert_eq!(l.len(), 2);
    }
}
