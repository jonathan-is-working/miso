//! `miso` without a sub-command: an inline CLI (like claude / codex / copilot) holding one
//! conversation over the three subscriptions.
//!
//! Every message is routed on its own (same selector and quota filter as `miso run`) and
//! sent to the chosen CLI in headless mode (`claude -p`, `codex exec`, `agy --print`),
//! resuming that agent's native session when it has one. miso keeps the transcript: an agent
//! that did not see the latest exchanges gets them as a text excerpt.
//!
//! Output goes to the terminal's own scrollback (native scrolling and selection); only the
//! input box, completion popups and the reply being streamed live at the bottom.
//! Input: `/` commands and skills, `$` skills, `@` files, `!` shell commands.

pub mod approve;
mod browser;
mod codex_app;
mod companion;
mod diff;
mod kitty;
mod pets;
mod complete;
mod extras;
mod history;
mod markdown;
mod modelpick;
mod snapshot;
pub mod store;
mod vim;

use crate::adapters::{self, Event as AgentEvent, LimitWindow};
use crate::registry::{self, AgentKind, Config, Profile};
use crate::selector::{Decision, ManualChoice, Source};
use crate::sessions::{self, DecisionRecord, RunRecord, Status, Store, Usage};
use crate::theme as th;
use complete::{FileIndex, Skill};
use ratatui::crossterm::event::{self, DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Widget};
use ratatui::{DefaultTerminal, Frame, TerminalOptions, Viewport};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

static TERMINATE: AtomicBool = AtomicBool::new(false);
/// After SIGINT, the agent's process group is killed if still alive.
const GRACE: Duration = Duration::from_secs(3);
/// Height of the live area at the bottom of the terminal.
const VIEW_H: u16 = 14;
const POPUP_ROWS: usize = 8;
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub struct Env {
    pub cfg: Config,
    pub cwd: PathBuf,
    pub project: String,
    /// Conversation to reopen at start ("last" = most recent of the project).
    pub resume: Option<String>,
}

// ───────────────────────── model ─────────────────────────

/// A tool call and, once known, its result (success, output or error).
#[derive(Debug, Clone, PartialEq)]
struct Tool {
    id: Option<String>,
    title: String,
    result: Option<(bool, String)>,
    /// The call's arguments (Claude), used to show an edit's diff.
    input: serde_json::Value,
    /// Diff of a file edit, once it is done.
    diff: Vec<diff::DiffLine>,
}

impl Tool {
    fn plain(title: &str) -> Tool {
        Tool { id: None, title: title.to_string(), result: None, input: serde_json::Value::Null, diff: vec![] }
    }
    fn name(&self) -> &str {
        self.title.split(' ').next().unwrap_or("")
    }
    /// Still waiting for its result (only calls with an id get one).
    fn pending(&self) -> bool {
        self.id.is_some() && self.result.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Part {
    Text(String),
    Tool(Tool),
    Warn(String),
    Blocked(String),
    /// A message the user added while the agent worked (Codex `turn/steer`).
    Steer(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Routing,
    Running,
    Done,
    Failed,
    Interrupted,
}

struct Reply {
    decision: Option<Decision>,
    notes: Vec<String>,
    parts: Vec<Part>,
    state: State,
    error: Option<String>,
    model: Option<String>,
    started: Instant,
    elapsed: Option<Duration>,
    usage: Usage,
    /// Exchanges handed to the agent as an excerpt.
    handed: usize,
    session: Option<String>,
    /// Last stderr lines, shown when the agent ends without any text.
    stderr: Vec<String>,
    /// Approvals were asked to the user (Claude's permission prompts go to miso).
    asked: bool,
    /// The last Text part is being built from deltas (claude then repeats it whole).
    streaming: bool,
    /// Rendering already written to the scrollback.
    /// When it ended in this run (not for resumed replies): the companion reacts to it.
    ended_at: Option<Instant>,
    head_done: bool,
    committed: usize,
    /// Lines of the text being streamed (part `committed`) already in the scrollback: its
    /// finished paragraphs go up as they come, the screen scrolls like a real terminal.
    text_lines: usize,
    foot_done: bool,
    /// The agent's plan / to-do list (status, step), replaced at each update.
    plan: Vec<(String, String)>,
    /// Tokens in the agent's context after its latest call, and its window when known.
    context: (Option<u64>, Option<u64>),
    /// Snapshot of the working tree taken before this turn (`/undo`), and whether it was undone.
    snap: Option<String>,
    /// Snapshot taken when the turn ended: `/undo` puts back only what the turn changed.
    snap_end: Option<String>,
    undone: bool,
    /// Images sent with the message.
    images: Vec<PathBuf>,
    /// Side question (`/ask`): fresh session, kept out of what the other turns are handed.
    aside: bool,
    /// This turn runs read-only whatever `/permissions` says (`/review`, `/ask`).
    read_only: bool,
    /// The message as typed, when it differs from what was sent (large pastes as markers).
    display: Option<String>,
}

impl Reply {
    fn new() -> Reply {
        Reply {
            decision: None,
            notes: vec![],
            parts: vec![],
            state: State::Routing,
            error: None,
            model: None,
            started: Instant::now(),
            elapsed: None,
            usage: Usage::default(),
            handed: 0,
            session: None,
            stderr: vec![],
            asked: false,
            streaming: false,
            ended_at: None,
            head_done: false,
            committed: 0,
            text_lines: 0,
            foot_done: false,
            plan: vec![],
            context: (None, None),
            snap: None,
            snap_end: None,
            undone: false,
            images: vec![],
            aside: false,
            display: None,
            read_only: false,
        }
    }
    fn text(&self) -> String {
        let t: Vec<&str> = self.parts.iter().filter_map(|p| if let Part::Text(t) = p { Some(t.trim()) } else { None }).collect();
        t.join("\n\n")
    }
    fn end(&mut self, state: State) {
        self.state = state;
        self.elapsed = Some(self.started.elapsed());
        self.ended_at = Some(Instant::now());
    }
    fn ended(&self) -> bool {
        matches!(self.state, State::Done | State::Failed | State::Interrupted)
    }
}

impl Part {
    fn save(&self) -> store::SavedPart {
        match self {
            Part::Text(t) => store::SavedPart::Text(t.clone()),
            Part::Tool(t) => store::SavedPart::Tool(t.title.clone()),
            Part::Warn(t) => store::SavedPart::Warn(t.clone()),
            Part::Blocked(t) => store::SavedPart::Blocked(t.clone()),
            Part::Steer(t) => store::SavedPart::Steer(t.clone()),
        }
    }
    fn load(p: &store::SavedPart) -> Part {
        match p {
            store::SavedPart::Text(t) => Part::Text(t.clone()),
            store::SavedPart::Tool(t) => Part::Tool(Tool::plain(t)),
            store::SavedPart::Warn(t) => Part::Warn(t.clone()),
            store::SavedPart::Blocked(t) => Part::Blocked(t.clone()),
            store::SavedPart::Steer(t) => Part::Steer(t.clone()),
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum Entry {
    Turn { user: String, skill: Option<Skill>, reply: Reply },
    /// `!command` run by the user; handed to the agents as context.
    Shell { cmd: String, output: String, code: Option<i32> },
}

/// Native session of one agent in this conversation.
struct AgentSession {
    id: String,
    profile: Profile,
    /// Entries `[0, seen)` are known by this agent.
    seen: usize,
    /// Tokens in its context after its last turn, and its window when known (`/context`).
    ctx: (Option<u64>, Option<u64>),
}

#[allow(clippy::large_enum_variant)]
enum Msg {
    /// Routing done, with the snapshot of the working tree taken meanwhile.
    Routed(u64, Result<(Decision, Vec<String>), String>, Option<String>),
    /// End-of-turn snapshot: entry, the turn's snapshot from before it (to find the turn again), the new one.
    EndSnap(usize, String, Option<String>),
    Out(u64, String),
    Err(u64, String),
    Eof(u64),
    Info(u64, Vec<Line<'static>>),
    /// Claude asks whether a tool call may run (see `approve`).
    Approval(approve::Request),
    /// `/compact` done (claude may give a new session id).
    Compacted(u64, AgentKind, Result<Option<String>, String>),
    /// The clipboard changed while the window had the focus (a selection was copied).
    Copied(usize),
}

struct Job {
    gen: u64,
    entry: usize,
    kind: AgentKind,
    child: Child,
    task_id: Option<String>,
    started_at: u64,
    stderr: VecDeque<String>,
    result: Option<(bool, Option<String>)>,
    limits: Vec<LimitWindow>,
    open_streams: u8,
    exit: Option<(ExitStatus, Instant)>,
    interrupt: Option<Instant>,
    /// The user answered "no, I'll say what to do" to an approval: the turn stops on purpose.
    declined: bool,
    /// codex through app-server (its own line format), and its control of the running turn
    app: bool,
    ctl: Option<codex_app::Control>,
    /// Last line received from the agent (stdout or stderr), for the stall warning.
    last_event: Instant,
    stall_warned: bool,
}

/// Silence after which a running agent is flagged (a warning only: nothing is stopped), and the
/// longer one when a tool call is in progress (builds and test suites are quiet for a while).
const STALL_IDLE: Duration = Duration::from_secs(300);
const STALL_TOOL: Duration = Duration::from_secs(900);

/// Whether `idle` of silence deserves a warning, given a tool call in progress or not.
fn stall_due(idle: Duration, in_tool: bool) -> bool {
    idle >= if in_tool { STALL_TOOL } else { STALL_IDLE }
}

struct ShellJob {
    gen: u64,
    cmd: String,
    child: Child,
    output: String,
    open_streams: u8,
    exit: Option<(ExitStatus, Instant)>,
    started: Instant,
    interrupted: bool,
}

enum Phase {
    Idle,
    Routing { gen: u64, entry: usize },
    Running(Box<Job>),
    Shell(Box<ShellJob>),
    /// Waiting for an informational command (e.g. /usage).
    Info { gen: u64, what: String, started: Instant },
}

#[derive(Clone, Copy, PartialEq)]
enum PopKind {
    Command,
    Skill,
    File,
    Arg,
}

#[derive(Clone)]
struct PopItem {
    insert: String,
    label: String,
    detail: String,
}

struct Popup {
    kind: PopKind,
    /// Replaced range of the input: [start, cursor).
    start: usize,
    items: Vec<PopItem>,
    sel: usize,
}

struct Chat {
    entries: Vec<Entry>,
    sessions: [Option<AgentSession>; 3],
    phase: Phase,
    gen: u64,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    input: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    hist_pos: Option<usize>,
    /// None = automatic routing, Some(i) = profile i forced for every message.
    profile: Option<usize>,
    /// Or a free native choice from `/model agent/model[/effort]` (any model × effort the CLI offers).
    triplet: Option<(AgentKind, String, Option<String>)>,
    /// Native model catalogue (loaded in the background at start).
    catalog: std::sync::Arc<std::sync::Mutex<Option<crate::catalog::Catalog>>>,
    permissions: String,
    flash: Option<(String, bool)>,
    popup: Option<Popup>,
    /// Input for which the user closed the popup with Esc.
    popup_dismissed: Option<String>,
    skills: Vec<Skill>,
    files: FileIndex,
    root: String,
    /// Lines waiting to be written into the scrollback.
    pending: Vec<Line<'static>>,
    width: u16,
    /// Saved conversation id (assigned at the first save) and creation time.
    chat_id: Option<String>,
    created_at: u64,
    /// Vim keys in the input box (`/vim`), and the cursor shape last sent to the terminal.
    vim_on: bool,
    vim: vim::Vim,
    cursor_block: Option<bool>,
    /// `/theme` picker: selected row (0 = follow second-brain), theme to restore on Esc.
    theme_pick: Option<ThemePick>,
    /// Permission requests waiting for an answer (the first one is shown), the selected option
    /// and the "don't ask again" rules of this conversation.
    approvals: VecDeque<approve::Request>,
    approval_sel: usize,
    allow_rules: Vec<(String, Option<String>)>,
    approve_sock: Option<PathBuf>,
    /// Messages typed while an agent works, sent one by one when it is done (as in Codex).
    queue: VecDeque<String>,
    /// Frame of the companion's kitty image currently shown (None: no image).
    img_key: Option<String>,
    /// companion next to the input box
    buddy_on: bool,
    buddy_kind: companion::Kind,
    /// name given with `/companion name` (else the pet's own)
    buddy_name: Option<String>,
    buddy_born: Instant,
    petted: Option<Instant>,
    last_key: Instant,
    /// Next free row at the top of a freshly cleared screen: the conversation starts there and
    /// flows down until it reaches the input area (None afterwards: lines scroll up).
    fill: Option<u16>,
    /// Screen row of the header (companion + banner) while it is still visible: it is repainted
    /// there so the companion stays animated; follows the scrolling, None once scrolled away.
    header: Option<i32>,
    term_h: u16,
    /// Ctrl-R: reverse search in the history.
    search: Option<Search>,
    /// Prompt commands (`.sr/commands`, `~/.config/miso/commands`, `~/.codex/prompts`).
    commands: Vec<extras::PromptCommand>,
    /// How the next message is routed and run (`/review`, `/ask`).
    oneshot: Option<OneShot>,
    /// Snapshots of the state before each `/undo`, for `/redo`: (snapshot, turn undone).
    redo: Vec<(String, usize)>,
    /// The files were put back with `/undo`: the next agent is told.
    undo_note: bool,
    /// Title given with `/rename`.
    title: Option<String>,
    /// More directories the agents may work in (`/add-dir`).
    add_dirs: Vec<PathBuf>,
    /// Images attached to the next message (Ctrl-V, dropped files).
    images: Vec<PathBuf>,
    /// The terminal window has the focus (None until the terminal reports it).
    focused: Option<bool>,
    /// The folder was trusted (else agents are read-only until `/trust`).
    trusted: bool,
    /// First run in an untrusted folder: the question is shown, with the selected answer.
    trust_ask: Option<usize>,
    /// Items of the status line, in order (`/statusline`).
    status_items: Vec<String>,
    /// `/statusline` editor: selected row and the items being edited.
    status_pick: Option<StatusPick>,
    /// Git branch of the folder (refreshed after each turn).
    branch: Option<String>,
    /// Miso's verb on the working line (`/spinner`), and the seed that picks it for each turn.
    spinner_on: bool,
    /// `/tools full`: every tool call in full, not one summary line per group
    tools_full: bool,
    verb_seed: u64,
    /// A conversation was reopened: clear the terminal, scrollback included, before showing it.
    wipe: bool,
    /// The window has the focus, for the clipboard watcher (unknown counts as focused).
    clip_focus: std::sync::Arc<AtomicBool>,
    /// Agents that have not been told about the extra directories yet (`/add-dir`).
    dirs_untold: [bool; 3],
    /// `/lock`: the router keeps this model family (agent, model; None = the CLI default).
    lock: Option<(AgentKind, Option<String>)>,
    /// A model change to confirm: the context windows differ.
    switch_ask: Option<SwitchAsk>,
    /// The model change to make once `/compact` is done.
    after_compact: Option<Switch>,
    /// `/model`: the model menu.
    model_pick: Option<modelpick::ModelPick>,
    /// the conversation scrolled back, full screen (mouse wheel, PgUp)
    hist: Option<history::History>,
    /// the message being sent, as typed (large pastes still as markers)
    display_once: Option<String>,
}

/// A model change asked with `/model` or `/lock`.
#[derive(Clone)]
enum Switch {
    Auto,
    Profile(usize),
    Triplet(AgentKind, String, Option<String>, String),
    Lock(AgentKind, Option<String>),
}

#[derive(Clone, Copy, PartialEq)]
enum SwitchOpt {
    Compact,
    Go,
    Cancel,
}

struct SwitchAsk {
    to: Switch,
    sel: usize,
    text: Vec<String>,
    opts: Vec<(SwitchOpt, String)>,
}

fn family_label(a: AgentKind, m: Option<&str>) -> String {
    format!("{}/{}", agents_text(&[a]), m.unwrap_or("default"))
}

struct StatusPick {
    sel: usize,
    /// every item, in display order, with whether it is shown
    rows: Vec<(String, bool)>,
}

struct Search {
    query: String,
    /// history index of the match shown
    at: Option<usize>,
    /// input before the search (Esc gives it back)
    saved: String,
}

/// Routing and run options of the next message only.
#[derive(Clone, Default)]
struct OneShot {
    /// only these agents (empty: any)
    agents: Vec<AgentKind>,
    read_only: bool,
    aside: bool,
    /// hint for the selector
    hint: &'static str,
}

struct ThemePick {
    sel: usize,
    original: usize,
    original_follow: bool,
}

enum Act {
    None,
    Quit,
    Native,
    Dashboard,
    Sessions,
}

// ───────────────────────── terminal ─────────────────────────

/// Make the palette the terminal's default colours (OSC 10/11) so that the whole window,
/// empty rows included, uses it; restored by `reset_colors` (OSC 110/111). Terminals that
/// ignore these sequences keep their own background outside the lines miso draws.
fn apply_colors() {
    let t = th::current();
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]11;{}\x1b\\\x1b]10;{}\x1b\\", t.bg, t.text);
    let _ = out.flush();
}

fn reset_colors() {
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]110\x1b\\\x1b]111\x1b\\");
    let _ = out.flush();
}

fn init_term() -> Result<DefaultTerminal, String> {
    let h = ratatui::crossterm::terminal::size().map(|(_, h)| h).unwrap_or(24);
    apply_colors();
    // take the whole window: clear it (in the palette colours) and anchor the input at the
    // bottom; the conversation then grows upwards into the terminal's own scrollback
    {
        let mut out = std::io::stdout();
        let _ = write!(out, "\x1b[0m\x1b[2J\x1b[{h};1H");
        let _ = out.flush();
    }
    let t = ratatui::try_init_with_options(TerminalOptions { viewport: Viewport::Inline(VIEW_H.min(h.saturating_sub(1)).max(6)) })
        .map_err(|e| {
            crate::restore_term();
            reset_colors();
            format!("cannot initialize the terminal ({e}); `miso run \"…\"` works without a UI")
        })?;
    let _ = execute!(std::io::stdout(), EnableBracketedPaste, EnableFocusChange);
    // mouse buttons and wheel (SGR): the wheel scrolls back through the conversation
    // (Shift + drag still selects text in the terminal)
    let _ = write!(std::io::stdout(), "\x1b[?1000h\x1b[?1006h");
    let _ = std::io::stdout().flush();
    Ok(t)
}

/// Start again on an empty terminal: screen and scrollback cleared (kitty images too).
fn wipe_term(terminal: &mut DefaultTerminal) -> Result<(), String> {
    leave_term(terminal);
    {
        let mut out = std::io::stdout();
        let _ = out.write_all(&kitty::clear());
        let _ = write!(out, "\x1b[0m\x1b[H\x1b[2J\x1b[3J");
        let _ = out.flush();
    }
    *terminal = init_term()?;
    Ok(())
}

fn leave_term(terminal: &mut DefaultTerminal) {
    let _ = terminal.clear();
    let _ = write!(std::io::stdout(), "\x1b[?1006l\x1b[?1000l");
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableFocusChange, SetCursorStyle::DefaultUserShape);
    crate::restore_term();
    reset_colors();
}

/// `miso sessions` in a terminal: the session browser alone; the conversation picked, if any.
pub fn browse_sessions(project: &str) -> Result<Option<String>, String> {
    crate::dashboard::load_theme_setting();
    apply_colors();
    let r = browser::run(project, None);
    reset_colors();
    Ok(r?.resume)
}

pub fn run(env: Env) -> Result<(), String> {
    let _ = ctrlc::set_handler(|| TERMINATE.store(true, Ordering::SeqCst));
    crate::dashboard::load_theme_setting();
    let mut terminal = init_term()?;
    let res = main_loop(&mut terminal, &env);
    leave_term(&mut terminal);
    let _ = std::fs::remove_file(approve::socket_path());
    res
}

fn main_loop(terminal: &mut DefaultTerminal, env: &Env) -> Result<(), String> {
    let (tx, rx) = channel();
    let root = crate::context::project_root(&env.cwd).0;
    let buddy = crate::dashboard::load_companion_setting();
    let mut c = Chat {
        entries: vec![],
        sessions: [None, None, None],
        phase: Phase::Idle,
        gen: 0,
        tx,
        rx,
        input: vec![],
        cursor: 0,
        history: vec![],
        hist_pos: None,
        profile: None,
        triplet: None,
        catalog: std::sync::Arc::new(std::sync::Mutex::new(None)),
        permissions: env.cfg.chat.permissions.clone(),
        flash: None,
        popup: None,
        popup_dismissed: None,
        skills: complete::discover_skills(&root),
        files: FileIndex::new(&env.cwd),
        root: env.cwd.display().to_string(),
        pending: vec![],
        width: terminal.size().map(|s| s.width).unwrap_or(80),
        chat_id: None,
        created_at: sessions::now(),
        vim_on: crate::dashboard::load_vim_setting(),
        vim: vim::Vim::default(),
        cursor_block: None,
        theme_pick: None,
        approvals: VecDeque::new(),
        approval_sel: 0,
        allow_rules: vec![],
        approve_sock: None,
        queue: VecDeque::new(),
        img_key: None,
        buddy_on: buddy.0,
        buddy_kind: buddy.1.as_deref().and_then(companion::Kind::parse).unwrap_or(companion::DEFAULT),
        buddy_name: buddy.2,
        buddy_born: Instant::now(),
        petted: None,
        last_key: Instant::now(),
        fill: Some(0),
        header: Some(0),
        term_h: terminal.size().map(|s| s.height).unwrap_or(24),
        search: None,
        commands: extras::discover_commands(&root),
        oneshot: None,
        redo: vec![],
        undo_note: false,
        title: None,
        add_dirs: vec![],
        images: vec![],
        focused: None,
        trusted: extras::is_trusted(&env.cwd),
        trust_ask: None,
        status_items: crate::dashboard::load_statusline_setting().unwrap_or_else(|| STATUS_DEFAULT.iter().map(|s| s.to_string()).collect()),
        status_pick: None,
        branch: git_branch(&env.cwd),
        spinner_on: crate::dashboard::load_spinner_setting(),
        tools_full: crate::dashboard::load_tools_setting(),
        wipe: false,
        clip_focus: std::sync::Arc::new(AtomicBool::new(true)),
        dirs_untold: [true; 3],
        lock: None,
        switch_ask: None,
        after_compact: None,
        model_pick: None,
        hist: None,
        display_once: None,
        verb_seed: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos() as u64 ^ d.as_secs()).unwrap_or(0),
    };
    c.history = extras::load_history(&env.project);
    // directories given in the configuration (`[chat] add_dirs`, e.g. "~")
    for d in &env.cfg.chat.add_dirs {
        let p = expand_home(d, &env.cwd);
        if let Ok(p) = p.canonicalize() {
            if p.is_dir() && !c.add_dirs.contains(&p) {
                c.add_dirs.push(p);
            }
        }
    }
    if !c.trusted {
        // as the native CLIs: a new folder is read-only until the user trusts it
        c.permissions = "read".into();
    }
    c.welcome(env);
    if !c.trusted {
        // asked once per folder, as Claude Code and Codex do
        c.trust_ask = Some(0);
    }
    {
        let tx = c.tx.clone();
        extras::watch_clipboard(c.clip_focus.clone(), move |n| {
            let _ = tx.send(Msg::Copied(n));
        });
    }
    {
        let tx = c.tx.clone();
        c.approve_sock = approve::listen(move |r| {
            let _ = tx.send(Msg::Approval(r));
        });
    }
    {
        let (cat, cfg) = (c.catalog.clone(), env.cfg.clone());
        std::thread::spawn(move || {
            let loaded = crate::catalog::load(&cfg, false);
            if let Ok(mut g) = cat.lock() {
                *g = Some(loaded);
            }
        });
    }
    if let Some(id) = &env.resume {
        c.resume(env, id);
    }
    let mut dirty = true;
    let mut tick = Instant::now();
    let mut tty_check = Instant::now();
    // the full-screen history (alternate screen) while it is open
    let mut alt: Option<ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>> = None;
    let leave_alt = |alt: &mut Option<_>| {
        if alt.take().is_some() {
            let _ = execute!(std::io::stdout(), ratatui::crossterm::terminal::LeaveAlternateScreen);
        }
    };
    loop {
        let gone = tty_check.elapsed() > Duration::from_secs(2) && {
            tty_check = Instant::now();
            crate::term_gone()
        };
        if gone {
            // nothing left to draw on: stop the agents and leave
            c.shutdown(env);
            return Ok(());
        }
        if TERMINATE.load(Ordering::SeqCst) {
            leave_alt(&mut alt);
            c.shutdown(env);
            c.flush_pending(terminal);
            return Ok(());
        }
        // open or close the full-screen history
        match (c.hist.is_some(), alt.is_some()) {
            (true, false) => {
                let _ = execute!(std::io::stdout(), ratatui::crossterm::terminal::EnterAlternateScreen);
                match ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(std::io::stdout())) {
                    Ok(mut t) => {
                        let _ = t.clear();
                        alt = Some(t);
                    }
                    Err(_) => {
                        let _ = execute!(std::io::stdout(), ratatui::crossterm::terminal::LeaveAlternateScreen);
                        c.hist = None;
                    }
                }
                dirty = true;
            }
            (false, true) => {
                leave_alt(&mut alt);
                // the main screen is back as it was: draw the prompt again
                let _ = terminal.clear();
                dirty = true;
            }
            _ => {}
        }
        if let Some(t) = alt.as_mut().filter(|_| c.hist.is_some()) {
            if dirty || tick.elapsed() > Duration::from_millis(250) {
                // rendered again: the agent may have written more, the window may have changed
                let (w, rows) = t.size().map(|s| (s.width, s.height.saturating_sub(1) as usize)).unwrap_or((80, 23));
                let lines = c.conversation_lines(w.max(20) as usize, false);
                let waiting = (!c.approvals.is_empty()).then_some("an agent waits for your approval: Esc");
                if let Some(h) = c.hist.as_mut() {
                    h.refresh(lines, w, rows);
                    t.draw(|f| h.draw(f, waiting)).map_err(|e| e.to_string())?;
                }
                dirty = false;
                tick = Instant::now();
            }
        }
        if c.term_h == 0 && terminal.size().is_ok_and(|s| s.height == 0) {
            // a terminal without rows (closed, or never sized): nothing can be drawn
            c.shutdown(env);
            return Ok(());
        }
        if let Ok(s) = terminal.size() {
            c.width = s.width;
            if s.height != c.term_h {
                c.term_h = s.height;
                c.fill = None;
                c.header = None;
            }
        }
        if c.wipe && alt.is_none() {
            c.wipe = false;
            wipe_term(terminal)?;
            c.fill = Some(0);
            c.header = Some(0);
            c.img_key = None;
            // the header first, then the conversation queued by `resume`
            let conv = std::mem::take(&mut c.pending);
            c.welcome(env);
            c.pending.extend(conv);
            dirty = true;
        }
        if !c.pending.is_empty() && alt.is_none() {
            c.flush_pending(terminal);
            dirty = true;
        }
        let busy = !matches!(c.phase, Phase::Idle);
        let every = if busy { 100 } else if c.buddy_on && c.header.is_some() { 200 } else { u64::MAX };
        if alt.is_none() && (dirty || tick.elapsed() > Duration::from_millis(every)) {
            c.paint_header(terminal, env);
            terminal.draw(|f| draw(f, &c, env)).map_err(|e| e.to_string())?;
            c.apply_cursor_shape();
            dirty = false;
            tick = Instant::now();
        }
        if crate::poll_input(Duration::from_millis(25)).map_err(|e| e.to_string())? {
            loop {
                let ev = event::read().map_err(|e| e.to_string())?;
                match c.on_event(ev, env) {
                    Act::None => {}
                    Act::Quit => {
                        leave_alt(&mut alt);
                        c.shutdown(env);
                        c.flush_pending(terminal);
                        return Ok(());
                    }
                    Act::Native => {
                        c.flush_pending(terminal);
                        c.open_native(env, terminal);
                    }
                    Act::Sessions => {
                        c.flush_pending(terminal);
                        leave_term(terminal);
                        let r = browser::run(&env.project, c.chat_id.as_deref());
                        *terminal = init_term()?;
                        c.fill = Some(0);
                        c.header = Some(0);
                        c.img_key = None;
                        match r {
                            Ok(out) => {
                                if out.deleted_current {
                                    c.chat_id = None;
                                }
                                if let Some(t) = out.renamed_current {
                                    c.title = Some(t);
                                }
                                match out.resume {
                                    Some(id) => c.resume(env, &id),
                                    None => c.redraw_all(env),
                                }
                            }
                            Err(e) => {
                                c.welcome(env);
                                c.flash = Some((e, true));
                            }
                        }
                    }
                    Act::Dashboard => {
                        c.flush_pending(terminal);
                        leave_term(terminal);
                        let r = crate::dashboard::run(env.project.clone(), env.cfg.profiles.clone(), env.cfg.cli.clone(), true);
                        crate::dashboard::load_theme_setting();
                        *terminal = init_term()?;
                        c.fill = Some(0);
                        c.header = Some(0);
                        c.img_key = None;
                        c.welcome(env);
                        if let Err(e) = r {
                            c.flash = Some((e, true));
                        }
                    }
                }
                dirty = true;
                if !crate::poll_input(Duration::ZERO).map_err(|e| e.to_string())? {
                    break;
                }
            }
        }
        while let Ok(m) = c.rx.try_recv() {
            c.on_msg(m, env);
            dirty = true;
        }
        if c.poll_jobs(env) {
            dirty = true;
        }
        // the agent is done: send the next queued message
        if !c.busy() && c.approvals.is_empty() && c.pending.is_empty() {
            if let Some(next) = c.queue.pop_front() {
                let keep = c.input_str();
                c.set_input(&next);
                let act = c.submit(env);
                c.set_input(&keep);
                if matches!(act, Act::Quit) {
                    c.shutdown(env);
                    c.flush_pending(terminal);
                    return Ok(());
                }
                dirty = true;
            }
        }
    }
}

impl Chat {
    fn agent_running(&self) -> String {
        match &self.phase {
            Phase::Running(j) => companion::short(j.kind).to_string(),
            _ => "the agent".into(),
        }
    }

    /// Options of the approval panel for the request in front.
    fn approval_options(&self) -> Vec<String> {
        let Some(r) = self.approvals.front() else { return vec![] };
        let always = match approve::rule_for(&r.tool, &r.input) {
            (_, Some(p)) => format!("Yes, and don't ask again for `{p}` commands in this conversation"),
            (t, None) => format!("Yes, and don't ask again for {t} in this conversation"),
        };
        vec!["Yes".into(), always, format!("No, and tell {} what to do differently", self.agent_running())]
    }

