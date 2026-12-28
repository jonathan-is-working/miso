//! The full-screen viewer: loading a path into a `Content`, keys, drawing, image placement.

use super::csv::{self, Table};
use super::kind::{self, Kind};
use super::kitty::{self, Fit, Placement};
use super::md;
use super::pdf::{self, Scale, Tools};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use std::io::Write;
use std::path::{Path, PathBuf};

const PDF_DPI: u32 = 150;
const MAX_TEXT_BYTES: u64 = 32 << 20;

pub struct ImageView {
    png: PathBuf,
    size: (u32, u32),
    /// Set for PDFs: path, key of the cache folder, page count and current page.
    pdf: Option<PdfDoc>,
    note: String,
    /// The frames of an animated GIF (PNG, delay in ms); the first one is `png`.
    frames: Vec<(PathBuf, u32)>,
}

pub struct PdfDoc {
    path: PathBuf,
    cache: PathBuf,
    pages: u32,
    page: u32,
    /// The text of every page, read on the first search.
    texts: Option<Vec<String>>,
}

pub enum Content {
    /// Lines already styled; `plain` is what search reads (and what a pipe gets).
    Lines {
        lines: Vec<Line<'static>>,
        plain: Vec<String>,
        md_src: Option<(String, usize)>,
    },
    Table(Table),
    Dir(Vec<(String, bool)>),
    Image(ImageView),
    Notice(String),
}

pub struct Loaded {
    pub content: Content,
    /// 1-based line to bring into view.
    pub focus: Option<usize>,
}

pub fn load(path: &Path, at: Option<usize>, tools: &Tools, cache_root: &Path, width: usize) -> Result<Loaded, String> {
    let md = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let k = kind::detect(path);
    let focus = at;
    let content = match k {
        Kind::Dir => {
            let mut v: Vec<(String, bool)> = std::fs::read_dir(path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .filter_map(|e| e.ok())
                .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path().is_dir()))
                .collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.to_lowercase().cmp(&b.0.to_lowercase())));
            Content::Dir(v)
        }
        Kind::Pdf => {
            let pages = pdf::page_count(tools, path)?;
            if pages == 0 {
                return Err(format!("{} has no pages", path.display()));
            }
            let cache = cache_root.join(pdf::cache_key(path)?);
            let page = at.map_or(1, |p| u32::try_from(p).unwrap_or(u32::MAX)).clamp(1, pages);
            let mut d = PdfDoc { path: path.to_path_buf(), cache, pages, page, texts: None };
            let (png, size) = pdf_page(tools, &mut d, page)?;
            Content::Image(ImageView { png, size, pdf: Some(d), note: String::new(), frames: vec![] })
        }
        Kind::Png | Kind::Image => {
            let is_gif = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"));
            let frames = if is_gif { pdf::gif_frames(tools, path, &cache_root.join("images")).unwrap_or_default() } else { vec![] };
            let (png, note) = if k == Kind::Png {
                (path.to_path_buf(), String::new())
            } else if let Some((first, _)) = frames.first() {
                (first.clone(), format!("animated GIF, {} frames", frames.len()))
            } else {
                let note = if is_gif { "first frame of the GIF".into() } else { String::new() };
                (pdf::convert_image(tools, path, &cache_root.join("images"))?, note)
            };
            let size = kitty::png_size(&png).ok_or_else(|| format!("{} is not a readable PNG", png.display()))?;
            Content::Image(ImageView { png, size, pdf: None, note, frames })
        }
        Kind::Binary => Content::Notice(format!("{} is a binary file ({} bytes)", path.display(), md.len())),
        _ if md.len() > MAX_TEXT_BYTES => Content::Notice(format!("{} is too large to view ({} bytes)", path.display(), md.len())),
        Kind::Markdown | Kind::Csv(_) | Kind::Text => {
            let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let src = String::from_utf8_lossy(&bytes).into_owned();
            match k {
                Kind::Markdown => {
                    let r = md::render(&src, width);
                    Content::Lines { lines: r.lines, plain: r.plain, md_src: Some((src, width)) }
                }
                Kind::Csv(d) => Content::Table(Table::new(csv::parse(&src, d))),
                _ => text_lines(&src),
            }
        }
    };
    Ok(Loaded { content, focus })
}

fn text_lines(src: &str) -> Content {
    let plain: Vec<String> = src.lines().map(|l| l.replace('\t', "    ")).collect();
    let g = plain.len().to_string().len();
    let lines = plain
        .iter()
        .enumerate()
        .map(|(i, l)| Line::from(vec![Span::styled(format!("{:>g$} │ ", i + 1), Style::new().fg(Color::DarkGray)), Span::raw(l.clone())]))
        .collect();
    Content::Lines { lines, plain, md_src: None }
}

