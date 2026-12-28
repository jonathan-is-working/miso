//! `miso attach`: a read-only live viewer of one agent of a served thread.
//!
//! The rows come from the index `miso serve` keeps (`serve::live`). A native subagent is followed
//! in its CLI's own transcript (Claude: `subagents/agent-*.jsonl`, Codex: its rollout file); the
//! passes Miso runs itself, and the subagents whose CLI keeps no readable transcript (Antigravity),
//! in Miso's own log. Files are polled a few times a second; nothing is ever written to them.

use crate::serve::{history, live, live::Row};
use crate::supervisor::Style;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(250);
/// Lines of a tool result shown (the rest is counted).
const RESULT_LINES: usize = 6;
/// A transcript bigger than this is followed from its end.
const BACKLOG: u64 = 4 * 1024 * 1024;
/// `--exit-on-end` leaves this long after the end.
const LINGER: Duration = Duration::from_secs(3);

pub struct Args {
    pub thread: Option<String>,
    pub target: Option<String>,
    pub list: bool,
    pub json: bool,
    pub exit_on_end: bool,
}

// ---------------------------------------------------------------- rendering

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Text,
    Tool,
    Result,
    Error,
    Note,
}

/// One block of the log, as plain text (the colour is added when it is printed).
#[derive(Debug, Clone, PartialEq)]
pub struct Out {
    pub kind: Kind,
    pub text: String,
}

fn out(kind: Kind, text: impl Into<String>) -> Out {
    Out { kind, text: text.into() }
}