    /// Keys of the approval panel: ↑↓ choose, Enter confirm, 1 2 3 direct, Esc no. False when
    /// the key is not the panel's (it goes to the input box).
    fn approval_key(&mut self, k: &KeyEvent) -> bool {
        let choice = match k.code {
            KeyCode::Up => {
                self.approval_sel = (self.approval_sel + 2) % 3;
                return true;
            }
            KeyCode::Down | KeyCode::Tab => {
                self.approval_sel = (self.approval_sel + 1) % 3;
                return true;
            }
            KeyCode::Enter if self.input.is_empty() => self.approval_sel,
            KeyCode::Char('1') if self.input.is_empty() => 0,
            KeyCode::Char('2') if self.input.is_empty() => 1,
            KeyCode::Char('3') if self.input.is_empty() => 2,
            KeyCode::Esc => 2,
            _ => return false,
        };
        let Some(r) = self.approvals.pop_front() else { return true };
        self.approval_sel = 0;
        match choice {
            0 => r.allow(),
            1 => {
                self.allow_rules.push(approve::rule_for(&r.tool, &r.input));
                r.allow();
                // the other waiting requests it now covers
                let rules = self.allow_rules.clone();
                self.approvals.retain(|x| {
                    let ok = approve::covered(&rules, &x.tool, &x.input);
                    if ok {
                        x.allow();
                    }
                    !ok
                });
            }
            _ => {
                r.deny("The user said no to this action and wants to tell you what to do instead. Stop here and wait for their message.", true);
                for x in self.approvals.drain(..) {
                    x.deny("The user stopped the turn.", true);
                }
                if let Phase::Running(job) = &mut self.phase {
                    job.declined = true;
                }
            }
        }
        true
    }

    fn buddy_label(&self) -> String {
        self.buddy_name.clone().unwrap_or_else(|| self.buddy_kind.label().to_string())
    }

    fn companion_cmd(&mut self, arg: &str) {
        let (word, rest) = arg.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((arg, ""));
        let ok = Style::default().fg(th::ok());
        match word {
            "on" | "off" => {
                self.buddy_on = word == "on";
                let who = self.buddy_label();
                let msg = if self.buddy_on { format!("  {who} is back next to the input box") } else { format!("  {who} is hiding (/companion on to bring it back)") };
                self.info(vec![Line::styled(msg, ok)]);
            }
            "name" if !rest.is_empty() => {
                self.buddy_name = Some(rest.chars().take(14).collect());
                self.buddy_born = Instant::now();
                self.info(vec![Line::styled(format!("  your companion is now called {}", self.buddy_label()), ok)]);
            }
            "name" => {
                self.buddy_name = None;
                self.info(vec![Line::styled(format!("  back to its own name: {}", self.buddy_label()), ok)]);
            }
            "list" => {
                self.companion_gallery();
                return;
            }
            "" | "pet" => {
                self.buddy_on = true;
                self.petted = Some(Instant::now());
                if word.is_empty() {
                    self.info(vec![
                        Line::from(vec![
                            Span::styled(format!("  {}", self.buddy_label()), Style::default().fg(th::accent()).add_modifier(Modifier::BOLD)),
                            Span::styled(format!(" · {} — {}", self.buddy_kind.name(), self.buddy_kind.blurb()), dim()),
                        ]),
                        Line::styled("  thinks while routing, works with the agent's colour, cheers or sulks when a reply ends, naps when idle", dim()),
                        Line::styled("  /companion list (its moods) · pet · name <name> · off", dim()),
                    ]);
                }
            }
            w => match companion::Kind::parse(w) {
                Some(k) => {
                    self.buddy_kind = k;
                    self.buddy_on = true;
                    self.buddy_born = Instant::now();
                    self.info(vec![Line::styled(format!("  {} joins you — {}", self.buddy_label(), k.blurb()), ok)]);
                }
                None => {
                    self.info(vec![Line::styled(
                        format!("  unknown value: {arg} (list | on | off | pet | name <name>)"),
                        Style::default().fg(th::due()),
                    )]);
                    return;
                }
            },
        }
        crate::dashboard::save_companion_setting(self.buddy_on, self.buddy_kind.name(), self.buddy_name.as_deref());
    }

    /// The companion's moods side by side (`/companion list`).
    fn companion_gallery(&mut self) {
        use companion::Mood;
        let col = companion::WIDTH as usize + 2;
        let moods = [(Mood::Idle, "idle"), (Mood::Routing, "routing"), (Mood::Working, "working"), (Mood::Happy, "done"), (Mood::Sad, "failed"), (Mood::Sleepy, "asleep")];
        let per_row = (self.w().saturating_sub(2) / col).clamp(1, moods.len());
        let mut out = vec![Line::from(vec![
            Span::styled(format!("  {}", self.buddy_label()), Style::default().fg(th::accent()).add_modifier(Modifier::BOLD)),
            Span::styled(format!("  · {}", self.buddy_kind.blurb()), dim()),
        ])];
        for chunk in moods.chunks(per_row) {
            let sprites: Vec<Vec<Line<'static>>> = chunk.iter().map(|(m, label)| companion::sample(self.buddy_kind, *m, label)).collect();
            let h = sprites.iter().map(|s| s.len()).max().unwrap_or(0);
            for y in 0..h {
                let mut spans: Vec<Span<'static>> = vec![Span::raw("  ")];
                for s in &sprites {
                    let line = s.get(y).cloned().unwrap_or_default();
                    let w: usize = line.spans.iter().map(|x| x.content.width()).sum();
                    spans.extend(line.spans);
                    spans.push(Span::raw(" ".repeat(col.saturating_sub(w))));
                }
                out.push(Line::from(spans));
            }
        }
        self.info(out);
    }

    /// What the companion shows, derived from the conversation state.
    fn companion_view(&self) -> companion::View {
        use companion::{Mood, View};
        let since = |t: Instant, s: u64| t.elapsed() < Duration::from_secs(s);
        if self.petted.is_some_and(|t| since(t, 3)) {
            return View { mood: Mood::Love, agent: None, say: Some("thanks!".into()) };
        }
        match &self.phase {
            Phase::Routing { .. } => return View { mood: Mood::Routing, agent: None, say: Some("who's free?".into()) },
            Phase::Running(job) => {
                let say = match self.entries.get(job.entry) {
                    Some(Entry::Turn { reply, .. }) if since(reply.started, 4) || reply.parts.is_empty() => Some(format!("→ {}", companion::short(job.kind))),
                    _ => None,
                };
                return View { mood: Mood::Working, agent: Some(job.kind), say };
            }
            Phase::Shell(_) | Phase::Info { .. } => return View { mood: Mood::Working, agent: None, say: None },
            Phase::Idle => {}
        }
        let last = self.entries.iter().enumerate().rev().find_map(|(i, e)| match e {
            Entry::Turn { reply, .. } => Some((i, reply)),
            _ => None,
        });
        if let Some((i, r)) = last {
            if r.ended_at.is_some_and(|t| since(t, 5)) {
                let agent = r.decision.as_ref().map(|d| d.profile.agent);
                let say = Some(companion::after_reply(r.state == State::Done, r.state == State::Interrupted, i));
                let mood = if r.state == State::Done { companion::Mood::Happy } else { companion::Mood::Sad };
                return View { mood, agent, say };
            }
        }
        if since(self.buddy_born, 6) {
            return View { mood: Mood::Idle, agent: None, say: Some("hi!".into()) };
        }
        if !since(self.last_key, 120) {
            let z = ["z", "z z", "z z Z"][(self.last_key.elapsed().as_millis() / 700 % 3) as usize];
            return View { mood: Mood::Sleepy, agent: None, say: Some(z.into()) };
        }
        View { mood: Mood::Idle, agent: None, say: None }
    }

    /// Task state file of this conversation: `<work_dir>/state/<conversation id>.md`.
    fn state_path(&mut self, env: &Env) -> PathBuf {
        let dir = ensure_work_dir(&env.cwd, &env.cfg.chat.work_dir).join("state");
        let _ = std::fs::create_dir_all(&dir);
        let id = self.chat_id.get_or_insert_with(store::new_id).clone();
        dir.join(format!("{id}.md"))
    }

    /// The agent holding the conversation: the one that answered last (not a side question)
    /// and still has its native session; with its configuration and whether that turn ended well.
    fn holder(&self) -> Option<(AgentKind, Profile, bool)> {
        self.entries.iter().rev().find_map(|e| match e {
            Entry::Turn { reply, .. } if !reply.aside => reply.decision.as_ref().map(|d| (d.profile.clone(), reply.state == State::Done)),
            _ => None,
        })
        .filter(|(p, _)| self.sessions[p.agent as usize].is_some())
        .map(|(p, ok)| (p.agent, p, ok))
    }

    /// Miso's verb for the message of entry `entry`: random per run, stable during the turn.
    fn verb(&self, entry: usize) -> &'static str {
        let h = (self.verb_seed ^ (entry as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        VERBS[((h >> 29) % VERBS.len() as u64) as usize]
    }

    fn trust_folder(&mut self, env: &Env) {
        match extras::trust(&env.cwd) {
            Ok(()) => {
                self.trusted = true;
                self.permissions = env.cfg.chat.permissions.clone();
                self.info(vec![Line::styled(format!("  trusted: {} · {}", tilde(&env.cwd), permissions_text(&self.permissions)), Style::default().fg(th::ok()))]);
            }
            Err(e) => self.info(vec![Line::styled(format!("  cannot save: {e}"), Style::default().fg(th::due()))]),
        }
    }

    /// The model family a change leads to (None: automatic routing).
    fn switch_family(&self, env: &Env, to: &Switch) -> Option<(AgentKind, Option<String>)> {
        match to {
            Switch::Auto => None,
            Switch::Profile(i) => Some((env.cfg.profiles[*i].agent, env.cfg.profiles[*i].model.clone())),
            Switch::Triplet(a, m, ..) => Some((*a, Some(m.clone()))),
            Switch::Lock(a, m) => Some((*a, m.clone())),
        }
    }

    fn apply_switch(&mut self, env: &Env, to: Switch) {
        let ok = Style::default().fg(th::ok());
        match to {
            Switch::Auto => {
                self.profile = None;
                self.triplet = None;
                let still = self.lock.as_ref().map(|(a, m)| format!(" · still locked on {} (/lock off)", family_label(*a, m.as_deref()))).unwrap_or_default();
                self.info(vec![Line::styled(format!("  automatic routing{still}"), ok)]);
            }
            Switch::Profile(i) => {
                self.profile = Some(i);
                self.triplet = None;
                let p = &env.cfg.profiles[i];
                self.info(vec![Line::styled(format!("  forced profile: {} ({})", p.id, p.label()), ok)]);
            }
            Switch::Triplet(a, m, e, note) => {
                self.triplet = Some((a, m, e));
                self.profile = None;
                self.info(vec![Line::styled(format!("  forced model: {}{note}", self.forced_label(env).unwrap_or_default()), ok)]);
            }
            Switch::Lock(a, m) => {
                // a forced model would override the lock: the lock replaces it
                self.profile = None;
                self.triplet = None;
                self.info(vec![Line::styled(
                    format!("  locked on {}: every message stays on it, the router only picks the reasoning effort · /lock off to unlock", family_label(a, m.as_deref())),
                    ok,
                )]);
                self.lock = Some((a, m));
            }
        }
    }

    /// Change the model, asking first when the new one has another context window than the
    /// one holding the conversation (compact the session, or know what the new one receives).
    fn request_switch(&mut self, env: &Env, to: Switch) {
        let (Some((ta, tm)), Some((ha, hp, _))) = (self.switch_family(env, &to), self.holder()) else {
            return self.apply_switch(env, to);
        };
        if ha == ta && hp.model == tm {
            return self.apply_switch(env, to);
        }
        let (used, win) = self.sessions[ha as usize].as_ref().map_or((None, None), |s| s.ctx);
        let cur_w = win.or_else(|| extras::known_window(ha, hp.model.as_deref()));
        let tw = extras::known_window(ta, tm.as_deref());
        let (Some(cw), Some(tw)) = (cur_w, tw) else {
            return self.apply_switch(env, to);
        };
        if cw == tw {
            return self.apply_switch(env, to);
        }
        let (cur, target) = (family_label(ha, hp.model.as_deref()), family_label(ta, tm.as_deref()));
        let mut text = vec![format!("{cur} → {target}: context window {} → {} tokens", tokens(cw), tokens(tw))];
        if let Some(u) = used {
            text.push(format!("The conversation fills {} tokens of {cur}'s window.", tokens(u)));
        }
        let mut opts = vec![];
        if ha == ta && ha != AgentKind::Antigravity {
            let must = used.is_some_and(|u| u > tw * 9 / 10);
            text.push(if must {
                format!("It no longer fits in {target}'s window: the session must be compacted first (summarized by {}).", agents_text(&[ha]))
            } else {
                format!("The same session continues with {target}; compacting it first (a summary) leaves it room.")
            });
            opts.push((SwitchOpt::Compact, "Compact the context, then switch".to_string()));
            if !must {
                opts.push((SwitchOpt::Go, "Switch without compacting".to_string()));
            }
        } else {
            text.push(format!(
                "{target} does not share {cur}'s memory: it gets a compacted context, the task state and the latest exchanges sized to its window, not the whole history."
            ));
            opts.push((SwitchOpt::Go, "Switch with the compacted context".to_string()));
        }
        opts.push((SwitchOpt::Cancel, format!("Cancel, stay on {cur}")));
        self.switch_ask = Some(SwitchAsk { to, sel: 0, text, opts });
    }

    fn switch_key(&mut self, k: &KeyEvent, env: &Env) {
        let Some(ask) = self.switch_ask.as_mut() else { return };
        let n = ask.opts.len();
        let pick = match k.code {
            KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => {
                ask.sel = (ask.sel + n - 1) % n;
                return;
            }
            KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
                ask.sel = (ask.sel + 1) % n;
                return;
            }
            KeyCode::Enter => ask.sel,
            KeyCode::Esc => n - 1,
            KeyCode::Char(c) if c.is_ascii_digit() && (1..=n).contains(&(c as usize - '0' as usize)) => c as usize - '1' as usize,
            _ => return,
        };
        let ask = self.switch_ask.take().expect("checked");
        match ask.opts[pick].0 {
            SwitchOpt::Cancel => self.info(vec![Line::styled("  model unchanged", dim())]),
            SwitchOpt::Go => self.apply_switch(env, ask.to),
            SwitchOpt::Compact => {
                self.after_compact = Some(ask.to);
                self.compact(env, "");
                if !matches!(self.phase, Phase::Info { .. }) {
                    self.after_compact = None;
                }
            }
        }
    }

    /// The question asked in a folder seen for the first time.
    fn trust_key(&mut self, k: &KeyEvent, env: &Env) {
        let Some(sel) = self.trust_ask else { return };
        let choice = match k.code {
            KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('j') | KeyCode::Char('k') => {
                self.trust_ask = Some(1 - sel);
                return;
            }
            KeyCode::Enter => sel,
            KeyCode::Char('1') | KeyCode::Char('y') => 0,
            KeyCode::Char('2') | KeyCode::Char('n') | KeyCode::Esc => 1,
            _ => return,
        };
        self.trust_ask = None;
        if choice == 0 {
            self.trust_folder(env);
        } else {
            self.info(vec![Line::styled("  read-only for this run: agents can read the folder, not change it (/trust to change your mind)", dim())]);
        }
    }

