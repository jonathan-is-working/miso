//! `miso` without a sub-command: an interactive shell that routes the first prompt with
//! the existing selector, then hosts the chosen native CLI (`claude`, `codex`, `agy`)
//! in an embedded terminal. Every key goes to the agent except the Miso menu
//! key (Ctrl-]). One agent on screen; supervision covers the process and its session,
//! never the quality of the work.

mod pty;

use crate::adapters;
use crate::registry::{self, Config};
use crate::selector::{Decision, ManualChoice, Source};
use crate::sessions::{self, DecisionRecord, RunRecord, Status, Store};
use pty::{Pty, PtyEvent};
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

const MENU_KEY_HINT: &str = "Ctrl-]";

static TERMINATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn is_menu_key(k: &KeyEvent) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && matches!(k.code, KeyCode::Char(']') | KeyCode::Char('5'))
}

pub struct Env {
    pub cfg: Config,
    pub cwd: PathBuf,
    pub project: String,
}

enum Screen {
    Prompt(PromptState),
    Agent(Box<AgentView>),
}

#[derive(Default)]
struct PromptState {
    input: Vec<char>,
    cursor: usize,
    /// None = automatic routing, Some(i) = profile i of the configuration.
    profile: Option<usize>,
    message: Option<(String, bool)>,
    busy: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Item {
    Resume,
    Info,
    Scroll,
    SendKey,
    Mouse,
    Dashboard,
    NewTask,
    Quit,
}

const ITEMS: [(Item, &str); 8] = [
    (Item::Resume, "Back to the agent"),
    (Item::Info, "Task info (config, reason, session)"),
    (Item::Scroll, "Scroll the history"),
    (Item::SendKey, "Send Ctrl-] to the agent"),
    (Item::Mouse, "Mouse: toggle agent ↔ terminal selection"),
    (Item::Dashboard, "Dashboard (miso dash)"),
    (Item::NewTask, "New task"),
    (Item::Quit, "Quit Miso"),
];

enum Overlay {
    None,
    Menu(usize),
    Info,
    Confirm(Item),
}

struct AgentView {
    pty: Pty,
    rx: Receiver<PtyEvent>,
    task_id: String,
    decision: Decision,
    notes: Vec<String>,
    exe: PathBuf,
    session: Option<String>,
    started: Instant,
    started_at: u64,
    exited: Option<i32>,
    ended: Option<Duration>,
    killed: bool,
    scroll: usize,
    overlay: Overlay,
    mouse: bool,
    size: (u16, u16),
}

enum Flow {
    Continue,
    Quit,
    NewTask,
    Dashboard,
}

pub fn run(env: Env) -> Result<(), String> {
    // SIGTERM / SIGHUP (terminal closed): stop the agent and record the task as interrupted.
    // Ctrl-C is not a signal here: in raw mode it is a key, forwarded to the agent.
    let _ = ctrlc::set_handler(|| TERMINATE.store(true, std::sync::atomic::Ordering::SeqCst));
    let mut terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste, EnableMouseCapture);
    let res = main_loop(&mut terminal, &env);
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture);
    crate::restore_term();
    res
}

fn reinit(terminal: &mut DefaultTerminal) {
    *terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste, EnableMouseCapture);
    let _ = terminal.clear();
}