fn pdf_page(tools: &Tools, d: &mut PdfDoc, page: u32) -> Result<(PathBuf, (u32, u32)), String> {
    let out = d.cache.join(format!("p{page}-r{PDF_DPI}.png"));
    pdf::render_page(tools, &d.path, page, Scale::Dpi(PDF_DPI), &out)?;
    let size = kitty::png_size(&out).ok_or("pdftoppm wrote no readable PNG")?;
    d.page = page;
    Ok((out, size))
}

/// What a pipe (or a terminal without graphics) gets instead of the full-screen viewer.
pub fn dump(c: &Content, path: &Path) -> String {
    match c {
        Content::Lines { plain, .. } => plain.join("\n"),
        Content::Table(t) => (0..t.rows.len())
            .map(|r| t.line(r, 0, t.gutter()).spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n"),
        Content::Dir(v) => v.iter().map(|(n, d)| if *d { format!("{n}/") } else { n.clone() }).collect::<Vec<_>>().join("\n"),
        Content::Image(i) => match &i.pdf {
            Some(p) => format!("{}: PDF, {} pages (page {} at {})", path.display(), p.pages, p.page, i.png.display()),
            None => format!("{}: image {}x{} at {}", path.display(), i.size.0, i.size.1, i.png.display()),
        },
        Content::Notice(s) => s.clone(),
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Input {
    None,
    Search,
    Cmd,
}

#[derive(PartialEq, Eq, Debug)]
pub enum Flow {
    Continue,
    Quit,
}

pub struct App {
    path: PathBuf,
    content: Content,
    tools: Tools,
    cache_root: PathBuf,
    back: Vec<PathBuf>,
    top: usize,
    left: usize,
    sel: usize,
    fit: Fit,
    img_scroll: u32,
    input: Input,
    buf: String,
    query: String,
    msg: String,
    focus: Option<usize>,
    mark: Option<usize>,
    h: usize,
    w: usize,
    want: Option<(PathBuf, Placement, Rect)>,
    placed: Option<(PathBuf, Placement, Rect)>,
    pending_out: String,
}

impl App {
    pub fn new(path: PathBuf, l: Loaded, tools: Tools, cache_root: PathBuf, size: (u16, u16)) -> App {
        App {
            mark: l.focus,
            focus: l.focus,
            path,
            content: l.content,
            tools,
            cache_root,
            back: vec![],
            top: 0,
            left: 0,
            sel: 0,
            fit: Fit::Page,
            img_scroll: 0,
            input: Input::None,
            buf: String::new(),
            query: String::new(),
            msg: String::new(),
            h: size.1.saturating_sub(1) as usize,
            w: size.0 as usize,
            want: None,
            placed: None,
            pending_out: String::new(),
        }
    }

    fn len(&self) -> usize {
        match &self.content {
            Content::Lines { lines, .. } => lines.len(),
            Content::Table(t) => t.rows.len(),
            Content::Dir(v) => v.len(),
            Content::Image(_) | Content::Notice(_) => 0,
        }
    }

    fn plain_of(&self, i: usize) -> String {
        match &self.content {
            Content::Lines { plain, .. } => plain[i].clone(),
            Content::Table(t) => t.row_text(i),
            _ => String::new(),
        }
    }

    fn matches(&self) -> Vec<usize> {
        if self.query.is_empty() {
            return vec![];
        }
        let q = self.query.to_lowercase();
        (0..self.len()).filter(|&i| self.plain_of(i).to_lowercase().contains(&q)).collect()
    }

    fn goto_line(&mut self, n: usize) {
        let n = n.clamp(1, self.len().max(1));
        self.sel = n - 1;
        self.top = n - 1;
        self.mark = Some(n);
    }

    fn open(&mut self, path: PathBuf, push: bool) {
        match load(&path, None, &self.tools, &self.cache_root, self.w.saturating_sub(2)) {
            Ok(l) => {
                if push {
                    self.back.push(std::mem::replace(&mut self.path, path));
                } else {
                    self.path = path;
                }
                self.content = l.content;
                self.top = 0;
                self.left = 0;
                self.sel = 0;
                self.img_scroll = 0;
                self.mark = None;
                self.query.clear();
                self.msg.clear();
            }
            Err(e) => self.msg = e,
        }
    }

    fn set_page(&mut self, page: i64, scroll_to_bottom: bool) {
        let Content::Image(iv) = &mut self.content else { return };
        let Some(d) = &mut iv.pdf else { return };
        let page = page.clamp(1, d.pages.max(1) as i64) as u32;
        if page == d.page {
            return;
        }
        match pdf_page(&self.tools, d, page) {
            Ok((png, size)) => {
                iv.png = png;
                iv.size = size;
                self.img_scroll = if scroll_to_bottom { u32::MAX } else { 0 };
                self.msg.clear();
            }
            Err(e) => self.msg = e,
        }
    }

    fn page(&self) -> Option<(u32, u32)> {
        match &self.content {
            Content::Image(ImageView { pdf: Some(d), .. }) => Some((d.page, d.pages)),
            _ => None,
        }
    }

    /// Vertical step: a line, a row of an image, or a page.
    fn step(&mut self, dir: i64, big: bool) {
        match &self.content {
            Content::Image(iv) => {
                let (cw, ch) = kitty::cell_px();
                let area = (self.w as u16, self.h as u16);
                let pl = kitty::fit(iv.size, area, (cw, ch), self.fit, u32::MAX);
                let scrollable = pl.max_scroll > 0;
                let cur = self.img_scroll.min(pl.max_scroll);
                if big || !scrollable {
                    if let Some((p, _)) = self.page() {
                        self.set_page(p as i64 + dir, dir < 0 && scrollable);
                    }
                    return;
                }
                let px = (ch as f64 * iv.size.0 as f64 * 3.0 / (area.0 as f64 * cw as f64)) as u32;
                let next = cur as i64 + dir * px.max(1) as i64;
                if next < 0 {
                    self.set_page(self.page().map_or(1, |p| p.0 as i64) - 1, true);
                } else if next > pl.max_scroll as i64 {
                    let before = self.page().map(|p| p.0);
                    self.set_page(self.page().map_or(1, |p| p.0 as i64) + 1, false);
                    if self.page().map(|p| p.0) == before {
                        self.img_scroll = pl.max_scroll;
                    }
                } else {
                    self.img_scroll = next as u32;
                }
            }
            Content::Dir(_) => self.sel = (self.sel as i64 + dir).clamp(0, self.len().max(1) as i64 - 1) as usize,
            _ => {
                let d = if big { self.h.saturating_sub(1).max(1) as i64 } else { 1 };
                self.top = (self.top as i64 + dir * d).max(0) as usize;
            }
        }
    }

    /// The pages of the PDF whose text has the query (reads the text of each page once).
    fn pdf_matches(&mut self) -> Result<Vec<u32>, String> {
        let Content::Image(ImageView { pdf: Some(d), .. }) = &mut self.content else { return Ok(vec![]) };
        if d.texts.is_none() {
            let texts = (1..=d.pages).map(|p| pdf::page_text(&self.tools, &d.path, p)).collect::<Result<Vec<_>, _>>()?;
            d.texts = Some(texts);
        }
        let q = self.query.to_lowercase();
        let texts = d.texts.as_deref().unwrap_or(&[]);
        Ok(if q.is_empty() { vec![] } else { (1..=d.pages).filter(|&p| texts[p as usize - 1].to_lowercase().contains(&q)).collect() })
    }

    /// `/` then `n` / `N` on a PDF: from page to page with a match.
    fn jump_to_pdf_match(&mut self, forward: bool, include_here: bool) {
        let here = self.page().map_or(1, |p| p.0);
        let m = match self.pdf_matches() {
            Ok(m) => m,
            Err(e) => return self.msg = e,
        };
        if m.is_empty() {
            return self.msg = format!("no match for \"{}\"", self.query);
        }
        let target = if forward {
            m.iter().find(|&&p| p > here || include_here && p == here).or(m.first())
        } else {
            m.iter().rev().find(|&&p| p < here).or(m.last())
        };
        if let Some(&p) = target {
            self.set_page(p as i64, false);
            self.msg = format!("match {}/{} · page {p}", m.iter().position(|&x| x == p).unwrap_or(0) + 1, m.len());
        }
    }

    fn jump_to_match(&mut self, forward: bool) {
        if self.page().is_some() {
            return self.jump_to_pdf_match(forward, false);
        }
        let m = self.matches();
        if m.is_empty() {
            self.msg = format!("no match for \"{}\"", self.query);
            return;
        }
        let here = self.top;
        let target = if forward { m.iter().find(|&&i| i > here).or(m.first()) } else { m.iter().rev().find(|&&i| i < here).or(m.last()) };
        if let Some(&i) = target {
            self.goto_line(i + 1);
            self.msg = format!("match {}/{}", m.iter().position(|&x| x == i).unwrap_or(0) + 1, m.len());
        }
    }

    fn run_input(&mut self) {
        let text = std::mem::take(&mut self.buf);
        match self.input {
            Input::Search => {
                self.query = text;
                if self.page().is_some() {
                    if !self.query.is_empty() {
                        self.jump_to_pdf_match(true, true);
                    }
                } else if !self.query.is_empty() {
                    let m = self.matches();
                    match m.iter().find(|&&i| i >= self.top).or(m.first()) {
                        Some(&i) => {
                            self.goto_line(i + 1);
                            self.msg = format!("{} matches", m.len());
                        }
                        None => self.msg = format!("no match for \"{}\"", self.query),
                    }
                }
            }
            Input::Cmd => match text.trim().parse::<usize>() {
                Ok(n) => match self.page() {
                    Some(_) => self.set_page(n as i64, false),
                    None => self.goto_line(n),
                },
                Err(_) => self.msg = format!("not a number: {text}"),
            },
            Input::None => {}
        }
        self.input = Input::None;
    }

    pub fn key(&mut self, k: KeyEvent) -> Flow {
        if k.kind == KeyEventKind::Release {
            return Flow::Continue;
        }
        if self.input != Input::None {
            match k.code {
                KeyCode::Esc => {
                    self.input = Input::None;
                    self.buf.clear();
                }
                KeyCode::Enter => self.run_input(),
                KeyCode::Backspace => {
                    if self.buf.pop().is_none() {
                        self.input = Input::None;
                    }
                }
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => self.buf.push(c),
                _ => {}
            }
            return Flow::Continue;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let is_text = matches!(self.content, Content::Lines { .. } | Content::Table(_)) || self.page().is_some();
        let last = self.len().max(1);
        self.msg.clear();
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => return Flow::Quit,
            KeyCode::Char('c') if ctrl => return Flow::Quit,
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Enter if !matches!(self.content, Content::Dir(_)) => self.step(1, false),
            KeyCode::Char('k') | KeyCode::Up => self.step(-1, false),
            KeyCode::Char('j') | KeyCode::Down => self.step(1, false),
            KeyCode::PageDown | KeyCode::Char(' ') | KeyCode::Char('f') if !ctrl || k.code == KeyCode::PageDown => self.step(1, true),
            KeyCode::Char('f') if ctrl => self.step(1, true),
            KeyCode::PageUp | KeyCode::Char('b') => self.step(-1, true),
            KeyCode::Char('d') if ctrl => {
                for _ in 0..2 {
                    self.step(1, true)
                }
                self.top = self.top.saturating_sub(self.h / 2);
            }
            KeyCode::Char('u') if ctrl => self.top = self.top.saturating_sub(self.h / 2),
            KeyCode::Char('g') | KeyCode::Home => match self.page() {
                Some(_) => self.set_page(1, false),
                None => {
                    self.top = 0;
                    self.sel = 0;
                    self.img_scroll = 0;
                }
            },
            KeyCode::Char('G') | KeyCode::End => match self.page() {
                Some((_, n)) => self.set_page(n as i64, false),
                None => {
                    self.top = last;
                    self.sel = last - 1;
                    self.img_scroll = u32::MAX;
                }
            },
            KeyCode::Char('l') | KeyCode::Right => self.left += if matches!(self.content, Content::Table(_)) { 1 } else { 8 },
            KeyCode::Char('h') | KeyCode::Left if self.left > 0 => {
                self.left = self.left.saturating_sub(if matches!(self.content, Content::Table(_)) { 1 } else { 8 })
            }
            KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace if matches!(self.content, Content::Dir(_)) => self.leave_dir(),
            KeyCode::Enter | KeyCode::Char('o') => {
                if let Content::Dir(v) = &self.content {
                    if let Some((n, _)) = v.get(self.sel) {
                        let p = self.path.join(n);
                        self.open(p, true);
                    }
                }
            }
            KeyCode::Char('+') | KeyCode::Char('=') => self.fit = Fit::Width,
            KeyCode::Char('-') | KeyCode::Char('_') => {
                self.fit = Fit::Page;
                self.img_scroll = 0;
            }
            KeyCode::Char('z') => self.fit = if self.fit == Fit::Page { Fit::Width } else { Fit::Page },
            KeyCode::Char(':') => {
                self.input = Input::Cmd;
                self.buf.clear();
            }
            KeyCode::Char('/') if is_text => {
                self.input = Input::Search;
                self.buf.clear();
            }
            KeyCode::Char('n') if is_text => self.jump_to_match(true),
            KeyCode::Char('N') if is_text => self.jump_to_match(false),
            KeyCode::Char('y') => {
                self.pending_out += &kitty::clipboard(&self.path.display().to_string());
                self.msg = "path copied".into();
            }
            _ => {}
        }
        Flow::Continue
    }

    fn leave_dir(&mut self) {
        if let Some(p) = self.back.pop() {
            self.open(p, false);
        } else if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let parent = parent.to_path_buf();
            self.open(parent, false);
        }
    }

    pub fn draw(&mut self, f: &mut Frame) {
        let full = f.area();
        self.w = full.width as usize;
        self.h = full.height.saturating_sub(1) as usize;
        let body = Rect { height: full.height.saturating_sub(1), ..full };
        let bar = Rect { y: full.y + full.height.saturating_sub(1), height: 1.min(full.height), ..full };
        self.want = None;
        if let Some(l) = self.focus.take() {
            self.top = l.saturating_sub(1).saturating_sub(self.h / 3);
        }
        // markdown follows the width
        if let Content::Lines { lines, plain, md_src: Some((src, w)) } = &mut self.content {
            if *w != self.w.saturating_sub(2) && self.w > 4 {
                let r = md::render(src, self.w.saturating_sub(2));
                *lines = r.lines;
                *plain = r.plain;
                *w = self.w.saturating_sub(2);
            }
        }
        let len = self.len();
        let max_top = len.saturating_sub(self.h);
        if !matches!(self.content, Content::Dir(_)) {
            self.top = self.top.min(max_top);
        }
        let q = self.query.to_lowercase();
        let mark = self.mark.map(|m| m - 1);
        let hl = |i: usize, mut line: Line<'static>, plain: &str| {
            if Some(i) == mark {
                line = line.patch_style(Style::new().bg(Color::Rgb(60, 60, 90)));
            } else if !q.is_empty() && plain.to_lowercase().contains(&q) {
                line = line.patch_style(Style::new().bg(Color::Rgb(70, 60, 20)));
            }
            line
        };
        let mut info = String::new();
        match &self.content {
            Content::Lines { lines, plain, .. } => {
                let end = (self.top + self.h).min(len);
                let vis: Vec<Line> = (self.top..end).map(|i| hl(i, lines[i].clone(), &plain[i])).collect();
                f.render_widget(Paragraph::new(vis).scroll((0, self.left as u16)), body);
                info = format!("{}/{}", (self.top + 1).min(len), len);
            }
            Content::Table(t) => {
                let g = t.gutter();
                let col = self.left.min(t.widths.len().saturating_sub(1));
                let mut vis = vec![t.line(0, col, g)];
                if body.height > 1 {
                    vis.push(t.rule(col, g));
                }
                let rows = body.height.saturating_sub(vis.len() as u16) as usize;
                let first = (self.top + 1).max(1);
                let end = (first + rows).min(len);
                vis.extend((first..end.max(first)).map(|i| hl(i, t.line(i, col, g), &t.row_text(i))));
                f.render_widget(Paragraph::new(vis), body);
                info = format!("row {}/{}  col {}/{}", first.min(len.saturating_sub(1)), len.saturating_sub(1), col + 1, t.widths.len());
            }
            Content::Dir(v) => {
                if self.sel < self.top {
                    self.top = self.sel;
                } else if self.sel >= self.top + self.h.max(1) {
                    self.top = self.sel + 1 - self.h.max(1);
                }
                let vis: Vec<Line> = v
                    .iter()
                    .enumerate()
                    .skip(self.top)
                    .take(self.h)
                    .map(|(i, (n, d))| {
                        let (icon, st) = if *d {
                            ("▸ ", Style::new().fg(Color::Rgb(130, 200, 255)).add_modifier(Modifier::BOLD))
                        } else {
                            ("  ", Style::new())
                        };
                        let line = Line::from(Span::styled(format!("{icon}{n}{}", if *d { "/" } else { "" }), st));
                        if i == self.sel {
                            line.patch_style(Style::new().add_modifier(Modifier::REVERSED))
                        } else {
                            line
                        }
                    })
                    .collect();
                f.render_widget(Paragraph::new(vis), body);
                info = format!("{}/{}  enter open · backspace up", (self.sel + 1).min(len), len);
            }
            Content::Image(iv) => {
                f.render_widget(Clear, body);
                let (cw, ch) = kitty::cell_px();
                let pl = kitty::fit(iv.size, (body.width, body.height), (cw, ch), self.fit, self.img_scroll);
                self.img_scroll = self.img_scroll.min(pl.max_scroll);
                let at = Rect { x: body.x + pl.col_off, y: body.y, width: pl.cols, height: pl.rows };
                self.want = Some((iv.png.clone(), pl, at));
                let fit = if self.fit == Fit::Page { "fit page" } else { "fit width" };
                info = match &iv.pdf {
                    Some(d) => format!("page {}/{}  {fit}", d.page, d.pages),
                    None => format!("{}x{}  {fit}  {}", iv.size.0, iv.size.1, iv.note),
                };
            }
            Content::Notice(s) => f.render_widget(Paragraph::new(s.clone()), body),
        }
        let status = match self.input {
            Input::Search => Line::from(format!("/{}", self.buf)),
            Input::Cmd => Line::from(format!(":{}", self.buf)),
            Input::None => {
                let dim = Style::new().fg(Color::Black).bg(Color::Gray);
                let name =
                    self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.path.display().to_string());
                let msg = if self.msg.is_empty() { String::new() } else { format!("  {}", self.msg) };
                Line::from(Span::styled(format!(" {name}  {info}{msg}"), dim)).patch_style(dim)
            }
        };
        f.render_widget(Paragraph::new(status), bar);
        if self.input != Input::None {
            let x = (self.buf.chars().count() as u16 + 1).min(bar.width.saturating_sub(1));
            f.set_cursor_position((bar.x + x, bar.y));
        }
    }

    /// Escape sequences to write after the frame: image (re)placement, clipboard.
    pub fn after_draw(&mut self) -> String {
        let mut out = std::mem::take(&mut self.pending_out);
        if self.want != self.placed {
            if self.placed.is_some() {
                out += &kitty::delete();
            }
            if let Some((png, pl, at)) = &self.want {
                match kitty::place(png, pl, kitty::is_remote()) {
                    Ok(mut seq) => {
                        // an animated GIF: the rest of its frames follow the first, uncropped
                        if let Content::Image(ImageView { frames, .. }) = &self.content {
                            if pl.crop.is_none() && frames.first().is_some_and(|f| &f.0 == png) {
                                seq += &kitty::animate(frames, kitty::is_remote()).unwrap_or_default();
                            }
                        }
                        out += &format!("\x1b7\x1b[{};{}H{seq}\x1b8", at.y + 1, at.x + 1)
                    }
                    Err(e) => self.msg = e.to_string(),
                }
            }
            self.placed = self.want.clone();
        }
        out
    }

    pub fn cleanup(&self) -> String {
        if self.placed.is_some() {
            kitty::delete()
        } else {
            String::new()
        }
    }
}