    /// `/statusline`: editor, or `/statusline item item…`, `/statusline reset`.
    fn statusline_cmd(&mut self, arg: &str) {
        let arg = arg.trim();
        if arg.is_empty() {
            let mut rows: Vec<(String, bool)> = self.status_items.iter().map(|s| (s.clone(), true)).collect();
            for (name, _) in STATUS_ITEMS {
                if !rows.iter().any(|r| r.0 == *name) {
                    rows.push((name.to_string(), false));
                }
            }
            self.status_pick = Some(StatusPick { sel: 0, rows });
            return;
        }
        let items: Vec<String> = if arg == "reset" || arg == "default" {
            STATUS_DEFAULT.iter().map(|s| s.to_string()).collect()
        } else {
            let words: Vec<&str> = arg.split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty()).collect();
            if let Some(bad) = words.iter().find(|w| !STATUS_ITEMS.iter().any(|(n, _)| n == *w)) {
                let names: Vec<&str> = STATUS_ITEMS.iter().map(|(n, _)| *n).collect();
                self.info(vec![Line::styled(format!("  unknown item \"{bad}\": {}", names.join(", ")), Style::default().fg(th::due()))]);
                return;
            }
            words.iter().map(|w| w.to_string()).collect()
        };
        self.set_status_items(items);
    }

    fn set_status_items(&mut self, items: Vec<String>) {
        crate::dashboard::save_statusline_setting(&items);
        self.info(vec![Line::styled(
            format!("  status line: {}", if items.is_empty() { "empty".to_string() } else { items.join(" · ") }),
            Style::default().fg(th::ok()),
        )]);
        self.status_items = items;
    }

    /// Editor keys: ↑↓ move, Space shows or hides, Shift-↑↓ (or K J) reorders, Enter saves.
    fn status_key(&mut self, k: &KeyEvent) {
        let Some(sp) = &mut self.status_pick else { return };
        let n = sp.rows.len();
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        match k.code {
            KeyCode::Up | KeyCode::Char('K') if shift || k.code == KeyCode::Char('K') => {
                if sp.sel > 0 {
                    sp.rows.swap(sp.sel, sp.sel - 1);
                    sp.sel -= 1;
                }
            }
            KeyCode::Down | KeyCode::Char('J') if shift || k.code == KeyCode::Char('J') => {
                if sp.sel + 1 < n {
                    sp.rows.swap(sp.sel, sp.sel + 1);
                    sp.sel += 1;
                }
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => sp.sel = (sp.sel + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => sp.sel = (sp.sel + 1) % n,
            KeyCode::Char(' ') | KeyCode::Char('x') => sp.rows[sp.sel].1 = !sp.rows[sp.sel].1,
            KeyCode::Char('r') => {
                let def: Vec<String> = STATUS_DEFAULT.iter().map(|s| s.to_string()).collect();
                let mut rows: Vec<(String, bool)> = def.iter().map(|s| (s.clone(), true)).collect();
                for (name, _) in STATUS_ITEMS {
                    if !def.iter().any(|d| d == name) {
                        rows.push((name.to_string(), false));
                    }
                }
                sp.rows = rows;
            }
            KeyCode::Enter => {
                let items: Vec<String> = sp.rows.iter().filter(|r| r.1).map(|r| r.0.clone()).collect();
                self.status_pick = None;
                self.set_status_items(items);
            }
            KeyCode::Esc | KeyCode::Char('q') => self.status_pick = None,
            _ => {}
        }
    }

    fn open_theme_picker(&mut self) {
        let follow = crate::dashboard::theme_follows();
        let cur = th::index();
        self.theme_pick = Some(ThemePick { sel: if follow { 0 } else { cur + 1 }, original: cur, original_follow: follow });
    }

    /// Picker keys: moving previews the theme on the whole terminal, Enter keeps it, Esc restores.
    fn theme_key(&mut self, k: &KeyEvent) {
        let Some(tp) = &mut self.theme_pick else { return };
        let n = th::THEMES.len() + 1;
        let preview = |sel: usize| {
            let i = if sel == 0 { th::second_brain().or_else(|| th::by_name("kanso-zen")).unwrap_or(0) } else { sel - 1 };
            th::set(i);
            apply_colors();
        };
        match k.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                tp.sel = (tp.sel + n - 1) % n;
                preview(tp.sel);
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                tp.sel = (tp.sel + 1) % n;
                preview(tp.sel);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                tp.sel = 0;
                preview(0);
            }
            KeyCode::End | KeyCode::Char('G') => {
                tp.sel = n - 1;
                preview(n - 1);
            }
            KeyCode::Enter => {
                let follow = tp.sel == 0;
                preview(tp.sel);
                crate::dashboard::save_theme_setting(if follow { "follow" } else { th::current().name });
                self.theme_pick = None;
                let t = th::current();
                self.info(vec![Line::from(vec![
                    Span::styled("  theme ", dim()),
                    Span::styled(t.label, bold()),
                    Span::styled(if follow { "  (following second-brain)" } else { "" }, dim()),
                    Span::styled("  · also used by miso dash; lines already shown keep their colours", dim()),
                ])]);
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                th::set(tp.original);
                apply_colors();
                let _ = tp.original_follow;
                self.theme_pick = None;
            }
            _ => {}
        }
    }

    /// The forced choice, as shown to the user ("claude-opus-high", "codex/gpt-6.2-sol/xhigh").
    fn forced_label(&self, env: &Env) -> Option<String> {
        if let Some((a, m, e)) = &self.triplet {
            return Some(format!("{}/{m}{}", agents_text(&[*a]), e.as_deref().map(|e| format!("/{e}")).unwrap_or_default()));
        }
        self.profile.map(|i| env.cfg.profiles[i].id.clone())
    }

    fn forced_agent(&self, env: &Env) -> Option<AgentKind> {
        self.triplet.as_ref().map(|t| t.0).or(self.profile.map(|i| env.cfg.profiles[i].agent))
    }

    fn manual(&self, env: &Env) -> ManualChoice {
        match &self.triplet {
            Some((a, m, e)) => ManualChoice { profile: None, agent: Some(a.to_string()), model: Some(m.clone()), effort: e.clone() },
            None => ManualChoice { profile: self.profile.map(|i| env.cfg.profiles[i].id.clone()), agent: None, model: None, effort: None },
        }
    }

    fn catalog(&self) -> Option<crate::catalog::Catalog> {
        self.catalog.lock().ok().and_then(|g| g.clone())
    }

    /// Key that stops a running reply: with vim keys, Esc first leaves Insert mode.
    fn stop_key(&self) -> &'static str {
        if self.vim_on && self.vim.mode == vim::Mode::Insert {
            "Ctrl-C"
        } else {
            "Esc"
        }
    }

    /// Block cursor in vim Normal mode, bar in Insert mode, the user's shape otherwise.
    fn apply_cursor_shape(&mut self) {
        let want = self.vim_on.then_some(self.vim.mode == vim::Mode::Normal);
        if want.is_some() != self.cursor_block.is_some() || want != self.cursor_block {
            let st = match want {
                Some(true) => SetCursorStyle::SteadyBlock,
                Some(false) => SetCursorStyle::SteadyBar,
                None => SetCursorStyle::DefaultUserShape,
            };
            let _ = execute!(std::io::stdout(), st);
            self.cursor_block = want;
        }
    }

    fn flush_pending(&mut self, terminal: &mut DefaultTerminal) {
        // a closed terminal reports 0 rows, and ratatui's insert_before then loops forever
        // (chunks of min(lines, rows) = 0 lines): nothing to write on, drop the lines
        let _ = terminal.autoresize();
        if crate::term_gone() || terminal.size().map_or(true, |s| s.height == 0 || s.width == 0) {
            self.pending.clear();
            return;
        }
        let mut lines = std::mem::take(&mut self.pending);
        // fresh screen: write from the top down into the empty rows above the input area
        if let Some(y) = self.fill {
            let top = terminal.get_frame().area().y;
            let k = (top.saturating_sub(y) as usize).min(lines.len());
            if k > 0 {
                let rest = lines.split_off(k);
                let w = terminal.size().map(|s| s.width).unwrap_or(80);
                let mut buf = ratatui::buffer::Buffer::empty(Rect { x: 0, y, width: w, height: k as u16 });
                let area = buf.area;
                Paragraph::new(std::mem::replace(&mut lines, rest)).style(base()).render(area, &mut buf);
                hide_wide_tails(&mut buf);
                let cells: Vec<(u16, u16, &ratatui::buffer::Cell)> = buf
                    .content
                    .iter()
                    .enumerate()
                    .map(|(i, cell)| {
                        let (x, y) = buf.pos_of(i);
                        (x, y, cell)
                    })
                    .collect();
                let be = terminal.backend_mut();
                let _ = ratatui::backend::Backend::draw(be, cells.into_iter());
                let _ = ratatui::backend::Backend::flush(be);
            }
            let next = y + k as u16;
            self.fill = if next >= top { None } else { Some(next) };
        }
        // the lines below scroll the screen up: the header goes with them
        if let Some(h) = self.header {
            let h = h - lines.len() as i32;
            self.header = if h + companion::ROWS as i32 > 0 { Some(h) } else { None };
        }
        // chunks: insert_before draws through a buffer as tall as the batch
        for chunk in lines.chunks(200) {
            let v = chunk.to_vec();
            let _ = terminal.insert_before(v.len() as u16, |buf| {
                Paragraph::new(v).style(base()).render(buf.area, buf);
                hide_wide_tails(buf);
            });
        }
    }

    fn emit(&mut self, lines: Vec<Line<'static>>) {
        self.pending.extend(lines);
    }

    fn info(&mut self, lines: Vec<Line<'static>>) {
        self.pending.push(Line::raw(""));
        self.pending.extend(lines);
    }

    fn w(&self) -> usize {
        self.width.max(20) as usize
    }

    /// The banner text beside the companion (5 rows).
    /// Three short lines, like Claude Code's: name and version, agents and permissions, folder.
    fn header_text(&self, env: &Env) -> Vec<Line<'static>> {
        let mut agents = vec![];
        for (i, a) in ["claude", "codex", "agy"].iter().enumerate() {
            if i > 0 {
                agents.push(Span::styled(" · ", dim()));
            }
            agents.push(Span::styled(a.to_string(), Style::default().fg(th::agent(a))));
        }
        agents.push(Span::styled(format!(" · permissions {}", self.permissions), dim()));
        let home = std::env::var("HOME").unwrap_or_default();
        let project = match env.project.strip_prefix(&home) {
            Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
            _ => env.project.clone(),
        };
        vec![
            Line::from(vec![
                Span::styled("Miso", Style::default().fg(th::text()).add_modifier(Modifier::BOLD)),
                Span::styled(format!(" v{}", env!("CARGO_PKG_VERSION")), dim()),
            ]),
            Line::from(agents),
            Line::styled(project, dim()),
        ]
    }

    fn header_lines(&self, env: &Env) -> Vec<Line<'static>> {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
        let sprite = self.buddy_on && self.width >= companion::MIN_TERM_WIDTH;
        let how = match (sprite, kitty::cell_px().is_some()) {
            (false, _) => companion::Sprite::Hidden,
            (true, true) => companion::Sprite::Image,
            (true, false) => companion::Sprite::Text,
        };
        companion::header(&self.companion_view(), self.buddy_kind, ms, self.header_text(env), self.w(), how)
    }

    fn welcome(&mut self, env: &Env) {
        let mut l = self.header_lines(env);
        l.push(Line::raw(""));
        self.emit(l);
    }

    /// Repaint the header where it is on screen (animation); only its visible rows.
    fn paint_header(&mut self, terminal: &mut DefaultTerminal, env: &Env) {
        let Some(top) = self.header else { return };
        if !self.pending.is_empty() {
            return;
        }
        // not before it is written, and never over the input area
        let limit = match self.fill {
            Some(y) => y as i32,
            None => terminal.get_frame().area().y as i32,
        };
        let lines = self.header_lines(env);
        let first = (-top).max(0) as usize;
        let rows: Vec<Line<'static>> = lines.into_iter().enumerate().filter(|(i, _)| *i >= first && top + (*i as i32) < limit).map(|(_, l)| l).collect();
        if rows.is_empty() {
            return;
        }
        let w = terminal.size().map(|s| s.width).unwrap_or(80);
        let mut buf = ratatui::buffer::Buffer::empty(Rect { x: 0, y: (top + first as i32) as u16, width: w, height: rows.len() as u16 });
        let area = buf.area;
        Paragraph::new(rows).style(base()).render(area, &mut buf);
        hide_wide_tails(&mut buf);
        let cells: Vec<(u16, u16, &ratatui::buffer::Cell)> = buf
            .content
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let (x, y) = buf.pos_of(i);
                (x, y, cell)
            })
            .collect();
        let be = terminal.backend_mut();
        let _ = ratatui::backend::Backend::hide_cursor(be);
        let _ = ratatui::backend::Backend::draw(be, cells.into_iter());
        let _ = ratatui::backend::Backend::flush(be);
        self.paint_image(top, limit);
    }

    /// kitty: the companion as a picture over the header's first cells (re-sent only when the
    /// frame changes; left in place, and scrolled by kitty, once the header leaves the screen).
    fn paint_image(&mut self, top: i32, limit: i32) {
        let shown = self.buddy_on && self.width >= companion::MIN_TERM_WIDTH;
        let Some(cell) = kitty::cell_px().filter(|_| shown) else {
            if self.img_key.take().is_some() {
                let _ = std::io::stdout().write_all(&kitty::clear());
                let _ = std::io::stdout().flush();
            }
            return;
        };
        if top < 0 || top + companion::ROWS as i32 > limit {
            return;
        }
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
        let (key, w, h, px) = companion::image(self.buddy_kind, &self.companion_view(), ms);
        if self.img_key.as_deref() == Some(key.as_str()) {
            return;
        }
        let (cols, rows) = (companion::WIDTH as u32, companion::ROWS as u32);
        let (iw, ih, data) = kitty::rgba(w, h, &px, cols, rows, cell);
        let mut out = std::io::stdout();
        let _ = write!(out, "\x1b7\x1b[{};1H", top + 1);
        let _ = out.write_all(&kitty::place(iw, ih, &data, cols, rows));
        let _ = write!(out, "\x1b8");
        let _ = out.flush();
        self.img_key = Some(key);
    }

    fn reply_mut(&mut self, entry: usize) -> Option<&mut Reply> {
        match self.entries.get_mut(entry) {
            Some(Entry::Turn { reply, .. }) => Some(reply),
            _ => None,
        }
    }

    /// The conversation full screen, `up` lines above its end.
    fn open_history(&mut self, up: usize) {
        let rows = self.term_h.saturating_sub(1) as usize;
        let lines = self.conversation_lines(self.w(), false);
        // nothing above the screen: nothing to scroll back to
        if lines.len() > rows.saturating_sub(VIEW_H as usize) {
            self.hist = Some(history::History::new(lines, self.width, rows, up));
        }
    }

    fn busy(&self) -> bool {
        !matches!(self.phase, Phase::Idle)
    }

    /// Write the finished parts of a reply to the scrollback.
    fn sync(&mut self, entry: usize) {
        let w = self.w();
        let root = self.root.clone();
        let full = self.tools_full;
        let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(entry) else { return };
        let mut out = vec![];
        if !reply.head_done && (reply.decision.is_some() || reply.ended()) {
            out.extend(render_head(reply, w));
            reply.head_done = true;
        }
        let running = reply.state == State::Running;
        while reply.committed < reply.parts.len() {
            let i = reply.committed;
            let end = segment_end(&reply.parts, i, full);
            let seg = &reply.parts[i..end];
            let last = end == reply.parts.len();
            if last && running {
                if let [Part::Text(t)] = seg {
                    // the text being written: its finished paragraphs go to the scrollback now
                    let b = stable_prefix(t);
                    if b > 0 {
                        let lines = markdown::render(&t[..b], w, "  ", &root);
                        if lines.len() > reply.text_lines {
                            if reply.text_lines == 0 {
                                out.push(Line::raw(""));
                            }
                            let n = lines.len();
                            out.extend(lines.into_iter().skip(reply.text_lines));
                            reply.text_lines = n;
                        }
                    }
                    break;
                }
            }
            // a group of tools may still grow; a running command waits for its result
            let group = seg.len() > 1 || (!full && matches!(&seg[0], Part::Tool(t) if quiet(t)));
            if running && ((group && last) || seg.iter().any(|p| matches!(p, Part::Tool(t) if t.pending()))) {
                break;
            }
            match seg {
                // a text partly written already: only its rest
                [Part::Text(t)] if reply.text_lines > 0 => out.extend(markdown::render(t, w, "  ", &root).into_iter().skip(reply.text_lines)),
                _ => out.extend(render_segment(seg, w, &root, full, None)),
            }
            reply.text_lines = 0;
            reply.committed = end;
        }
        if reply.ended() && !reply.foot_done {
            out.extend(render_foot(reply, w));
            reply.foot_done = true;
        }
        self.pending.extend(out);
    }

    // ── input ──

    fn on_event(&mut self, ev: Event, env: &Env) -> Act {
        if let Some(h) = self.hist.as_mut() {
            let out = match &ev {
                Event::Key(k) if k.kind != KeyEventKind::Release => h.key(k),
                Event::Mouse(m) => h.mouse(m),
                Event::Paste(_) => history::Out::Close,
                _ => history::Out::Stay,
            };
            match out {
                history::Out::Stay => return Act::None,
                history::Out::Close => {
                    self.hist = None;
                    if !matches!(ev, Event::Paste(_)) {
                        return Act::None;
                    }
                }
                history::Out::Type => self.hist = None,
            }
        }
        match ev {
            Event::Mouse(m) => {
                if m.kind == ratatui::crossterm::event::MouseEventKind::ScrollUp {
                    self.open_history(3);
                }
            }
            Event::Paste(s) => {
                // a dropped or pasted image file is attached, not typed
                if let Some(p) = extras::image_path(&s, &env.cwd) {
                    self.attach(p);
                    return Act::None;
                }
                if let Some(q) = self.search.as_mut() {
                    q.query.push_str(&s.replace(['\r', '\n'], " "));
                    self.search_step(false);
                    return Act::None;
                }
                let s: String = s.chars().filter(|c| *c != '\r').collect();
                // a large block becomes a marker; the text is put back when sent
                let s = if extras::is_large_paste(&s) { extras::store_paste(&s) } else { s };
                for ch in s.chars() {
                    self.insert(if ch == '\t' { ' ' } else { ch });
                }
                self.refresh_popup(env);
            }
            Event::FocusGained => {
                self.focused = Some(true);
                self.clip_focus.store(true, Ordering::Relaxed);
            }
            Event::FocusLost => {
                self.focused = Some(false);
                self.clip_focus.store(false, Ordering::Relaxed);
            }
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                self.last_key = Instant::now();
                let a = self.on_key(k, env);
                self.refresh_popup(env);
                return a;
            }
            _ => {}
        }
        Act::None
    }

    fn on_key(&mut self, k: KeyEvent, env: &Env) -> Act {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        self.flash = None;
        let ctrl_c = ctrl && k.code == KeyCode::Char('c');
        // the approval panel takes its own keys; letters still go to the input box (to type the
        // next message, queued)
        if !self.approvals.is_empty() && !ctrl_c && self.approval_key(&k) {
            return Act::None;
        }
        if self.trust_ask.is_some() && !ctrl_c {
            self.trust_key(&k, env);
            return Act::None;
        }
        if self.switch_ask.is_some() && !ctrl_c {
            self.switch_key(&k, env);
            return Act::None;
        }
        if self.theme_pick.is_some() {
            self.theme_key(&k);
            return Act::None;
        }
        if self.status_pick.is_some() {
            self.status_key(&k);
            return Act::None;
        }
        if let Some(mp) = self.model_pick.as_mut() {
            if let Some(done) = mp.key(&k) {
                self.model_pick = None;
                match done {
                    None => {}
                    Some(modelpick::Pick::Auto) => {
                        self.lock = None;
                        self.request_switch(env, Switch::Auto);
                    }
                    Some(modelpick::Pick::Use(a, m, e)) => self.request_switch(env, Switch::Triplet(a, m, e, String::new())),
                    Some(modelpick::Pick::Lock(a, m)) => self.request_switch(env, Switch::Lock(a, Some(m))),
                }
            }
            return Act::None;
        }
        if self.search.is_some() {
            self.search_key(&k);
            return Act::None;
        }
        // Ctrl-R: reverse search in the history (vim's own Ctrl-R, redo, stays in Normal mode)
        if ctrl && k.code == KeyCode::Char('r') && !(self.vim_on && self.vim.mode == vim::Mode::Normal) {
            self.search = Some(Search { query: String::new(), at: None, saved: self.input_str() });
            return Act::None;
        }
        if ctrl && k.code == KeyCode::Char('v') {
            match extras::clipboard_image() {
                Ok(p) => self.attach(p),
                Err(e) => self.flash = Some((format!("Ctrl-V: {e} (text is pasted with the terminal's own paste)"), false)),
            }
            return Act::None;
        }
        // completion popup first
        if self.popup.is_some() {
            match k.code {
                KeyCode::Up => {
                    let p = self.popup.as_mut().expect("popup");
                    p.sel = p.sel.checked_sub(1).unwrap_or(p.items.len().saturating_sub(1));
                    return Act::None;
                }
                KeyCode::Down => {
                    let p = self.popup.as_mut().expect("popup");
                    p.sel = (p.sel + 1) % p.items.len().max(1);
                    return Act::None;
                }
                KeyCode::Esc => {
                    self.popup = None;
                    self.popup_dismissed = Some(self.input_str());
                    return Act::None;
                }
                KeyCode::Tab => {
                    self.accept_popup();
                    return Act::None;
                }
                KeyCode::Enter if !k.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) => {
                    let kind = self.popup.as_ref().map(|p| p.kind);
                    // the typed token is already the selected item: Enter sends
                    let typed = self.popup.as_ref().is_some_and(|p| {
                        let tok: String = self.input[p.start..self.cursor].iter().collect();
                        p.items.get(p.sel).is_some_and(|it| it.insert == tok)
                    });
                    if typed && kind != Some(PopKind::Arg) {
                        self.popup = None;
                        return self.submit(env);
                    }
                    let run = self.accept_popup();
                    // a command without arguments or a completed argument runs right away
                    if run || kind == Some(PopKind::Arg) {
                        return self.submit(env);
                    }
                    return Act::None;
                }
                _ => {}
            }
        }
        if self.vim_on {
            // Esc in Normal mode with nothing pending stops a running reply (below)
            let stop = self.vim.mode == vim::Mode::Normal && k.code == KeyCode::Esc && self.vim.pending_text().is_empty();
            if !stop {
                let mut buf = std::mem::take(&mut self.input);
                let mut cur = self.cursor;
                let out = self.vim.key(&k, &mut buf, &mut cur);
                self.input = buf;
                self.cursor = cur.min(self.input.len());
                match out {
                    vim::Out::Handled => return Act::None,
                    vim::Out::Submit => return self.submit(env),
                    vim::Out::History(d) => {
                        self.history_move(d);
                        if self.vim.mode == vim::Mode::Normal {
                            self.cursor = self.input.len().saturating_sub(1);
                        }
                        return Act::None;
                    }
                    vim::Out::Pass => {}
                }
            }
        }
        match k.code {
            KeyCode::Char('q') if ctrl => return Act::Quit,
            KeyCode::Char('c') if ctrl => {
                if self.busy() {
                    self.cancel();
                } else if !self.input.is_empty() {
                    self.set_input("");
                } else {
                    return Act::Quit;
                }
            }
            KeyCode::Esc if self.busy() => self.cancel(),
            KeyCode::Up if k.modifiers.contains(KeyModifiers::ALT) && !self.queue.is_empty() => {
                if let Some(q) = self.queue.pop_back() {
                    self.set_input(&q);
                }
            }
            KeyCode::PageUp => self.open_history(self.term_h.saturating_sub(3) as usize),
            KeyCode::Char('o') if ctrl => return self.guard_idle(Act::Native, "open the native TUI"),
            KeyCode::Char('d') if ctrl => return self.guard_idle(Act::Dashboard, "open the dashboard"),
            KeyCode::Char('s') if ctrl => return self.guard_idle(Act::Sessions, "open the sessions"),
            KeyCode::Enter if k.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) => self.insert('\n'),
            KeyCode::Char('j') if ctrl => self.insert('\n'),
            KeyCode::Enter => {
                // trailing backslash = new line (as in claude)
                if self.cursor > 0 && self.cursor == self.input.len() && self.input[self.cursor - 1] == '\\' {
                    self.input.pop();
                    self.cursor -= 1;
                    self.insert('\n');
                } else {
                    return self.submit(env);
                }
            }
            // as in Claude Code: Shift-Tab cycles the mode (edits → auto → plan)
            KeyCode::BackTab => self.cycle_mode(),
            KeyCode::Char('m') if k.modifiers.contains(KeyModifiers::ALT) => self.cycle_profile(env),
            // while an agent works, Tab queues the message instead of sending it into the turn
            KeyCode::Tab if self.busy() && !self.input.is_empty() => self.enqueue(),
            KeyCode::Backspace if self.cursor == 0 && self.input.is_empty() && !self.images.is_empty() => {
                self.images.pop();
            }
            KeyCode::Up if !self.input.contains(&'\n') => self.history_move(-1),
            KeyCode::Down if !self.input.contains(&'\n') => self.history_move(1),
            KeyCode::Char('u') if ctrl => {
                self.input.drain(..self.cursor);
                self.cursor = 0;
            }
            KeyCode::Char('k') if ctrl => self.input.truncate(self.cursor),
            KeyCode::Char('w') if ctrl => {
                let mut i = self.cursor;
                while i > 0 && self.input[i - 1].is_whitespace() {
                    i -= 1;
                }
                while i > 0 && !self.input[i - 1].is_whitespace() {
                    i -= 1;
                }
                self.input.drain(i..self.cursor);
                self.cursor = i;
            }
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.input.len(),
            KeyCode::Char(ch) if !ctrl => self.insert(ch),
            KeyCode::Backspace if self.cursor > 0 => {
                // a paste marker goes as a whole
                let start = self.marker_at(|_, e| e == self.cursor).map_or(self.cursor - 1, |(s, _)| s);
                self.input.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Delete if self.cursor < self.input.len() => {
                let end = self.marker_at(|s, _| s == self.cursor).map_or(self.cursor + 1, |(_, e)| e);
                self.input.drain(self.cursor..end);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.len(),
            _ => {}
        }
        Act::None
    }

    fn guard_idle(&mut self, a: Act, what: &str) -> Act {
        if self.busy() {
            self.flash = Some((format!("Wait for the reply to finish (or press Esc) to {what}."), true));
            Act::None
        } else {
            a
        }
    }

    fn insert(&mut self, ch: char) {
        self.input.insert(self.cursor, ch);
        self.cursor += 1;
        self.hist_pos = None;
    }

    /// The paste marker of the input (char positions start..end) matching `f`.
    fn marker_at(&self, f: impl Fn(usize, usize) -> bool) -> Option<(usize, usize)> {
        let text = self.input_str();
        let ch = |b: usize| text[..b].chars().count();
        extras::paste_markers(&text).into_iter().map(|(s, e, _)| (ch(s), ch(e))).find(|&(s, e)| f(s, e))
    }

    fn input_str(&self) -> String {
        self.input.iter().collect()
    }

    fn set_input(&mut self, s: &str) {
        self.input = s.chars().collect();
        self.cursor = self.input.len();
    }

    /// Queue the input: sent when the agent is done (Alt-↑ takes the last one back).
    fn enqueue(&mut self) {
        let text = self.input_str().trim().to_string();
        if text.is_empty() {
            return;
        }
        self.popup = None;
        self.queue.push_back(text);
        self.set_input("");
        self.vim.reset();
    }

    /// Send `text` into the running codex turn (`turn/steer`); false when not possible.
    fn steer(&mut self, text: &str) -> bool {
        let Phase::Running(job) = &self.phase else { return false };
        if job.interrupt.is_some() || !job.ctl.as_ref().is_some_and(|c| c.steer(text)) {
            return false;
        }
        let entry = job.entry;
        if let Some(rep) = self.reply_mut(entry) {
            rep.streaming = false;
            rep.parts.push(Part::Steer(text.to_string()));
        }
        self.sync(entry);
        true
    }

    fn attach(&mut self, p: PathBuf) {
        if self.images.len() >= 8 {
            self.flash = Some(("8 images at most per message".into(), true));
            return;
        }
        self.flash = Some((format!("image attached: {} (Backspace on an empty line removes it)", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()), false));
        self.images.push(p);
    }

    /// Shift-Tab: all → plan (read-only) → edits → auto → all.
    fn cycle_mode(&mut self) {
        if !self.trusted {
            self.flash = Some(("This folder is not trusted yet: /trust to let agents edit it.".into(), true));
            return;
        }
        self.permissions = match self.permissions.as_str() {
            "all" => "read",
            "read" => "edits",
            "edits" => "auto",
            _ => "all",
        }
        .into();
        self.flash = Some((format!("mode: {}", mode_label(&self.permissions)), self.permissions == "all"));
    }

    fn search_step(&mut self, older: bool) {
        let Some(q) = self.search.as_mut() else { return };
        let before = match (q.at, older) {
            (Some(i), true) => i,
            _ => self.history.len(),
        };
        if let Some(i) = extras::search(&self.history, &q.query, before) {
            q.at = Some(i);
        } else if !older {
            q.at = None;
        }
    }

    fn search_key(&mut self, k: &KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('r') if ctrl => self.search_step(true),
            KeyCode::Esc => {
                let q = self.search.take().expect("search");
                self.set_input(&q.saved);
            }
            KeyCode::Char('c' | 'g') if ctrl => {
                let q = self.search.take().expect("search");
                self.set_input(&q.saved);
            }
            KeyCode::Enter | KeyCode::Tab | KeyCode::Right | KeyCode::Left => {
                let q = self.search.take().expect("search");
                let found = q.at.map(|i| self.history[i].clone()).unwrap_or(q.saved);
                self.set_input(&found);
                self.popup_dismissed = Some(found);
            }
            KeyCode::Backspace => {
                if let Some(q) = self.search.as_mut() {
                    q.query.pop();
                }
                self.search_step(false);
            }
            KeyCode::Char(ch) if !ctrl => {
                if let Some(q) = self.search.as_mut() {
                    q.query.push(ch);
                }
                self.search_step(false);
            }
            _ => {}
        }
    }

    fn history_move(&mut self, d: isize) {
        if self.history.is_empty() {
            return;
        }
        let n = self.history.len();
        let pos = match (self.hist_pos, d < 0) {
            (None, true) => Some(n - 1),
            (None, false) => None,
            (Some(p), true) => Some(p.saturating_sub(1)),
            (Some(p), false) if p + 1 < n => Some(p + 1),
            (Some(_), false) => None,
        };
        let s = pos.map(|p| self.history[p].clone()).unwrap_or_default();
        self.set_input(&s);
        self.hist_pos = pos;
        // browsing history must not pop completion lists up
        self.popup_dismissed = Some(s);
    }

    /// Maj-Tab: auto → each enabled profile → auto.
    fn cycle_profile(&mut self, env: &Env) {
        let next = |from: usize| (from..env.cfg.profiles.len()).find(|&i| env.cfg.profiles[i].enabled);
        self.triplet = None;
        self.profile = match self.profile {
            None => next(0),
            Some(i) => next(i + 1),
        };
    }

    // ── completion ──

    fn refresh_popup(&mut self, env: &Env) {
        let input = self.input_str();
        if self.popup_dismissed.as_deref() == Some(input.as_str()) {
            self.popup = None;
            return;
        }
        self.popup_dismissed = None;
        let before: String = self.input[..self.cursor].iter().collect();
        let start = before.rfind(char::is_whitespace).map(|i| before[..i].chars().count() + 1).unwrap_or(0);
        let token: String = self.input[start..self.cursor].iter().collect();
        let prev = self.popup.as_ref().map(|p| (p.kind, p.sel));
        let mut items: Vec<PopItem> = vec![];
        let mut kind = PopKind::Command;

        // arguments of /model and /permissions
        let arg_of = |cmd: &str| before.strip_prefix(&format!("/{cmd} ")).filter(|r| !r.contains(char::is_whitespace)).map(String::from);
        if let Some(q) = arg_of("model") {
            kind = PopKind::Arg;
            let mut all = vec![PopItem { insert: "auto".into(), label: "auto".into(), detail: "automatic routing (selector + quotas)".into() }];
            all.extend(env.cfg.profiles.iter().filter(|p| p.enabled).map(|p| PopItem { insert: p.id.clone(), label: p.id.clone(), detail: format!("profile · {}", p.label()) }));
            // every native model × effort, as in the CLIs' own /model menus
            if let Some(cat) = self.catalog() {
                for m in &cat.models {
                    let a = agents_text(&[m.agent]);
                    let desc = if m.description.is_empty() || m.description == m.label { m.label.clone() } else { format!("{} — {}", m.label, m.description) };
                    if m.efforts.is_empty() {
                        all.push(PopItem { insert: format!("{a}/{}", m.id), label: format!("{a}/{}", m.id), detail: desc });
                    } else {
                        for e in &m.efforts {
                            let def = if m.default_effort.as_deref() == Some(e.as_str()) { " (default)" } else { "" };
                            all.push(PopItem {
                                insert: format!("{a}/{}/{e}", m.id),
                                label: format!("{a}/{}/{e}", m.id),
                                detail: format!("{e}{def} · {desc}"),
                            });
                        }
                    }
                }
            }
            items = complete::best(&q, &all, |i| i.label.as_str(), 200).into_iter().cloned().collect();
        } else if let Some(q) = arg_of("lock") {
            kind = PopKind::Arg;
            let mut all = vec![PopItem { insert: "off".into(), label: "off".into(), detail: "unlock: automatic routing again".into() }];
            let mut seen = std::collections::HashSet::new();
            let mut add = |a: AgentKind, m: Option<&str>, detail: String| {
                let l = family_label(a, m);
                if seen.insert(l.clone()) {
                    all.push(PopItem { insert: l.clone(), label: l, detail });
                }
            };
            for p in env.cfg.profiles.iter().filter(|p| p.enabled) {
                add(p.agent, p.model.as_deref(), format!("profile {}", p.id));
            }
            if let Some(cat) = self.catalog() {
                for m in &cat.models {
                    let w = extras::known_window(m.agent, Some(&m.id)).map(|w| format!(" · {} window", tokens(w))).unwrap_or_default();
                    add(m.agent, Some(&m.id), format!("{}{w}", m.label));
                }
            }
            items = complete::best(&q, &all, |i| i.label.as_str(), 200).into_iter().cloned().collect();
        } else if let Some(q) = arg_of("resume") {
            kind = PopKind::Arg;
            let all: Vec<PopItem> = store::list(Some(&env.project))
                .iter()
                .map(|c| PopItem {
                    insert: c.id.clone(),
                    label: adapters::short(&c.title, 40),
                    detail: format!("{} · {} msg · {}", store::ago(c.updated_at), c.messages(), c.agents().join(", ")),
                })
                .collect();
            items = complete::best(&q, &all, |i| i.label.as_str(), 50).into_iter().cloned().collect();
        } else if let Some(q) = arg_of("theme") {
            kind = PopKind::Arg;
            let sb = th::second_brain().map(|i| th::THEMES[i].label).unwrap_or("—");
            let mut all = vec![PopItem { insert: "follow".into(), label: "follow".into(), detail: format!("follow second-brain ({sb})") }];
            all.extend(th::THEMES.iter().map(|t| PopItem { insert: t.name.into(), label: t.name.into(), detail: t.label.into() }));
            items = complete::best(&q, &all, |i| i.label.as_str(), 50).into_iter().cloned().collect();
        } else if let Some(q) = arg_of("vim") {
            kind = PopKind::Arg;
            let all: Vec<PopItem> = [("on", "Normal / Insert modes, vim motions and operators"), ("off", "plain line editing")]
                .iter()
                .map(|(v, d)| PopItem { insert: v.to_string(), label: v.to_string(), detail: d.to_string() })
                .collect();
            items = complete::best(&q, &all, |i| i.label.as_str(), 2).into_iter().cloned().collect();
        } else if let Some(q) = arg_of("permissions") {
            kind = PopKind::Arg;
            let all: Vec<PopItem> = ["all", "read", "edits", "auto"]
                .iter()
                .map(|l| PopItem { insert: l.to_string(), label: l.to_string(), detail: permissions_text(l).to_string() })
                .collect();
            items = complete::best(&q, &all, |i| i.label.as_str(), 3).into_iter().cloned().collect();
        } else if let Some(q) = token.strip_prefix('/').filter(|_| start == 0) {
            let mut all: Vec<PopItem> = complete::COMMANDS
                .iter()
                .map(|c| PopItem {
                    insert: format!("/{}", c.name),
                    label: format!("/{} {}", c.name, c.args).trim_end().to_string(),
                    detail: c.help.to_string(),
                })
                .collect();
            all.extend(self.skills.iter().map(|s| PopItem {
                insert: format!("/{}", s.name),
                label: format!("/{}", s.name),
                detail: format!("skill · {} · {}", agents_text(&s.agents), s.description),
            }));
            all.extend(self.commands.iter().map(|c| PopItem { insert: format!("/{}", c.name), label: format!("/{}", c.name), detail: format!("prompt · {}", c.description) }));
            items = complete::best(q, &all, |i| &i.insert[1..], 50).into_iter().cloned().collect();
        } else if let Some(q) = token.strip_prefix('$') {
            kind = PopKind::Skill;
            let all: Vec<PopItem> = self
                .skills
                .iter()
                .map(|s| PopItem {
                    insert: format!("${}", s.name),
                    label: format!("${}", s.name),
                    detail: format!("{} · {}", agents_text(&s.agents), s.description),
                })
                .collect();
            items = complete::best(q, &all, |i| &i.insert[1..], 50).into_iter().cloned().collect();
        } else if let Some(q) = token.strip_prefix('@') {
            kind = PopKind::File;
            let files = self.files.files();
            items = complete::best(q, files, |s| s.as_str(), 50)
                .into_iter()
                .map(|f| PopItem { insert: format!("@{f}"), label: f.clone(), detail: String::new() })
                .collect();
        }
        if items.is_empty() {
            self.popup = None;
            return;
        }
        let sel = match prev {
            Some((k, s)) if k == kind => s.min(items.len() - 1),
            _ => 0,
        };
        let start = if kind == PopKind::Arg { before.rfind(' ').map(|i| before[..i].chars().count() + 1).unwrap_or(0) } else { start };
        self.popup = Some(Popup { kind, start, items, sel });
    }

    /// Insert the selected completion; true when it is a command to run now.
    fn accept_popup(&mut self) -> bool {
        let Some(p) = self.popup.take() else { return false };
        let Some(it) = p.items.get(p.sel) else { return false };
        let mut ins = it.insert.clone();
        let mut run = false;
        if p.kind == PopKind::Command {
            match complete::command(&ins[1..]) {
                Some(c) if c.args.is_empty() => run = true,
                _ => ins.push(' '), // command arguments or skill text follow
            }
        } else if !ins.ends_with('/') && p.kind != PopKind::Arg {
            ins.push(' ');
        }
        let tail: Vec<char> = self.input[self.cursor..].to_vec();
        self.input.truncate(p.start);
        self.input.extend(ins.chars());
        self.cursor = self.input.len();
        self.input.extend(tail);
        // a completed argument should not reopen its list (commands and directories should)
        if p.kind == PopKind::Arg {
            self.popup_dismissed = Some(self.input_str());
        }
        run
    }

    // ── submit ──

    fn submit(&mut self, env: &Env) -> Act {
        let a = self.submit_inner(env);
        // only for the message this submit sent (a command may send nothing)
        self.display_once = None;
        a
    }

    fn submit_inner(&mut self, env: &Env) -> Act {
        let text = self.input_str().trim().to_string();
        if text.is_empty() {
            return Act::None;
        }
        if self.busy() {
            // codex takes it into the running turn (as in Codex); otherwise it is queued
            if !text.starts_with(['/', '!', '$']) && self.steer(&extras::expand_pastes(&text)) {
                self.set_input("");
                self.vim.reset();
                self.popup = None;
                return Act::None;
            }
            self.enqueue();
            return Act::None;
        }
        self.popup = None;
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
            extras::save_history(&env.project, &text);
        }
        self.hist_pos = None;
        self.set_input("");
        self.vim.reset();
        // large pastes: the history keeps the markers, the agent gets the text
        let typed = text;
        let text = extras::expand_pastes(&typed);
        self.display_once = (text != typed).then_some(typed);

        if let Some(cmd) = text.strip_prefix('!') {
            self.run_shell(cmd.trim(), env);
            return Act::None;
        }
        if let Some(rest) = text.strip_prefix('/') {
            let (name, arg) = rest.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim())).unwrap_or((rest, ""));
            if complete::command(name).is_some() {
                return self.command(name, arg, env);
            }
            if let Some(s) = self.skills.iter().find(|s| s.name == name).cloned() {
                self.send(env, arg.to_string(), Some(s));
                return Act::None;
            }
            if let Some(c) = self.commands.iter().find(|c| c.name == name).cloned() {
                self.send(env, c.expand(arg), None);
                return Act::None;
            }
            self.info(vec![Line::styled(format!("  unknown command: /{name} — /help for the list"), Style::default().fg(th::due()))]);
            return Act::None;
        }
        if let Some(rest) = text.strip_prefix('$') {
            let (name, arg) = rest.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim())).unwrap_or((rest, ""));
            if let Some(s) = self.skills.iter().find(|s| s.name == name).cloned() {
                self.send(env, arg.to_string(), Some(s));
                return Act::None;
            }
        }
        self.send(env, text, None);
        Act::None
    }

    fn send(&mut self, env: &Env, msg: String, skill: Option<Skill>) {
        let once = self.oneshot.take().unwrap_or_default();
        let images = std::mem::take(&mut self.images);
        let shown = match &skill {
            Some(s) => format!("${} {msg}", s.name).trim_end().to_string(),
            None => msg.clone(),
        };
        let mut cfg = env.cfg.clone();
        if let Some(s) = &skill {
            if let Some(a) = self.forced_agent(env) {
                if !s.agents.contains(&a) {
                    self.info(vec![Line::styled(
                        format!("  skill {} only exists for {}: change profile (/model)", s.name, agents_text(&s.agents)),
                        Style::default().fg(th::due()),
                    )]);
                    return;
                }
            }
            restrict(&mut cfg, &s.agents);
        }
        // only claude and codex read images
        let mut only = once.agents.clone();
        if !images.is_empty() {
            only = if only.is_empty() { vec![AgentKind::Claude, AgentKind::Codex] } else { only.into_iter().filter(|a| *a != AgentKind::Antigravity).collect() };
        }
        if !only.is_empty() && cfg.profiles.iter().any(|p| p.enabled && only.contains(&p.agent)) {
            restrict(&mut cfg, &only);
        }
        let mut request = routing_request(&self.entries, &shown);
        if let Some(s) = &skill {
            request.push_str(&format!("\n(skill \"{}\": {})", s.name, s.description));
        }
        if !once.hint.is_empty() {
            request.push_str(&format!("\n({})", once.hint));
        }
        let mut manual = self.manual(env);
        // a forced agent that this message excludes (/review by another agent, images): route
        if !only.is_empty() && self.forced_agent(env).is_some_and(|a| !only.contains(&a)) {
            manual = ManualChoice { profile: None, agent: None, model: None, effort: None };
        }
        // stay on the agent holding the conversation (unless this message is routed elsewhere)
        let cont = skill.is_none() && images.is_empty() && is_continuation(&msg);
        let prefer = if manual.is_set() || !once.agents.is_empty() || once.aside {
            None
        } else if let Some((agent, model)) = self.lock.clone() {
            let keep = self.holder().filter(|(_, p, ok)| *ok && cont && p.agent == agent && p.model == model).map(|h| h.1);
            Some(crate::Prefer { agent, keep, min_left: 0.0, lock: Some(model) })
        } else if !env.cfg.chat.sticky {
            None
        } else {
            self.holder().map(|(agent, last, ok)| crate::Prefer {
                agent,
                keep: (ok && cont).then_some(last),
                min_left: env.cfg.chat.sticky_min_pct / 100.0,
                lock: None,
            })
        };
        let w = self.w();
        let display = self.display_once.take();
        let mut lines = render_user(display.as_deref().unwrap_or(&shown), w);
        for p in &images {
            lines.push(Line::styled(format!("  ▣ {}", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()), dim()));
        }
        self.emit(lines);
        let mut reply = Reply::new();
        reply.images = images;
        reply.aside = once.aside;
        reply.display = display;
        reply.read_only = once.read_only || self.permissions == "read";
        let snap = !reply.read_only;
        self.entries.push(Entry::Turn { user: msg, skill, reply });
        let entry = self.entries.len() - 1;
        self.gen += 1;
        let gen = self.gen;
        let (cwd, tx) = (env.cwd.clone(), self.tx.clone());
        std::thread::spawn(move || {
            // the snapshot for /undo is taken while the selector thinks
            let snap = if snap { snapshot::take(&cwd).ok() } else { None };
            let r = crate::decide_with(&cfg, &cwd, &request, &manual, false, prefer.as_ref());
            let _ = tx.send(Msg::Routed(gen, r, snap));
        });
        self.phase = Phase::Routing { gen, entry };
    }

    fn run_shell(&mut self, cmd: &str, env: &Env) {
        if cmd.is_empty() {
            return;
        }
        self.emit(vec![
            Line::raw(""),
            Line::from(vec![Span::styled("! ", Style::default().fg(th::tone()).add_modifier(Modifier::BOLD)), Span::styled(cmd.to_string(), bold())]),
        ]);
        let spawned = std::process::Command::new("sh")
            .args(["-c", cmd])
            .current_dir(&env.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                self.emit(vec![Line::styled(format!("  ✗ {e}"), Style::default().fg(th::due()))]);
                return;
            }
        };
        self.gen += 1;
        let gen = self.gen;
        let mut open = 0;
        if let Some(o) = child.stdout.take() {
            pipe(o, gen, self.tx.clone(), false);
            open += 1;
        }
        if let Some(e) = child.stderr.take() {
            pipe(e, gen, self.tx.clone(), true);
            open += 1;
        }
        self.phase = Phase::Shell(Box::new(ShellJob {
            gen,
            cmd: cmd.to_string(),
            child,
            output: String::new(),
            open_streams: open,
            exit: None,
            started: Instant::now(),
            interrupted: false,
        }));
    }

    // ── commands ──

    fn command(&mut self, name: &str, arg: &str, env: &Env) -> Act {
        let w = self.w();
        match name {
            "exit" | "quit" => return Act::Quit,
            "native" => return Act::Native,
            "dashboard" => return Act::Dashboard,
            "help" => {
                let key = |k: &str, h: &str, kw: usize| {
                    Line::from(vec![Span::styled(format!("  {k:<kw$}"), Style::default().fg(th::accent())), Span::styled(format!(" {h}"), dim())])
                };
                let mut l = vec![Line::styled("  Commands", bold())];
                for c in complete::COMMANDS {
                    l.push(key(format!("/{} {}", c.name, c.args).trim_end(), c.help, 32));
                }
                l.push(Line::raw(""));
                l.push(Line::styled("  Prefixes", bold()));
                for (p, h) in [
                    ("/skill", "claude or agy skill (offered with the commands)"),
                    ("$skill", "skill (codex style): routing is limited to the agents that have it"),
                    ("@path", "mention a file or directory of the project (fuzzy completion)"),
                    ("!command", "run a shell command; its output is handed to the agents"),
                    ("\\ + Enter", "new line (also Alt-Enter, Ctrl-J)"),
                ] {
                    l.push(key(p, h, 32));
                }
                l.push(Line::raw(""));
                l.push(Line::styled(format!("  Vim keys ({}, /vim on|off)", if self.vim_on { "on" } else { "off" }), bold()));
                for (p, h) in [
                    ("Esc · i a I A o O", "Normal mode · back to Insert (before/after, line start/end, new line)"),
                    ("h l 0 ^ $ w b e W B E", "move by character, line start / first non-blank / end, word, WORD"),
                    ("f F t T ; ,  gg G  j k", "find on the line and repeat · buffer start / end · lines (history at the edges)"),
                    ("d c y + motion, dd cc yy", "delete / change / yank (iw aw objects, counts: 3w, d2w)"),
                    ("x X D C s S r ~ J p P", "edit, replace, toggle case, join, put"),
                    ("u Ctrl-r . : Enter", "undo / redo · repeat the last change · start a /command · send"),
                ] {
                    l.push(key(p, h, 32));
                }
                l.push(Line::raw(""));
                l.push(Line::styled("  Keys", bold()));
                for (p, h) in [
                    ("Tab", "complete; while an agent works: queue the message"),
                    ("Shift-Tab · Alt-M", "mode: edits → auto → plan (read-only) · cycle forced profiles (like /model)"),
                    ("↑ / ↓ · Ctrl-R", "message history (kept across runs) · search it"),
                    ("Enter while codex works", "add the message to its running turn (other agents: queued)"),
                    ("Ctrl-V · drop a file", "attach an image (claude, codex)"),
                    ("Esc / Ctrl-C", "stop the current reply; Ctrl-C on an empty line: quit"),
                    ("Ctrl-O", "open the current agent session in its native TUI"),
                    ("Ctrl-D · Ctrl-Q", "dashboard · quit"),
                ] {
                    l.push(key(p, h, 32));
                }
                self.info(l);
            }
            "model" => {
                if arg.is_empty() {
                    // the model menu, as in Claude Code's /model
                    let cur = match (&self.triplet, self.profile, &self.lock) {
                        (Some((a, m, e)), _, _) => Some(modelpick::Current { agent: *a, model: Some(m.clone()), effort: e.clone() }),
                        (None, Some(i), _) => {
                            let p = &env.cfg.profiles[i];
                            Some(modelpick::Current { agent: p.agent, model: p.model.clone(), effort: p.effort.clone() })
                        }
                        (None, None, Some((a, m))) => Some(modelpick::Current { agent: *a, model: m.clone(), effort: None }),
                        _ => None,
                    };
                    match self.catalog() {
                        Some(cat) => self.model_pick = Some(modelpick::build(&cat, &env.cfg.profiles, cur.as_ref())),
                        None => {
                            self.set_input("/model ");
                            self.flash = Some(("model list still loading: pick from the completion list".into(), false));
                        }
                    }
                } else if arg == "auto" {
                    self.request_switch(env, Switch::Auto);
                } else if let Some(i) = env.cfg.profiles.iter().position(|p| p.id == arg && p.enabled) {
                    self.request_switch(env, Switch::Profile(i));
                } else if let Some((a, rest)) = arg.split_once('/') {
                    let (m, e) = match rest.rsplit_once('/') {
                        Some((m, e)) => (m.to_string(), Some(e.to_string())),
                        None => (rest.to_string(), None),
                    };
                    let Some(agent) = AgentKind::parse(a) else {
                        self.info(vec![Line::styled(format!("  unknown agent: {a} (claude | codex | agy)"), Style::default().fg(th::due()))]);
                        return Act::None;
                    };
                    let cat = self.catalog();
                    let info = cat.as_ref().and_then(|c| c.find(agent, Some(&m)).cloned());
                    if let (Some(i), Some(e)) = (&info, &e) {
                        if !i.efforts.contains(e) {
                            let ok = if i.efforts.is_empty() { "none (the effort is part of the model id)".to_string() } else { i.efforts.join(" | ") };
                            self.info(vec![Line::styled(format!("  {m} does not accept effort {e}: {ok}"), Style::default().fg(th::due()))]);
                            return Act::None;
                        }
                    }
                    let note = if info.is_none() && cat.is_some() { "  (not in the native model list: passed as is)" } else { "" };
                    self.request_switch(env, Switch::Triplet(agent, m, e, note.to_string()));
                } else {
                    self.info(vec![Line::styled(format!("  unknown profile: {arg} (or use <agent>/<model>[/<effort>])"), Style::default().fg(th::due()))]);
                }
            }
            "lock" => {
                let ok = Style::default().fg(th::ok());
                if arg == "off" {
                    match self.lock.take() {
                        Some((a, m)) => self.info(vec![Line::styled(format!("  unlocked {}: automatic routing again", family_label(a, m.as_deref())), ok)]),
                        None => self.info(vec![Line::styled("  not locked", dim())]),
                    }
                } else if arg.is_empty() {
                    if let Some((a, m)) = &self.lock {
                        self.info(vec![Line::styled(format!("  locked on {} · /lock off to unlock · /lock <agent>/<model> for another", family_label(*a, m.as_deref())), dim())]);
                        return Act::None;
                    }
                    // the model forced, else the one that answered last
                    let fam = match (&self.triplet, self.profile) {
                        (Some((a, m, _)), _) => Some((*a, Some(m.clone()))),
                        (None, Some(i)) => Some((env.cfg.profiles[i].agent, env.cfg.profiles[i].model.clone())),
                        _ => self.holder().map(|(a, p, _)| (a, p.model)),
                    };
                    match fam {
                        Some((a, m)) => self.request_switch(env, Switch::Lock(a, m)),
                        None => self.info(vec![Line::styled("  nothing to lock yet: send a message first, or /lock <agent>/<model>", dim())]),
                    }
                } else if let Some(p) = env.cfg.profiles.iter().find(|p| p.id == arg && p.enabled) {
                    self.request_switch(env, Switch::Lock(p.agent, p.model.clone()));
                } else {
                    let mut it = arg.split('/');
                    let (a, m) = (it.next().unwrap_or(""), it.next().unwrap_or("default"));
                    let Some(agent) = AgentKind::parse(a) else {
                        self.info(vec![Line::styled(format!("  unknown model: {arg} (<agent>/<model>, a profile, or off)"), Style::default().fg(th::due()))]);
                        return Act::None;
                    };
                    // the effort is not part of the lock: the router keeps choosing it
                    let m = (!m.is_empty() && m != "default").then(|| m.to_string());
                    self.request_switch(env, Switch::Lock(agent, m));
                }
            }
            "models" => {
                if arg == "refresh" {
                    let (cat, cfg, tx) = (self.catalog.clone(), env.cfg.clone(), self.tx.clone());
                    self.gen += 1;
                    let gen = self.gen;
                    std::thread::spawn(move || {
                        let c = crate::catalog::load(&cfg, true);
                        let lines = models_lines(&c, w);
                        if let Ok(mut g) = cat.lock() {
                            *g = Some(c);
                        }
                        let _ = tx.send(Msg::Info(gen, lines));
                    });
                    self.phase = Phase::Info { gen, what: "asking each CLI for its models".into(), started: Instant::now() };
                } else {
                    match self.catalog() {
                        Some(c) => self.info(models_lines(&c, w)),
                        None => self.info(vec![Line::styled("  model list still loading — try again in a second", dim())]),
                    }
                }
            }
            "sessions" if arg == "list" || arg == "all" => self.list_sessions(env, arg == "all", w),
            "sessions" => return self.guard_idle(Act::Sessions, "open the sessions"),
            "resume" => {
                if arg.is_empty() {
                    return self.guard_idle(Act::Sessions, "open the sessions");
                }
                self.resume(env, arg);
            }
            "vim" => {
                let on = match arg {
                    "on" => true,
                    "off" => false,
                    "" => !self.vim_on,
                    _ => {
                        self.info(vec![Line::styled(format!("  unknown value: {arg} (on | off)"), Style::default().fg(th::due()))]);
                        return Act::None;
                    }
                };
                self.vim_on = on;
                self.vim.reset();
                crate::dashboard::save_vim_setting(on);
                self.info(vec![Line::styled(
                    if on {
                        "  vim keys on — Esc: Normal mode · i a o: Insert · Enter sends in both · /help for the keys"
                    } else {
                        "  vim keys off — plain line editing"
                    },
                    Style::default().fg(th::ok()),
                )]);
            }
            "companion" | "buddy" => self.companion_cmd(arg),
            "theme" if arg.is_empty() => self.open_theme_picker(),
            "theme" => {
                if arg == "follow" {
                    th::set(th::second_brain().or_else(|| th::by_name("kanso-zen")).unwrap_or(0));
                    crate::dashboard::save_theme_setting("follow");
                } else if let Some(i) = th::by_name(arg) {
                    th::set(i);
                    crate::dashboard::save_theme_setting(arg);
                } else if !arg.is_empty() {
                    self.info(vec![Line::styled(format!("  unknown theme: {arg} (/theme then Tab for the list)"), Style::default().fg(th::due()))]);
                    return Act::None;
                }
                apply_colors();
                let t = th::current();
                self.info(vec![Line::from(vec![
                    Span::styled("  theme ", dim()),
                    Span::styled(t.label, bold()),
                    Span::styled("  ● accent", Style::default().fg(th::accent())),
                    Span::styled("  ● ok", Style::default().fg(th::ok())),
                    Span::styled("  ● warning", Style::default().fg(th::warn())),
                    Span::styled("  ● error", Style::default().fg(th::due())),
                    Span::styled("  (also for miso dash; lines already shown keep the old one)", dim()),
                ])]);
            }
            "permissions" => {
                if matches!(arg, "read" | "edits" | "auto" | "all") {
                    if !self.trusted && arg != "read" {
                        self.info(vec![Line::styled("  this folder is not trusted yet: /trust first", Style::default().fg(th::due()))]);
                        return Act::None;
                    }
                    self.permissions = arg.to_string();
                } else if !arg.is_empty() {
                    self.info(vec![Line::styled(format!("  unknown level: {arg} (read | edits | auto | all)"), Style::default().fg(th::due()))]);
                    return Act::None;
                }
                self.info(wrap_line(&format!("  permissions {}", permissions_text(&self.permissions)), w, dim()));
            }
            "new" | "clear" => {
                self.entries.clear();
                self.sessions = [None, None, None];
                self.chat_id = None;
                self.created_at = sessions::now();
                self.title = None;
                self.redo.clear();
                self.undo_note = false;
                self.emit(vec![Line::raw(""), Line::styled(format!("─── new conversation {}", "─".repeat(30)), dim())]);
            }
            "status" => {
                let sel = env
                    .cfg
                    .selector
                    .as_ref()
                    .map(|s| if s.provider == "cli" { s.chain.iter().map(|a| a.label()).collect::<Vec<_>>().join(" → ") } else { s.provider.clone() })
                    .unwrap_or("none".into());
                let mut l = vec![
                    kv("directory", &env.cwd.display().to_string()),
                    kv("model", &self.forced_label(env).unwrap_or("auto".into())),
                    kv("permissions", permissions_text(&self.permissions)),
                    kv("selector", &sel),
                    kv("messages", &self.entries.iter().filter(|e| matches!(e, Entry::Turn { .. })).count().to_string()),
                    kv("skills", &self.skills.len().to_string()),
                ];
                for s in self.sessions.iter().flatten() {
                    l.push(kv(&agents_text(&[s.profile.agent]), &format!("session {} · {} · saw {} exchange(s)", s.id, s.profile.id, s.seen)));
                }
                self.info(l);
            }
            "why" => {
                let last = self.entries.iter().rev().find_map(|e| match e {
                    Entry::Turn { reply, .. } => Some(reply),
                    _ => None,
                });
                match last.and_then(|r| r.decision.as_ref().map(|d| (d, r))) {
                    None => self.info(vec![Line::styled("  no routed message yet", dim())]),
                    Some((d, r)) => {
                        let mut l = vec![kv("profile", &format!("{} ({})", d.profile.id, d.profile.label())), kv("origin", &d.source.describe())];
                        l.extend(wrap_line(&format!("  reason       {}", d.reason), w, dim()));
                        for n in &r.notes {
                            l.extend(wrap_line(&format!("  ·            {n}"), w, dim()));
                        }
                        if r.handed > 0 {
                            l.push(kv("context", &format!("{} exchange(s) handed over", r.handed)));
                        }
                        self.info(l);
                    }
                }
            }
            "diff" => {
                let git = |args: &[&str]| {
                    std::process::Command::new("git")
                        .args(args)
                        .current_dir(&env.cwd)
                        .output()
                        .map(|o| String::from_utf8_lossy(if o.status.success() { &o.stdout } else { &o.stderr }).to_string())
                        .unwrap_or_else(|e| e.to_string())
                };
                let st = git(&["status", "--short"]);
                let stat = git(&["diff", "--stat"]);
                let mut l = vec![Line::styled("  git status --short", bold())];
                l.extend(st.lines().take(60).map(|x| Line::styled(format!("  {x}"), dim())));
                if st.trim().is_empty() {
                    l.push(Line::styled("  (no changes)", dim()));
                }
                if !stat.trim().is_empty() {
                    l.push(Line::styled("  git diff --stat", bold()));
                    l.extend(stat.lines().take(60).map(|x| Line::styled(format!("  {x}"), dim())));
                }
                self.info(l);
            }
            "copy" => {
                let last = self.entries.iter().rev().find_map(|e| match e {
                    Entry::Turn { reply, .. } if !reply.text().is_empty() => Some(reply.text()),
                    _ => None,
                });
                match last {
                    Some(t) => {
                        let mut out = std::io::stdout();
                        let _ = write!(out, "\x1b]52;c;{}\x07", base64(t.as_bytes()));
                        let _ = out.flush();
                        self.info(vec![Line::styled(
                            format!("  last reply copied ({} characters), if the terminal supports OSC 52", t.chars().count()),
                            dim(),
                        )]);
                    }
                    None => self.info(vec![Line::styled("  no reply to copy", dim())]),
                }
            }
            "skills" => {
                if self.skills.is_empty() {
                    self.info(vec![Line::styled("  no skill found (.claude/skills, .agents/skills, ~/.codex/skills)", dim())]);
                } else {
                    self.info(skills_lines(&self.skills, w));
                }
            }
            "history" => {
                let l = match Store::open(&sessions::default_dir()) {
                    Ok(store) => store
                        .history(&env.project, 12)
                        .iter()
                        .map(|t| {
                            let s = t.runs.last().and_then(|r| r.summary.as_deref()).map(|s| adapters::short(s, 60)).unwrap_or_default();
                            Line::styled(format!("  {}  {:<11} {:<20} {s}", sessions::fmt_ts(t.created_at), t.status.to_string(), t.profile.id), dim())
                        })
                        .collect(),
                    Err(e) => vec![Line::styled(format!("  {e}"), Style::default().fg(th::due()))],
                };
                self.info(l);
            }
            "plan" => {
                if !self.trusted {
                    self.info(vec![Line::styled("  this folder is not trusted yet: agents only read it (/trust to let them edit)", dim())]);
                    return Act::None;
                }
                self.permissions = if self.permissions == "read" { env.cfg.chat.permissions.clone() } else { "read".into() };
                if self.permissions == "read" && env.cfg.chat.permissions == "read" {
                    self.permissions = "edits".into();
                }
                self.info(vec![Line::styled(
                    if self.permissions == "read" {
                        "  plan mode: agents read and propose, nothing is changed (/plan or Shift-Tab to leave)".to_string()
                    } else {
                        format!("  plan mode off: {}", permissions_text(&self.permissions))
                    },
                    Style::default().fg(th::ok()),
                )]);
            }
            "trust" => self.trust_folder(env),
            "statusline" => self.statusline_cmd(arg),
            "state" => {
                if !env.cfg.chat.state_file {
                    self.info(vec![Line::styled("  the task state file is off ([chat] state_file = false)", dim())]);
                    return Act::None;
                }
                if self.chat_id.is_none() && self.entries.is_empty() {
                    self.info(vec![Line::styled("  no task state yet: the agents write it once the work starts", dim())]);
                    return Act::None;
                }
                let p = self.state_path(env);
                if arg == "clear" {
                    let _ = std::fs::remove_file(&p);
                    self.info(vec![Line::styled("  task state cleared: the agents start a new one", Style::default().fg(th::ok()))]);
                    return Act::None;
                }
                match std::fs::read_to_string(&p) {
                    Ok(t) if !t.trim().is_empty() => {
                        let mut l = vec![Line::from(vec![
                            Span::styled("  Task state", bold()),
                            Span::styled(format!("  {} · {} lines · ~{} tokens · handed first to an agent taking over", tilde(&p), t.lines().count(), t.chars().count() / 4), dim()),
                        ])];
                        l.extend(markdown::render(&t, w, "  ", &self.root));
                        self.info(l);
                    }
                    _ => self.info(vec![Line::styled(format!("  no task state yet ({}): the agents write it when the work changes files or makes decisions", tilde(&p)), dim())]),
                }
            }
            "spinner" => {
                let on = match arg {
                    "on" => true,
                    "off" => false,
                    "" => !self.spinner_on,
                    _ => {
                        self.info(vec![Line::styled(format!("  unknown value: {arg} (on | off)"), Style::default().fg(th::due()))]);
                        return Act::None;
                    }
                };
                self.spinner_on = on;
                crate::dashboard::save_spinner_setting(on);
                self.info(vec![Line::styled(
                    if on { "  Miso's words on: a verb on the working line, one per message" } else { "  Miso's words off: the working line shows only what the agent does" },
                    Style::default().fg(th::ok()),
                )]);
            }
            "tools" => {
                let full = match arg {
                    "full" => true,
                    "compact" => false,
                    "" => !self.tools_full,
                    _ => {
                        self.info(vec![Line::styled(format!("  unknown value: {arg} (compact | full)"), Style::default().fg(th::due()))]);
                        return Act::None;
                    }
                };
                self.tools_full = full;
                crate::dashboard::save_tools_setting(full);
                self.info(vec![Line::styled(
                    if full {
                        "  tools in full: each command, read and search with its output (/tools compact for one line per group)"
                    } else {
                        "  tools compact: reads, searches and commands summed up in one line per group; edits keep their diff"
                    },
                    Style::default().fg(th::ok()),
                )]);
            }
            "undo" => return self.guard_idle_then(env, |c, env| c.undo(env, arg.trim() == "all"), "undo"),
            "redo" => return self.guard_idle_then(env, Self::redo_last, "redo"),
            "review" => {
                if snapshot::root(&env.cwd).is_none() {
                    self.info(vec![Line::styled("  /review needs a git repository", Style::default().fg(th::due()))]);
                    return Act::None;
                }
                // a second opinion: another agent than the last one that wrote
                let writer = self.entries.iter().rev().find_map(|e| match e {
                    Entry::Turn { reply, .. } if !reply.read_only && reply.state == State::Done => reply.decision.as_ref().map(|d| d.profile.agent),
                    _ => None,
                });
                let others: Vec<AgentKind> = [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity].into_iter().filter(|a| Some(*a) != writer).collect();
                self.oneshot = Some(OneShot { agents: others, read_only: true, aside: false, hint: "code review: prefer a strong reasoning model" });
                let focus = if arg.is_empty() { String::new() } else { format!(" Focus on: {arg}.") };
                self.send(
                    env,
                    format!(
                        "Review the uncommitted changes of this repository (run `git status` and `git diff`, and read the untracked files).{focus} \
Report bugs, risks, missing tests and needless complexity, most severe first, each with file:line and a concrete fix. \
Do not modify any file."
                    ),
                    None,
                );
            }
            "ask" => {
                if arg.is_empty() {
                    self.info(vec![Line::styled("  /ask <question> — a quick side question, kept out of the conversation", dim())]);
                    return Act::None;
                }
                self.oneshot = Some(OneShot { agents: vec![], read_only: true, aside: true, hint: "side question: a quick answer, prefer a fast, low-cost profile" });
                self.send(env, arg.to_string(), None);
            }
            "init" => self.send(
                env,
                "Write AGENTS.md at the root of this repository (update it if it exists): the instructions any coding agent needs here — \
what the project is, how to build, test and lint it (exact commands), the layout, the conventions and the pitfalls. Keep it short and factual, from the actual files. \
Then, so that every agent reads the same file: if CLAUDE.md does not exist, create it with the single line `@AGENTS.md`; same for GEMINI.md."
                    .to_string(),
                None,
            ),
            "context" => {
                let mut l = vec![Line::styled("  Context window of each agent's session", bold())];
                let mut any = false;
                for s in self.sessions.iter().flatten() {
                    any = true;
                    let a = agents_text(&[s.profile.agent]);
                    let line = match s.ctx {
                        (Some(u), Some(win)) if win > 0 => {
                            let pct = (u as f64 * 100.0 / win as f64).min(100.0);
                            let bar = 20;
                            let full = ((pct / 100.0) * bar as f64).round() as usize;
                            let color = if pct >= 80.0 { th::due() } else if pct >= 60.0 { th::warn() } else { th::ok() };
                            Line::from(vec![
                                Span::styled(format!("  {a:<8}"), Style::default().fg(th::agent(&a))),
                                Span::styled("█".repeat(full), Style::default().fg(color)),
                                Span::styled("░".repeat(bar - full), Style::default().fg(th::faint())),
                                Span::styled(format!(" {pct:>3.0}%  {} / {} tokens · {}", tokens(u), tokens(win), s.profile.id), dim()),
                            ])
                        }
                        (Some(u), _) => Line::styled(format!("  {a:<8}{} tokens used · window unknown · {}", tokens(u), s.profile.id), dim()),
                        _ => Line::styled(format!("  {a:<8}unknown until its next reply · {}", s.profile.id), dim()),
                    };
                    l.push(line);
                }
                if !any {
                    l.push(Line::styled("  no agent session yet", dim()));
                } else {
                    l.push(Line::styled("  /compact [focus] summarizes the last agent's session (claude, codex)", dim()));
                }
                self.info(l);
            }
            "compact" => return self.guard_idle_then(env, |c, env| c.compact(env, arg), "compact"),
            "add-dir" => {
                if arg.is_empty() {
                    let l = if self.add_dirs.is_empty() {
                        vec![Line::styled("  no extra directory — /add-dir <path>", dim())]
                    } else {
                        self.add_dirs.iter().map(|d| Line::styled(format!("  + {}", d.display()), dim())).collect()
                    };
                    self.info(l);
                    return Act::None;
                }
                let p = expand_home(arg.trim_matches(['\'', '"']), &env.cwd);
                match p.canonicalize() {
                    Ok(d) if d.is_dir() => {
                        self.info(vec![Line::styled(format!("  agents may also work in {} (claude, codex and agy, this conversation)", d.display()), Style::default().fg(th::ok()))]);
                        if !self.add_dirs.contains(&d) {
                            self.add_dirs.push(d);
                            // agents with a session are told on their next turn
                            self.dirs_untold = [true; 3];
                        }
                    }
                    _ => self.info(vec![Line::styled(format!("  not a directory: {}", p.display()), Style::default().fg(th::due()))]),
                }
            }
            "rename" => {
                if arg.is_empty() {
                    self.info(vec![Line::styled("  /rename <title>", dim())]);
                    return Act::None;
                }
                self.title = Some(arg.to_string());
                self.persist(env);
                self.info(vec![Line::styled(format!("  conversation renamed: {arg}"), Style::default().fg(th::ok()))]);
            }
            "fork" => {
                if self.entries.is_empty() {
                    self.info(vec![Line::styled("  nothing to fork yet", dim())]);
                    return Act::None;
                }
                let old_state = self.chat_id.is_some().then(|| self.state_path(env));
                let old = self.chat_id.take();
                self.created_at = sessions::now();
                // the agents' native sessions stay with the original: here they get an excerpt
                self.sessions = [None, None, None];
                let base = self.title.clone().unwrap_or_else(|| store::load(old.as_deref().unwrap_or("")).map(|c| c.title).unwrap_or_else(|_| "conversation".into()));
                self.title = Some(format!("{} (fork)", adapters::short(&base, 80)));
                self.persist(env);
                // the fork starts from the same task state
                if let Some(o) = old_state.filter(|o| o.is_file()) {
                    let _ = std::fs::copy(&o, self.state_path(env));
                }
                self.info(vec![Line::styled(
                    format!("  forked: you are now in {} — {} stays as it was", self.chat_id.clone().unwrap_or_default(), old.unwrap_or("the original".into())),
                    Style::default().fg(th::ok()),
                )]);
            }
            "export" | "share" => self.export(env, arg),
            "usage" => {
                self.gen += 1;
                let gen = self.gen;
                let (cfg, tx) = (env.cfg.clone(), self.tx.clone());
                std::thread::spawn(move || {
                    let qs = crate::limits::gather(&cfg, &[AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity]);
                    let _ = tx.send(Msg::Info(gen, usage_lines(&cfg, &qs, w)));
                });
                self.phase = Phase::Info { gen, what: "reading quotas (claude /usage, agy /quota, codex journal)".into(), started: Instant::now() };
            }
            _ => {}
        }
        Act::None
    }

    /// Run `f` when no turn is running.
    fn guard_idle_then(&mut self, env: &Env, f: impl FnOnce(&mut Self, &Env), what: &str) -> Act {
        if self.busy() {
            self.flash = Some((format!("Wait for the reply to finish (or press Esc) to {what}."), true));
        } else {
            f(self, env);
        }
        Act::None
    }

    /// `/undo`: the files go back to the snapshot taken before the last turn not undone yet.
    fn undo(&mut self, env: &Env, all: bool) {
        let warn = Style::default().fg(th::due());
        let last = self.entries.iter().enumerate().rev().find_map(|(i, e)| match e {
            Entry::Turn { reply, .. } if reply.snap.is_some() && !reply.undone => Some((i, reply.snap.clone().unwrap_or_default(), reply.snap_end.clone())),
            _ => None,
        });
        let Some((i, snap, snap_end)) = last else {
            let why = if snapshot::root(&env.cwd).is_none() { "not a git repository: no snapshots" } else { "no turn to undo (read-only turns change nothing)" };
            self.info(vec![Line::styled(format!("  {why}"), dim())]);
            return;
        };
        let now = match snapshot::take(&env.cwd) {
            Ok(c) => c,
            Err(e) => return self.info(vec![Line::styled(format!("  /undo: {e}"), warn)]),
        };
        // with the end-of-turn snapshot only the turn's own changes are put back, and what the
        // user edited since is kept; without it (turn still ending, older conversation) the
        // whole tree goes back as it was before the turn
        let done = match &snap_end {
            Some(end) => snapshot::restore_turn(&env.cwd, &snap, end, all),
            None => snapshot::restore(&env.cwd, &snap).map(|files| snapshot::Undone { files, kept: vec![] }),
        };
        match done.map(|u| (u.files, u.kept)) {
            Ok((files, kept)) => {
                if let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(i) {
                    reply.undone = true;
                }
                self.redo.push((now, i));
                self.undo_note = !files.is_empty();
                let user = match &self.entries[i] {
                    Entry::Turn { user, .. } => adapters::short(user, 50),
                    _ => String::new(),
                };
                let mut l = vec![Line::styled(format!("  ↶ files put back as before \"{user}\""), Style::default().fg(th::ok()))];
                if files.is_empty() {
                    l.push(Line::styled("    (that turn changed no file)", dim()));
                }
                l.extend(files_lines(&files));
                if !kept.is_empty() {
                    l.push(Line::styled(format!("    kept (edited since the turn ended, /undo all takes them too): {}", adapters::short(&kept.join(", "), 200)), Style::default().fg(th::due())));
                }
                l.push(Line::styled("    the conversation stays; the next agent is told · /redo cancels · /undo again goes one turn further back", dim()));
                self.info(l);
                self.persist(env);
            }
            Err(e) => self.info(vec![Line::styled(format!("  /undo failed: {e}"), warn)]),
        }
    }

    fn redo_last(&mut self, env: &Env) {
        let Some((snap, i)) = self.redo.pop() else {
            self.info(vec![Line::styled("  nothing to redo", dim())]);
            return;
        };
        match snapshot::restore(&env.cwd, &snap) {
            Ok(files) => {
                if let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(i) {
                    reply.undone = false;
                }
                let mut l = vec![Line::styled("  ↷ undo cancelled: files as they were before /undo", Style::default().fg(th::ok()))];
                l.extend(files_lines(&files));
                self.info(l);
                self.persist(env);
            }
            Err(e) => self.info(vec![Line::styled(format!("  /redo failed: {e}"), Style::default().fg(th::due()))]),
        }
    }

    /// `/compact`: summarize the last agent's native session (claude: `/compact`, codex:
    /// `thread/compact/start`).
    fn compact(&mut self, env: &Env, focus: &str) {
        let last = self.entries.iter().rev().find_map(|e| match e {
            Entry::Turn { reply, .. } if !reply.aside => reply.decision.as_ref().map(|d| d.profile.agent),
            _ => None,
        });
        let Some(s) = last.and_then(|k| self.sessions[k as usize].as_ref()) else {
            self.info(vec![Line::styled("  no agent session to compact yet", dim())]);
            return;
        };
        let (kind, id, profile) = (s.profile.agent, s.id.clone(), s.profile.clone());
        let exe = env.cfg.cli.for_agent(kind).to_string();
        let (cwd, focus) = (env.cwd.clone(), focus.to_string());
        let codex_cfg = codex_app::config_pairs(&profile.extra_args);
        if kind == AgentKind::Antigravity {
            self.info(vec![Line::styled("  agy cannot compact a session in headless mode", dim())]);
            return;
        }
        self.gen += 1;
        let (gen, tx) = (self.gen, self.tx.clone());
        std::thread::spawn(move || {
            let r: Result<Option<String>, String> = match kind {
                AgentKind::Claude => {
                    let cmd = format!("/compact {focus}").trim_end().to_string();
                    std::process::Command::new(&exe)
                        .args(["-p", &cmd, "--resume", &id, "--output-format", "json"])
                        .current_dir(&cwd)
                        .stdin(Stdio::null())
                        .output()
                        .map_err(|e| e.to_string())
                        .and_then(|o| {
                            let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
                            if o.status.success() && v["is_error"] != true {
                                Ok(v["session_id"].as_str().map(String::from))
                            } else {
                                Err(v["result"].as_str().map(String::from).unwrap_or_else(|| String::from_utf8_lossy(&o.stderr).trim().to_string()))
                            }
                        })
                }
                _ => codex_app::compact(&exe, &cwd, &id, &codex_cfg).map(|_| None),
            };
            let _ = tx.send(Msg::Compacted(gen, kind, r));
        });
        self.phase = Phase::Info { gen, what: format!("compacting {}'s session", companion::short(kind)), started: Instant::now() };
    }

    /// `/export [file]`: the conversation as Markdown.
    fn export(&mut self, env: &Env, arg: &str) {
        let turns: Vec<extras::ExportTurn> = self
            .entries
            .iter()
            .map(|e| match e {
                Entry::Turn { user, reply, .. } => extras::ExportTurn {
                    user: user.clone(),
                    agent: reply.decision.as_ref().map(|d| format!("{} · {}", d.profile.id, reply.model.clone().unwrap_or_else(|| d.profile.label()))),
                    text: reply.text(),
                    tools: reply.parts.iter().filter_map(|p| if let Part::Tool(t) = p { Some(t.title.clone()) } else { None }).collect(),
                },
                Entry::Shell { cmd, output, .. } => extras::ExportTurn { user: format!("!{cmd}"), agent: None, text: format!("```\n{}\n```", output.trim_end()), tools: vec![] },
            })
            .collect();
        if turns.is_empty() {
            self.info(vec![Line::styled("  nothing to export yet", dim())]);
            return;
        }
        let title = self.title.clone().unwrap_or_else(|| turns[0].user.lines().next().map(|l| adapters::short(l, 80)).unwrap_or_default());
        let name = if arg.is_empty() { format!("sr-{}.md", self.chat_id.clone().unwrap_or_else(|| sessions::now().to_string())) } else { arg.to_string() };
        let path = env.cwd.join(name);
        match std::fs::write(&path, extras::markdown(&title, &env.project, &turns)) {
            Ok(()) => self.info(vec![Line::styled(format!("  conversation saved to {}", path.display()), Style::default().fg(th::ok()))]),
            Err(e) => self.info(vec![Line::styled(format!("  cannot write {}: {e}", path.display()), Style::default().fg(th::due()))]),
        }
    }

    // ── agent runs ──

    fn on_msg(&mut self, m: Msg, env: &Env) {
        match m {
            Msg::Approval(r) => {
                if !matches!(self.phase, Phase::Running(_)) {
                    r.deny("no turn is running in miso", false);
                } else if approve::covered(&self.allow_rules, &r.tool, &r.input) {
                    r.allow();
                } else {
                    if self.approvals.is_empty() {
                        self.approval_sel = 0;
                        // the terminal's bell: the turn waits for the user
                        let _ = write!(std::io::stdout(), "\x07");
                        let _ = std::io::stdout().flush();
                        if self.focused == Some(false) {
                            extras::notify("miso", &format!("{} is waiting for your approval", self.agent_running()));
                        }
                    }
                    self.approvals.push_back(r);
                }
            }
            Msg::EndSnap(entry, before, end) => {
                // only for the turn it was taken for (the conversation may have been cleared)
                if let Some(rep) = self.reply_mut(entry).filter(|r| r.snap.as_deref() == Some(before.as_str())) {
                    rep.snap_end = end;
                    self.persist(env);
                }
            }
            Msg::Routed(gen, r, snap) => {
                let Phase::Routing { gen: g, entry } = self.phase else { return };
                if g != gen {
                    return;
                }
                self.phase = Phase::Idle;
                if let Some(rep) = self.reply_mut(entry) {
                    rep.snap = snap;
                }
                match r {
                    Err(e) => {
                        if let Some(rep) = self.reply_mut(entry) {
                            rep.error = Some(format!("routing failed: {e}"));
                            rep.end(State::Failed);
                        }
                        self.sync(entry);
                        self.persist(env);
                    }
                    Ok((d, notes)) => {
                        if let Some(rep) = self.reply_mut(entry) {
                            rep.decision = Some(d);
                            rep.notes = notes;
                        }
                        self.start(entry, env);
                    }
                }
                self.sync(entry);
            }
            Msg::Copied(n) => {
                // only while nothing more important is shown
                if self.flash.as_ref().is_none_or(|f| !f.1) {
                    self.flash = Some((format!("copied to the clipboard · {n} character{}", if n == 1 { "" } else { "s" }), false));
                }
            }
            Msg::Compacted(gen, kind, r) => {
                if !matches!(self.phase, Phase::Info { gen: g, .. } if g == gen) {
                    return;
                }
                self.phase = Phase::Idle;
                match r {
                    Ok(new_id) => {
                        if let Some(s) = self.sessions[kind as usize].as_mut() {
                            if let Some(id) = new_id {
                                s.id = id;
                            }
                            s.ctx = (None, s.ctx.1);
                        }
                        self.persist(env);
                        self.info(vec![Line::styled(format!("  {}'s session compacted: its next turn starts from a summary", companion::short(kind)), Style::default().fg(th::ok()))]);
                        if let Some(to) = self.after_compact.take() {
                            self.apply_switch(env, to);
                        }
                    }
                    Err(e) => {
                        let not = if self.after_compact.take().is_some() { " · model unchanged" } else { "" };
                        self.info(vec![Line::styled(format!("  /compact failed: {}{not}", adapters::short(&e, 200)), Style::default().fg(th::due()))]);
                    }
                }
            }
            Msg::Info(gen, lines) => {
                if matches!(self.phase, Phase::Info { gen: g, .. } if g == gen) {
                    self.phase = Phase::Idle;
                    self.info(lines);
                }
            }
            Msg::Out(gen, line) => match &mut self.phase {
                Phase::Shell(j) if j.gen == gen => {
                    j.output.push_str(&line);
                    j.output.push('\n');
                }
                Phase::Running(job) if job.gen == gen => {
                    job.last_event = Instant::now();
                    job.stall_warned = false;
                    let events = if job.app { codex_app::parse_line(&line) } else { adapters::for_agent(job.kind).parse_line(&line) };
                    let entry = job.entry;
                    let mut session = None;
                    for ev in &events {
                        match ev {
                            AgentEvent::RateLimits(w) => job.limits = w.clone(),
                            AgentEvent::Result { ok, detail, .. } => job.result = Some((*ok, detail.clone())),
                            AgentEvent::Session(id) => session = Some(id.clone()),
                            _ => {}
                        }
                    }
                    let root = format!("{}/", env.cwd.display());
                    if let Some(rep) = self.reply_mut(entry) {
                        if rep.session.is_none() {
                            rep.session = session;
                        }
                        for ev in events {
                            let ev = match ev {
                                AgentEvent::Tool(t) => AgentEvent::Tool(t.replace(&root, "")),
                                AgentEvent::ToolCall { id, title, input } => AgentEvent::ToolCall { id, title: title.replace(&root, ""), input },
                                AgentEvent::ToolResult { id, ok, output } => AgentEvent::ToolResult { id, ok, output: output.replace(&root, "") },
                                other => other,
                            };
                            apply(rep, ev);
                        }
                    }
                    self.sync(entry);
                }
                _ => {}
            },
            Msg::Err(gen, line) => match &mut self.phase {
                Phase::Shell(j) if j.gen == gen => {
                    j.output.push_str(&line);
                    j.output.push('\n');
                }
                Phase::Running(job) if job.gen == gen && !line.trim().is_empty() => {
                    job.last_event = Instant::now();
                    job.stall_warned = false;
                    job.stderr.push_back(line);
                    if job.stderr.len() > 20 {
                        job.stderr.pop_front();
                    }
                }
                _ => {}
            },
            Msg::Eof(gen) => match &mut self.phase {
                Phase::Shell(j) if j.gen == gen => j.open_streams = j.open_streams.saturating_sub(1),
                Phase::Running(job) if job.gen == gen => job.open_streams = job.open_streams.saturating_sub(1),
                _ => {}
            },
        }
    }

    /// Launch the routed agent for `entry` (headless, native session resumed).
    fn start(&mut self, entry: usize, env: &Env) {
        let Some(Entry::Turn { user, skill, reply }) = self.entries.get(entry) else { return };
        let Some(d) = reply.decision.clone() else { return };
        let (aside, images) = (reply.aside, reply.images.clone());
        let permissions = if reply.read_only { "read".to_string() } else { self.permissions.clone() };
        let kind = d.profile.agent;
        // a side question starts a fresh session (its answer stays out of the agent's own)
        let sess = if aside { None } else { self.sessions[kind as usize].as_ref().map(|s| (s.id.clone(), s.seen, s.ctx)) };
        let from = sess.as_ref().map_or(0, |s| s.1).min(entry);
        let (user, skill) = (user.clone(), skill.clone());
        let read_only = reply.read_only;
        let ctx_now = sess.as_ref().map(|s| s.2);
        let had_session = sess.is_some();
        // the task state written by the agents: handed first to an agent taking over
        let state_path = (env.cfg.chat.state_file && !aside).then(|| self.state_path(env));
        let state = state_path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| truncate_chars(t.trim(), STATE_MAX)).filter(|t| !t.is_empty());
        // sized to the room left in this agent's window; the state carries the gist
        let mut budget = context_budget(env.cfg.chat.context_chars, ctx_now);
        if state.is_some() {
            budget /= 2;
        }
        let (excerpt, handed) = handoff(&self.entries[from..entry], budget);
        let takes_over = handed > 0 || !had_session;
        let files = if handed > 0 { changed_since(&env.cwd, &self.entries[from..entry]) } else { vec![] };
        let (excerpt, handed) = handover(state.as_deref().filter(|_| takes_over), &files, &excerpt, handed);
        let mut prompt = build_prompt(&user, skill.as_ref(), kind, &excerpt, handed, had_session);
        if !had_session && !aside {
            // first message of this agent in the conversation: its session keeps the rules
            let dir = ensure_work_dir(&env.cwd, &env.cfg.chat.work_dir);
            prompt = with_note(&prompt, &work_dir_note(&dir), skill.is_some());
            if let Some(p) = state_path.as_ref().filter(|_| !read_only) {
                prompt = with_note(&prompt, &state_rule(p), skill.is_some());
            }
        } else if let Some(p) = state_path.as_ref().filter(|_| !read_only) {
            // a one-line reminder (the rule itself may have been compacted away)
            prompt = with_note(&prompt, &format!("[Miso] If this turn changes the task state, rewrite {} (same sections, at most 40 lines).", p.display()), skill.is_some());
        }
        if self.undo_note {
            prompt = with_note(
                &prompt,
                "[Miso] The user reverted the file changes of the previous turn(s) with /undo: the files are back as they were before them. Check the files before relying on what was done.",
                skill.is_some(),
            );
        }
        // the agents look outside the project only when they know they may
        if !self.add_dirs.is_empty() && !aside && (self.dirs_untold[kind as usize] || !had_session) {
            prompt = with_note(&prompt, &dirs_note(&self.add_dirs), skill.is_some());
            self.dirs_untold[kind as usize] = false;
        }
        // images: codex and claude get the pictures, the others their paths
        let pictures = !images.is_empty() && kind != AgentKind::Antigravity;
        if !images.is_empty() && !pictures {
            let list: Vec<String> = images.iter().map(|p| p.display().to_string()).collect();
            prompt = format!("{prompt}\n\nAttached images (read these files): {}", list.join(", "));
        }
        let resume = sess.map(|s| s.0);

        let mut profile = d.profile.clone();
        // codex through app-server: sandbox and approvals are set on its thread (codex_app)
        let app = kind == AgentKind::Codex && env.cfg.chat.codex_app_server;
        if !app {
            profile.extra_args.extend(adapters::headless_permission_args(kind, &permissions));
        }
        // more working directories
        if !self.add_dirs.is_empty() {
            match kind {
                AgentKind::Claude | AgentKind::Antigravity => {
                    for d in &self.add_dirs {
                        profile.extra_args.extend(["--add-dir".to_string(), d.display().to_string()]);
                    }
                }
                AgentKind::Codex => {
                    let roots: Vec<String> = self.add_dirs.iter().map(|d| format!("{:?}", d.display().to_string())).collect();
                    profile.extra_args.extend(["-c".to_string(), format!("sandbox_workspace_write.writable_roots=[{}]", roots.join(","))]);
                }
            }
        }
        if kind == AgentKind::Codex && env.cfg.chat.network && !read_only {
            profile.extra_args.extend(["-c".to_string(), "sandbox_workspace_write.network_access=true".to_string()]);
        }
        // Claude's permission prompts come to miso (approval panel) instead of being denied
        let asked = ((kind == AgentKind::Claude && self.approve_sock.is_some()) || app) && !matches!(permissions.as_str(), "read" | "all");
        if asked {
            if let Some(sock) = &self.approve_sock {
                profile.extra_args.extend(approve::claude_args(sock));
            }
        }
        if kind == AgentKind::Claude {
            // streamed text (verified: deltas, then the whole message again)
            profile.extra_args.push("--include-partial-messages".into());
        }
        // claude takes images in a stream-json message on stdin
        let stdin_text = if pictures && kind == AgentKind::Claude {
            profile.extra_args.extend(["--input-format".to_string(), "stream-json".to_string()]);
            claude_message(&prompt, &images)
        } else {
            prompt.clone()
        };
        let exe = env.cfg.cli.for_agent(kind).to_string();
        let adapter = adapters::for_agent(kind);
        let launch = adapters::Launch { exe: &exe, profile: &profile, prompt: &prompt, resume: resume.as_deref() };
        let mut cmd = adapter.command(&launch);
        if asked {
            // the user may take a while to answer
            cmd.env("MCP_TOOL_TIMEOUT", "86400000");
        }
        cmd.current_dir(&env.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if adapter.prompt_on_stdin() { Stdio::piped() } else { Stdio::null() })
            // own process group: Échap / Ctrl-C stop the agent and its tools, never miso
            .process_group(0);

        let task_id = record_start(env, &d, resume.clone());
        let mut ctl = None;
        let spawned = if app {
            codex_app::spawn(
                codex_app::Launch {
                    exe: &exe,
                    cwd: &env.cwd,
                    prompt: prompt.clone(),
                    model: profile.model.clone(),
                    effort: profile.effort.clone(),
                    resume: resume.clone(),
                    config: codex_app::config_pairs(&profile.extra_args),
                    permissions: &permissions,
                    images: if pictures { images } else { vec![] },
                },
                self.gen,
                self.tx.clone(),
            )
            .map(|(child, c)| {
                ctl = Some(c);
                child
            })
        } else {
            cmd.spawn()
        };
        self.undo_note = false;
        let rep = self.reply_mut(entry).expect("turn");
        rep.handed = handed;
        rep.asked = asked;
        rep.session = resume;
        rep.started = Instant::now();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                let msg = if e.kind() == std::io::ErrorKind::NotFound {
                    format!("CLI not found: \"{exe}\" (see [cli] in the configuration)")
                } else {
                    format!("cannot start \"{exe}\": {e}")
                };
                rep.error = Some(msg.clone());
                rep.end(State::Failed);
                if let Some(id) = task_id {
                    record_end(&id, kind, Status::Failed, sessions::now(), 0, None, rep, &[], Some(msg));
                }
                return;
            }
        };
        rep.state = State::Running;
        if let Some(mut stdin) = child.stdin.take() {
            std::thread::spawn(move || {
                let _ = stdin.write_all(stdin_text.as_bytes());
            });
        }
        let gen = self.gen;
        // app-server: its driver reads stdout and ends with Eof
        let mut open = u8::from(app);
        if let Some(out) = child.stdout.take() {
            pipe(out, gen, self.tx.clone(), false);
            open += 1;
        }
        if let Some(err) = child.stderr.take() {
            pipe(err, gen, self.tx.clone(), true);
            open += 1;
        }
        self.phase = Phase::Running(Box::new(Job {
            gen,
            entry,
            kind,
            child,
            task_id,
            started_at: sessions::now(),
            stderr: VecDeque::new(),
            result: None,
            limits: vec![],
            open_streams: open,
            exit: None,
            interrupt: None,
            declined: false,
            app,
            ctl,
            last_event: Instant::now(),
            stall_warned: false,
        }));
    }

    /// Stall warning: the agent has been silent for a long time. Only tells the user (once per
    /// silence, in the conversation and, when the window is not focused, by notification); the
    /// agent keeps running and `Esc` stays the way to stop it. True when a warning was added.
    fn watchdog(&mut self) -> bool {
        let (entry, kind, idle) = match &self.phase {
            Phase::Running(j) if j.exit.is_none() && j.interrupt.is_none() && !j.stall_warned => (j.entry, j.kind, j.last_event.elapsed()),
            _ => return false,
        };
        // waiting for the user's answer is not a stall of the agent
        if idle < STALL_IDLE || !self.approvals.is_empty() {
            return false;
        }
        let in_tool = self.reply_mut(entry).is_some_and(|r| matches!(r.parts.last(), Some(Part::Tool(t)) if t.result.is_none()));
        if !stall_due(idle, in_tool) {
            return false;
        }
        if let Phase::Running(j) = &mut self.phase {
            j.stall_warned = true;
        }
        let name = companion::short(kind);
        let msg = format!(
            "no output from {name} for {}{} — it may be thinking or stuck; it keeps running (Esc stops it)",
            secs(idle),
            if in_tool { " while a tool call runs" } else { "" }
        );
        if let Some(rep) = self.reply_mut(entry) {
            rep.streaming = false;
            rep.parts.push(Part::Warn(msg));
        }
        self.sync(entry);
        if self.focused == Some(false) {
            extras::notify("miso", &format!("{name} has been silent for {}", secs(idle)));
        }
        true
    }

    /// Process supervision; true when something changed.
    fn poll_jobs(&mut self, env: &Env) -> bool {
        let stalled = self.watchdog();
        let polled = self.poll_jobs_inner(env);
        stalled || polled
    }

    fn poll_jobs_inner(&mut self, env: &Env) -> bool {
        match &mut self.phase {
            Phase::Running(job) => {
                let mut changed = false;
                if job.exit.is_none() {
                    if let Ok(Some(st)) = job.child.try_wait() {
                        job.exit = Some((st, Instant::now()));
                        changed = true;
                    }
                }
                if job.exit.is_none() && job.interrupt.is_some_and(|t| t.elapsed() > GRACE) {
                    signal_group(&job.child, libc::SIGKILL);
                }
                // a grandchild may keep the pipes open after the CLI exited
                if job.exit.is_some_and(|(_, at)| job.open_streams == 0 || at.elapsed() > Duration::from_secs(2)) {
                    self.finish(env);
                    return true;
                }
                changed
            }
            Phase::Shell(j) => {
                if j.exit.is_none() {
                    if let Ok(Some(st)) = j.child.try_wait() {
                        j.exit = Some((st, Instant::now()));
                    }
                }
                if !j.exit.is_some_and(|(_, at)| j.open_streams == 0 || at.elapsed() > Duration::from_secs(1)) {
                    return false;
                }
                let Phase::Shell(j) = std::mem::replace(&mut self.phase, Phase::Idle) else { return false };
                let code = j.exit.and_then(|(s, _)| s.code());
                let w = self.w();
                let mut lines: Vec<Line<'static>> = vec![];
                let all: Vec<&str> = j.output.lines().collect();
                let skip = all.len().saturating_sub(60);
                if skip > 0 {
                    lines.push(Line::styled(format!("  … {skip} line(s) above"), dim()));
                }
                for l in &all[skip..] {
                    lines.extend(prefixed(l, "  ", w, dim()));
                }
                lines.push(match (code, j.interrupted) {
                    (_, true) => Line::styled("  ■ interrupted".to_string(), Style::default().fg(th::warn())),
                    (Some(0), _) => Line::styled(format!("  ✓ {}", secs(j.started.elapsed())), dim()),
                    (c, _) => Line::styled(format!("  ✗ code {}", c.map(|c| c.to_string()).unwrap_or("signal".into())), Style::default().fg(th::due())),
                });
                self.emit(lines);
                self.entries.push(Entry::Shell { cmd: j.cmd.clone(), output: j.output.clone(), code });
                self.persist(env);
                true
            }
            _ => false,
        }
    }

    fn finish(&mut self, env: &Env) {
        self.branch = git_branch(&env.cwd);
        for r in self.approvals.drain(..) {
            r.deny("the turn ended before the user answered", false);
        }
        let Phase::Running(job) = std::mem::replace(&mut self.phase, Phase::Idle) else { return };
        let job = *job;
        let st = job.exit.map(|(s, _)| s);
        let code = st.and_then(|s| s.code());
        let stderr_hint = {
            let tail: Vec<_> = job.stderr.iter().rev().take(3).rev().cloned().collect();
            if tail.is_empty() {
                String::new()
            } else {
                format!(" — stderr: {}", adapters::short(&tail.join(" | "), 300))
            }
        };
        let (state, error) = if job.declined {
            (State::Interrupted, Some(format!("stopped: you declined an action. Tell {} what to do instead.", companion::short(job.kind))))
        } else if job.interrupt.is_some() {
            (State::Interrupted, Some("interrupted by the user".to_string()))
        } else if !st.is_some_and(|s| s.success()) {
            let e = match &job.result {
                Some((false, Some(d))) => format!("{d}{stderr_hint}"),
                _ => format!(
                    "the CLI exited with {}{stderr_hint}",
                    code.map(|c| format!("code {c}")).unwrap_or("a signal".into())
                ),
            };
            (State::Failed, Some(e))
        } else {
            match &job.result {
                Some((false, d)) => (State::Failed, Some(d.clone().unwrap_or("the agent reported an error".into()))),
                _ => (State::Done, None),
            }
        };
        let entry = job.entry;
        let kind = job.kind;
        let tx = self.tx.clone();
        let Some(rep) = self.reply_mut(entry) else { return };
        rep.error = error.clone();
        rep.stderr = job.stderr.iter().rev().take(4).rev().cloned().collect();
        rep.streaming = false;
        rep.end(state);
        let session = rep.session.clone();
        let profile = rep.decision.as_ref().map(|d| d.profile.clone());
        if let Some(before) = rep.snap.clone() {
            // the end-of-turn snapshot is taken off the UI thread
            let cwd = env.cwd.clone();
            std::thread::spawn(move || {
                let end = snapshot::take(&cwd).ok();
                let _ = tx.send(Msg::EndSnap(entry, before, end));
            });
        }
        if let Some(id) = &job.task_id {
            let status = match state {
                State::Done => Status::Finished,
                State::Interrupted => Status::Interrupted,
                _ => Status::Failed,
            };
            let dur = rep.elapsed.unwrap_or_default().as_millis() as u64;
            record_end(id, kind, status, job.started_at, dur, code, rep, &job.limits, error);
        }
        let (aside, ctx, took) = (rep.aside, rep.context, rep.elapsed.unwrap_or_default());
        let ended = match state {
            State::Done => "finished",
            State::Interrupted => "stopped",
            _ => "failed",
        };
        if let (Some(id), Some(profile), false) = (session, profile, aside) {
            let ctx = if ctx.0.is_some() { ctx } else { self.sessions[kind as usize].as_ref().map_or((None, None), |s| s.ctx) };
            if let Some(w) = ctx.1 {
                extras::learn_window(kind, profile.model.as_deref(), w);
            }
            self.sessions[kind as usize] = Some(AgentSession { id, profile, seen: entry + 1, ctx });
        }
        self.sync(entry);
        self.persist(env);
        // tell the user, when they are elsewhere
        if state != State::Interrupted && (self.focused == Some(false) || (self.focused.is_none() && took > Duration::from_secs(30))) {
            extras::notify("miso", &format!("{} {ended} ({})", companion::short(kind), secs(took)));
        }
    }

    fn cancel(&mut self) {
        // stopping also holds the queued messages: they come back to the input box
        if !self.queue.is_empty() && self.input.is_empty() {
            let back: Vec<String> = self.queue.drain(..).collect();
            self.set_input(&back.join("\n"));
        }
        match &mut self.phase {
            Phase::Idle => {}
            Phase::Info { .. } => self.phase = Phase::Idle,
            Phase::Routing { entry, .. } => {
                let entry = *entry;
                self.phase = Phase::Idle;
                if let Some(rep) = self.reply_mut(entry) {
                    rep.error = Some("routing cancelled".into());
                    rep.end(State::Interrupted);
                }
                self.sync(entry);
            }
            Phase::Running(job) => {
                for r in self.approvals.drain(..) {
                    r.deny("the user stopped the turn", true);
                }
                if job.interrupt.is_none() {
                    job.interrupt = Some(Instant::now());
                    // codex stops its turn cleanly when asked; the others get SIGINT
                    if !job.ctl.as_ref().is_some_and(|c| c.interrupt()) {
                        signal_group(&job.child, libc::SIGINT);
                    }
                }
            }
            Phase::Shell(j) => {
                j.interrupted = true;
                signal_group(&j.child, libc::SIGINT);
            }
        }
    }

    fn shutdown(&mut self, env: &Env) {
        match &mut self.phase {
            Phase::Running(job) => {
                job.interrupt.get_or_insert_with(Instant::now);
                signal_group(&job.child, libc::SIGKILL);
                let st = job.child.wait().ok();
                job.exit = st.map(|s| (s, Instant::now()));
                self.finish(env);
            }
            Phase::Shell(j) => {
                signal_group(&j.child, libc::SIGKILL);
                let _ = j.child.wait();
            }
            _ => {}
        }
    }

    /// Save the conversation (finished entries and native sessions).
    fn persist(&mut self, env: &Env) {
        let entries: Vec<store::SavedEntry> = self
            .entries
            .iter()
            .filter_map(|e| match e {
                Entry::Shell { cmd, output, code } => Some(store::SavedEntry::Shell { cmd: cmd.clone(), output: output.clone(), code: *code }),
                Entry::Turn { user, skill, reply } if reply.ended() => Some(store::SavedEntry::Turn {
                    user: user.clone(),
                    skill: skill.as_ref().map(|s| s.name.clone()),
                    decision: reply.decision.clone(),
                    notes: reply.notes.clone(),
                    parts: reply.parts.iter().map(Part::save).collect(),
                    state: match reply.state {
                        State::Done => "done",
                        State::Interrupted => "interrupted",
                        _ => "failed",
                    }
                    .into(),
                    error: reply.error.clone(),
                    model: reply.model.clone(),
                    elapsed_ms: reply.elapsed.unwrap_or_default().as_millis() as u64,
                    input_tokens: reply.usage.input_tokens,
                    output_tokens: reply.usage.output_tokens,
                    handed: reply.handed,
                    session: reply.session.clone(),
                    snap: reply.snap.clone(),
                    snap_end: reply.snap_end.clone(),
                    undone: reply.undone,
                    aside: reply.aside,
                    display: reply.display.clone(),
                }),
                _ => None,
            })
            .collect();
        if entries.is_empty() {
            return;
        }
        let title = self
            .entries
            .iter()
            .find_map(|e| match e {
                Entry::Turn { user, skill, .. } => Some(match skill {
                    Some(s) => format!("${} {user}", s.name),
                    None => user.clone(),
                }),
                _ => None,
            })
            .unwrap_or_else(|| "shell commands".into());
        let id = self.chat_id.get_or_insert_with(store::new_id).clone();
        let c = store::SavedChat {
            id,
            project: env.project.clone(),
            cwd: env.cwd.display().to_string(),
            created_at: self.created_at,
            updated_at: sessions::now(),
            title: adapters::short(self.title.as_deref().unwrap_or(title.trim()), 100),
            entries,
            sessions: self
                .sessions
                .iter()
                .flatten()
                .map(|s| store::SavedSession { agent: s.profile.agent, id: s.id.clone(), profile: s.profile.clone(), seen: s.seen })
                .collect(),
        };
        if let Err(e) = store::save(&c) {
            self.flash = Some((format!("cannot save the conversation: {e}"), true));
        }
    }

    fn list_sessions(&mut self, env: &Env, all: bool, w: usize) {
        let v = store::list(if all { None } else { Some(&env.project) });
        if v.is_empty() {
            self.info(vec![Line::styled(
                if all { "  no saved session".to_string() } else { "  no session for this project (/sessions all: every project)".to_string() },
                dim(),
            )]);
            return;
        }
        let mut l = vec![Line::styled(format!("  Sessions{}", if all { "" } else { " of this project" }), bold())];
        for c in v.iter().take(30) {
            let current = self.chat_id.as_deref() == Some(c.id.as_str());
            let mut spans = vec![
                Span::styled(format!("  {:<13}", c.id), Style::default().fg(if current { th::ok() } else { th::accent() })),
                Span::styled(format!(" {:<13} {:>3} msg  {:<14} ", store::ago(c.updated_at), c.messages(), c.agents().join(", ")), dim()),
            ];
            let used: usize = spans.iter().map(|s| s.content.width()).sum();
            spans.push(Span::styled(truncate_w(&c.title, w.saturating_sub(used + 1)), Style::default().fg(th::text())));
            l.push(Line::from(spans));
            if all {
                l.push(Line::styled(format!("                {}", c.project), Style::default().fg(th::faint())));
            }
        }
        if v.len() > 30 {
            l.push(Line::styled(format!("  … {} more (miso sessions --all)", v.len() - 30), dim()));
        }
        l.push(Line::styled("  /resume <id> to resume (Tab completes)", dim()));
        self.info(l);
    }

    /// Reopen a saved conversation: transcript shown again, native sessions resumed.
    fn resume(&mut self, env: &Env, id: &str) {
        if self.busy() {
            self.flash = Some(("Wait for the reply to finish before resuming a session.".into(), true));
            return;
        }
        let found = if id == "last" { store::list(Some(&env.project)).into_iter().next().ok_or("no session for this project".to_string()) } else { store::load(id) };
        let c = match found {
            Ok(c) => c,
            Err(e) => {
                self.info(vec![Line::styled(format!("  {e}"), Style::default().fg(th::due()))]);
                return;
            }
        };
        let same_dir = c.cwd == env.cwd.display().to_string();
        self.entries = c
            .entries
            .iter()
            .map(|e| match e {
                store::SavedEntry::Shell { cmd, output, code } => Entry::Shell { cmd: cmd.clone(), output: output.clone(), code: *code },
                store::SavedEntry::Turn { user, skill, decision, notes, parts, state, error, model, elapsed_ms, input_tokens, output_tokens, handed, session, snap, snap_end, undone, aside, display } => {
                    let mut r = Reply::new();
                    r.decision = decision.clone();
                    r.notes = notes.clone();
                    r.parts = parts.iter().map(Part::load).collect();
                    r.state = match state.as_str() {
                        "done" => State::Done,
                        "interrupted" => State::Interrupted,
                        _ => State::Failed,
                    };
                    r.error = error.clone();
                    r.model = model.clone();
                    r.elapsed = Some(Duration::from_millis(*elapsed_ms));
                    r.usage = Usage { input_tokens: *input_tokens, output_tokens: *output_tokens, cost_usd: None };
                    r.handed = *handed;
                    r.session = session.clone();
                    r.snap = snap.clone();
                    r.snap_end = snap_end.clone();
                    r.undone = *undone;
                    r.aside = *aside;
                    r.display = display.clone();
                    let skill = skill.as_ref().map(|n| {
                        self.skills.iter().find(|s| &s.name == n).cloned().unwrap_or(Skill { name: n.clone(), description: String::new(), agents: vec![] })
                    });
                    Entry::Turn { user: user.clone(), skill, reply: r }
                }
            })
            .collect();
        // native sessions belong to the directory they were created in
        self.sessions = [None, None, None];
        if same_dir {
            for s in &c.sessions {
                self.sessions[s.agent as usize] = Some(AgentSession { id: s.id.clone(), profile: s.profile.clone(), seen: s.seen.min(self.entries.len()), ctx: (None, None) });
            }
        }
        self.chat_id = Some(c.id.clone());
        self.created_at = c.created_at;
        // keep the saved title (it may have been renamed)
        self.title = Some(c.title.clone());
        self.redo.clear();

        // the terminal is cleared before the conversation is shown (no mix with what was there)
        self.pending.clear();
        self.wipe = true;
        let mut out = vec![
            Line::styled(format!("─── resuming \"{}\" · {} ───", adapters::short(&c.title, 60), store::ago(c.updated_at)), Style::default().fg(th::accent())),
        ];
        out.extend(self.transcript());
        out.push(Line::raw(""));
        out.push(Line::styled(
            if same_dir {
                format!("─── {} message(s) restored; agents resume their native session ───", c.messages())
            } else {
                format!("─── session created in {}: agents will get an excerpt instead of resuming their session ───", c.cwd)
            },
            Style::default().fg(if same_dir { th::accent() } else { th::warn() }),
        ));
        self.emit(out);
    }

    /// The screen was cleared (full-screen browser): header and conversation drawn again.
    fn redraw_all(&mut self, env: &Env) {
        self.welcome(env);
        let out = self.transcript();
        if !out.is_empty() {
            self.emit(out);
        }
    }

    /// The whole conversation rendered for the scrollback (ended turns).
    fn transcript(&mut self) -> Vec<Line<'static>> {
        let out = self.conversation_lines(self.w(), true);
        for e in &mut self.entries {
            if let Entry::Turn { reply, .. } = e {
                reply.head_done = true;
                reply.committed = reply.parts.len();
                reply.text_lines = 0;
                reply.foot_done = true;
            }
        }
        out
    }

    /// The whole conversation, rendered at width `w` (also what is still being written);
    /// `feet`: the closing line of a reply still running too.
    fn conversation_lines(&self, w: usize, feet: bool) -> Vec<Line<'static>> {
        let mut out = vec![];
        for e in &self.entries {
            match e {
                Entry::Shell { cmd, output, code } => {
                    out.push(Line::raw(""));
                    out.push(Line::from(vec![Span::styled("! ", Style::default().fg(th::tone()).add_modifier(Modifier::BOLD)), Span::styled(cmd.clone(), bold())]));
                    let all: Vec<&str> = output.lines().collect();
                    for l in &all[all.len().saturating_sub(20)..] {
                        out.extend(prefixed(l, "  ", w, dim()));
                    }
                    out.push(Line::styled(format!("  code {}", code.map(|c| c.to_string()).unwrap_or("?".into())), dim()));
                }
                Entry::Turn { user, skill, reply } => {
                    let shown = match (&reply.display, skill) {
                        (Some(d), _) => d.clone(),
                        (None, Some(s)) => format!("${} {user}", s.name).trim_end().to_string(),
                        (None, None) => user.clone(),
                    };
                    out.extend(render_user(&shown, w));
                    out.extend(render_head(reply, w));
                    let mut i = 0;
                    while i < reply.parts.len() {
                        let end = segment_end(&reply.parts, i, self.tools_full);
                        out.extend(render_segment(&reply.parts[i..end], w, &self.root, self.tools_full, None));
                        i = end;
                    }
                    if feet || reply.ended() {
                        out.extend(render_foot(reply, w));
                    }
                }
            }
        }
        out
    }

    /// Reopen the latest agent session in its native interactive UI (permissions,
    /// slash commands…). miso's transcript does not see what happens there.
    fn open_native(&mut self, env: &Env, terminal: &mut DefaultTerminal) {
        let last = self.entries.iter().rev().find_map(|e| match e {
            Entry::Turn { reply, .. } => reply.decision.as_ref().map(|d| d.profile.agent),
            _ => None,
        });
        let Some(s) = last.and_then(|k| self.sessions[k as usize].as_ref()) else {
            self.flash = Some(("No agent session to open: send a message first.".into(), true));
            return;
        };
        let kind = s.profile.agent;
        let Some(exe) = registry::resolve_exe(env.cfg.cli.for_agent(kind)) else {
            self.flash = Some((format!("{kind} executable not found"), true));
            return;
        };
        let args = adapters::native_resume_args(&s.profile, &s.id);
        let id = s.id.clone();
        leave_term(terminal);
        println!("── miso: {kind} session {id} in its native TUI. Quit it to come back to the conversation. ──");
        let r = std::process::Command::new(&exe).args(&args).current_dir(&env.cwd).status();
        match init_term() {
            Ok(t) => {
                *terminal = t;
                self.fill = Some(0);
                self.header = Some(0);
                self.img_key = None;
                self.welcome(env);
            }
            Err(e) => {
                eprintln!("miso: {e}");
                std::process::exit(2);
            }
        }
        let note = match r {
            Ok(_) => format!("── back from {kind}'s native TUI: what was said there stays in its session; the other agents do not see it"),
            Err(e) => format!("cannot open {kind}'s native TUI: {e}"),
        };
        let w = self.w();
        self.info(wrap_line(&note, w, dim()));
    }
}