fn main_loop(terminal: &mut DefaultTerminal, env: &Env) -> Result<(), String> {
    let mut screen = Screen::Prompt(PromptState::default());
    let mut dirty = true;
    let mut last_poll = Instant::now();
    let mut tty_check = Instant::now();
    loop {
        if dirty {
            terminal.draw(|f| draw(f, &mut screen, env)).map_err(|e| e.to_string())?;
            dirty = false;
        }
        let gone = tty_check.elapsed() > Duration::from_secs(2) && {
            tty_check = Instant::now();
            crate::term_gone()
        };
        let mut flow = if gone || TERMINATE.load(std::sync::atomic::Ordering::SeqCst) { Flow::Quit } else { Flow::Continue };
        if matches!(flow, Flow::Continue) && crate::poll_input(Duration::from_millis(15)).map_err(|e| e.to_string())? {
            // drain everything already queued (fast typing, pastes)
            loop {
                let ev = event::read().map_err(|e| e.to_string())?;
                flow = match &mut screen {
                    Screen::Prompt(p) => match prompt_event(p, ev, env) {
                        PromptAction::None => Flow::Continue,
                        PromptAction::Quit => Flow::Quit,
                        PromptAction::Dashboard => Flow::Dashboard,
                        PromptAction::Submit => {
                            p.busy = true;
                            p.message = Some(("Reading quotas and selecting the configuration…".into(), false));
                            terminal.draw(|f| draw(f, &mut screen, env)).map_err(|e| e.to_string())?;
                            let Screen::Prompt(p) = &mut screen else { unreachable!() };
                            p.busy = false;
                            let size = terminal.size().map_err(|e| e.to_string())?;
                            match start_task(env, p, (size.width, size.height.saturating_sub(1).max(1))) {
                                Ok(view) => screen = Screen::Agent(Box::new(view)),
                                Err(e) => p.message = Some((e, true)),
                            }
                            Flow::Continue
                        }
                    },
                    Screen::Agent(a) => agent_event(a, ev, env),
                };
                dirty = true;
                if !matches!(flow, Flow::Continue) || !crate::poll_input(Duration::ZERO).map_err(|e| e.to_string())? {
                    break;
                }
            }
        }
        if let Screen::Agent(a) = &mut screen {
            while let Ok(ev) = a.rx.try_recv() {
                match ev {
                    PtyEvent::Output(b) => a.pty.feed(&b),
                    PtyEvent::Closed => {}
                }
                dirty = true;
            }
            if a.exited.is_none() && last_poll.elapsed() > Duration::from_millis(200) {
                last_poll = Instant::now();
                if let Some(code) = a.pty.try_exit() {
                    finish(env, a, code);
                    dirty = true;
                }
            }
        }
        match flow {
            Flow::Continue => {}
            Flow::Quit => {
                if let Screen::Agent(a) = &mut screen {
                    stop(env, a);
                }
                return Ok(());
            }
            Flow::NewTask => {
                if let Screen::Agent(a) = &mut screen {
                    stop(env, a);
                }
                screen = Screen::Prompt(PromptState::default());
                dirty = true;
            }
            Flow::Dashboard => {
                let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture);
                crate::restore_term();
                let r = crate::dashboard::run(env.project.clone(), env.cfg.profiles.clone(), env.cfg.cli.clone(), true);
                reinit(terminal);
                if let (Err(e), Screen::Prompt(p)) = (r, &mut screen) {
                    p.message = Some((e, true));
                }
                dirty = true;
            }
        }
    }
}

// ───────────────────────── prompt screen ─────────────────────────

enum PromptAction {
    None,
    Submit,
    Quit,
    Dashboard,
}