/// The first `RESULT_LINES` lines of a tool result, indented, the rest counted.
pub fn clip(output: &str, width: usize) -> String {
    let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut s: Vec<String> =
        lines.iter().take(RESULT_LINES).map(|l| format!("  │ {}", crate::adapters::short(l, width.saturating_sub(4)))).collect();
    if s.is_empty() {
        s.push("  │ (no output)".into());
    }
    if lines.len() > RESULT_LINES {
        s.push(format!("  │ … +{} lines", lines.len() - RESULT_LINES));
    }
    s.join("\n")
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source {
    /// Miso's own log (`only`: the lines of one native subagent in it).
    Miso,
    Claude,
    Codex,
}

/// Turns the lines of a source into blocks of the log, and keeps what the header shows.
pub struct Reader {
    source: Source,
    only: Option<String>,
    width: usize,
    pending: String,
    streamed: bool,
    titles: HashMap<String, String>,
    first_user: bool,
    pub tokens: u64,
    pub model: Option<String>,
}

impl Reader {
    pub fn new(source: Source, only: Option<&str>, width: usize) -> Reader {
        Reader {
            source,
            only: only.map(String::from),
            width: width.max(20),
            pending: String::new(),
            streamed: false,
            titles: HashMap::new(),
            first_user: true,
            tokens: 0,
            model: None,
        }
    }

    /// Text streamed so far that did not end a line.
    pub fn flush(&mut self) -> Vec<Out> {
        if self.pending.trim().is_empty() {
            self.pending.clear();
            return vec![];
        }
        vec![out(Kind::Text, std::mem::take(&mut self.pending))]
    }

    fn delta(&mut self, t: &str) -> Vec<Out> {
        self.streamed = true;
        self.pending.push_str(t);
        let mut v = vec![];
        while let Some(i) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=i).collect();
            if !line.trim().is_empty() {
                v.push(out(Kind::Text, line.trim_end()));
            }
        }
        v
    }

    fn text(&mut self, t: &str) -> Vec<Out> {
        let mut v = self.flush();
        // the whole message follows its own deltas
        if std::mem::take(&mut self.streamed) {
            return v;
        }
        if !t.trim().is_empty() {
            v.push(out(Kind::Text, t.trim_end()));
        }
        v
    }

    fn result(&self, ok: bool, output: &str) -> Out {
        if ok {
            out(Kind::Result, clip(output, self.width))
        } else {
            out(Kind::Error, clip(output, self.width))
        }
    }

    /// The blocks one line of the source gives (a line that is not JSON gives none).
    pub fn feed(&mut self, line: &str) -> Vec<Out> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![] };
        match self.source {
            Source::Miso => self.miso(&v),
            Source::Claude => self.claude(&v),
            Source::Codex => self.codex(&v),
        }
    }

    fn miso(&mut self, v: &Value) -> Vec<Out> {
        let k = v["k"].as_str().unwrap_or("");
        // what is not streamed text ends the line being streamed
        let mut before = if self.only.is_none() && matches!(k, "tool" | "result" | "warn" | "blocked" | "sub_start" | "sub_end" | "end") {
            self.flush()
        } else {
            vec![]
        };
        before.extend(self.miso_line(k, v));
        before
    }

    fn miso_line(&mut self, k: &str, v: &Value) -> Vec<Out> {
        let s = |key: &str| v[key].as_str().unwrap_or("");
        if let Some(only) = &self.only {
            // a native subagent followed in its pass's log: its own events only
            return match k {
                "sub_start" if v["id"] == only.as_str() => vec![out(Kind::Note, format!("◆ {}: {}", s("name"), s("task")))],
                "sub_progress" if v["id"] == only.as_str() => {
                    if let Some(t) = v["tokens"].as_u64() {
                        self.tokens = t;
                    } else {
                        self.tokens += v["add"].as_u64().unwrap_or(0);
                    }
                    v["activity"].as_str().map(|a| vec![out(Kind::Tool, format!("▸ {a}"))]).unwrap_or_default()
                }
                _ => vec![],
            };
        }
        match k {
            "delta" => self.delta(s("text")),
            "text" => self.text(s("text")),
            "tool" => vec![out(Kind::Tool, format!("▸ {}", s("title")))],
            "result" => vec![self.result(v["ok"].as_bool().unwrap_or(true), s("output"))],
            "warn" | "blocked" => vec![out(Kind::Error, format!("! {}", s("text")))],
            "usage" => {
                self.tokens += v["input"].as_u64().unwrap_or(0) + v["output"].as_u64().unwrap_or(0);
                vec![]
            }
            "model" => {
                self.model = Some(s("model").into());
                vec![]
            }
            "sub_start" => vec![out(Kind::Note, format!("◆ subagent {}: {}", s("name"), s("task")))],
            "sub_end" => vec![out(Kind::Note, format!("◆ subagent {} {}", s("id"), if v["ok"] == false { "failed" } else { "done" }))],
            "end" if v["ok"] == false => {
                vec![out(Kind::Error, format!("! {}", v["detail"].as_str().unwrap_or("the agent reported an error")))]
            }
            _ => vec![],
        }
    }

    fn claude(&mut self, v: &Value) -> Vec<Out> {
        let m = &v["message"];
        let mut o = vec![];
        match v["type"].as_str() {
            Some("assistant") => {
                if let Some(model) = m["model"].as_str() {
                    self.model = Some(model.into());
                }
                let u = &m["usage"];
                self.tokens +=
                    ["input_tokens", "cache_creation_input_tokens", "output_tokens"].iter().filter_map(|k| u[*k].as_u64()).sum::<u64>();
                for b in m["content"].as_array().into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("text") => o.extend(self.text(b["text"].as_str().unwrap_or(""))),
                        Some("tool_use") => {
                            let title = crate::adapters::claude::tool_summary(b);
                            self.titles.insert(b["id"].as_str().unwrap_or("").into(), title.clone());
                            o.push(out(Kind::Tool, format!("▸ {title}")));
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => match &m["content"] {
                Value::String(t) if std::mem::take(&mut self.first_user) => {
                    o.push(out(Kind::Note, format!("task: {}", crate::adapters::short(t, 200))))
                }
                Value::Array(blocks) => {
                    for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                        let text = match &b["content"] {
                            Value::String(s) => s.clone(),
                            Value::Array(a) => a.iter().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join("\n"),
                            _ => String::new(),
                        };
                        o.push(self.result(b["is_error"] != true, &text));
                    }
                }
                _ => {}
            },
            _ => {}
        }
        o
    }

    fn codex(&mut self, v: &Value) -> Vec<Out> {
        let p = &v["payload"];
        let mut o = vec![];
        match (v["type"].as_str(), p["type"].as_str()) {
            (Some("turn_context"), _) => {
                if let Some(m) = p["model"].as_str() {
                    self.model = Some(m.into());
                }
            }
            (Some("event_msg"), Some("token_count")) => {
                if let Some(t) = p["info"]["total_token_usage"]["total_tokens"].as_u64() {
                    self.tokens = t;
                }
            }
            (Some("response_item"), Some("message")) if p["role"] == "assistant" => {
                for t in p["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()) {
                    o.extend(self.text(t));
                }
            }
            (Some("response_item"), Some("message")) if p["role"] == "user" && std::mem::take(&mut self.first_user) => {
                if let Some(t) = p["content"].as_array().into_iter().flatten().find_map(|c| c["text"].as_str()) {
                    o.push(out(Kind::Note, format!("task: {}", crate::adapters::short(t, 200))));
                }
            }
            (Some("response_item"), Some("function_call")) => {
                let args: Value = p["arguments"].as_str().and_then(|a| serde_json::from_str(a).ok()).unwrap_or(Value::Null);
                let arg = ["cmd", "command", "path", "query"].iter().find_map(|k| match &args[*k] {
                    Value::String(s) => Some(s.clone()),
                    Value::Array(a) => Some(a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ")),
                    _ => None,
                });
                let title = format!("{} {}", p["name"].as_str().unwrap_or("tool"), crate::adapters::short(&arg.unwrap_or_default(), 120));
                o.push(out(Kind::Tool, format!("▸ {}", title.trim_end())));
            }
            (Some("response_item"), Some("custom_tool_call")) => {
                let input = p["input"].as_str().unwrap_or("");
                let title = format!("{} {}", p["name"].as_str().unwrap_or("tool"), crate::adapters::codex_rollout::call_text(input));
                o.push(out(Kind::Tool, format!("▸ {}", title.trim_end())));
            }
            (Some("response_item"), Some("function_call_output" | "custom_tool_call_output")) => {
                // a function call gives a string, a code-mode call a list of `input_text` parts
                // (the first one is the "Script completed ... Output:" header)
                let parts: Vec<&str> = p["output"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect();
                let joined = match parts.as_slice() {
                    [h, rest @ ..] if !rest.is_empty() && h.starts_with("Script ") => rest.concat(),
                    all => all.concat(),
                };
                let raw = p["output"].as_str().unwrap_or(&joined);
                let text = serde_json::from_str::<Value>(raw)
                    .ok()
                    .and_then(|j| j["output"].as_str().map(String::from))
                    .unwrap_or_else(|| raw.to_string());
                o.push(self.result(true, &text));
            }
            _ => {}
        }
        o
    }
}

pub fn fmt_dur(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

pub fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

/// `● name · agent · model · 12s · ↓ 1.2k tokens`.
pub fn header(row: &Row, model: Option<&str>, tokens: u64, now: u64) -> String {
    let mark = match row.state_at(now) {
        "running" => "●",
        "failed" | "lost" => "✗",
        _ => "✓",
    };
    let elapsed = row.ended.unwrap_or(now).saturating_sub(row.started);
    let model = model.or(row.model.as_deref()).unwrap_or("?");
    format!("{mark} {} · {} · {model} · {} · ↓ {} tokens", row.name, row.agent, fmt_dur(elapsed), fmt_tokens(tokens))
}

pub fn footer(row: &Row, tokens: u64) -> String {
    if row.ended.is_none() {
        return format!("✗ lost (server gone) ({} tokens)", fmt_tokens(tokens));
    }
    let d = fmt_dur(row.ended.unwrap_or(row.started).saturating_sub(row.started));
    if row.state() == "failed" {
        format!("✗ failed ({d} · {} tokens)", fmt_tokens(tokens))
    } else {
        format!("✓ finished ({d} · {} tokens)", fmt_tokens(tokens))
    }
}

// ---------------------------------------------------------------- tailing

/// Follows a file that only grows: each poll gives the complete lines written since the last.
pub struct Tail {
    path: PathBuf,
    pos: u64,
    started: bool,
    buf: Vec<u8>,
}

impl Tail {
    pub fn new(path: &Path) -> Tail {
        Tail { path: path.into(), pos: 0, started: false, buf: vec![] }
    }

    /// As `new`, without skipping the backlog: the first poll gives the file from its start.
    pub fn from_start(path: &Path) -> Tail {
        Tail { started: true, ..Tail::new(path) }
    }

    pub fn poll(&mut self) -> Vec<String> {
        let Ok(mut f) = std::fs::File::open(&self.path) else { return vec![] };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if !self.started {
            self.started = true;
            if len > BACKLOG {
                self.pos = len - BACKLOG;
                // the first line cut in two is not a line
                let mut skip = true;
                self.buf.clear();
                if f.seek(SeekFrom::Start(self.pos)).is_ok() {
                    let mut rest = vec![];
                    let _ = f.read_to_end(&mut rest);
                    self.pos += rest.len() as u64;
                    self.buf = rest;
                    if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                        self.buf.drain(..=i);
                        skip = false;
                    }
                    if skip {
                        self.buf.clear();
                    }
                }
                return self.lines();
            }
        }
        if len < self.pos {
            // the file was started again
            self.pos = 0;
            self.buf.clear();
        }
        if len == self.pos || f.seek(SeekFrom::Start(self.pos)).is_err() {
            return vec![];
        }
        let mut chunk = vec![];
        let _ = f.read_to_end(&mut chunk);
        self.pos += chunk.len() as u64;
        self.buf.extend(chunk);
        self.lines()
    }

    fn lines(&mut self) -> Vec<String> {
        let mut v = vec![];
        while let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            v.push(String::from_utf8_lossy(&line[..line.len() - 1]).into_owned());
        }
        v
    }
}

// ---------------------------------------------------------------- choosing

/// Where a row is followed: its native transcript when it has one, else Miso's log.
pub fn source_of(row: &Row) -> (Source, PathBuf, Option<String>) {
    let miso = || PathBuf::from(&row.miso_log);
    if row.kind == "native" {
        let transcript = row.transcript.as_deref().map(PathBuf::from).filter(|p| p.is_file());
        return match (transcript, row.agent.as_str()) {
            (Some(p), "claude") => (Source::Claude, p, None),
            (Some(p), "codex") => (Source::Codex, p, None),
            _ => (Source::Miso, miso(), Some(row.id.clone())),
        };
    }
    (Source::Miso, miso(), None)
}

/// The row opened without a choice: the newest running subagent, else the main pass.
pub fn default_index(rows: &[Row]) -> Option<usize> {
    rows.iter()
        .rposition(|r| r.id != "main" && r.ended.is_none())
        .or_else(|| rows.iter().position(|r| r.id == "main"))
        .or(rows.len().checked_sub(1))
}

/// A row named by the user: its number in the list, its id or name (a prefix that fits one row).
pub fn choose(rows: &[Row], input: &str) -> Option<usize> {
    let input = input.trim();
    if input.is_empty() {
        return default_index(rows);
    }
    if let Ok(n) = input.parse::<usize>() {
        if (1..=rows.len()).contains(&n) && !rows.iter().any(|r| r.id == input) {
            return Some(n - 1);
        }
    }
    if let Some(i) = rows.iter().position(|r| r.id == input) {
        return Some(i);
    }
    let low = input.to_lowercase();
    let hits: Vec<usize> =
        (0..rows.len()).filter(|&i| rows[i].id.to_lowercase().starts_with(&low) || rows[i].name.to_lowercase() == low).collect();
    (hits.len() == 1).then(|| hits[0])
}

/// The thread asked for (an id or a unique prefix), else the newest of this folder.
pub fn resolve_thread(state: &Path, cwd: &Path, want: Option<&str>) -> Result<String, String> {
    let stored = history::all(state);
    if let Some(w) = want {
        let mut ids: Vec<String> = stored.iter().map(|t| t.id.clone()).collect();
        if let Ok(d) = std::fs::read_dir(state.join("agents")) {
            for e in d.flatten() {
                if let Some(id) = e.file_name().to_string_lossy().strip_suffix(".json") {
                    ids.push(id.to_string());
                }
            }
        }
        ids.sort();
        ids.dedup();
        if ids.iter().any(|i| i == w) {
            return Ok(w.into());
        }
        let hits: Vec<&String> = ids.iter().filter(|i| i.starts_with(w)).collect();
        return match hits.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(format!("no thread {w}")),
            _ => Err(format!("{w} fits several threads")),
        };
    }
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    let here = real(cwd);
    let worktrees = crate::worktree::home(state.parent().unwrap_or(state));
    // the conversations in a worktree of this folder count too
    let same = |c: &str| real(Path::new(c)) == here || real(Path::new(&history::folder_of(&worktrees, c))) == here;
    stored
        .iter()
        .find(|t| same(&t.cwd) && !live::read_index(state, &t.id).is_empty())
        .or_else(|| stored.iter().find(|t| same(&t.cwd)))
        .map(|t| t.id.clone())
        .ok_or_else(|| format!("no miso thread for {}", cwd.display()))
}