/// `insert_before` writes every cell, including the one hidden behind a double-width
/// character (emoji, CJK) although the terminal already advanced two columns: the rest of
/// the row would shift right. Emptying those cells makes them print nothing.
fn hide_wide_tails(buf: &mut ratatui::buffer::Buffer) {
    let a = buf.area;
    for y in a.top()..a.bottom() {
        let mut x = a.left();
        while x < a.right() {
            let w = buf[(x, y)].symbol().width().max(1) as u16;
            for k in 1..w {
                if x + k < a.right() {
                    buf[(x + k, y)].set_symbol("");
                }
            }
            x += w;
        }
    }
}

/// Create the hidden working folder (ignored by git through its own `.gitignore`).
fn ensure_work_dir(cwd: &std::path::Path, rel: &str) -> PathBuf {
    let d = cwd.join(rel);
    let _ = std::fs::create_dir_all(&d);
    let gi = d.join(".gitignore");
    if !gi.exists() {
        let _ = std::fs::write(&gi, "# created by miso: contents are not versioned\n*\n");
    }
    d
}

fn work_dir_note(dir: &std::path::Path) -> String {
    format!(
        "[Miso — rule] Any working file you create that is not a requested change to the project \
(report, analysis, plan, notes, artifact, draft, script or temporary file) must be written to {} \
(hidden, unversioned folder shared by every agent of this conversation), never elsewhere in the project \
nor in your own artifact folder. Only mention this rule or that folder when you actually create such a file.",
        dir.display()
    )
}