fn prompt_event(p: &mut PromptState, ev: Event, env: &Env) -> PromptAction {
    match ev {
        Event::Paste(s) => {
            for c in s.chars().filter(|c| *c != '\r') {
                p.input.insert(p.cursor, c);
                p.cursor += 1;
            }
        }
        Event::Key(k) if k.kind != KeyEventKind::Release => {
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            match k.code {
                KeyCode::Esc => return PromptAction::Quit,
                KeyCode::Char('c') | KeyCode::Char('q') if ctrl => return PromptAction::Quit,
                KeyCode::Char('d') if ctrl => return PromptAction::Dashboard,
                KeyCode::Enter if k.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) => {
                    p.input.insert(p.cursor, '\n');
                    p.cursor += 1;
                }
                KeyCode::Enter => {
                    if p.input.iter().all(|c| c.is_whitespace()) {
                        p.message = Some(("Describe the task before starting.".into(), true));
                    } else {
                        return PromptAction::Submit;
                    }
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    let n = env.cfg.profiles.len();
                    if n > 0 {
                        let fwd = k.code == KeyCode::Tab;
                        p.profile = match (p.profile, fwd) {
                            (None, true) => Some(0),
                            (None, false) => Some(n - 1),
                            (Some(i), true) if i + 1 < n => Some(i + 1),
                            (Some(i), false) if i > 0 => Some(i - 1),
                            _ => None,
                        };
                    }
                }
                KeyCode::Char('u') if ctrl => {
                    p.input.drain(..p.cursor);
                    p.cursor = 0;
                }
                KeyCode::Char('w') if ctrl => {
                    let mut i = p.cursor;
                    while i > 0 && p.input[i - 1].is_whitespace() {
                        i -= 1;
                    }
                    while i > 0 && !p.input[i - 1].is_whitespace() {
                        i -= 1;
                    }
                    p.input.drain(i..p.cursor);
                    p.cursor = i;
                }
                KeyCode::Char('a') if ctrl => p.cursor = 0,
                KeyCode::Char('e') if ctrl => p.cursor = p.input.len(),
                KeyCode::Char(c) if !ctrl => {
                    p.input.insert(p.cursor, c);
                    p.cursor += 1;
                }
                KeyCode::Backspace if p.cursor > 0 => {
                    p.cursor -= 1;
                    p.input.remove(p.cursor);
                }
                KeyCode::Delete if p.cursor < p.input.len() => {
                    p.input.remove(p.cursor);
                }
                KeyCode::Left => p.cursor = p.cursor.saturating_sub(1),
                KeyCode::Right => p.cursor = (p.cursor + 1).min(p.input.len()),
                KeyCode::Home => p.cursor = 0,
                KeyCode::End => p.cursor = p.input.len(),
                _ => {}
            }
            p.message = None;
        }
        _ => {}
    }
    PromptAction::None
}

fn start_task(env: &Env, p: &PromptState, size: (u16, u16)) -> Result<AgentView, String> {
    let prompt: String = p.input.iter().collect::<String>().trim().to_string();
    let manual = ManualChoice { profile: p.profile.map(|i| env.cfg.profiles[i].id.clone()), agent: None, model: None, effort: None };
    let (decision, notes) = crate::decide(&env.cfg, &env.cwd, &prompt, &manual, false)?;
    let adapter = adapters::for_agent(decision.profile.agent);
    let exe_name = env.cfg.cli.for_agent(decision.profile.agent);
    let exe = registry::resolve_exe(exe_name).ok_or_else(|| format!("executable \"{exe_name}\" not found"))?;
    let new_session = uuid_v4();
    let launch = adapters::Launch { exe: exe_name, profile: &decision.profile, prompt: &prompt, images: &[], resume: None };
    let args = adapter.interactive_args(&launch, &new_session);

    let mut store = Store::open(&sessions::default_dir())?;
    let rec = DecisionRecord {
        source: decision.source.clone(),
        reason: decision.reason.clone(),
        selector_usage: decision.selector_usage.clone(),
        selector_called: decision.selector_called,
    };
    let task_id = store.create_task(&env.project, decision.profile.clone(), rec);
    let session = adapters::session_to_adopt(adapter.as_ref(), &new_session);
    if let Some(t) = store.task_mut(&task_id) {
        t.native_session_id = session.clone();
    }
    store.save()?;

    let (tx, rx) = channel();
    let spawned = Pty::spawn(&exe, &args, &env.cwd, size.1, size.0, tx);
    let pty = match spawned {
        Ok(p) => p,
        Err(e) => {
            if let Some(t) = store.task_mut(&task_id) {
                t.status = Status::Failed;
                t.runs.push(run_record(sessions::now(), 0, Status::Failed, None, Some(e.clone())));
            }
            let _ = store.save();
            return Err(e);
        }
    };
    if let Some(t) = store.task_mut(&task_id) {
        t.status = Status::Running;
        t.updated_at = sessions::now();
    }
    store.save()?;
    Ok(AgentView {
        pty,
        rx,
        task_id,
        decision,
        notes,
        exe,
        session,
        started: Instant::now(),
        started_at: sessions::now(),
        exited: None,
        ended: None,
        killed: false,
        scroll: 0,
        overlay: Overlay::None,
        mouse: true,
        size,
    })
}