/// The rows as `--list --json` prints them: the index plus `thread`, `state` and `elapsedMs`.
pub fn rows_json(thread: &str, rows: &[Row], now: u64) -> Value {
    Value::Array(
        rows.iter()
            .map(|r| {
                let mut v = serde_json::to_value(r).unwrap_or(Value::Null);
                v["thread"] = json!(thread);
                v["state"] = json!(r.state_at(now));
                v["elapsedMs"] = json!(r.ended.unwrap_or(now).saturating_sub(r.started));
                v
            })
            .collect(),
    )
}

fn list_text(rows: &[Row], now: u64) -> String {
    let mut s = String::new();
    for (i, r) in rows.iter().enumerate() {
        let d = fmt_dur(r.ended.unwrap_or(now).saturating_sub(r.started));
        s.push_str(&format!(
            "{:>2}  {:<22} {:<8} {:<7} {:<7} {:<10} {:>7}  {}\n",
            i + 1,
            r.id,
            r.state_at(now),
            r.agent,
            r.kind,
            r.name,
            d,
            r.task
        ));
    }
    s
}

// ---------------------------------------------------------------- terminal

fn term_size() -> (usize, usize) {
    let mut ws = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCGWINSZ fills the struct we pass; stdout is a valid fd
    let ok = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0;
    if ok {
        (ws.ws_row as usize, ws.ws_col as usize)
    } else {
        (24, 100)
    }
}