fn agents_text(a: &[AgentKind]) -> String {
    a.iter()
        .map(|k| match k {
            AgentKind::Antigravity => "agy".to_string(),
            k => k.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Keep only the profiles of `agents` (skill routing); the reference follows.
fn restrict(cfg: &mut Config, agents: &[AgentKind]) {
    for p in &mut cfg.profiles {
        if !agents.contains(&p.agent) {
            p.enabled = false;
        }
    }
    if !cfg.profiles.iter().any(|p| p.enabled && p.id == cfg.reference) {
        if let Some(p) = cfg.profiles.iter().find(|p| p.enabled) {
            cfg.reference = p.id.clone();
        }
    }
}

fn apply(rep: &mut Reply, ev: AgentEvent) {
    match ev {
        AgentEvent::Model(m) => rep.model = Some(m),
        AgentEvent::Text(t) => {
            // claude sends the whole message after its deltas: it replaces them
            if rep.streaming {
                if let Some(Part::Text(last)) = rep.parts.last_mut() {
                    *last = t;
                    rep.streaming = false;
                    return;
                }
            }
            rep.parts.push(Part::Text(t));
        }
        AgentEvent::TextDelta(d) => {
            match rep.parts.last_mut() {
                Some(Part::Text(t)) if rep.streaming => t.push_str(&d),
                _ => rep.parts.push(Part::Text(d)),
            }
            rep.streaming = true;
        }
        AgentEvent::Tool(t) => {
            rep.streaming = false;
            rep.parts.push(Part::Tool(Tool::plain(&t)));
        }
        AgentEvent::ToolCall { id, title, input } => {
            rep.streaming = false;
            // a retry of a call that never finished (codex: blocked by the sandbox, then run
            // again once approved) takes its place instead of a second line
            let retry = rep.parts.iter_mut().rev().find_map(|p| match p {
                Part::Tool(t) if t.pending() && t.title == title => Some(t),
                _ => None,
            });
            match retry {
                Some(t) => {
                    t.id = Some(id);
                    t.input = input;
                }
                None => rep.parts.push(Part::Tool(Tool { id: Some(id), title, result: None, input, diff: vec![] })),
            }
        }
        AgentEvent::ToolResult { id, ok, output } => {
            let found = rep.parts.iter_mut().rev().find_map(|p| match p {
                Part::Tool(t) if t.id.as_deref() == Some(id.as_str()) => Some(t),
                _ => None,
            });
            if let Some(t) = found {
                if ok {
                    t.diff = match t.name() {
                        "Edit" | "MultiEdit" | "Write" if !t.input.is_null() => diff::from_claude(t.name(), &t.input),
                        _ if output.starts_with("@@") || output.contains("\n@@") => diff::from_unified(&output),
                        _ => vec![],
                    };
                }
                t.result = Some((ok, output));
            }
        }
        AgentEvent::Denials(n) => {
            // with approvals in miso, a denial is the user's own answer: nothing to add
            if !rep.asked {
                rep.streaming = false;
                rep.parts.push(Part::Blocked(format!("{n} permission request(s) denied: nobody can approve them in headless mode")));
            }
        }
        AgentEvent::Warning(w) => {
            rep.streaming = false;
            rep.parts.push(Part::Warn(w));
        }
        AgentEvent::Blocked(b) => {
            rep.streaming = false;
            rep.parts.push(Part::Blocked(b));
        }
        AgentEvent::Usage { input_tokens, output_tokens, cost_usd } => {
            let add = |a: Option<u64>, b: Option<u64>| match (a, b) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
            };
            rep.usage.input_tokens = add(rep.usage.input_tokens, input_tokens);
            rep.usage.output_tokens = add(rep.usage.output_tokens, output_tokens);
            if let Some(c) = cost_usd {
                rep.usage.cost_usd = Some(rep.usage.cost_usd.unwrap_or(0.0) + c);
            }
        }
        AgentEvent::Result { final_text, .. } => {
            // the final text repeats the streamed message: only used when nothing was shown
            if let Some(t) = final_text.filter(|t| !t.trim().is_empty()) {
                if !rep.parts.iter().any(|p| matches!(p, Part::Text(_))) {
                    rep.parts.push(Part::Text(t));
                }
            }
        }
        AgentEvent::Plan(p) => rep.plan = p,
        AgentEvent::Context { used, window } => {
            if used.is_some() {
                rep.context.0 = used;
            }
            if window.is_some() {
                rep.context.1 = window;
            }
        }
        AgentEvent::Session(_) | AgentEvent::RateLimits(_) => {}
    }
}

fn pipe(r: impl std::io::Read + Send + 'static, gen: u64, tx: Sender<Msg>, err: bool) {
    std::thread::spawn(move || {
        let mut rd = BufReader::new(r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match rd.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let l = String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r']).to_string();
                    if tx.send(if err { Msg::Err(gen, l) } else { Msg::Out(gen, l) }).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = tx.send(Msg::Eof(gen));
    });
}

fn signal_group(child: &Child, sig: libc::c_int) {
    let pid = child.id() as libc::pid_t;
    // SAFETY: plain kill(2) on the process group created for this child.
    unsafe {
        libc::kill(-pid, sig);
    }
}

fn record_start(env: &Env, d: &Decision, resume: Option<String>) -> Option<String> {
    let mut store = Store::open(&sessions::default_dir()).ok()?;
    let rec = DecisionRecord {
        source: d.source.clone(),
        reason: d.reason.clone(),
        selector_usage: d.selector_usage.clone(),
        selector_called: d.selector_called,
    };
    let id = store.create_task(&env.project, d.profile.clone(), rec);
    if let Some(t) = store.task_mut(&id) {
        t.status = Status::Running;
        t.native_session_id = resume;
    }
    store.save().ok()?;
    Some(id)
}

#[allow(clippy::too_many_arguments)]
fn record_end(
    task_id: &str,
    kind: AgentKind,
    status: Status,
    started_at: u64,
    duration_ms: u64,
    exit_code: Option<i32>,
    rep: &Reply,
    limits: &[LimitWindow],
    error: Option<String>,
) {
    let Ok(mut store) = Store::open(&sessions::default_dir()) else { return };
    if let Some(t) = store.task_mut(task_id) {
        t.status = status;
        t.updated_at = sessions::now();
        if rep.session.is_some() {
            t.native_session_id = rep.session.clone();
        }
        let text = rep.text();
        t.runs.push(RunRecord {
            kind: "chat".into(),
            started_at,
            duration_ms,
            status,
            exit_code,
            usage: rep.usage.clone(),
            summary: (!text.is_empty()).then(|| adapters::short(&text, 300)),
            blockers: rep.parts.iter().filter_map(|p| if let Part::Blocked(b) = p { Some(b.clone()) } else { None }).collect(),
            error,
            model: rep.model.clone(),
        });
    }
    store.record_limits(&kind.to_string(), limits);
    let _ = store.save();
}

/// `/usage`: one block per agent, one gauge per quota window (part LEFT, coloured by how
/// much is left), reset time, the profiles that draw on it and whether routing still uses them.
fn usage_lines(cfg: &Config, qs: &[crate::quotas::AgentQuota], w: usize) -> Vec<Line<'static>> {
    let threshold = cfg.min_remaining_pct / 100.0;
    let level = |left: f64| {
        if left < threshold.max(0.10) {
            th::due()
        } else if left < 0.5 {
            th::warn()
        } else {
            th::ok()
        }
    };
    let mut l = vec![Line::from(vec![
        Span::styled("  Quota left", bold()),
        Span::styled(format!("  · routing skips a profile under {} % in any window", cfg.min_remaining_pct), dim()),
    ])];
    for kind in [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity] {
        let profiles: Vec<&Profile> = cfg.profiles.iter().filter(|p| p.enabled && p.agent == kind).collect();
        let q = qs.iter().find(|q| q.agent == kind.to_string());
        if profiles.is_empty() && q.is_none() {
            continue;
        }
        let name = agents_text(&[kind]);
        l.push(Line::raw(""));
        let mut head = vec![Span::styled(format!("  {name}"), Style::default().fg(th::agent(&kind.to_string())).add_modifier(Modifier::BOLD))];
        if let Some(q) = q {
            use crate::quotas::Extra;
            for e in &q.extra {
                match e {
                    Extra::Plan(p) => head.push(Span::styled(format!("  {p} plan"), dim())),
                    Extra::LimitReached(_) => head.push(Span::styled("  · limit reached", Style::default().fg(th::due()).add_modifier(Modifier::BOLD))),
                    Extra::ResetCredits(n) => head.push(Span::styled(
                        format!("  · {n} full reset credit{} available", if *n > 1 { "s" } else { "" }),
                        Style::default().fg(th::tone()),
                    )),
                    Extra::Credits(c) => head.push(Span::styled(format!("  · credits {c}"), dim())),
                    _ => {}
                }
            }
            if q.source == crate::quotas::SourceKind::CodexJournal && q.observed_at > 0 {
                head.push(Span::styled(
                    format!("  · from its journal, {} (live query failed)", store::ago(q.observed_at)),
                    Style::default().fg(th::warn()),
                ));
            }
        }
        l.push(Line::from(head));
        let Some(q) = q else {
            l.push(Line::styled("    not queried (executable missing)", dim()));
            continue;
        };
        let gauges = crate::limits::gauges(q);
        if gauges.is_empty() {
            let why = q.error.clone().unwrap_or_else(|| "no quota reported yet".into());
            l.extend(prefixed(&format!("unavailable — {why}"), "    ", w, Style::default().fg(th::warn())));
        }
        let label = |g: &crate::limits::Gauge| if g.group.is_empty() { g.window.clone() } else { format!("{} {}", g.group, g.window) };
        let lw = gauges.iter().map(|g| label(g).width()).max().unwrap_or(4).max(4);
        let bw = w.saturating_sub(4 + lw + 2 + 7 + 22).clamp(10, 32);
        // agy: each model group has its own windows and profiles; other agents share theirs
        let per_group = kind == AgentKind::Antigravity;
        let in_group = |p: &Profile, group: &str| {
            let m = p.model.as_deref().unwrap_or("").to_lowercase();
            if group == "Gemini" { m.contains("gemini") || m.is_empty() } else { !m.contains("gemini") && !m.is_empty() }
        };
        let mut groups: Vec<String> = vec![];
        for g in &gauges {
            if !groups.contains(&g.group) {
                groups.push(g.group.clone());
            }
        }
        let mut listed: Vec<&str> = vec![];
        for (gi, group) in groups.iter().enumerate() {
            for g in gauges.iter().filter(|g| &g.group == group) {
                let full = ((g.left * bw as f64).round() as usize).min(bw);
                let c = level(g.left);
                l.push(Line::from(vec![
                    Span::styled(format!("    {:<lw$}  ", label(g)), Style::default().fg(th::text())),
                    Span::styled("█".repeat(full), Style::default().fg(c)),
                    Span::styled("░".repeat(bw - full), Style::default().fg(th::faint())),
                    Span::styled(format!(" {:>4.0}%", g.left * 100.0), Style::default().fg(c).add_modifier(Modifier::BOLD)),
                    Span::styled(if g.reset.is_empty() { String::new() } else { format!("  resets {}", g.reset) }, dim()),
                ]));
            }
            let last = gi + 1 == groups.len();
            if !per_group && !last {
                continue;
            }
            let mine: Vec<&&Profile> =
                profiles.iter().filter(|p| !listed.contains(&p.id.as_str()) && (!per_group || in_group(p, group))).collect();
            listed.extend(mine.iter().map(|p| p.id.as_str()));
            l.extend(profile_lines(&mine, qs, threshold, w));
        }
        if gauges.is_empty() {
            l.extend(profile_lines(&profiles.iter().collect::<Vec<_>>(), qs, threshold, w));
        }
    }
    l
}

/// `/skills`: one aligned row per skill — name, which agents have it, description.
fn skills_lines(skills: &[Skill], w: usize) -> Vec<Line<'static>> {
    let mut l = vec![Line::from(vec![
        Span::styled("  Skills", bold()),
        Span::styled(format!("  · {} found · $name or /name uses one; routing goes to an agent that has it", skills.len()), dim()),
    ])];
    l.push(Line::raw(""));
    let nw = skills.iter().map(|s| s.name.width() + 1).max().unwrap_or(8).min(26);
    for s in skills {
        let mut spans = vec![Span::styled(format!("  {:<nw$}", truncate_w(&format!("${}", s.name), nw)), Style::default().fg(th::accent()).add_modifier(Modifier::BOLD))];
        for (kind, tag) in [(AgentKind::Claude, "claude"), (AgentKind::Codex, "codex"), (AgentKind::Antigravity, "agy")] {
            let st = if s.agents.contains(&kind) { Style::default().fg(th::agent(&kind.to_string())) } else { Style::default().fg(th::faint()) };
            let txt = if s.agents.contains(&kind) { tag.to_string() } else { "·".to_string() };
            spans.push(Span::styled(format!("  {txt:<6}"), st));
        }
        let used: usize = spans.iter().map(|x| x.content.width()).sum();
        let desc = if s.description.is_empty() { "—".to_string() } else { s.description.clone() };
        spans.push(Span::styled(format!("  {}", truncate_w(&desc, w.saturating_sub(used + 3))), Style::default().fg(th::muted())));
        l.push(Line::from(spans));
    }
    l
}

/// Rows of the `/theme` picker: each theme drawn in its own colours, then a live sample.
fn theme_picker_lines(tp: &ThemePick, height: usize, width: usize) -> Vec<Line<'static>> {
    let n = th::THEMES.len() + 1;
    let list_h = height.saturating_sub(4).max(3).min(n);
    let first = tp.sel.saturating_sub(list_h - 1).min(n - list_h);
    let mut l = vec![Line::from(vec![
        Span::styled("  Theme", bold()),
        Span::styled("  · ↑↓ j/k preview on the whole terminal · Enter keep · Esc cancel", dim()),
    ])];
    let sb = th::second_brain().map(|i| th::THEMES[i].label).unwrap_or("—");
    for row in first..first + list_h {
        let selected = row == tp.sel;
        let mark = if selected { "› " } else { "  " };
        let name_st = if selected {
            Style::default().fg(th::text()).bg(th::sel()).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(th::text())
        };
        let mut spans = vec![Span::styled(format!("  {mark}"), Style::default().fg(th::accent()))];
        if row == 0 {
            spans.push(Span::styled(format!("{:<26}", "follow second-brain"), name_st));
            spans.push(Span::styled(format!("  currently {sb}"), dim()));
        } else {
            let t = &th::THEMES[row - 1];
            spans.push(Span::styled(format!("{:<26}", t.label), name_st));
            // swatch in the theme's own colours: text sample, then accent / ok / warn / error / agents
            let bg = th::hex(t.bg);
            spans.push(Span::raw("  "));
            spans.push(Span::styled(" Aa ", Style::default().fg(th::hex(t.text)).bg(bg)));
            for c in [t.accent, t.ok, t.warn, t.due, t.session, t.concept] {
                spans.push(Span::styled("██", Style::default().fg(th::hex(c)).bg(bg)));
            }
            spans.push(Span::styled(" ", Style::default().bg(bg)));
        }
        l.push(Line::from(spans));
    }
    // sample of the conversation in the previewed theme
    let band = Style::default().bg(th::panel());
    let sample = " › Refactor the parser and add tests ";
    l.push(Line::from(vec![
        Span::styled(sample.to_string(), band.fg(th::text()).add_modifier(Modifier::BOLD)),
        Span::styled(" ".repeat(width.saturating_sub(sample.width()).min(20)), band),
    ]));
    l.push(Line::from(vec![
        Span::styled("● claude-opus-high", Style::default().fg(th::agent("claude")).add_modifier(Modifier::BOLD)),
        Span::styled("  ▸ Bash cargo test  ", dim()),
        Span::styled("████████", Style::default().fg(th::ok())),
        Span::styled("░░░░", Style::default().fg(th::faint())),
        Span::styled(" 68%  ", Style::default().fg(th::ok()).add_modifier(Modifier::BOLD)),
        Span::styled("parse()", Style::default().fg(th::tone()).bg(th::panel())),
        Span::styled("  ✓ 4 s", Style::default().fg(th::ok())),
        Span::styled("  ✗ denied", Style::default().fg(th::warn())),
    ]));
    l
}