fn run_record(started_at: u64, duration_ms: u64, status: Status, exit_code: Option<i32>, error: Option<String>) -> RunRecord {
    RunRecord {
        kind: "interactive".into(),
        started_at,
        duration_ms,
        status,
        exit_code,
        usage: Default::default(),
        summary: None,
        blockers: vec![],
        error,
        model: None,
        role: None,
        verdict: None,
        issues: None,
        wrote_during_review: false,
    }
}

/// Record the end of the process (technical end only).
fn finish(env: &Env, a: &mut AgentView, code: i32) {
    a.exited = Some(code);
    a.ended = Some(a.started.elapsed());
    if a.session.is_none() && a.decision.profile.agent == registry::AgentKind::Codex {
        a.session = codex_session(&env.cwd, a.started_at);
    }
    let status = if a.killed {
        Status::Interrupted
    } else if code == 0 {
        Status::Finished
    } else {
        Status::Failed
    };
    let Ok(mut store) = Store::open(&sessions::default_dir()) else { return };
    if let Some(t) = store.task_mut(&a.task_id) {
        t.status = status;
        t.updated_at = sessions::now();
        if t.native_session_id.is_none() {
            t.native_session_id = a.session.clone();
        }
        let err = (status == Status::Failed).then(|| format!("the CLI exited with code {code}"));
        t.runs.push(run_record(a.started_at, a.ended.unwrap_or_default().as_millis() as u64, status, Some(code), err));
    }
    let _ = store.save();
}

fn stop(env: &Env, a: &mut AgentView) {
    if a.exited.is_none() {
        a.killed = true;
        a.pty.kill();
        let code = a.pty.try_exit().unwrap_or(-1);
        finish(env, a, code);
    }
}