/// The keyboard without echo or line buffering, until dropped.
struct RawKeys(libc::termios);

impl RawKeys {
    fn on() -> Option<RawKeys> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        // SAFETY: plain termios calls on stdin, the saved state is put back on drop
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return None;
            }
            let saved = t;
            t.c_lflag &= !(libc::ICANON | libc::ECHO);
            t.c_cc[libc::VMIN] = 0;
            t.c_cc[libc::VTIME] = 0;
            (libc::tcsetattr(0, libc::TCSANOW, &t) == 0).then_some(RawKeys(saved))
        }
    }

    fn quit_pressed(&self) -> bool {
        let mut b = [0u8; 16];
        // SAFETY: reads at most 16 bytes into a 16-byte buffer (non-blocking: VMIN=0)
        let n = unsafe { libc::read(0, b.as_mut_ptr().cast(), b.len()) };
        n > 0 && b[..n as usize].iter().any(|c| matches!(c, b'q' | b'Q'))
    }
}

impl Drop for RawKeys {
    fn drop(&mut self) {
        // SAFETY: restores the state saved in `on`
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.0) };
    }
}

/// The log under a header kept on the first line (a scroll region) when it is a terminal. The
/// region is lifted when this is dropped, so an error or a panic does not leave the shell with a
/// one-line-shorter screen.
struct Screen {
    tty: bool,
    st: Style,
    last_header: String,
    out: std::cell::RefCell<Box<dyn Write>>,
    closed: std::cell::Cell<bool>,
}