/// `/models`: each CLI's native models and the efforts they accept.
fn models_lines(c: &crate::catalog::Catalog, w: usize) -> Vec<Line<'static>> {
    let mut l = vec![Line::from(vec![
        Span::styled("  Native models", bold()),
        Span::styled(format!("  · listed {} · /model <agent>/<model>/<effort> to force one · /models refresh", store::ago(c.fetched_at)), dim()),
    ])];
    for kind in [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity] {
        let ms: Vec<&crate::catalog::ModelInfo> = c.models.iter().filter(|m| m.agent == kind).collect();
        if ms.is_empty() {
            continue;
        }
        l.push(Line::raw(""));
        l.push(Line::styled(format!("  {}", agents_text(&[kind])), Style::default().fg(th::agent(&kind.to_string())).add_modifier(Modifier::BOLD)));
        let iw = ms.iter().map(|m| m.id.width()).max().unwrap_or(4);
        for m in ms {
            let efforts = if m.efforts.is_empty() {
                "effort in the model id".to_string()
            } else {
                m.efforts.iter().map(|e| if m.default_effort.as_deref() == Some(e.as_str()) { format!("{e}*") } else { e.clone() }).collect::<Vec<_>>().join(" ")
            };
            let mut spans = vec![
                Span::styled(format!("    {:<iw$}{} ", m.id, if m.default { " ◆" } else { "  " }), Style::default().fg(th::text())),
                Span::styled(format!("{efforts}  "), Style::default().fg(th::accent())),
            ];
            let used: usize = spans.iter().map(|s| s.content.width()).sum();
            let desc = if m.description.is_empty() { m.label.clone() } else { m.description.clone() };
            spans.push(Span::styled(truncate_w(&desc, w.saturating_sub(used + 1)), dim()));
            l.push(Line::from(spans));
        }
    }
    l.push(Line::styled("  ◆ CLI default model · * default effort", dim()));
    for e in &c.errors {
        l.push(Line::styled(format!("  ! {e}"), Style::default().fg(th::warn())));
    }
    l
}

/// "↳ profiles" drawing on the windows above, and "⊘ …" for those routing skips.
fn profile_lines(ps: &[&&Profile], qs: &[crate::quotas::AgentQuota], threshold: f64, w: usize) -> Vec<Line<'static>> {
    let (out, ok): (Vec<&&Profile>, Vec<&&Profile>) =
        ps.iter().copied().partition(|p| crate::limits::for_profile(p, qs).is_some_and(|q| q.min_remaining < threshold));
    let mut l = vec![];
    if !ok.is_empty() {
        let ids: Vec<&str> = ok.iter().map(|p| p.id.as_str()).collect();
        l.extend(prefixed(&ids.join(" · "), "    ↳ ", w, dim()));
    }
    if !out.is_empty() {
        let ids: Vec<&str> = out.iter().map(|p| p.id.as_str()).collect();
        l.extend(prefixed(&format!("{} — skipped by routing until reset", ids.join(" · ")), "    ⊘ ", w, Style::default().fg(th::due())));
    }
    l
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

// ───────────────────────── context hand-off ─────────────────────────

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        format!("{} […]", s.chars().take(max).collect::<String>())
    } else {
        s.to_string()
    }
}

/// Text excerpt of finished exchanges (and shell commands), newest kept first within
/// `budget` characters. Returns the excerpt and the number of items it contains.
fn handoff(entries: &[Entry], budget: usize) -> (String, usize) {
    let mut blocks: Vec<String> = vec![];
    for e in entries {
        match e {
            Entry::Shell { cmd, output, code } => {
                blocks.push(format!(
                    "### Command run by the user\n$ {cmd}\n```\n{}\n```\n(code {})\n",
                    truncate_chars(output.trim_end(), 3000),
                    code.map(|c| c.to_string()).unwrap_or("?".into())
                ));
            }
            Entry::Turn { user, skill, reply } => {
                if matches!(reply.state, State::Routing | State::Running) || reply.aside {
                    continue;
                }
                let who = reply.decision.as_ref().map(|d| format!("{} ({})", d.profile.id, d.profile.label())).unwrap_or("no agent".into());
                let asked = match skill {
                    Some(s) => format!("[skill {}] {user}", s.name),
                    None => user.clone(),
                };
                let mut b = format!("### User\n{}\n\n### Reply — {who}\n", truncate_chars(asked.trim(), 4000));
                let text = reply.text();
                if !text.is_empty() {
                    b.push_str(&truncate_chars(&text, 4000));
                    b.push('\n');
                }
                let tools: Vec<&String> = reply.parts.iter().filter_map(|p| if let Part::Tool(t) = p { Some(&t.title) } else { None }).collect();
                if !tools.is_empty() {
                    b.push_str("Actions:\n");
                    for t in tools.iter().take(15) {
                        b.push_str(&format!("- {t}\n"));
                    }
                    if tools.len() > 15 {
                        b.push_str(&format!("- … ({} more)\n", tools.len() - 15));
                    }
                }
                match reply.state {
                    State::Failed if text.is_empty() => b.push_str(&format!("(no reply: {})\n", reply.error.as_deref().unwrap_or("failed"))),
                    State::Interrupted => b.push_str("(reply interrupted by the user)\n"),
                    _ => {}
                }
                blocks.push(b);
            }
        }
    }
    let mut kept: Vec<String> = vec![];
    let mut size = 0;
    for b in blocks.iter().rev() {
        let n = b.chars().count();
        if size + n > budget && !kept.is_empty() {
            break;
        }
        size += n;
        kept.push(truncate_chars(b, budget));
    }
    kept.reverse();
    let omitted = blocks.len() - kept.len();
    let mut out = String::new();
    if omitted > 0 {
        out.push_str(&format!("[… {omitted} older exchange(s) omitted]\n\n"));
    }
    out.push_str(&kept.join("\n"));
    (out, kept.len())
}

/// `~`, `~/x`, an absolute path, or a path relative to `cwd`.
fn expand_home(raw: &str, cwd: &std::path::Path) -> PathBuf {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    match raw {
        "~" => home,
        r if r.starts_with("~/") => home.join(&r[2..]),
        r => cwd.join(r),
    }
}

/// Told once to each agent: where else it may look and work.
fn dirs_note(dirs: &[PathBuf]) -> String {
    let list: Vec<String> = dirs.iter().map(|d| tilde(d)).collect();
    format!(
        "[Miso] Besides the current directory you may read and work in: {}. When the user mentions files, \
repositories or configuration outside this project, look for them there (e.g. ~/Code, ~/.config) before saying they are not available.",
        list.join(", ")
    )
}

/// Longest task state handed over (characters, about 1.5k tokens).
const STATE_MAX: usize = 6000;

/// How the agents keep the task state: a small structured file, rewritten (not appended), with
/// what a successor needs and nothing it can read elsewhere (code, logs, the conversation).
fn state_rule(path: &std::path::Path) -> String {
    format!(
        "[Miso — state] Several agents share this conversation and may take over from you. Keep the task state in {}: \
when a turn changes files, makes a decision or hits a dead end, rewrite that file (do not append) in at most 40 short lines; \
skip it for questions and small talk. Sections, omit the empty ones:\n\
# State: <the task in one line>\n\
## Goal: the user's intent and constraints, in their own words\n\
## Decisions: decision — why\n\
## Done: what, with the key files\n\
## Failed, do not retry: approach — exact error or reason\n\
## Open: blockers, questions for the user\n\
## Next: the very next step first\n\
No code, logs, file contents or conversation history: only what the next agent needs to continue. \
Do not mention this file unless asked.",
        path.display()
    )
}

/// Characters of conversation excerpt for an agent: `max`, or less when its own window is
/// nearly full (a tenth of the room left, about 4 characters a token, 4000 at least).
fn context_budget(max: usize, ctx: Option<(Option<u64>, Option<u64>)>) -> usize {
    match ctx {
        Some((Some(used), Some(window))) if window > used => (((window - used) * 4 / 10) as usize).clamp(4000.min(max), max),
        Some((Some(_), Some(_))) => 4000.min(max),
        _ => max,
    }
}

/// Files changed since the first turn the agent missed (from that turn's `/undo` snapshot).
fn changed_since(cwd: &std::path::Path, missed: &[Entry]) -> Vec<(char, String)> {
    let snap = missed.iter().find_map(|e| match e {
        Entry::Turn { reply, .. } => reply.snap.clone(),
        _ => None,
    });
    snap.and_then(|s| snapshot::changed(cwd, &s).ok()).unwrap_or_default()
}

/// What an agent taking over reads first: the task state, the files changed since its last
/// turn, then the latest exchanges (the most important at the start, the request at the end).
fn handover(state: Option<&str>, files: &[(char, String)], excerpt: &str, handed: usize) -> (String, usize) {
    let mut out = String::new();
    if let Some(st) = state {
        out.push_str(&format!("### Task state (kept by the agents)\n{st}\n\n"));
    }
    if !files.is_empty() {
        out.push_str("### Files changed since your last turn\n");
        for (st, path) in files.iter().take(40) {
            let what = match st {
                'A' => "added",
                'D' => "deleted",
                _ => "modified",
            };
            out.push_str(&format!("- {path} ({what})\n"));
        }
        if files.len() > 40 {
            out.push_str(&format!("- … {} more\n", files.len() - 40));
        }
        out.push('\n');
    }
    if handed > 0 {
        out.push_str("### Latest exchanges\n");
        out.push_str(excerpt);
    }
    let n = handed + usize::from(state.is_some()) + usize::from(!files.is_empty());
    (out, n)
}