/// Codex picks its own session id: find the rollout it created for this directory.
fn codex_session(cwd: &Path, since: u64) -> Option<String> {
    let mut files = vec![];
    crate::quotas::rollouts(&crate::quotas::codex_home().join("sessions"), &mut files, 0);
    let since = std::time::UNIX_EPOCH + Duration::from_secs(since.saturating_sub(2));
    files.retain(|(m, _)| *m >= since);
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, path) in files {
        let Ok(f) = std::fs::File::open(&path) else { continue };
        let mut first = String::new();
        let _ = std::io::BufRead::read_line(&mut std::io::BufReader::new(f), &mut first);
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&first) else { continue };
        let p = &v["payload"];
        if p["cwd"].as_str().map(Path::new) == Some(cwd) {
            if let Some(id) = p["id"].as_str() {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b)).is_err() {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        b = (t ^ ((std::process::id() as u128) << 64)).to_le_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

// ───────────────────────── agent view ─────────────────────────

fn agent_event(a: &mut AgentView, ev: Event, env: &Env) -> Flow {
    match ev {
        Event::Resize(w, h) => {
            a.size = (w, h.saturating_sub(1).max(1));
            a.pty.resize(a.size.1, a.size.0);
        }
        Event::Paste(s) => {
            if matches!(a.overlay, Overlay::None) && a.exited.is_none() {
                a.scroll = 0;
                a.pty.paste(&s);
            }
        }
        Event::Mouse(m) => {
            let row = m.row.checked_sub(1);
            match m.kind {
                _ if !matches!(a.overlay, Overlay::None) => {}
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if !(a.mouse && a.pty.wants_mouse() && a.scroll == 0) => {
                    a.scroll = if m.kind == MouseEventKind::ScrollUp { a.scroll + 3 } else { a.scroll.saturating_sub(3) };
                }
                _ if a.mouse && a.exited.is_none() => {
                    if let Some(r) = row {
                        a.pty.mouse(&m, m.column, r);
                    }
                }
                _ => {}
            }
        }
        Event::Key(k) if k.kind != KeyEventKind::Release => return agent_key(a, k, env),
        _ => {}
    }
    Flow::Continue
}

fn agent_key(a: &mut AgentView, k: KeyEvent, env: &Env) -> Flow {
    match a.overlay {
        Overlay::Menu(sel) => {
            let pick = |a: &mut AgentView, item: Item| -> Flow {
                a.overlay = Overlay::None;
                match item {
                    Item::Resume => {}
                    Item::Info => {
                        if a.session.is_none() && a.decision.profile.agent == registry::AgentKind::Codex {
                            a.session = codex_session(&env.cwd, a.started_at);
                        }
                        a.overlay = Overlay::Info;
                    }
                    Item::Scroll => a.scroll = a.scroll.max(1),
                    Item::SendKey => {
                        if a.exited.is_none() {
                            a.pty.write(&[0x1d]);
                        }
                    }
                    Item::Mouse => {
                        a.mouse = !a.mouse;
                        let _ = if a.mouse {
                            execute!(std::io::stdout(), EnableMouseCapture)
                        } else {
                            execute!(std::io::stdout(), DisableMouseCapture)
                        };
                    }
                    Item::Dashboard => return Flow::Dashboard,
                    Item::NewTask | Item::Quit if a.exited.is_none() => a.overlay = Overlay::Confirm(item),
                    Item::NewTask => return Flow::NewTask,
                    Item::Quit => return Flow::Quit,
                }
                Flow::Continue
            };
            match k.code {
                KeyCode::Esc | KeyCode::Char('q') => a.overlay = Overlay::None,
                _ if is_menu_key(&k) => a.overlay = Overlay::None,
                KeyCode::Up | KeyCode::Char('k') => a.overlay = Overlay::Menu(sel.checked_sub(1).unwrap_or(ITEMS.len() - 1)),
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => a.overlay = Overlay::Menu((sel + 1) % ITEMS.len()),
                KeyCode::Enter => return pick(a, ITEMS[sel].0),
                KeyCode::Char(c @ '1'..='8') => return pick(a, ITEMS[c as usize - '1' as usize].0),
                _ => {}
            }
            Flow::Continue
        }
        Overlay::Info => {
            a.overlay = Overlay::None;
            Flow::Continue
        }
        Overlay::Confirm(item) => {
            a.overlay = Overlay::None;
            match (k.code, item) {
                (KeyCode::Char('o' | 'O' | 'y' | 'Y') | KeyCode::Enter, Item::Quit) => Flow::Quit,
                (KeyCode::Char('o' | 'O' | 'y' | 'Y') | KeyCode::Enter, _) => Flow::NewTask,
                _ => Flow::Continue,
            }
        }
        Overlay::None => {
            if is_menu_key(&k) {
                a.overlay = Overlay::Menu(0);
                return Flow::Continue;
            }
            // scrollback mode: navigation keys move the view, anything else returns to live
            if a.scroll > 0 || a.exited.is_some() {
                let page = a.size.1.saturating_sub(2).max(1) as usize;
                match k.code {
                    KeyCode::PageUp | KeyCode::Char('b') => return scroll(a, page as isize),
                    KeyCode::PageDown | KeyCode::Char('f') | KeyCode::Char(' ') => return scroll(a, -(page as isize)),
                    KeyCode::Up | KeyCode::Char('k') => return scroll(a, 1),
                    KeyCode::Down | KeyCode::Char('j') => return scroll(a, -1),
                    KeyCode::Home | KeyCode::Char('g') => return scroll(a, pty::SCROLLBACK as isize),
                    KeyCode::End | KeyCode::Char('G') => {
                        a.scroll = 0;
                        return Flow::Continue;
                    }
                    _ => {}
                }
            }
            if a.exited.is_some() {
                return match k.code {
                    KeyCode::Enter | KeyCode::Char('n') => Flow::NewTask,
                    KeyCode::Char('q') | KeyCode::Esc => Flow::Quit,
                    KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => Flow::Quit,
                    _ => Flow::Continue,
                };
            }
            if a.scroll > 0 && matches!(k.code, KeyCode::Esc | KeyCode::Char('q')) {
                a.scroll = 0;
                return Flow::Continue;
            }
            a.scroll = 0;
            a.pty.key(&k);
            Flow::Continue
        }
    }
}

fn scroll(a: &mut AgentView, by: isize) -> Flow {
    a.scroll = (a.scroll as isize + by).clamp(0, pty::SCROLLBACK as isize) as usize;
    Flow::Continue
}

// ───────────────────────── drawing ─────────────────────────

const ACCENT: Color = Color::Cyan;

fn draw(f: &mut Frame, screen: &mut Screen, env: &Env) {
    match screen {
        Screen::Prompt(p) => draw_prompt(f, p, env),
        Screen::Agent(a) => draw_agent(f, a),
    }
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn routing_label(env: &Env, p: &PromptState) -> (String, String) {
    match p.profile {
        Some(i) => {
            let pr = &env.cfg.profiles[i];
            (format!("{}  ({})", pr.id, pr.label()), "manual choice, no selector call".into())
        }
        None => {
            let how = match env.cfg.selector.as_ref() {
                Some(s) if s.provider == "cli" => {
                    format!("selector {} by task and remaining quotas", s.chain.iter().map(|a| a.label()).collect::<Vec<_>>().join(" → "))
                }
                Some(s) if std::env::var(&s.api_key_env).map(|v| !v.is_empty()).unwrap_or(false) => {
                    "the small LLM (API) picks among admissible profiles".to_string()
                }
                _ => format!("no usable selector → reference \"{}\"", env.cfg.reference),
            };
            ("auto".into(), how)
        }
    }
}

fn draw_prompt(f: &mut Frame, p: &PromptState, env: &Env) {
    let area = f.area();
    let w = area.width.min(100);
    let [_, mid, _] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(w), Constraint::Fill(1)]).areas(area);
    let input: String = p.input.iter().collect();
    let inner_w = w.saturating_sub(4).max(1) as usize;
    let input_rows = wrapped_rows(&input, inner_w).clamp(3, 12) as u16;
    let [_, head, _, box_, info, _, help, _] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(2),
        Constraint::Length(1),
        Constraint::Length(input_rows + 2),
        Constraint::Length(3),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(mid);

    f.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("◆ Miso", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
                Span::styled("  claude · codex · agy", dim()),
            ]),
            Line::styled(env.project.clone(), dim()),
        ]),
        head,
    );

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if p.busy { Color::Yellow } else { ACCENT }))
        .title(" New task ");
    let inner = block.inner(box_);
    f.render_widget(block, box_);
    if input.is_empty() {
        f.render_widget(Paragraph::new(Line::styled("Describe the task…", dim())), inner);
    } else {
        f.render_widget(Paragraph::new(input.clone()).wrap(Wrap { trim: false }), inner);
    }
    if !p.busy {
        let (cx, cy) = cursor_xy(&p.input[..p.cursor], inner.width.max(1) as usize);
        if cy < inner.height as usize {
            f.set_cursor_position(Position { x: inner.x + cx as u16, y: inner.y + cy as u16 });
        }
    }

    let (who, how) = routing_label(env, p);
    let mut lines = vec![Line::from(vec![
        Span::styled("Profile: ", dim()),
        Span::styled(who, Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("  — {how}"), dim()),
    ])];
    if let Some((m, err)) = &p.message {
        lines.push(Line::styled(m.clone(), Style::default().fg(if *err { Color::Red } else { Color::Yellow })));
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), info);
    f.render_widget(
        Paragraph::new(Line::styled(
            format!("Enter start · Alt-Enter new line · Tab profile · Ctrl-D dashboard · Esc quit · in session: {MENU_KEY_HINT} menu"),
            dim(),
        ))
        .wrap(Wrap { trim: true }),
        help,
    );
}

