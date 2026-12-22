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

mod agentpick;
pub mod approve;
mod browser;
mod codex_app;
mod commands;
mod companion;
mod complete;
mod diff;
mod draw;
mod extras;
mod failover;
mod fanout;
mod fusionrun;
mod history;
mod input;
mod kitty;
mod lines;
mod markdown;
mod marks;
mod modelpick;
mod notify;
mod output;
mod panels;
mod pets;
mod prompt;
mod render;
mod review;
mod session;
pub(crate) mod snapshot;
mod state;
pub mod store;
mod turn;
mod vim;
mod worktree;

use crate::adapters::{self, Event as AgentEvent, LimitWindow};
use crate::registry::{self, AgentKind, Config, Profile};
use crate::selector::{Decision, ManualChoice, Source};
use crate::sessions::{self, DecisionRecord, RunRecord, Status, Store, Usage};
use crate::theme as th;
use complete::{FileIndex, Skill};
use draw::*;
use lines::*;
use prompt::*;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Widget};
use ratatui::{DefaultTerminal, Frame, TerminalOptions, Viewport};
use render::*;
use state::*;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};
use turn::*;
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
    /// `--agent`: start on this choice (`agent` or `agent/model[/effort]`) without the picker.
    pub agent: Option<String>,
    /// `--worktree`: run a new conversation in its own git worktree.
    pub worktree: bool,
}

// ───────────────────────── model ─────────────────────────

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
    if let Some(n) = worktree::take_quit_note() {
        println!("{n}");
    }
    res
}

fn main_loop(terminal: &mut DefaultTerminal, env: &Env) -> Result<(), String> {
    let (tx, rx) = channel();
    let root = crate::context::project_root(&env.cwd).0;
    let buddy = crate::dashboard::load_companion_setting();
    let mut c = Chat {
        entries: vec![],
        sessions: [None, None, None, None],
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
        acp: None,
        catalog: std::sync::Arc::new(std::sync::Mutex::new(None)),
        permissions: env.cfg.chat.permissions.clone(),
        tier: crate::fusion::Tier::from_config(&env.cfg.routing),
        fusion_tier: crate::fusion::Tier::from_config(&env.cfg.routing).fusion_or_default(),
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
        undo_wait: None,
        learned_cache: None,
        route_ctx: None,
        pending_failure: None,
        retry_offer: None,
        chain: None,
        prepared: None,
        prepared_fan: None,
        fusion_wait: None,
        last_guards: vec![],
        failover_notice: None,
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
        passes_open: false,
        wipe: false,
        clip_focus: std::sync::Arc::new(AtomicBool::new(true)),
        dirs_untold: [true; 4],
        perm_warned: [false; 4],
        lock: None,
        switch_ask: None,
        after_compact: None,
        model_pick: None,
        agent_pick: None,
        work: None,
        wt_pending: false,
        wt_ask: None,
        picker_flow: false,
        quotas: std::sync::Arc::new(std::sync::Mutex::new(None)),
        hist: None,
        display_once: None,
        verb_seed: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64 ^ d.as_secs())
            .unwrap_or(0),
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
    } else {
        if let Some(spec) = &env.agent {
            c.start_with(env, spec);
        } else if env.cfg.chat.picker {
            c.open_agent_picker(env);
        }
        c.worktree_start(env);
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
        if c.wt_pending && c.agent_pick.is_none() && c.model_pick.is_none() && c.trust_ask.is_none() {
            c.wt_pending = false;
            c.wt_ask = Some(0);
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
        let every = if busy {
            100
        } else if (c.buddy_on && c.header.is_some()) || c.agent_pick.is_some() {
            200
        } else {
            u64::MAX
        };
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
        if !c.busy() && c.approvals.is_empty() && c.pending.is_empty() && c.retry_offer.is_none() {
            // (queued messages wait while a /retry is on offer: sending one would drop the offer)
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_review_level_is_the_strictest_read_only_mode_of_each_agent() {
        let r = adapters::REVIEW;
        assert_eq!(adapters::headless_permission_args(AgentKind::Claude, r), ["--permission-mode", "plan"]);
        assert!(adapters::headless_permission_args(AgentKind::Claude, "read").is_empty(), "claude's plain read is only your settings");
        assert_eq!(adapters::headless_permission_args(AgentKind::Codex, r), ["-c", "sandbox_mode=\"read-only\""]);
        assert_eq!(adapters::headless_permission_args(AgentKind::Antigravity, r), ["--mode=plan"]);
        assert!(adapters::headless_permission_args(AgentKind::Acp, r).is_empty());
        assert_eq!(codex_app::policy(r), ("read-only", "never"));
    }

    #[test]
    fn plan_images_and_modes() {
        let plan = vec![
            ("completed".to_string(), "read the code".to_string()),
            ("in_progress".to_string(), "fix it".to_string()),
            ("pending".to_string(), "test".to_string()),
        ];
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
        let (st, fi, ex) =
            (h.find("### Task state").unwrap(), h.find("### Files changed").unwrap(), h.find("### Latest exchanges").unwrap());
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