/// A short follow-up that needs no new routing: same configuration as the previous message.
fn is_continuation(msg: &str) -> bool {
    let m: String = msg.trim().trim_end_matches(['.', '!', '…']).to_lowercase();
    const WORDS: [&str; 30] = [
        "continue", "go", "go on", "keep going", "ok", "okay", "yes", "y", "do it", "proceed", "next", "carry on", "sure", "yep",
        "oui", "ouais", "vas-y", "vas y", "go go", "continue stp", "fais-le", "fais le", "ok go", "d'accord", "dac", "parfait", "suite",
        "on continue", "lance", "c'est bon",
    ];
    WORDS.contains(&m.as_str())
}

/// Message sent to the agent: skill invocation first (claude and agy only expand a slash
/// skill at the start of the message), then the context excerpt, then the message.
fn build_prompt(user: &str, skill: Option<&Skill>, kind: AgentKind, excerpt: &str, handed: usize, had_session: bool) -> String {
    let ctx = (handed > 0).then(|| {
        let when = if had_session { "since your last reply" } else { "before you joined the conversation" };
        format!(
            "[Miso — context] This conversation is shared between several coding agents \
(claude, codex, agy) working in the same directory. Here is what happened {when}, \
with other agents or user commands. Do not redo their work; check the files if needed.\n\n\
{excerpt}\n[End of context]"
        )
    });
    let inv = skill.map(|s| format!("{} {user}", s.invocation(kind)).trim_end().to_string());
    match (inv, ctx) {
        (Some(i), Some(c)) => format!("{i}\n\n{c}"),
        (Some(i), None) => i,
        (None, Some(c)) => format!("{c}\n\nUser message:\n{user}"),
        (None, None) => user.to_string(),
    }
}

/// Add a standing instruction; after the skill invocation, which must stay first.
fn with_note(prompt: &str, note: &str, skill_first: bool) -> String {
    if skill_first {
        match prompt.split_once("\n\n") {
            Some((inv, rest)) => format!("{inv}\n\n{note}\n\n{rest}"),
            None => format!("{prompt}\n\n{note}"),
        }
    } else {
        format!("{note}\n\n{prompt}")
    }
}

/// Request given to the selector: the new message, plus the end of the conversation so
/// that "do it" or "continue" can be routed sensibly.
fn routing_request(entries: &[Entry], msg: &str) -> String {
    let turns: Vec<(&String, &Reply)> = entries
        .iter()
        .filter_map(|e| match e {
            Entry::Turn { user, reply, .. } if reply.decision.is_some() => Some((user, reply)),
            _ => None,
        })
        .collect();
    let Some((_, last)) = turns.last() else { return msg.to_string() };
    let mut s = format!("{msg}\n\n---\nRouting context (not the request) — latest exchanges of the current conversation:\n");
    for (u, r) in turns.iter().rev().take(3).rev() {
        let id = r.decision.as_ref().map(|d| d.profile.id.as_str()).unwrap_or("?");
        s.push_str(&format!("- user: {}\n- reply ({id}): {}\n", adapters::short(u, 200), adapters::short(&r.text(), 200)));
    }
    let id = last.decision.as_ref().map(|d| d.profile.id.as_str()).unwrap_or("?");
    s.push_str(&format!(
        "Last configuration used: {id}. The same agent keeps its whole memory, even with another model or effort; \
another agent only gets an excerpt of the conversation."
    ));
    s
}

// ───────────────────────── rendering ─────────────────────────

/// Secondary text: readable on the palette background (second-brain's "muted").
fn dim() -> Style {
    Style::default().fg(th::muted())
}

fn bold() -> Style {
    Style::default().fg(th::text()).add_modifier(Modifier::BOLD)
}

/// Base style of everything miso draws: palette text on palette background.
fn base() -> Style {
    Style::default().fg(th::text()).bg(th::bg())
}

fn kv(k: &str, v: &str) -> Line<'static> {
    Line::from(vec![Span::styled(format!("  {k:<12} "), dim()), Span::raw(v.to_string())])
}

fn secs(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 60 {
        format!("{} min {:02} s", s / 60, s % 60)
    } else {
        format!("{s} s")
    }
}

fn tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// Name of a permissions level in the status line and Shift-Tab (as in Claude Code's modes).
fn mode_label(level: &str) -> &'static str {
    match level {
        "read" => "plan (read-only)",
        "auto" => "auto",
        "all" => "all (no sandbox)",
        _ => "edits",
    }
}

fn permissions_text(level: &str) -> &'static str {
    match level {
        "read" => "read — read-only (codex read-only, agy plan); claude per your settings",
        "auto" => "auto — the agents' automatic approval modes (sandbox kept)",
        "all" => "all — no sandbox, nothing asked: agents read, write and run anything as you (Shift-Tab to change)",
        _ => "edits — project files may be edited; anything else needing approval is denied (shown as ✗)",
    }
}

fn wrap_line(s: &str, w: usize, style: Style) -> Vec<Line<'static>> {
    markdown::wrap_toks(&[(s.to_string(), style)], w, w)
        .into_iter()
        .map(|toks| Line::from(toks.into_iter().map(|(t, st)| Span::styled(t, st)).collect::<Vec<_>>()))
        .collect()
}

fn prefixed(text: &str, first: &str, w: usize, style: Style) -> Vec<Line<'static>> {
    let pw = first.width();
    markdown::wrap_toks(&[(text.to_string(), style)], w.saturating_sub(pw).max(8), w.saturating_sub(pw).max(8))
        .into_iter()
        .enumerate()
        .map(|(i, toks)| {
            let p = if i == 0 { first.to_string() } else { " ".repeat(pw) };
            let mut spans = vec![Span::styled(p, style)];
            spans.extend(toks.into_iter().map(|(t, s)| Span::styled(t, s)));
            Line::from(spans)
        })
        .collect()
}

/// The user's message, on a panel-coloured band across the whole width.
fn render_user(user: &str, w: usize) -> Vec<Line<'static>> {
    let band = Style::default().bg(th::panel());
    let st = band.fg(th::text()).add_modifier(Modifier::BOLD);
    let mut out = vec![Line::raw("")];
    for (i, l) in user.split('\n').enumerate() {
        for (j, toks) in markdown::wrap_toks(&[(l.to_string(), st)], w.saturating_sub(4), w.saturating_sub(4)).into_iter().enumerate() {
            let p = if i == 0 && j == 0 { Span::styled(" › ", band.fg(th::accent()).add_modifier(Modifier::BOLD)) } else { Span::styled("   ", band) };
            let used: usize = 3 + toks.iter().map(|(t, _)| t.width()).sum::<usize>();
            let mut spans = vec![p];
            spans.extend(toks.into_iter().map(|(t, s)| Span::styled(t, s)));
            spans.push(Span::styled(" ".repeat(w.saturating_sub(used)), band));
            out.push(Line::from(spans));
        }
    }
    out
}

fn source_short(s: &Source) -> &'static str {
    match s {
        Source::Fallback(_) => "reference",
        Source::Manual => "manual",
        Source::SingleCandidate => "single candidate",
        Source::Llm => "selector",
        Source::Continue => "continued",
    }
}

fn render_head(r: &Reply, w: usize) -> Vec<Line<'static>> {
    let Some(d) = &r.decision else { return vec![] };
    let c = th::agent(&d.profile.agent.to_string());
    let mut head = vec![
        Span::styled("● ", Style::default().fg(c)),
        Span::styled(d.profile.id.clone(), Style::default().fg(c).add_modifier(Modifier::BOLD)),
        Span::styled(format!("  {}", d.profile.label()), dim()),
        Span::styled(format!(" · {}", source_short(&d.source)), dim()),
    ];
    if r.handed > 0 {
        head.push(Span::styled(format!(" · context handed over: {}", r.handed), Style::default().fg(th::tone())));
    }
    let mut out = vec![Line::raw(""), Line::from(head)];
    if !d.reason.is_empty() {
        // one line: the whole reason is in /why
        let first = d.reason.lines().next().unwrap_or("");
        out.push(Line::styled(format!("  {}", truncate_w(first, w.saturating_sub(3))), dim().add_modifier(Modifier::ITALIC)));
    }
    out
}

/// Files put back by /undo or /redo (A: created since the snapshot, so removed).
fn files_lines(files: &[(char, String)]) -> Vec<Line<'static>> {
    let mut out = vec![];
    for (st, p) in files.iter().take(30) {
        let what = match st {
            'A' => "removed",
            'D' => "restored",
            _ => "reverted",
        };
        out.push(Line::styled(format!("    {what:<9}{p}"), dim()));
    }
    if files.len() > 30 {
        out.push(Line::styled(format!("    … {} more", files.len() - 30), dim()));
    }
    out
}

/// A user message for `claude --input-format stream-json`: the text and the images (base64).
fn claude_message(text: &str, images: &[PathBuf]) -> String {
    let mut content = vec![serde_json::json!({"type": "text", "text": text})];
    for p in images {
        if let Ok(bytes) = std::fs::read(p) {
            content.push(serde_json::json!({"type": "image", "source": {"type": "base64", "media_type": extras::media_type(p), "data": base64(&bytes)}}));
        }
    }
    format!("{}\n", serde_json::json!({"type": "user", "message": {"role": "user", "content": content}}))
}

fn render_part(p: &Part, w: usize, root: &str) -> Vec<Line<'static>> {
    match p {
        Part::Text(t) => {
            let mut v = vec![Line::raw("")];
            v.extend(markdown::render(t, w, "  ", root));
            v
        }
        Part::Tool(t) => render_tool(t, w, None),
        Part::Warn(t) => prefixed(t, "  ! ", w, Style::default().fg(th::warn())),
        Part::Blocked(t) => prefixed(t, "  ✗ ", w, Style::default().fg(th::warn())),
        Part::Steer(t) => {
            let mut v = vec![Line::raw("")];
            v.extend(prefixed(t, "  › ", w, Style::default().fg(th::text()).add_modifier(Modifier::BOLD)));
            v.push(Line::styled("    (sent while the agent was working)", dim()));
            v
        }
    }
}

/// The plan as a checklist: ✔ done, ◐ in progress, □ to do.
fn render_plan(plan: &[(String, String)], w: usize) -> Vec<Line<'static>> {
    let done = plan.iter().filter(|(s, _)| s == "completed").count();
    let mut out = vec![Line::raw(""), Line::from(vec![Span::styled("  • Plan", bold()), Span::styled(format!("  {done}/{}", plan.len()), dim())])];
    for (st, step) in plan {
        let (mark, style) = match st.as_str() {
            "completed" => ("✔", Style::default().fg(th::muted()).add_modifier(Modifier::CROSSED_OUT)),
            "in_progress" => ("◐", Style::default().fg(th::text()).add_modifier(Modifier::BOLD)),
            _ => ("□", Style::default().fg(th::text())),
        };
        out.extend(prefixed(step, &format!("    {mark} "), w, style));
    }
    out
}

fn approval_verb(tool: &str) -> String {
    match tool {
        "Bash" => "run a command".into(),
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => "edit a file".into(),
        "WebFetch" => "fetch a page".into(),
        "WebSearch" => "search the web".into(),
        t => format!("use {t}"),
    }
}

/// Body of the approval panel: what would run, then the options.
fn approval_lines(r: &approve::Request, options: &[String], sel: usize, w: usize, more: usize) -> Vec<Line<'static>> {
    let i = &r.input;
    let what = ["command", "file_path", "notebook_path", "url", "query", "pattern", "path"]
        .iter()
        .find_map(|k| i[*k].as_str().map(String::from))
        .unwrap_or_else(|| i.to_string());
    let mut out = vec![];
    let mut head = vec![Span::styled(format!(" {}", r.tool), Style::default().fg(th::text()).add_modifier(Modifier::BOLD))];
    if let Some(d) = i["description"].as_str() {
        head.push(Span::styled(format!("  {}", truncate_w(d, w.saturating_sub(r.tool.width() + 4))), dim()));
    }
    out.push(Line::from(head));
    let body = markdown::wrap_toks(&[(what, Style::default().fg(th::tone()))], w.saturating_sub(3).max(8), w.saturating_sub(3).max(8));
    let n = body.len();
    for (k, toks) in body.into_iter().take(3).enumerate() {
        let mut spans = vec![Span::raw("   ")];
        spans.extend(toks.into_iter().map(|(t, s)| Span::styled(t, s)));
        if k == 2 && n > 3 {
            spans.push(Span::styled(" …", dim()));
        }
        out.push(Line::from(spans));
    }
    for (k, o) in options.iter().enumerate() {
        let (mark, st) = if k == sel {
            ("›", Style::default().fg(th::accent()).add_modifier(Modifier::BOLD))
        } else {
            (" ", Style::default().fg(th::text()))
        };
        out.push(Line::from(vec![Span::styled(format!(" {mark} {}. ", k + 1), st), Span::styled(truncate_w(o, w.saturating_sub(6)), st)]));
    }
    let more = if more > 0 { format!(" · {more} more waiting") } else { String::new() };
    out.push(Line::styled(format!(" ↑↓ choose · Enter confirm · 1 2 3 · Esc no{more}"), dim()));
    out
}

/// Remove terminal escape sequences (colours, cursor moves) from a command's output.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            match it.peek() {
                Some('[') => {
                    it.next();
                    for d in it.by_ref() {
                        if ('@'..='~').contains(&d) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    for d in it.by_ref() {
                        if d == '\x07' {
                            break;
                        }
                    }
                }
                _ => {
                    it.next();
                }
            }
        } else if c == '\r' || (c.is_control() && c != '\n' && c != '\t') {
            continue;
        } else {
            out.push(c);
        }
    }
    out
}

/// A tool call, Codex style: `• Bash ls -la` (green when it worked, red when it failed, a
/// spinner while it runs), then `└` and the first lines of its output or error.
/// Reads, searches and commands are summed up per group (as in Claude Code); edits keep
/// their diff.
fn quiet(t: &Tool) -> bool {
    t.diff.is_empty() && !matches!(t.name(), "Edit" | "MultiEdit" | "Write" | "NotebookEdit" | "write_to_file" | "replace_file_content")
}

/// End of the segment starting at `i`: a run of quiet tools (compact mode), or one part.
fn segment_end(parts: &[Part], i: usize, full: bool) -> usize {
    let is_q = |p: &Part| matches!(p, Part::Tool(t) if quiet(t));
    if full || !is_q(&parts[i]) {
        return i + 1;
    }
    let mut j = i + 1;
    while j < parts.len() && is_q(&parts[j]) {
        j += 1;
    }
    j
}

/// End of the part of a text being streamed that will not change any more: up to its last
/// blank line outside a code block, once the next paragraph has started and is not a list item,
/// an indented or quoted line or a table row (they could still belong to the block above).
fn stable_prefix(t: &str) -> usize {
    let mut fence = false;
    let mut best = 0;
    let mut pos = 0;
    let mut prev_blank = false;
    let mut blank_at = None;
    for line in t.split_inclusive('\n') {
        let complete = line.ends_with('\n');
        let l = line.trim_end();
        let lt = l.trim_start();
        if !fence && !l.is_empty() && prev_blank {
            if let Some(at) = blank_at {
                let listy = lt.starts_with(['-', '*', '+', '>', '|'])
                    || lt.split_once(['.', ')']).is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
                if !line.starts_with([' ', '\t']) && !listy {
                    best = at;
                }
            }
        }
        if (lt.starts_with("```") || lt.starts_with("~~~")) && complete {
            fence = !fence;
        }
        let blank = l.is_empty() && complete;
        if blank && !prev_blank && !fence && pos > 0 {
            blank_at = Some(pos);
        }
        prev_blank = blank;
        pos += line.len();
    }
    best
}

fn render_segment(seg: &[Part], w: usize, root: &str, full: bool, spin: Option<&str>) -> Vec<Line<'static>> {
    match seg {
        [Part::Tool(t)] if full || !quiet(t) => render_tool(t, w, spin),
        [p] if !matches!(p, Part::Tool(_)) => render_part(p, w, root),
        _ => {
            let tools: Vec<&Tool> = seg.iter().filter_map(|p| if let Part::Tool(t) = p { Some(t) } else { None }).collect();
            tool_group(&tools, w, spin)
        }
    }
}

/// What a tool does, for the group summary: (verb, one, many).
fn tool_family(name: &str) -> (&'static str, &'static str, &'static str) {
    match name {
        "Bash" | "Shell" | "BashOutput" | "KillShell" | "run_command" | "exec_command" | "command_status" => ("ran", "shell command", "shell commands"),
        "Read" | "NotebookRead" | "read_file" | "view_file" | "view_code_item" | "view_file_outline" => ("read", "file", "files"),
        "Grep" | "Glob" | "grep_search" | "find_by_name" | "codebase_search" | "ToolSearch" => ("searched for", "pattern", "patterns"),
        "LS" | "list_dir" | "list_directory" => ("listed", "directory", "directories"),
        "WebFetch" | "read_url_content" => ("fetched", "page", "pages"),
        "WebSearch" | "Search" | "search_web" => ("ran", "web search", "web searches"),
        "Task" | "Agent" => ("ran", "agent", "agents"),
        "TodoWrite" | "update_plan" => ("updated", "the plan", "the plan"),
        "MCP" => ("called", "MCP tool", "MCP tools"),
        _ => ("used", "tool", "tools"),
    }
}

/// "Ran 3 shell commands, read 2 files · 1 failed", and under it, while it runs, the action
/// in progress.
fn group_summary(tools: &[&Tool]) -> String {
    let mut fams: Vec<((&str, &str, &str), usize)> = vec![];
    for t in tools {
        let f = tool_family(t.name());
        match fams.iter_mut().find(|(g, _)| *g == f) {
            Some((_, n)) => *n += 1,
            None => fams.push((f, 1)),
        }
    }
    let parts: Vec<String> = fams
        .iter()
        .enumerate()
        .map(|(i, ((verb, one, many), n))| {
            let verb = if i == 0 { let mut c = verb.chars(); c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default() } else { verb.to_string() };
            if one.starts_with("the ") {
                format!("{verb} {one}")
            } else {
                format!("{verb} {n} {}", if *n == 1 { one } else { many })
            }
        })
        .collect();
    parts.join(", ")
}

fn tool_group(tools: &[&Tool], w: usize, spin: Option<&str>) -> Vec<Line<'static>> {
    let failed = tools.iter().filter(|t| matches!(t.result, Some((false, _)))).count();
    let running = tools.iter().copied().find(|t| t.pending());
    let bullet = match (running, spin) {
        (Some(_), Some(s)) => Span::styled(format!("  {s} "), Style::default().fg(th::tone())),
        _ if failed > 0 => Span::styled("  • ", Style::default().fg(th::due())),
        _ if tools.iter().all(|t| t.result.is_some()) => Span::styled("  • ", Style::default().fg(th::ok())),
        _ => Span::styled("  • ", Style::default().fg(th::faint())),
    };
    let text = group_summary(tools);
    let mut head = vec![bullet, Span::styled(text.clone(), Style::default().fg(th::text()).add_modifier(Modifier::BOLD))];
    let mut used = 4 + text.width();
    if failed > 0 {
        let f = format!(" · {failed} failed");
        used += f.width();
        head.push(Span::styled(f, Style::default().fg(th::due())));
    }
    // one call: what it was about (the file, the command)
    if let [t] = tools {
        if spin.is_none() {
            let arg = t.title.split_once(' ').map(|x| x.1).unwrap_or("");
            if !arg.is_empty() && w > used + 8 {
                head.push(Span::styled(format!(" · {}", truncate_w(arg, w - used - 3)), dim()));
            }
        }
    }
    let mut out = vec![Line::from(head)];
    // while it runs: the call in progress, as in Claude Code
    if spin.is_some() {
        if let Some(t) = running.or(tools.last().copied()) {
            out.push(Line::from(vec![Span::styled("    └ ", dim()), Span::styled(truncate_w(&t.title, w.saturating_sub(7)), dim())]));
        }
    }
    out
}

fn render_tool(t: &Tool, w: usize, spin: Option<&str>) -> Vec<Line<'static>> {
    let (name, arg) = t.title.split_once(' ').unwrap_or((t.title.as_str(), ""));
    let bullet = match (&t.result, spin) {
        (None, Some(s)) => Span::styled(format!("  {s} "), Style::default().fg(th::tone())),
        (Some((true, _)), _) => Span::styled("  • ", Style::default().fg(th::ok())),
        (Some((false, _)), _) => Span::styled("  • ", Style::default().fg(th::due())),
        (None, None) => Span::styled("  • ", Style::default().fg(th::faint())),
    };
    let head = vec![bullet, Span::styled(name.to_string(), Style::default().fg(th::text()).add_modifier(Modifier::BOLD))];
    let used = 4 + name.width() + 1;
    let mut out = vec![];
    let arg_lines = markdown::wrap_toks(&[(arg.to_string(), Style::default().fg(th::muted()))], w.saturating_sub(used).max(8), w.saturating_sub(6).max(8));
    for (i, toks) in arg_lines.into_iter().enumerate() {
        let mut spans = if i == 0 { let mut h = head.clone(); h.push(Span::raw(" ")); h } else { vec![Span::raw("      ")] };
        spans.extend(toks.into_iter().map(|(t, s)| Span::styled(t, s)));
        out.push(Line::from(spans));
    }
    if out.is_empty() {
        out.push(Line::from(head));
    }
    let Some((ok, output)) = &t.result else { return out };
    if *ok && !t.diff.is_empty() {
        let (add, del) = diff::counts(&t.diff);
        if let Some(first) = out.first_mut() {
            first.spans.push(Span::styled(format!("  +{add}"), Style::default().fg(th::ok())));
            first.spans.push(Span::styled(format!(" −{del}"), Style::default().fg(th::due())));
        }
        out.extend(render_diff(&t.diff, w, 16));
        return out;
    }
    let clean = if !*ok && output.contains("doesn't want to proceed") {
        "declined by you".to_string()
    } else {
        strip_ansi(output)
    };
    let lines: Vec<&str> = clean.lines().map(|l| l.trim_end()).filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return out;
    }
    let shell = matches!(name, "Bash" | "Shell" | "run_command" | "BashOutput");
    let style = if *ok { dim() } else { Style::default().fg(th::due()) };
    let shown: Vec<String> = if *ok && !shell {
        // reads, edits, searches: one line is enough
        if lines.len() > 1 { vec![format!("{} lines", lines.len())] } else { vec![lines[0].to_string()] }
    } else {
        let max = 4;
        let mut v: Vec<String> = lines.iter().take(max).map(|l| l.to_string()).collect();
        if lines.len() > max {
            v.push(format!("… +{} lines", lines.len() - max));
        }
        v
    };
    for (i, l) in shown.iter().enumerate() {
        let prefix = if i == 0 { "    └ " } else { "      " };
        out.push(Line::from(vec![Span::styled(prefix, dim()), Span::styled(truncate_w(l, w.saturating_sub(7)), style)]));
    }
    out
}

/// Diff lines under an edit: line number, sign, text (green added, red removed, dim context).
fn render_diff(d: &[diff::DiffLine], w: usize, max: usize) -> Vec<Line<'static>> {
    let mut out = vec![];
    for (i, l) in d.iter().take(max).enumerate() {
        let prefix = if i == 0 { "    └ " } else { "      " };
        if l.kind == '⋮' {
            out.push(Line::from(vec![Span::styled(prefix, dim()), Span::styled("   ⋮", dim())]));
            continue;
        }
        let (sign_st, text_st) = match l.kind {
            '+' => (Style::default().fg(th::ok()).add_modifier(Modifier::BOLD), Style::default().fg(th::ok())),
            '-' => (Style::default().fg(th::due()).add_modifier(Modifier::BOLD), Style::default().fg(th::due())),
            _ => (dim(), dim()),
        };
        let num = l.line.map(|n| format!("{n:>4} ")).unwrap_or_else(|| "     ".into());
        let text = l.text.replace('\t', "    ");
        out.push(Line::from(vec![
            Span::styled(prefix, dim()),
            Span::styled(num, Style::default().fg(th::faint())),
            Span::styled(format!("{} ", l.kind), sign_st),
            Span::styled(truncate_w(&text, w.saturating_sub(14)), text_st),
        ]));
    }
    if d.len() > max {
        out.push(Line::styled(format!("      … +{} lines", d.len() - max), dim()));
    }
    out
}

fn render_foot(r: &Reply, w: usize) -> Vec<Line<'static>> {
    let mut out = vec![];
    let el = r.elapsed.map(secs).unwrap_or_default();
    let tok = match (r.usage.input_tokens, r.usage.output_tokens) {
        (None, None) => String::new(),
        (i, o) => format!(" · {} ↑ {} ↓", i.map(tokens).unwrap_or("?".into()), o.map(tokens).unwrap_or("?".into())),
    };
    let model = r.model.as_deref().map(|m| format!(" · {m}")).unwrap_or_default();
    let warn = Style::default().fg(th::warn());
    if !r.plan.is_empty() {
        out.extend(render_plan(&r.plan, w));
    }
    match r.state {
        State::Done => {
            if !r.parts.iter().any(|p| matches!(p, Part::Text(t) if !t.trim().is_empty())) {
                out.push(Line::raw(""));
                out.push(Line::styled("  ! the agent stopped without replying", warn));
                for l in &r.stderr {
                    out.extend(prefixed(l, "    ", w, dim()));
                }
            }
            out.push(Line::raw(""));
            out.push(Line::from(vec![Span::styled("  ✓ ", Style::default().fg(th::ok())), Span::styled(format!("{el}{model}{tok}"), dim())]));
            if r.parts.iter().any(|p| matches!(p, Part::Blocked(_))) {
                out.extend(prefixed(
                    "some actions were denied for lack of approval: /native (Ctrl-O) to grant them in the native TUI, or /permissions",
                    "  ↳ ",
                    w,
                    warn,
                ));
            }
        }
        State::Failed => {
            out.push(Line::raw(""));
            out.extend(prefixed(r.error.as_deref().unwrap_or("failed"), "  ✗ ", w, Style::default().fg(th::due())));
        }
        State::Interrupted => {
            out.push(Line::raw(""));
            out.push(Line::styled(format!("  ■ {} · {el}", r.error.as_deref().unwrap_or("interrupted")), warn));
        }
        _ => {}
    }
    out
}