fn wrapped_rows(s: &str, w: usize) -> usize {
    s.split('\n').map(|l| l.chars().count().max(1).div_ceil(w)).sum::<usize>().max(1)
}

/// Cursor position for character-wrapped text (approximation of ratatui word wrap
/// is avoided: we only place the cursor, wrapping at the box width).
fn cursor_xy(before: &[char], w: usize) -> (usize, usize) {
    let (mut x, mut y) = (0, 0);
    for &c in before {
        if c == '\n' {
            x = 0;
            y += 1;
        } else {
            x += 1;
            if x >= w {
                x = 0;
                y += 1;
            }
        }
    }
    (x, y)
}

fn source_short(s: &Source) -> &'static str {
    match s {
        Source::Fallback(_) => "reference",
        Source::Manual => "manual",
        Source::SingleCandidate => "single candidate",
        Source::Rule => "rule",
        Source::Quota => "quota",
        Source::Llm => "selector",
        Source::Continue => "continued",
    }
}

fn draw_agent(f: &mut Frame, a: &mut AgentView) {
    let area = f.area();
    let [bar, body] = Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    if (body.width, body.height) != a.size {
        a.size = (body.width, body.height);
        a.pty.resize(body.height, body.width);
    }

    let (state, st_style) = match a.exited {
        None if a.scroll > 0 => ("scrolling".to_string(), Style::default().fg(Color::Yellow)),
        None => ("running".to_string(), Style::default().fg(Color::Green)),
        Some(c) if a.killed => (format!("stopped ({c})"), Style::default().fg(Color::Yellow)),
        Some(0) => ("finished (code 0)".to_string(), dim()),
        Some(c) => (format!("failed (code {c})"), Style::default().fg(Color::Red)),
    };
    let hint = match (a.exited, a.scroll > 0) {
        (Some(_), _) => format!("Enter new task · q quit · PgUp scroll · {MENU_KEY_HINT} menu"),
        (None, true) => format!("PgUp/PgDn j/k scroll · Esc back · {MENU_KEY_HINT} menu"),
        (None, false) => format!("{MENU_KEY_HINT} menu"),
    };
    let p = &a.decision.profile;
    let bar_style = Style::default().bg(Color::Indexed(236)).fg(Color::Gray);
    let left = vec![
        Span::styled(" ◆ miso ", Style::default().bg(ACCENT).fg(Color::Black).add_modifier(Modifier::BOLD)),
        Span::raw(" "),
        Span::styled(p.id.clone(), Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
        Span::raw(format!("  {}  ", p.label())),
        Span::styled(format!("[{}]", source_short(&a.decision.source)), dim()),
        Span::raw("  "),
        Span::styled(format!("● {state}"), st_style),
    ];
    let width = |v: &[Span]| v.iter().map(|s| s.content.chars().count()).sum::<usize>();
    let mut spans = left;
    let mut hint = hint;
    if width(&spans) + hint.chars().count() + 2 > bar.width as usize {
        spans.remove(3); // model label
        spans.insert(3, Span::raw("  "));
    }
    if width(&spans) + hint.chars().count() + 2 > bar.width as usize {
        hint = MENU_KEY_HINT.to_string();
    }
    let pad = (bar.width as usize).saturating_sub(width(&spans) + hint.chars().count() + 1).max(1);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.push(Span::styled(hint, dim()));
    f.render_widget(Paragraph::new(Line::from(spans)).style(bar_style), bar);

    let (lines, applied) = a.pty.lines(a.scroll, body.height, body.width);
    a.scroll = applied;
    f.render_widget(Paragraph::new(lines), body);
    if a.scroll == 0 && a.exited.is_none() && matches!(a.overlay, Overlay::None) && !a.pty.parser.screen().hide_cursor() {
        let (r, c) = a.pty.parser.screen().cursor_position();
        if r < body.height && c < body.width {
            f.set_cursor_position(Position { x: body.x + c, y: body.y + r });
        }
    }

    match a.overlay {
        Overlay::None => {}
        Overlay::Menu(sel) => {
            let lines: Vec<Line> = ITEMS
                .iter()
                .enumerate()
                .map(|(i, (item, label))| {
                    let mut label = label.to_string();
                    if *item == Item::Mouse {
                        label = format!("Mouse: {} (toggle)", if a.mouse { "handled by miso/agent" } else { "terminal selection" });
                    }
                    let st = if i == sel { Style::default().bg(ACCENT).fg(Color::Black) } else { Style::default() };
                    Line::styled(format!(" {}  {label} ", i + 1), st)
                })
                .collect();
            popup(f, area, " Miso ", lines, 58);
        }
        Overlay::Info => {
            let d = &a.decision;
            let resume = a
                .session
                .as_deref()
                .map(|s| adapters::for_agent(p.agent).interactive_resume_hint(&a.exe.display().to_string(), s))
                .unwrap_or_else(|| "unknown (session not reported by the CLI)".into());
            let mut lines = vec![
                Line::from(vec![Span::styled("Profile  ", dim()), Span::raw(format!("{}  ({})", p.id, p.label()))]),
                Line::from(vec![Span::styled("Choice   ", dim()), Span::raw(d.source.describe())]),
                Line::from(vec![Span::styled("Reason   ", dim()), Span::raw(d.reason.clone())]),
                Line::from(vec![Span::styled("Task     ", dim()), Span::raw(a.task_id.clone())]),
                Line::from(vec![Span::styled("Session  ", dim()), Span::raw(a.session.clone().unwrap_or("—".into()))]),
                Line::from(vec![Span::styled("Resume   ", dim()), Span::raw(resume)]),
                Line::from(vec![
                    Span::styled("Process  ", dim()),
                    Span::raw(match (a.exited, a.ended) {
                        (Some(c), Some(d)) => format!(" finished, code {c} · {} s", d.as_secs()),
                        _ => format!(
                            " pid {} · running for {} s",
                            a.pty.pid().map(|p| p.to_string()).unwrap_or("—".into()),
                            a.started.elapsed().as_secs()
                        ),
                    }),
                ]),
            ];
            for n in &a.notes {
                lines.push(Line::from(vec![Span::styled("Routing  ", dim()), Span::raw(n.clone())]));
            }
            lines.extend([
                Line::raw(""),
                Line::styled("The end of the process does not certify that the task succeeded.", dim()),
                Line::styled("Any key to close.", dim()),
            ]);
            popup(f, area, " Task ", lines, 90);
        }
        Overlay::Confirm(item) => {
            let what = if item == Item::Quit { "quit Miso" } else { "start a new task" };
            let lines = vec![
                Line::raw(format!("The agent is still running. Stop it to {what}?")),
                Line::styled("y / Enter: yes   ·   any other key: no", dim()),
            ];
            popup(f, area, " Confirmation ", lines, 64);
        }
    }
}

fn popup(f: &mut Frame, area: Rect, title: &str, lines: Vec<Line>, width: u16) {
    let w = width.min(area.width.saturating_sub(2)).max(10);
    let inner_w = w.saturating_sub(2).max(1) as usize;
    let rows: usize = lines.iter().map(|l| l.width().max(1).div_ceil(inner_w)).sum();
    let h = (rows as u16 + 2).min(area.height);
    let r = Rect { x: area.x + (area.width.saturating_sub(w)) / 2, y: area.y + (area.height.saturating_sub(h)) / 2, width: w, height: h };
    f.render_widget(Clear, r);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .title(title.to_string());
    f.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), r);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_format() {
        let u = uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
    }

    #[test]
    fn cursor_wraps() {
        let s: Vec<char> = "abcde".chars().collect();
        assert_eq!(cursor_xy(&s, 3), (2, 1));
        let s: Vec<char> = "ab\nc".chars().collect();
        assert_eq!(cursor_xy(&s, 10), (1, 1));
    }
}