impl Screen {
    fn open(header: &str) -> Screen {
        let tty = std::io::stdout().is_terminal();
        Screen::with_writer(header, tty, Box::new(std::io::stdout()))
    }

    fn with_writer(header: &str, tty: bool, out: Box<dyn Write>) -> Screen {
        let s = Screen { tty, st: Style::detect(), last_header: header.into(), out: out.into(), closed: false.into() };
        if tty {
            let (rows, _) = term_size();
            s.write(&format!("\x1b[2J\x1b[H{}\n\x1b[2;{rows}r\x1b[2;1H", s.st.bold(header)));
        } else {
            s.write(&format!("{header}\n"));
        }
        s
    }

    fn write(&self, text: &str) {
        let mut o = self.out.borrow_mut();
        let _ = o.write_all(text.as_bytes()).and_then(|_| o.flush());
    }

    fn header(&mut self, h: &str) {
        if self.tty && h != self.last_header {
            self.write(&format!("\x1b7\x1b[1;1H\x1b[2K{}\x1b8", self.st.bold(h)));
        }
        self.last_header = h.into();
    }

    fn show(&self, o: &Out) {
        let t = &o.text;
        let line = match o.kind {
            Kind::Text => t.clone(),
            Kind::Tool => self.st.green(t),
            Kind::Result => self.st.dim(t),
            Kind::Error => self.st.red(t),
            Kind::Note => self.st.yellow(t),
        };
        self.write(&format!("{line}\n"));
    }

    fn close(&self) {
        if self.tty && !self.closed.replace(true) {
            let (rows, _) = term_size();
            self.write(&format!("\x1b[r\x1b[{rows};1H\n"));
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.close();
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

fn follow(state: &Path, thread: &str, id: &str, exit_on_end: bool) -> Result<(), String> {
    let find = || live::read_index(state, thread).into_iter().find(|r| r.id == id);
    let mut row = find().ok_or_else(|| format!("no agent {id} in thread {thread}"))?;
    let _ = ctrlc::set_handler(|| STOP.store(true, Ordering::SeqCst));
    let (_, width) = term_size();
    let mut spec = source_of(&row);
    let mut tail = Tail::new(&spec.1);
    let mut reader = Reader::new(spec.0, spec.2.as_deref(), width);
    let mut screen = Screen::open(&header(&row, None, 0, live::now_ms()));
    if spec.0 == Source::Miso && row.kind == "native" {
        screen.show(&out(Kind::Note, "no native transcript for this agent: showing its activity from Miso's log"));
    }
    let keys = RawKeys::on();
    let (mut ended_at, mut resolved) = (None::<Instant>, Instant::now());
    let mut finished = false;
    loop {
        if let Some(r) = find() {
            row = r;
        }
        // a transcript that shows up after the row started: follow it from its start
        if row.kind == "native" && spec.0 == Source::Miso && resolved.elapsed() > Duration::from_secs(1) {
            resolved = Instant::now();
            let next = source_of(&row);
            if next.0 != Source::Miso {
                screen.show(&out(Kind::Note, "following the native transcript"));
                (tail, reader, spec) = (Tail::new(&next.1), Reader::new(next.0, None, width), next);
            }
        }
        let lines = tail.poll();
        for l in &lines {
            for o in reader.feed(l) {
                screen.show(&o);
            }
        }
        screen.header(&header(&row, reader.model.as_deref(), reader.tokens, live::now_ms()));
        if (row.ended.is_some() || row.lost(live::now_ms())) && lines.is_empty() && !finished {
            for o in reader.flush() {
                screen.show(&o);
            }
            screen.show(&out(if row.state_at(live::now_ms()) != "done" { Kind::Error } else { Kind::Note }, footer(&row, reader.tokens)));
            finished = true;
            ended_at = Some(Instant::now());
            // nobody to press q: leave
            if keys.is_none() {
                break;
            }
        }
        if STOP.load(Ordering::SeqCst) || keys.as_ref().is_some_and(|k| k.quit_pressed()) {
            break;
        }
        if exit_on_end && ended_at.is_some_and(|t| t.elapsed() >= LINGER) {
            break;
        }
        std::thread::sleep(POLL);
    }
    screen.close();
    Ok(())
}

pub fn run(args: Args, cwd: &Path, state: &Path) -> Result<ExitCode, String> {
    let thread = resolve_thread(state, cwd, args.thread.as_deref())?;
    let rows = live::read_index(state, &thread);
    if args.list {
        if args.json {
            println!("{}", rows_json(&thread, &rows, live::now_ms()));
        } else {
            print!("{}", list_text(&rows, live::now_ms()));
        }
        return Ok(ExitCode::SUCCESS);
    }
    if rows.is_empty() {
        return Err(format!("thread {thread} has no agent yet"));
    }
    let idx = match args.target.as_deref() {
        Some(t) => choose(&rows, t).ok_or_else(|| format!("no agent {t} in thread {thread}"))?,
        None if rows.len() > 1 && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() => {
            println!("thread {thread}\n{}", list_text(&rows, live::now_ms()));
            print!("agent [number or id, Enter = {}]: ", default_index(&rows).map(|i| rows[i].id.clone()).unwrap_or_default());
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
            choose(&rows, &line).ok_or("no such agent")?
        }
        None => default_index(&rows).ok_or("no agent")?,
    };
    follow(state, &thread, &rows[idx].id.clone(), args.exit_on_end)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{antigravity::Antigravity, claude::Claude, codex::Codex, Adapter};

    /// A writer a test can read after the screen that owns it is gone.
    #[derive(Clone, Default)]
    struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_scroll_region_is_lifted_even_when_the_follower_panics() {
        let sink = Sink::default();
        let writer = sink.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _screen = Screen::with_writer("agent", true, Box::new(writer));
            panic!("boom");
        }));
        assert!(result.is_err());
        let out = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(out.contains("r\x1b[2;1H"), "opened: {out:?}");
        assert_eq!(out.matches("\x1b[r").count(), 1, "lifted once: {out:?}");
        // closing by hand and then dropping lifts it once, not twice
        let sink = Sink::default();
        let screen = Screen::with_writer("agent", true, Box::new(sink.clone()));
        screen.close();
        drop(screen);
        assert_eq!(String::from_utf8(sink.0.lock().unwrap().clone()).unwrap().matches("\x1b[r").count(), 1);
    }