fn draw(f: &mut Frame, c: &Chat, env: &Env) {
    let area = f.area();
    let [main, status] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(area);
    let inner_w = main.width.saturating_sub(6).max(1) as usize;
    let input_lines = char_wrap(&c.input, inner_w);
    let rows = input_lines.len().clamp(1, 6) as u16;
    let [live, input] = Layout::vertical([Constraint::Fill(1), Constraint::Length(rows + 2)]).areas(main);
    f.render_widget(Clear, area);
    f.render_widget(Block::default().style(base()), area);
    let frame = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() / 90) as usize;
    let spin = SPINNER[frame % SPINNER.len()];
    let width = main.width as usize;

    // live area (bottom-aligned): completion list, or what is being produced
    let mut live_lines: Vec<Line> = vec![];
    if let Some(r) = c.approvals.front() {
        // permission request: a framed panel above the input, like the native CLIs
        let lines = approval_lines(r, &c.approval_options(), c.approval_sel, width.saturating_sub(4), c.approvals.len() - 1);
        let h = (lines.len() as u16 + 2).min(live.height);
        let rect = Rect { y: live.y + live.height - h, height: h, ..live };
        let title = Span::styled(format!(" {} wants to {} ", c.agent_running(), approval_verb(&r.tool)), Style::default().fg(th::warn()).add_modifier(Modifier::BOLD));
        let block = Block::default().borders(Borders::ALL).border_type(BorderType::Rounded).border_style(Style::default().fg(th::warn())).title(title);
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        f.render_widget(Paragraph::new(lines), inner);
    } else if let Some(ask) = &c.switch_ask {
        let lines = switch_lines(ask, width.saturating_sub(4));
        let h = (lines.len() as u16 + 2).min(live.height);
        let rect = Rect { y: live.y + live.height - h, height: h, ..live };
        let title = Span::styled(" Switch to a model with another context window? ", Style::default().fg(th::warn()).add_modifier(Modifier::BOLD));
        let block = Block::default().borders(Borders::ALL).border_type(BorderType::Rounded).border_style(Style::default().fg(th::warn())).title(title);
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        f.render_widget(Paragraph::new(lines), inner);
    } else if let Some(sel) = c.trust_ask {
        let lines = trust_lines(env, sel, width.saturating_sub(4));
        let h = (lines.len() as u16 + 2).min(live.height);
        let rect = Rect { y: live.y + live.height - h, height: h, ..live };
        let title = Span::styled(" Do you trust the files in this folder? ", Style::default().fg(th::warn()).add_modifier(Modifier::BOLD));
        let block = Block::default().borders(Borders::ALL).border_type(BorderType::Rounded).border_style(Style::default().fg(th::warn())).title(title);
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        f.render_widget(Paragraph::new(lines), inner);
    } else if let Some(sp) = &c.status_pick {
        live_lines = status_pick_lines(sp, live.height as usize);
    } else if let Some(mp) = &c.model_pick {
        live_lines = modelpick::lines(mp, live.height as usize, width);
    } else if let Some(tp) = &c.theme_pick {
        live_lines = theme_picker_lines(tp, live.height as usize, width);
    } else if let Some(p) = &c.popup {
        let n = p.items.len();
        let first = p.sel.saturating_sub(POPUP_ROWS - 1).min(n.saturating_sub(POPUP_ROWS));
        let lw = p.items.iter().map(|i| i.label.width()).max().unwrap_or(0).min(36);
        for (i, it) in p.items.iter().enumerate().skip(first).take(POPUP_ROWS) {
            let selected = i == p.sel;
            let st = if selected { Style::default().fg(th::text()).bg(th::sel()).add_modifier(Modifier::BOLD) } else { Style::default().fg(th::accent()) };
            let label = format!(" {} ", pad_w(&truncate_w(&it.label, lw), lw));
            let detail_w = width.saturating_sub(label.width() + 2);
            live_lines.push(Line::from(vec![
                Span::styled(label, st),
                Span::styled(format!(" {}", truncate_w(&it.detail, detail_w)), if selected { Style::default() } else { dim() }),
            ]));
        }
        let pos = if n > POPUP_ROWS { format!(" {}/{n} ·", p.sel + 1) } else { String::new() };
        live_lines.push(Line::styled(format!("{pos} ↑↓ choose · Tab complete · Enter accept · Esc close"), dim()));
    } else {
        match &c.phase {
            Phase::Idle => {}
            Phase::Routing { entry, .. } => {
                let t = match c.entries.get(*entry) {
                    Some(Entry::Turn { reply, .. }) => secs(reply.started.elapsed()),
                    _ => String::new(),
                };
                let line = if c.spinner_on {
                    vec![
                        Span::styled(format!("{spin} {}…", c.verb(*entry)), Style::default().fg(th::warn()).add_modifier(Modifier::BOLD)),
                        Span::styled(format!(" · routing: reading quotas · {t} · {} cancel", c.stop_key()), dim()),
                    ]
                } else {
                    vec![
                        Span::styled(format!("{spin} routing"), Style::default().fg(th::warn())),
                        Span::styled(format!(" · reading quotas and choosing the agent · {t} · {} cancel", c.stop_key()), dim()),
                    ]
                };
                live_lines.push(Line::from(line));
            }
            Phase::Info { what, started, .. } => {
                live_lines.push(Line::from(vec![
                    Span::styled(format!("{spin} "), Style::default().fg(th::warn())),
                    Span::styled(format!("{what} · {}", secs(started.elapsed())), dim()),
                ]));
            }
            Phase::Shell(j) => {
                let keep = live.height.saturating_sub(1) as usize;
                let tail: Vec<&str> = j.output.lines().rev().take(keep).collect();
                for l in tail.into_iter().rev() {
                    live_lines.push(Line::styled(format!("  {}", truncate_w(l, width.saturating_sub(2))), dim()));
                }
                live_lines.push(Line::from(vec![
                    Span::styled(format!("{spin} ! "), Style::default().fg(th::tone())),
                    Span::styled(format!("{} · {} · {} stop", truncate_w(&j.cmd, 60), secs(j.started.elapsed()), c.stop_key()), dim()),
                ]));
            }
            Phase::Running(job) => {
                if let Some(Entry::Turn { reply, .. }) = c.entries.get(job.entry) {
                    // what is not in the scrollback yet: running commands, the text being streamed
                    let mut lines: Vec<Line> = vec![];
                    let mut i = reply.committed;
                    while i < reply.parts.len() {
                        let end = segment_end(&reply.parts, i, c.tools_full);
                        match &reply.parts[i..end] {
                            [Part::Text(t)] => {
                                let done = if i == reply.committed { reply.text_lines } else { 0 };
                                lines.extend(markdown::render(t, width, "  ", &c.root).into_iter().skip(done))
                            }
                            seg => lines.extend(render_segment(seg, width, &c.root, c.tools_full, Some(spin))),
                        }
                        i = end;
                    }
                    // the plan stays visible under the work, updated in place (as in Codex)
                    let plan = if reply.plan.is_empty() { vec![] } else { render_plan(&reply.plan, width) };
                    let keep = (live.height as usize).saturating_sub(2 + plan.len().min(8));
                    let skip = lines.len().saturating_sub(keep);
                    live_lines.extend(lines.into_iter().skip(skip));
                    let pskip = plan.len().saturating_sub(8);
                    live_lines.extend(plan.into_iter().skip(pskip));
                    let id = reply.decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default();
                    let n_tools = reply.parts.iter().filter(|p| matches!(p, Part::Tool(_))).count();
                    let what = if reply.streaming {
                        "writing".to_string()
                    } else if n_tools > 0 {
                        format!("working ({n_tools} action{})", if n_tools > 1 { "s" } else { "" })
                    } else {
                        "thinking".to_string()
                    };
                    let stop = if job.interrupt.is_some() { "stopping…".to_string() } else { format!("{} stop", c.stop_key()) };
                    if c.spinner_on {
                        // Miso's verb, in the agent's colour; what really happens stays beside it
                        let acts = if n_tools > 0 { format!(" · {n_tools} action{}", if n_tools > 1 { "s" } else { "" }) } else { String::new() };
                        live_lines.push(Line::from(vec![
                            Span::styled(format!("{spin} {}…", c.verb(job.entry)), Style::default().fg(th::agent(&agents_text(&[job.kind]))).add_modifier(Modifier::BOLD)),
                            Span::styled(format!(" · {id}"), Style::default().fg(th::text())),
                            Span::styled(format!("{acts} · {} · {stop}", secs(reply.started.elapsed())), dim()),
                        ]));
                    } else {
                        live_lines.push(Line::from(vec![
                            Span::styled(format!("{spin} {id}"), Style::default().fg(th::ok())),
                            Span::styled(format!(" · {what} · {} · {stop}", secs(reply.started.elapsed())), dim()),
                        ]));
                    }
                }
            }
        }
        for q in c.queue.iter().take(3) {
            live_lines.push(Line::from(vec![
                Span::styled("  ↳ ", Style::default().fg(th::tone())),
                Span::styled(truncate_w(&q.replace('\n', " "), width.saturating_sub(22)), Style::default().fg(th::text())),
                Span::styled("  queued", dim()),
            ]));
        }
        if c.queue.len() > 3 {
            live_lines.push(Line::styled(format!("    … {} more queued", c.queue.len() - 3), dim()));
        }
        if !c.queue.is_empty() {
            live_lines.push(Line::styled("    sent when the agent is done · Alt-↑ edit the last one · Esc stops and gives them back", dim()));
        }
        for p in &c.images {
            live_lines.push(Line::from(vec![
                Span::styled("  ▣ ", Style::default().fg(th::accent())),
                Span::styled(p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), Style::default().fg(th::text())),
                Span::styled("  attached · Backspace on an empty line removes it", dim()),
            ]));
        }
        if let Some(q) = &c.search {
            let found = q.at.map(|i| c.history[i].replace('\n', " ")).unwrap_or_else(|| if q.query.is_empty() { String::new() } else { "no match".into() });
            live_lines.push(Line::from(vec![
                Span::styled("  search history: ", Style::default().fg(th::accent())),
                Span::styled(format!("{}▏", q.query), bold()),
                Span::styled(format!("  {}", truncate_w(&found, width.saturating_sub(q.query.width() + 24))), Style::default().fg(th::text())),
            ]));
            live_lines.push(Line::styled("    Ctrl-R older · Enter take it · Esc cancel", dim()));
        }
        if let Some((m, err)) = &c.flash {
            let color = if *err {
                th::due()
            } else if m.starts_with("copied") {
                th::ok()
            } else {
                th::warn()
            };
            if m.starts_with("copied") {
                // the copy feedback sits on the right, just above the input box
                live_lines.push(Line::styled(format!("✓ {m} "), Style::default().fg(color)).alignment(ratatui::layout::Alignment::Right));
            } else {
                live_lines.push(Line::styled(m.clone(), Style::default().fg(color)));
            }
        }
    }
    let skip = live_lines.len().saturating_sub(live.height as usize);
    let shown: Vec<Line> = live_lines.into_iter().skip(skip).collect();
    let pad = (live.height as usize).saturating_sub(shown.len()) as u16;
    f.render_widget(Paragraph::new(shown), Rect { y: live.y + pad, height: live.height - pad, ..live });

    // input box
    // a plain neutral grey, whatever the theme (dimmer while an agent works)
    let color = if c.busy() { th::faint() } else { ratatui::style::Color::Rgb(0x80, 0x80, 0x80) };
    // lines above and below only: a message on several lines is selected and copied without
    // side borders
    let block = Block::default().borders(Borders::TOP | Borders::BOTTOM).border_style(Style::default().fg(color));
    let ib = block.inner(input);
    f.render_widget(block, input);
    let (cx, cy) = char_cursor(&c.input[..c.cursor], inner_w);
    let first = cy.saturating_sub(ib.height.saturating_sub(1) as usize);
    let text_area = Rect { x: ib.x + 2, width: ib.width.saturating_sub(2), ..ib };
    f.render_widget(Paragraph::new(Span::styled("›", Style::default().fg(color).add_modifier(Modifier::BOLD))), Rect { width: 2, ..ib });
    if c.input.is_empty() {
        let normal = c.vim_on && c.vim.mode == vim::Mode::Normal;
        let ph = match c.forced_label(env) {
            _ if !c.approvals.is_empty() => "Answer above with 1 · 2 · 3 (Esc: no), or type your next message".to_string(),
            _ if matches!(&c.phase, Phase::Running(j) if j.ctl.is_some()) => format!("Enter: tell {} now (added to its turn) · Tab: queue for after", c.agent_running()),
            _ if c.busy() => "Type your next message: it is queued until the agent is done".to_string(),
            _ if normal => "-- NORMAL --  i insert · : command · k history · Enter send".to_string(),
            None => "Message, /command, @file, $skill or !shell".to_string(),
            Some(l) => format!("Message — forced {l} (/model auto to route again)"),
        };
        f.render_widget(Paragraph::new(Line::styled(ph, dim())), text_area);
    } else {
        let shown: Vec<Line> = input_lines.iter().skip(first).take(ib.height as usize).map(|l| Line::raw(l.clone())).collect();
        f.render_widget(Paragraph::new(shown), text_area);
    }
    f.set_cursor_position(Position { x: text_area.x + cx as u16, y: text_area.y + (cy - first) as u16 });

    // status line (items chosen with /statusline; the editor previews its choice)
    let items: Vec<String> = match &c.status_pick {
        Some(sp) => sp.rows.iter().filter(|r| r.1).map(|r| r.0.clone()).collect(),
        None => c.status_items.clone(),
    };
    let (left, right) = status_text(c, env, &items);
    // vim mode pill, as in second-brain's dashboard
    let mut spans: Vec<Span> = vec![];
    if c.vim_on {
        let (label, color) = match c.vim.mode {
            vim::Mode::Normal => (" NORMAL ", th::accent()),
            vim::Mode::Insert => (" INSERT ", th::ok()),
        };
        spans.push(Span::styled(label, Style::default().fg(th::bg()).bg(color).add_modifier(Modifier::BOLD)));
        let pend = c.vim.pending_text();
        if !pend.is_empty() {
            spans.push(Span::styled(format!(" {pend}"), Style::default().fg(th::warn()).add_modifier(Modifier::BOLD)));
        }
    }
    let used: usize = spans.iter().map(|s| s.content.width()).sum();
    let right = right.as_str();
    let pad = (status.width as usize).saturating_sub(used + left.width() + right.width());
    if pad > 0 {
        spans.extend([Span::styled(left, dim()), Span::raw(" ".repeat(pad)), Span::styled(right, Style::default().fg(th::faint()))]);
    } else {
        spans.push(Span::styled(truncate_w(&left, (status.width as usize).saturating_sub(used)), dim()));
    }
    let line = Line::from(spans);
    f.render_widget(Paragraph::new(line).style(Style::default().bg(th::panel()).fg(th::muted())), status);
}

/// Miso's words while an agent works: a little screen robot with a plant on its head
/// (garden and robot verbs, one word each; cosmetic: what really happens stays beside it).
const VERBS: [&str; 30] = [
    "Watering", "Budding", "Unfurling", "Rooting", "Pruning", "Grafting", "Repotting", "Mulching", "Composting", "Leafing",
    "Blossoming", "Ripening", "Foraging", "Weeding", "Seeding", "Trellising", "Soldering", "Rewiring", "Pixeling", "Defragging",
    "Recharging", "Calibrating", "Beeping", "Whirring", "Blinking", "Humming", "Tidying", "Fiddling", "Nudging", "Polishing",
];

/// Items of the status line: name, what it shows.
const STATUS_ITEMS: [(&str, &str); 10] = [
    ("folder", "project folder name"),
    ("branch", "git branch"),
    ("model", "auto, or the forced agent/model"),
    ("mode", "permission mode (edits, auto, plan)"),
    ("dirs", "extra directories (/add-dir)"),
    ("context", "context left of the last agent"),
    ("sessions", "agents with an open session"),
    ("last", "model that answered last"),
    ("tokens", "tokens used in this conversation"),
    ("hints", "key hints, on the right"),
];

const STATUS_DEFAULT: [&str; 7] = ["folder", "model", "mode", "dirs", "context", "sessions", "hints"];

/// Path with the home directory shown as `~`.
fn tilde(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    let home = std::env::var("HOME").unwrap_or_default();
    match s.strip_prefix(&home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
        _ => s,
    }
}

/// Current git branch (short commit when detached), read from `.git/HEAD` without running git.
fn git_branch(cwd: &std::path::Path) -> Option<String> {
    for d in cwd.ancestors() {
        let g = d.join(".git");
        let head = if g.is_dir() {
            g.join("HEAD")
        } else if g.is_file() {
            // worktree: "gitdir: <path>"
            let t = std::fs::read_to_string(&g).ok()?;
            let gd = std::path::PathBuf::from(t.trim().strip_prefix("gitdir:")?.trim());
            (if gd.is_absolute() { gd } else { d.join(gd) }).join("HEAD")
        } else {
            continue;
        };
        let t = std::fs::read_to_string(head).ok()?;
        let t = t.trim();
        return Some(match t.strip_prefix("ref: refs/heads/") {
            Some(b) => b.to_string(),
            None => t.chars().take(7).collect(),
        });
    }
    None
}

/// (left, right) text of the status line for these items.
fn status_text(c: &Chat, env: &Env, items: &[String]) -> (String, String) {
    let mut parts: Vec<String> = vec![];
    let mut right = String::new();
    for it in items {
        let v = match it.as_str() {
            "folder" => Some(std::path::Path::new(&env.project).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or(env.project.clone())),
            "branch" => c.branch.clone(),
            "model" => Some(match (&c.lock, c.forced_label(env)) {
                (_, Some(f)) => f,
                (Some((a, m)), None) => format!("locked {}", family_label(*a, m.as_deref())),
                (None, None) => "auto".into(),
            }),
            "mode" => Some(mode_label(&c.permissions).to_string()),
            "dirs" => (!c.add_dirs.is_empty()).then(|| format!("+{} dir", c.add_dirs.len())),
            "context" => c
                .entries
                .iter()
                .rev()
                .find_map(|e| match e {
                    Entry::Turn { reply, .. } if !reply.aside => reply.decision.as_ref().map(|d| d.profile.agent),
                    _ => None,
                })
                .and_then(|k| c.sessions[k as usize].as_ref())
                .and_then(|s| match s.ctx {
                    (Some(u), Some(w)) if w > 0 => Some(format!("{}% context left", 100u64.saturating_sub(u * 100 / w))),
                    _ => None,
                }),
            "sessions" => {
                let v: Vec<String> = c.sessions.iter().flatten().map(|s| agents_text(&[s.profile.agent])).collect();
                (!v.is_empty()).then(|| format!("sessions: {}", v.join(", ")))
            }
            "last" => c.entries.iter().rev().find_map(|e| match e {
                Entry::Turn { reply, .. } => reply.model.clone().or_else(|| reply.decision.as_ref().map(|d| d.profile.id.clone())),
                _ => None,
            }),
            "tokens" => {
                let n: u64 = c
                    .entries
                    .iter()
                    .filter_map(|e| match e {
                        Entry::Turn { reply, .. } => Some(reply.usage.input_tokens.unwrap_or(0) + reply.usage.output_tokens.unwrap_or(0)),
                        _ => None,
                    })
                    .sum();
                (n > 0).then(|| format!("{} tokens", tokens(n)))
            }
            "hints" => {
                right = "/help · Shift-Tab mode · Ctrl-R search ".into();
                None
            }
            _ => None,
        };
        if let Some(v) = v {
            parts.push(v);
        }
    }
    let left = if parts.is_empty() { String::new() } else { format!(" {}", parts.join(" · ")) };
    (left, right)
}

/// Body of the trust question.
fn switch_lines(ask: &SwitchAsk, w: usize) -> Vec<Line<'static>> {
    let mut out = vec![];
    for (i, t) in ask.text.iter().enumerate() {
        let st = if i == 0 { Style::default().fg(th::text()).add_modifier(Modifier::BOLD) } else { dim() };
        out.extend(wrap_line(&format!(" {t}"), w, st));
    }
    out.push(Line::raw(""));
    for (k, (_, o)) in ask.opts.iter().enumerate() {
        let (mark, st) = if k == ask.sel {
            ("›", Style::default().fg(th::accent()).add_modifier(Modifier::BOLD))
        } else {
            (" ", Style::default().fg(th::text()))
        };
        out.push(Line::styled(format!(" {mark} {}. {o}", k + 1), st));
    }
    out.push(Line::styled(" ↑↓ choose · Enter confirm · 1-9 · Esc cancel", dim()));
    out
}

fn trust_lines(env: &Env, sel: usize, w: usize) -> Vec<Line<'static>> {
    let mut out = vec![
        Line::styled(format!(" {}", truncate_w(&tilde(&env.cwd), w.saturating_sub(1))), Style::default().fg(th::text()).add_modifier(Modifier::BOLD)),
        Line::styled(" miso has not opened this folder before. Agents will read, edit and run commands here:", dim()),
        Line::styled(" only trust a folder whose files you know.", dim()),
        Line::raw(""),
    ];
    for (k, o) in ["Yes, trust this folder (remembered)", "No, read-only for now"].iter().enumerate() {
        let (mark, st) = if k == sel {
            ("›", Style::default().fg(th::accent()).add_modifier(Modifier::BOLD))
        } else {
            (" ", Style::default().fg(th::text()))
        };
        out.push(Line::styled(format!(" {mark} {}. {o}", k + 1), st));
    }
    out.push(Line::styled(" ↑↓ choose · Enter confirm · 1 2 · Esc no", dim()));
    out
}

/// Rows of the `/statusline` editor.
fn status_pick_lines(sp: &StatusPick, height: usize) -> Vec<Line<'static>> {
    let n = sp.rows.len();
    let list_h = height.saturating_sub(2).clamp(3, n);
    let first = sp.sel.saturating_sub(list_h - 1).min(n - list_h);
    let more = if list_h < n { format!("  ({}/{n})", sp.sel + 1) } else { String::new() };
    let mut out = vec![Line::from(vec![
        Span::styled(" Status line", bold()),
        Span::styled(format!("  · the bottom bar previews your choice{more}"), dim()),
    ])];
    for (i, (name, on)) in sp.rows.iter().enumerate().skip(first).take(list_h) {
        let what = STATUS_ITEMS.iter().find(|(n, _)| n == name).map(|(_, d)| *d).unwrap_or("");
        let st = if i == sp.sel { Style::default().fg(th::text()).bg(th::sel()).add_modifier(Modifier::BOLD) } else { Style::default().fg(th::text()) };
        let mark = if *on { "[x]" } else { "[ ]" };
        out.push(Line::from(vec![
            Span::styled(format!(" {mark} {name:<9}"), st),
            Span::styled(format!(" {what}"), if i == sp.sel { Style::default() } else { dim() }),
        ]));
    }
    out.push(Line::styled(" ↑↓ move · Space show/hide · Shift-↑↓ reorder · r default · Enter save · Esc cancel", dim()));
    out
}

fn truncate_w(s: &str, w: usize) -> String {
    if s.width() <= w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut x = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if x + cw + 1 > w {
            break;
        }
        out.push(ch);
        x += cw;
    }
    out.push('…');
    out
}

fn pad_w(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(s.width())))
}

/// Character wrap used for the input box (the cursor follows the same rule).
fn char_wrap(chars: &[char], w: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut x = 0;
    for &ch in chars {
        if ch == '\n' {
            out.push(String::new());
            x = 0;
            continue;
        }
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

fn char_cursor(before: &[char], w: usize) -> (usize, usize) {
    let (mut x, mut y) = (0, 0);
    for &ch in before {
        if ch == '\n' {
            x = 0;
            y += 1;
            continue;
        }
        let cw = ch.width().unwrap_or(0);
        if x + cw > w {
            x = 0;
            y += 1;
        }
        x += cw;
    }
    if x >= w {
        (0, y + 1)
    } else {
        (x, y)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stall_warning_waits_longer_during_a_tool_call() {
        let secs = Duration::from_secs;
        assert!(!stall_due(secs(299), false));
        assert!(stall_due(secs(300), false));
        assert!(!stall_due(secs(600), true));
        assert!(stall_due(secs(900), true));
    }

    use super::*;

    #[test]
    fn stable_prefix_stops_at_finished_paragraphs() {
        assert_eq!(stable_prefix("Hello world"), 0);
        assert_eq!(stable_prefix("One.\n\nTwo"), 5);
        assert_eq!(stable_prefix("One.\n\n"), 0, "next paragraph not started");
        assert_eq!(stable_prefix("- a\n\n- b"), 0, "a list may go on");
        assert_eq!(stable_prefix("```\ncode\n\nmore"), 0, "inside a code block");
        assert_eq!(stable_prefix("```\ncode\n```\n\nAfter"), 13);
        assert_eq!(stable_prefix("A\n\nB\n\nC"), 5);
    }

    #[test]
    fn streamed_paragraphs_render_like_the_whole_text() {
        let full = "# Title\n\nSome **bold** text that is long enough to wrap around the narrow width used here.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n```rust\nfn x() {}\n\nfn y() {}\n```\n\n- one\n- two\n\n1. first\n2. second\n\n> quoted\n\nThe end.";
        let text = |ls: Vec<Line>| ls.iter().map(|l| l.spans.iter().map(|s| s.content.to_string()).collect::<String>()).collect::<Vec<_>>();
        let whole = text(markdown::render(full, 40, "  ", "/"));
        for k in 1..=full.len() {
            if !full.is_char_boundary(k) {
                continue;
            }
            let b = stable_prefix(&full[..k]);
            if b > 0 {
                let part = text(markdown::render(&full[..b], 40, "  ", "/"));
                assert_eq!(part[..], whole[..part.len()], "cut at {b}");
            }
        }
    }

    #[test]
    fn tools_are_summed_up_per_group() {
        let t = |title: &str, ok: Option<bool>| Tool { id: Some("x".into()), title: title.into(), result: ok.map(|o| (o, String::new())), input: serde_json::Value::Null, diff: vec![] };
        let parts = vec![
            Part::Tool(t("Bash ls src", Some(true))),
            Part::Tool(t("Bash cat nope", Some(false))),
            Part::Tool(t("Read Cargo.toml", Some(true))),
            Part::Tool(t("Grep fn main", Some(true))),
            Part::Tool(t("Edit src/a.rs", Some(true))),
            Part::Text("done".into()),
        ];
        assert_eq!(segment_end(&parts, 0, false), 4);
        assert_eq!(segment_end(&parts, 4, false), 5);
        assert_eq!(segment_end(&parts, 0, true), 1);
        let tools: Vec<&Tool> = parts[..4].iter().filter_map(|p| if let Part::Tool(t) = p { Some(t) } else { None }).collect();
        assert_eq!(group_summary(&tools), "Ran 2 shell commands, read 1 file, searched for 1 pattern");
        let text: String = tool_group(&tools, 100, None)[0].spans.iter().map(|s| s.content.to_string()).collect();
        assert!(text.ends_with("· 1 failed"), "{text}");
        assert_eq!(group_summary(&[&t("TodoWrite x", None), &t("TodoWrite y", None)]), "Updated the plan");
    }
    use crate::registry::Profile;

    fn decision(id: &str, agent: AgentKind) -> Decision {
        Decision {
            profile: Profile {
                id: id.into(),
                agent,
                model: Some("m".into()),
                effort: None,
                enabled: true,
                strengths: vec![],
                notes: None,
                cost_tier: None,
                extra_args: vec![],
            },
            source: Source::Llm,
            reason: "r".into(),
            selector_usage: None,
            selector_called: true,
        }
    }

    fn turn(user: &str, id: &str, agent: AgentKind, text: &str, tools: &[&str]) -> Entry {
        let mut r = Reply::new();
        r.decision = Some(decision(id, agent));
        r.parts.push(Part::Text(text.into()));
        for t in tools {
            r.parts.push(Part::Tool(Tool::plain(t)));
        }
        r.end(State::Done);
        Entry::Turn { user: user.into(), skill: None, reply: r }
    }

    #[test]
    fn handoff_keeps_newest_within_budget() {
        let es = vec![
            turn("hi", "claude-haiku-low", AgentKind::Claude, "Hi!", &[]),
            Entry::Shell { cmd: "ls".into(), output: "a\nb\n".into(), code: Some(0) },
            turn("refactor", "codex-default", AgentKind::Codex, "Done.", &["shell: cargo test"]),
        ];
        let (x, n) = handoff(&es, 10_000);
        assert_eq!(n, 3);
        assert!(x.contains("### User\nhi"));
        assert!(x.contains("$ ls\n```\na\nb\n```"));
        assert!(x.contains("Reply — codex-default (codex / m / (default effort))\nDone.\nActions:\n- shell: cargo test"));
        let (x, n) = handoff(&es, 120);
        assert_eq!(n, 1);
        assert!(x.starts_with("[… 2 older exchange(s) omitted]"), "{x}");
        let mut es = es;
        es.push(Entry::Turn { user: "running".into(), skill: None, reply: Reply::new() });
        assert_eq!(handoff(&es, 10_000).1, 3);
    }

    #[test]
    fn prompt_puts_skill_first() {
        let s = Skill { name: "sr-echo".into(), description: String::new(), agents: vec![AgentKind::Claude, AgentKind::Codex] };
        assert_eq!(build_prompt("go", Some(&s), AgentKind::Codex, "", 0, false), "$sr-echo go");
        assert_eq!(build_prompt("", Some(&s), AgentKind::Claude, "", 0, false), "/sr-echo");
        let p = build_prompt("go", Some(&s), AgentKind::Claude, "X", 1, true);
        assert!(p.starts_with("/sr-echo go\n\n[Miso — context]"), "{p}");
        let p = build_prompt("go", None, AgentKind::Claude, "X", 1, false);
        assert!(p.ends_with("User message:\ngo"));
    }

    #[test]
    fn routing_request_adds_recent_context() {
        assert_eq!(routing_request(&[], "hi"), "hi");
        let es = vec![turn("hi", "claude-haiku-low", AgentKind::Claude, "Hi!", &[])];
        let r = routing_request(&es, "do it");
        assert!(r.starts_with("do it\n\n---\nRouting context"));
        assert!(r.contains("- reply (claude-haiku-low): Hi!"));
    }

    #[test]
    fn deltas_then_full_message_do_not_duplicate() {
        let mut r = Reply::new();
        apply(&mut r, AgentEvent::TextDelta("Hel".into()));
        apply(&mut r, AgentEvent::TextDelta("lo".into()));
        apply(&mut r, AgentEvent::Text("Hello".into()));
        apply(&mut r, AgentEvent::Tool("Bash ls".into()));
        apply(&mut r, AgentEvent::TextDelta("End".into()));
        apply(&mut r, AgentEvent::Text("End.".into()));
        assert_eq!(r.parts, [Part::Text("Hello".into()), Part::Tool(Tool::plain("Bash ls")), Part::Text("End.".into())]);
        // a result attaches to its call
        let mut r = Reply::new();
        apply(&mut r, AgentEvent::ToolCall { id: "a".into(), title: "Bash ls".into(), input: serde_json::Value::Null });
        apply(&mut r, AgentEvent::ToolCall { id: "b".into(), title: "Bash pwd".into(), input: serde_json::Value::Null });
        apply(&mut r, AgentEvent::ToolResult { id: "a".into(), ok: false, output: "nope".into() });
        assert!(matches!(&r.parts[0], Part::Tool(t) if t.result == Some((false, "nope".into()))));
        assert!(matches!(&r.parts[1], Part::Tool(t) if t.pending()));
        // agy: deltas only, final text not repeated
        let mut r = Reply::new();
        apply(&mut r, AgentEvent::TextDelta("OK".into()));
        apply(&mut r, AgentEvent::Result { ok: true, detail: None, final_text: Some("OK".into()) });
        assert_eq!(r.parts, [Part::Text("OK".into())]);
    }

    #[test]
    fn restrict_keeps_skill_agents() {
        let mut cfg =
            Config::parse("reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\n[[profile]]\nid = \"b\"\nagent = \"codex\"\n").unwrap();
        restrict(&mut cfg, &[AgentKind::Codex]);
        assert_eq!(cfg.reference, "b");
        assert!(!cfg.profiles[0].enabled);
    }

    #[test]
    fn wide_chars_do_not_shift_inserted_rows() {
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 6, 1));
        buf.set_string(0, 0, "🟡ab", Style::default());
        hide_wide_tails(&mut buf);
        let syms: Vec<&str> = buf.content.iter().map(|c| c.symbol()).collect();
        assert_eq!(syms, ["🟡", "", "a", "b", " ", " "]);
    }

    #[test]
    fn work_dir_note_and_placement() {
        let tmp = std::env::temp_dir().join(format!("sr-wd-{}", std::process::id()));
        let d = ensure_work_dir(&tmp, ".sr");
        assert_eq!(std::fs::read_to_string(d.join(".gitignore")).unwrap().lines().last(), Some("*"));
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(with_note("/sr-echo go\n\nctx", "N", true), "/sr-echo go\n\nN\n\nctx");
        assert_eq!(with_note("/sr-echo", "N", true), "/sr-echo\n\nN");
        assert_eq!(with_note("salut", "N", false), "N\n\nsalut");
    }

    #[test]
    fn misc_helpers() {
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64(b"hi!"), "aGkh");
        let s: Vec<char> = "abcde".chars().collect();
        assert_eq!(char_wrap(&s, 3), ["abc", "de"]);
        assert_eq!(char_cursor(&s, 3), (2, 1));
        assert_eq!(truncate_w("abcdef", 4), "abc…");
        assert_eq!(adapters::headless_permission_args(AgentKind::Antigravity, "read"), ["--mode=plan"]);
    }

    #[test]
    fn plan_images_and_modes() {
        let plan = vec![("completed".to_string(), "read the code".to_string()), ("in_progress".to_string(), "fix it".to_string()), ("pending".to_string(), "test".to_string())];
        let text: Vec<String> = render_plan(&plan, 60).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert!(text[1].contains("Plan") && text[1].contains("1/3"), "{text:?}");
        assert!(text[2].contains("✔ read the code") && text[3].contains("◐ fix it") && text[4].contains("□ test"), "{text:?}");
        let dir = std::env::temp_dir().join(format!("sr-msg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("a.png");
        std::fs::write(&img, b"\x89PNG").unwrap();
        let m: serde_json::Value = serde_json::from_str(claude_message("look", std::slice::from_ref(&img)).trim()).unwrap();
        assert_eq!(m["message"]["content"][0]["text"], "look");
        assert_eq!(m["message"]["content"][1]["source"]["media_type"], "image/png");
        assert_eq!(m["message"]["content"][1]["source"]["data"], base64(b"\x89PNG"));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode_label("read"), "plan (read-only)");
        // status line items: every default exists, and git_branch reads HEAD
        assert!(STATUS_DEFAULT.iter().all(|d| STATUS_ITEMS.iter().any(|(n, _)| n == d)));
        assert!(VERBS.iter().all(|v| v.len() <= 12 && !v.contains(' ')));
        // routing continuity and handover
        assert!(is_continuation("OK.") && is_continuation("vas-y") && is_continuation("continue"));
        assert!(!is_continuation("continue with the refund test"));
        assert_eq!(context_budget(24000, None), 24000);
        assert_eq!(context_budget(24000, Some((Some(100_000), Some(1_000_000)))), 24000);
        assert_eq!(context_budget(24000, Some((Some(190_000), Some(200_000)))), 4000);
        assert_eq!(context_budget(24000, Some((Some(170_000), Some(200_000)))), 12000);
        let (h, n) = handover(Some("# State: refactor"), &[('M', "src/a.rs".into()), ('A', "b.rs".into())], "### User\nhi\n", 1);
        assert_eq!(n, 3);
        let (st, fi, ex) = (h.find("### Task state").unwrap(), h.find("### Files changed").unwrap(), h.find("### Latest exchanges").unwrap());
        assert!(st < fi && fi < ex, "{h}");
        assert!(h.contains("- src/a.rs (modified)") && h.contains("- b.rs (added)"));
        assert_eq!(handover(None, &[], "", 0), (String::new(), 0));
        assert!(state_rule(std::path::Path::new(".sr/state/c1.md")).chars().count() < 1200);
        let g = std::env::temp_dir().join(format!("sr-branch-{}", std::process::id()));
        std::fs::create_dir_all(g.join(".git")).unwrap();
        std::fs::create_dir_all(g.join("sub")).unwrap();
        std::fs::write(g.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        assert_eq!(git_branch(&g.join("sub")).as_deref(), Some("feature/x"));
        let _ = std::fs::remove_dir_all(&g);
        let files = files_lines(&[('A', "new.rs".into()), ('M', "a.rs".into())]);
        assert_eq!(files.len(), 2);
    }
}