/// What a panic writes before the terminal is restored: the picture is taken off the screen.
fn panic_cleanup(out: &mut impl Write) {
    let _ = out.write_all(kitty::delete().as_bytes()).and_then(|()| out.flush());
}

/// Chained after `ratatui::init`'s hook (which restores the terminal), so a panic in the viewer
/// leaves neither raw mode nor a placed image behind.
fn install_panic_cleanup() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        panic_cleanup(&mut std::io::stdout().lock());
        previous(info);
    }));
}

pub fn run_tui(path: PathBuf, l: Loaded, tools: Tools, cache_root: PathBuf) -> Result<(), String> {
    let size = ratatui::crossterm::terminal::size().unwrap_or((80, 24));
    let mut app = App::new(path, l, tools, cache_root, size);
    let mut term = ratatui::init();
    install_panic_cleanup();
    let mut result = Ok(());
    loop {
        if let Err(e) = term.draw(|f| app.draw(f)) {
            result = Err(e.to_string());
            break;
        }
        let seq = app.after_draw();
        if !seq.is_empty() {
            let mut o = std::io::stdout().lock();
            let _ = o.write_all(seq.as_bytes()).and_then(|_| o.flush());
        }
        match event::read() {
            Ok(Event::Key(k)) => {
                if app.key(k) == Flow::Quit {
                    break;
                }
            }
            Ok(_) => {}
            Err(e) => {
                result = Err(e.to_string());
                break;
            }
        }
    }
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(app.cleanup().as_bytes()).and_then(|_| o.flush());
    drop(o);
    ratatui::restore();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyEventState;
    use ratatui::Terminal;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent { code: c, modifiers: KeyModifiers::NONE, kind: KeyEventKind::Press, state: KeyEventState::NONE }
    }

    fn app_for(file: &str, body: &str) -> (App, Terminal<TestBackend>) {
        let d = kind::tmp("app");
        let p = d.join(file);
        std::fs::write(&p, body).unwrap();
        let l = load(&p, None, &Tools::default(), &d.join("cache"), 40).unwrap();
        (App::new(p, l, Tools::default(), d.join("cache"), (40, 8)), Terminal::new(TestBackend::new(40, 8)).unwrap())
    }

    fn screen(t: &Terminal<TestBackend>) -> String {
        let b = t.backend().buffer();
        (0..b.area.height)
            .map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn text_scrolls_jumps_and_searches() {
        let body: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        let (mut a, mut t) = app_for("a.txt", &body);
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains(" 1 │ line 1"));
        a.key(key(KeyCode::Char('j')));
        a.key(key(KeyCode::Char('j')));
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).starts_with(" 3 │ line 3"));
        for c in ":20\n".chars() {
            a.key(key(if c == '\n' { KeyCode::Enter } else { KeyCode::Char(c) }));
        }
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).starts_with("20 │ line 20"));
        for c in "/line 27".chars() {
            a.key(key(KeyCode::Char(c)));
        }
        a.key(key(KeyCode::Enter));
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("27 │ line 27"), "{}", screen(&t));
        assert_eq!(a.key(key(KeyCode::Char('q'))), Flow::Quit);
    }

    #[test]
    fn csv_shows_header_and_scrolls_columns() {
        let (mut a, mut t) = app_for("t.csv", "id,name,city\n1,ann,paris\n2,bob,rome\n");
        t.draw(|f| a.draw(f)).unwrap();
        let s = screen(&t);
        assert!(s.contains("id │ name │ city"), "{s}");
        assert!(s.contains("│ ann"), "{s}");
        a.key(key(KeyCode::Char('l')));
        t.draw(|f| a.draw(f)).unwrap();
        assert!(!screen(&t).contains("id │"), "{}", screen(&t));
    }

    #[test]
    fn directories_list_and_open() {
        let d = kind::tmp("dir");
        std::fs::create_dir(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/in.txt"), "inside\n").unwrap();
        std::fs::write(d.join("b.txt"), "x").unwrap();
        let l = load(&d, None, &Tools::default(), &d.join("c"), 40).unwrap();
        let mut a = App::new(d.clone(), l, Tools::default(), d.join("c"), (40, 8));
        let mut t = Terminal::new(TestBackend::new(40, 8)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).starts_with("▸ sub/"), "{}", screen(&t));
        a.key(key(KeyCode::Enter));
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("in.txt"));
        a.key(key(KeyCode::Backspace));
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).starts_with("▸ sub/"));
    }

    #[test]
    fn pdf_pages_navigate_with_fake_tools_and_place_the_image() {
        let d = kind::tmp("pdfapp");
        let fake = |name: &str, body: &str| kind::fake_tool(&d, name, body);
        // a 1x1 PNG header is enough: only the size is read
        let png = "\\211PNG\\r\\n\\032\\n\\0\\0\\0\\rIHDR\\0\\0\\3\\350\\0\\0\\7\\320";
        let tools = Tools {
            pdfinfo: fake("pdfinfo", "echo 'Pages: 3'"),
            pdftoppm: fake("pdftoppm", &format!("for last; do :; done\nprintf '{png}' > \"$last.png\"")),
            // the text of page N is "page N" plus a marker on the pages 2 and 3
            pdftotext: fake("pdftotext", "p=$2\necho \"page $p\"\n[ \"$p\" -ge 2 ] && echo needle\nexit 0"),
            ..Tools::default()
        };
        let pdf = d.join("d.pdf");
        std::fs::write(&pdf, "%PDF").unwrap();
        let l = load(&pdf, None, &tools, &d.join("cache"), 40).unwrap();
        let mut a = App::new(pdf, l, tools, d.join("cache"), (70, 8));
        let mut t = Terminal::new(TestBackend::new(70, 8)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("page 1/3"), "{}", screen(&t));
        let seq = a.after_draw();
        assert!(seq.contains("a=T,f=100") && seq.contains("t=f;"), "{seq:?}");
        assert_eq!(a.after_draw(), "", "an unchanged placement is not sent twice");
        a.key(key(KeyCode::Char('j')));
        for c in ":3\n".chars() {
            a.key(key(if c == '\n' { KeyCode::Enter } else { KeyCode::Char(c) }));
        }
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("page 3/3"));
        a.after_draw();
        a.key(key(KeyCode::Char('j')));
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("page 3/3"), "stays on the last page");
        a.key(key(KeyCode::Char('g')));
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("page 1/3"));
        assert!(a.after_draw().contains("_Ga=d"), "moving replaces the image");
        assert!(a.cleanup().contains("a=d"));
        // search: the pages with a match, n / N from page to page
        for c in "/needle\n".chars() {
            a.key(key(if c == '\n' { KeyCode::Enter } else { KeyCode::Char(c) }));
        }
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("match 1/2 · page 2"), "{}", screen(&t));
        a.key(key(KeyCode::Char('n')));
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("match 2/2 · page 3"), "{}", screen(&t));
        a.key(key(KeyCode::Char('n')));
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("match 1/2 · page 2"), "wraps: {}", screen(&t));
        a.key(key(KeyCode::Char('N')));
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("match 2/2 · page 3"), "{}", screen(&t));
    }

    #[test]
    fn an_animated_gif_is_placed_with_its_frames_and_a_loop() {
        let d = kind::tmp("gifapp");
        let png = "\\211PNG\\r\\n\\032\\n\\0\\0\\0\\rIHDR\\0\\0\\0\\144\\0\\0\\0\\144";
        let body = format!(
            "if [ \"$1\" = identify ]; then printf '5\\n5\\n'; exit 0; fi\nfor last; do :; done\nfor i in 0000 0001; do printf '{png}' > \"$(dirname \"$last\")/f-$i.png\"; done"
        );
        let tools = Tools { magick: kind::fake_tool(&d, "magick", &body), ..Tools::default() };
        let gif = d.join("a.gif");
        std::fs::write(&gif, "GIF89a").unwrap();
        let l = load(&gif, None, &tools, &d.join("cache"), 40).unwrap();
        let mut a = App::new(gif, l, tools, d.join("cache"), (70, 20));
        let mut t = Terminal::new(TestBackend::new(70, 20)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("animated GIF, 2 frames"), "{}", screen(&t));
        let seq = a.after_draw();
        assert!(seq.contains("a=T,f=100") && seq.contains("a=f,i=4242") && seq.contains("a=a,i=4242,s=3,v=1"), "{seq:?}");
    }

    /// Draws `a` on terminals of odd sizes, scrolls it, searches it: none of it may panic.
    fn poke(mut a: App) {
        for (w, h) in [(1u16, 1u16), (2, 2), (3, 1), (40, 8), (200, 3)] {
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            a.w = w as usize;
            a.h = h.saturating_sub(1) as usize;
            t.draw(|f| a.draw(f)).unwrap();
            for c in "jjjkGgl$0h/x\n:5\nnN".chars() {
                a.key(key(match c {
                    '\n' => KeyCode::Enter,
                    c => KeyCode::Char(c),
                }));
                t.draw(|f| a.draw(f)).unwrap();
            }
            a.key(key(KeyCode::Esc));
            a.after_draw();
        }
    }

    #[test]
    fn odd_text_does_not_panic_the_viewer() {
        let cases: [(&str, Vec<u8>); 9] = [
            ("empty.txt", vec![]),
            ("empty.md", vec![]),
            ("empty.csv", vec![]),
            ("blank.md", b"\n\n   \n".to_vec()),
            ("ragged.csv", b"a,b,c\n1\n1,2,3,4,5\n\n,,\n\"x\n".to_vec()),
            ("ragged.tsv", b"a\tb\n\t\t\t\n".to_vec()),
            ("latin1.txt", b"caf\xe9 \xff\xfe\n\x1b]52;c;eA==\x07 tab\there\r\n".to_vec()),
            ("emoji.md", "# \u{1f600} 中文标题\n\n| a | b |\n|--|--|\n| 1 |\n\n```\ncode\n```\n> quote\n".as_bytes().to_vec()),
            ("one.txt", b"no newline at the end".to_vec()),
        ];
        for (name, body) in cases {
            let d = kind::tmp("odd");
            let p = d.join(name);
            std::fs::write(&p, &body).unwrap();
            for width in [0, 1, 2, 40] {
                let l = load(&p, None, &Tools::default(), &d.join("cache"), width).unwrap_or_else(|e| panic!("{name}: {e}"));
                dump(&l.content, &p);
                poke(App::new(p.clone(), l, Tools::default(), d.join("cache"), (40, 8)));
            }
            let l = load(&p, Some(usize::MAX), &Tools::default(), &d.join("cache"), 40).unwrap();
            poke(App::new(p.clone(), l, Tools::default(), d.join("cache"), (40, 8)));
        }
    }

    #[test]
    fn a_directory_with_odd_names_lists() {
        let d = kind::tmp("oddnames");
        for n in ["with space.txt", "quo'te\".md", "hash#1.md", "-dash"] {
            std::fs::write(d.join(n), "x").unwrap();
        }
        let l = load(&d, None, &Tools::default(), &d.join("cache"), 40).unwrap();
        poke(App::new(d.clone(), l, Tools::default(), d.join("cache"), (40, 8)));
    }

    #[test]
    fn a_pdf_with_no_pages_says_so() {
        let d = kind::tmp("pdf0");
        let tools = Tools { pdfinfo: kind::fake_tool(&d, "pdfinfo", "echo 'Pages: 0'"), ..Tools::default() };
        let pdf = d.join("z.pdf");
        std::fs::write(&pdf, "%PDF").unwrap();
        let err = load(&pdf, None, &tools, &d.join("cache"), 40).err().expect("an error");
        assert!(err.contains("no pages"), "{err}");
    }

    #[test]
    fn a_page_number_too_big_for_u32_clamps_to_the_last_page() {
        let d = kind::tmp("pdfbig");
        let png = "\\211PNG\\r\\n\\032\\n\\0\\0\\0\\rIHDR\\0\\0\\3\\350\\0\\0\\7\\320";
        let tools = Tools {
            pdfinfo: kind::fake_tool(&d, "pdfinfo", "echo 'Pages: 3'"),
            pdftoppm: kind::fake_tool(&d, "pdftoppm", &format!("for last; do :; done\nprintf '{png}' > \"$last.png\"")),
            ..Tools::default()
        };
        let pdf = d.join("b.pdf");
        std::fs::write(&pdf, "%PDF").unwrap();
        // 2^32 + 1 truncates to page 1 with a plain `as u32`
        let l = load(&pdf, Some((1usize << 32) + 1), &tools, &d.join("cache"), 40).unwrap();
        let Content::Image(ImageView { pdf: Some(doc), .. }) = &l.content else { panic!("an image") };
        assert_eq!(doc.page, 3);
    }

    #[test]
    fn a_panic_takes_the_picture_off_the_screen() {
        let mut out = Vec::new();
        panic_cleanup(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), kitty::delete());
    }

    #[test]
    fn markdown_renders_and_y_copies_the_path() {
        let (mut a, mut t) = app_for("r.md", "# Hello\n\n- item\n");
        t.draw(|f| a.draw(f)).unwrap();
        assert!(screen(&t).contains("Hello") && screen(&t).contains("• item"));
        a.key(key(KeyCode::Char('y')));
        assert!(a.after_draw().contains("]52;c;"));
    }
}