    fn row(id: &str, kind: &str, ended: Option<u64>) -> Row {
        Row {
            id: id.into(),
            name: id.into(),
            kind: kind.into(),
            agent: "claude".into(),
            started: 1_000,
            ended,
            ok: ended.map(|_| true),
            transcript: None,
            miso_log: format!("/nowhere/{id}.jsonl"),
            model: None,
            task: String::new(),
            session: None,
            pid: None,
            heartbeat: None,
        }
    }

    fn plain(o: &[Out]) -> Vec<String> {
        o.iter().flat_map(|o| o.text.lines().map(String::from).collect::<Vec<_>>()).collect()
    }

    /// The fixture's adapter events, as Miso's log lines, rendered.
    fn render_fixture(a: &dyn Adapter, text: &str, only: Option<&str>) -> (Vec<Out>, Reader) {
        let mut r = Reader::new(Source::Miso, only, 100);
        let mut all = vec![];
        for l in text.lines() {
            for ev in a.parse_line(l) {
                if let Some(v) = live::event_json(&ev) {
                    all.extend(r.feed(&v.to_string()));
                }
            }
        }
        all.extend(r.flush());
        (all, r)
    }

    #[test]
    fn the_claude_fixture_renders_the_subagent_and_the_answer() {
        let (o, r) = render_fixture(&Claude, include_str!("../tests/fixtures/claude/subagent.jsonl"), None);
        let t = plain(&o);
        assert!(t.iter().any(|l| l.starts_with("◆ subagent Explore: Count files")), "{t:?}");
        assert!(t.iter().any(|l| l.contains("4 files")), "{t:?}");
        assert!(t.iter().any(|l| l.contains("subagent") && l.ends_with("done")), "{t:?}");
        assert!(r.tokens > 0);
        // the subagent alone: its start, its tools
        let (o, r) =
            render_fixture(&Claude, include_str!("../tests/fixtures/claude/subagent.jsonl"), Some("toolu_01CSemtxAcXLcXgbBRvaWTVC"));
        let t = plain(&o);
        assert!(t[0].starts_with("◆ Explore"), "{t:?}");
        assert!(t.iter().any(|l| l.starts_with("▸ Bash")), "{t:?}");
        assert!(r.tokens >= 15549);
    }

    #[test]
    fn the_codex_fixture_renders_the_spawn() {
        let (o, _) = render_fixture(&Codex, include_str!("../tests/fixtures/codex/subagent.jsonl"), None);
        let t = plain(&o);
        assert!(t.iter().any(|l| l.starts_with("◆ subagent ")), "{t:?}");
    }

    #[test]
    fn the_antigravity_fixtures_render_the_subagents() {
        for f in [
            include_str!("../tests/fixtures/antigravity/subagent.jsonl"),
            include_str!("../tests/fixtures/antigravity/subagent_parallel.jsonl"),
        ] {
            let (o, _) = render_fixture(&Antigravity, f, None);
            let t = plain(&o);
            assert!(t.iter().any(|l| l.starts_with("◆ subagent research")), "{t:?}");
        }
    }

    #[test]
    fn a_claude_transcript_renders_text_calls_results_and_errors() {
        let mut r = Reader::new(Source::Claude, None, 60);
        let lines = include_str!("../tests/fixtures/claude/subagent_transcript.jsonl");
        let o: Vec<Out> = lines.lines().flat_map(|l| r.feed(l)).collect();
        let t = plain(&o);
        assert_eq!(t[0], "task: Count the files in /tmp/work");
        assert!(t.contains(&"▸ Bash find . -type f | wc -l".to_string()), "{t:?}");
        assert!(t.contains(&"  │ 4".to_string()), "{t:?}");
        assert!(o.iter().any(|o| o.kind == Kind::Error && o.text.contains("denied")), "{o:?}");
        assert_eq!(t.last().unwrap(), "There are 4 files.");
        assert_eq!(r.model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(r.tokens, 12 + 20 + 30 + 15);
        assert!(!t.iter().any(|l| l.contains("secret thought")), "thinking stays out");
    }

    #[test]
    fn a_codex_rollout_renders_text_calls_results_and_tokens() {
        let mut r = Reader::new(Source::Codex, None, 80);
        let o: Vec<Out> = include_str!("../tests/fixtures/codex/subagent_rollout.jsonl").lines().flat_map(|l| r.feed(l)).collect();
        let t = plain(&o);
        assert_eq!(t[0], "task: count the files");
        assert!(t.contains(&"▸ exec rg --files | wc -l".to_string()), "{t:?}");
        assert!(t.contains(&"▸ exec_command ls".to_string()), "{t:?}");
        assert!(t.contains(&"  │ 4".to_string()), "a code-mode result is a list of parts: {t:?}");
        assert!(t.contains(&"  │ a.rs".to_string()), "{t:?}");
        assert_eq!(t.last().unwrap(), "4 files.");
        assert_eq!((r.tokens, r.model.as_deref()), (17000, Some("gpt-6-luna")));
    }

    #[test]
    fn long_results_are_clipped_and_counted() {
        let body = (1..=10).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let c = clip(&body, 40);
        assert_eq!(c.lines().count(), RESULT_LINES + 1);
        assert!(c.ends_with("… +4 lines"));
        assert_eq!(clip("", 40), "  │ (no output)");
    }

    #[test]
    fn streamed_deltas_become_lines_and_the_whole_message_is_not_repeated() {
        let mut r = Reader::new(Source::Miso, None, 80);
        let mut feed = |v: Value| r.feed(&v.to_string());
        assert!(feed(json!({"k": "delta", "text": "Hel"})).is_empty());
        assert_eq!(plain(&feed(json!({"k": "delta", "text": "lo\nwor"}))), ["Hello"]);
        assert_eq!(plain(&feed(json!({"k": "tool", "title": "Bash ls"}))), ["wor", "▸ Bash ls"], "the partial line comes out first");
        feed(json!({"k": "delta", "text": "x\n"}));
        assert!(feed(json!({"k": "text", "text": "x"})).is_empty());
        assert_eq!(plain(&feed(json!({"k": "text", "text": "alone"}))), ["alone"]);
    }

    #[test]
    fn a_tail_gives_whole_lines_as_they_are_appended() {
        let d = std::env::temp_dir().join(format!("miso-tail-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("a.jsonl");
        let mut t = Tail::new(&p);
        assert!(t.poll().is_empty(), "no file yet");
        std::fs::write(&p, "one\ntw").unwrap();
        assert_eq!(t.poll(), ["one"], "the cut line waits");
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"o\nthree\n").unwrap();
        assert_eq!(t.poll(), ["two", "three"]);
        assert!(t.poll().is_empty());
        std::fs::write(&p, "new\n").unwrap();
        assert_eq!(t.poll(), ["new"], "a file started again is read from its start");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_huge_file_is_followed_from_its_end() {
        let d = std::env::temp_dir().join(format!("miso-tail-big-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("big.jsonl");
        let mut body = "x".repeat(BACKLOG as usize + 10);
        body.push_str("\nlast\n");
        std::fs::write(&p, body).unwrap();
        assert_eq!(Tail::new(&p).poll(), ["last"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_chooser_takes_a_number_an_id_a_name_or_the_default() {
        let rows = vec![
            row("main", "fusion", None),
            row("toolu_A", "native", None),
            row("pass-judge-0", "fusion", Some(5_000)),
            row("toolu_B", "native", Some(4_000)),
        ];
        assert_eq!(default_index(&rows), Some(1), "the newest running subagent");
        assert_eq!(choose(&rows, ""), Some(1));
        assert_eq!(choose(&rows, "3"), Some(2));
        assert_eq!(choose(&rows, "9"), None);
        assert_eq!(choose(&rows, "main"), Some(0));
        assert_eq!(choose(&rows, "toolu_B"), Some(3));
        assert_eq!(choose(&rows, "pass"), Some(2), "a prefix of one id");
        assert_eq!(choose(&rows, "toolu"), None, "ambiguous");
        assert_eq!(choose(&[], ""), None);
        let done = vec![row("main", "fusion", Some(1)), row("pass-x-0", "fusion", Some(2))];
        assert_eq!(default_index(&done), Some(0), "nothing runs: the main pass");
    }

    #[test]
    fn a_native_row_is_followed_in_its_transcript_else_in_the_miso_log() {
        let d = std::env::temp_dir().join(format!("miso-src-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let t = d.join("agent-x.jsonl");
        std::fs::write(&t, "{}\n").unwrap();
        let mut r = row("toolu_A", "native", None);
        assert_eq!(source_of(&r).0, Source::Miso);
        assert_eq!(source_of(&r).2.as_deref(), Some("toolu_A"));
        r.transcript = Some(t.display().to_string());
        assert_eq!(source_of(&r), (Source::Claude, t.clone(), None));
        r.agent = "codex".into();
        assert_eq!(source_of(&r).0, Source::Codex);
        r.agent = "agy".into();
        assert_eq!(source_of(&r).0, Source::Miso, "agy keeps no readable transcript");
        assert_eq!(source_of(&row("main", "fusion", None)).2, None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_json_listing_has_the_rows_and_their_state() {
        let rows = vec![row("main", "fusion", None), row("toolu_A", "native", Some(3_000))];
        let v = rows_json("t-1", &rows, 5_000);
        assert_eq!(v[0]["id"], "main");
        assert_eq!((v[0]["state"].as_str(), v[0]["elapsedMs"].as_u64()), (Some("running"), Some(4_000)));
        assert_eq!((v[1]["state"].as_str(), v[1]["kind"].as_str(), v[1]["thread"].as_str()), (Some("done"), Some("native"), Some("t-1")));
        assert_eq!(v[1]["ended"], 3_000);
        assert!(v[1]["transcript"].is_null());
        for k in ["id", "name", "kind", "agent", "started", "transcript", "miso_log"] {
            assert!(v[0].get(k).is_some(), "{k}");
        }
    }

    #[test]
    fn a_running_row_whose_server_is_gone_is_lost() {
        let mut r = row("a", "fusion", None);
        assert_eq!(r.state_at(50_000), "running", "no heartbeat: an older Miso, never lost");
        r.heartbeat = Some(40_000);
        r.pid = Some(std::process::id());
        assert_eq!(r.state_at(45_000), "running");
        assert_eq!(r.state_at(51_000), "lost", "silent for more than 10 s");
        assert!(header(&r, None, 0, 51_000).starts_with("✗ "));
        assert!(footer(&r, 0).contains("lost (server gone)"));
        // a fresh heartbeat of a pid that does not exist
        r.heartbeat = Some(50_000);
        r.pid = Some(u32::MAX - 1);
        // only Linux can tell that the pid is gone; elsewhere the heartbeat decides
        let now = if std::path::Path::new("/proc/self").exists() { 51_000 } else { 61_000 };
        assert_eq!(r.state_at(now), "lost", "dead pid");
        let json = rows_json("t", &[r.clone()], now);
        assert_eq!(json[0]["state"], "lost");
        r.ended = Some(50_500);
        assert_eq!(r.state_at(99_000), "done", "an ended row is never lost");
    }

    #[test]
    fn the_header_and_the_footer_say_who_how_long_and_how_much() {
        let mut r = row("w", "native", None);
        r.model = Some("claude-haiku-5-5".into());
        assert_eq!(header(&r, None, 1500, 13_000), "● w · claude · claude-haiku-5-5 · 12s · ↓ 1.5k tokens");
        r.ended = Some(66_000);
        assert_eq!(footer(&r, 12), "✓ finished (1m05s · 12 tokens)");
        r.ok = Some(false);
        assert!(footer(&r, 0).starts_with("✗ failed"));
    }

    #[test]
    fn a_thread_is_found_by_prefix_or_by_folder() {
        let d = std::env::temp_dir().join(format!("miso-thr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let proj = d.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let mut s = crate::serve::history::Stored {
            id: "aaa-111".into(),
            cwd: proj.display().to_string(),
            name: None,
            model: None,
            created: 1,
            updated: 1,
            preview: String::new(),
            sessions: vec![None; 4],
            holder: None,
            last_profile: None,
            ctx_tokens: None,
            seen: vec![],
            contexts: vec![],
            answered: 0,
            turns: vec![],
        };
        crate::serve::history::save(&d, &s).unwrap();
        s.id = "bbb-222".into();
        s.updated = 2;
        crate::serve::history::save(&d, &s).unwrap();
        assert_eq!(resolve_thread(&d, &proj, None).unwrap(), "bbb-222", "the newest of the folder");
        assert_eq!(resolve_thread(&d, &proj, Some("aaa")).unwrap(), "aaa-111");
        assert!(resolve_thread(&d, &proj, Some("zzz")).is_err());
        assert!(resolve_thread(&d, &d, None).is_err(), "another folder");
        // a conversation in a worktree of the folder, even one that is gone
        let state = d.join("serve");
        let repo = d.join("worktrees/proj-1");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join(".repo.json"), json!({"root": proj}).to_string()).unwrap();
        s.cwd = repo.join("w1").display().to_string();
        crate::serve::history::save(&state, &s).unwrap();
        assert_eq!(resolve_thread(&state, &proj, None).unwrap(), "bbb-222");
        let _ = std::fs::remove_dir_all(&d);
    }
}
