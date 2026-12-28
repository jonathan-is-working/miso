//! Shared process supervision: spawn the CLI (argv only), stream and render
//! its events, handle Ctrl-C, and report an honest technical end.

use crate::adapters::{Adapter, Event, Launch};
use crate::sessions::{Status, Usage};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub struct Outcome {
    /// The agent that ran.
    pub agent: crate::registry::AgentKind,
    pub status: Status,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub usage: Usage,
    pub summary: Option<String>,
    pub blockers: Vec<String>,
    pub error: Option<String>,
    pub session: Option<String>,
    /// Model reported by the CLI for this run.
    pub model: Option<String>,
    /// Latest quota windows reported during the run.
    pub limits: Vec<crate::adapters::LimitWindow>,
    /// Why the run failed (rate limit, auth, crash...), when it did.
    pub failure: Option<crate::fusion::failure::Failure>,
    /// The agent called a tool: it may have touched files.
    pub tools_seen: bool,
    /// The agent's last message, whole (`summary` is a cut of it).
    pub final_text: Option<String>,
    /// The tool calls made, `(title, input)`: what a read-only guard reads to know which files an
    /// agent says it wrote.
    pub tools: Vec<(String, serde_json::Value)>,
}

pub struct Style {
    on: bool,
}

impl Style {
    pub fn detect() -> Style {
        Style { on: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() }
    }
    fn wrap(&self, code: &str, s: &str) -> String {
        if self.on {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn dim(&self, s: &str) -> String {
        self.wrap("2", s)
    }
    pub fn bold(&self, s: &str) -> String {
        self.wrap("1", s)
    }
    pub fn yellow(&self, s: &str) -> String {
        self.wrap("33", s)
    }
    pub fn red(&self, s: &str) -> String {
        self.wrap("31", s)
    }
    pub fn green(&self, s: &str) -> String {
        self.wrap("32", s)
    }
}

/// Where the agent's stream is shown: the terminal's stdout (the default), stderr (stdout is
/// kept for a machine-readable result) or nowhere (a reviewer's verdict is read, not shown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Show {
    Stdout,
    Stderr,
    Silent,
}

macro_rules! say {
    ($show:expr, $($a:tt)*) => {
        match $show {
            Show::Stdout => println!($($a)*),
            Show::Stderr => eprintln!($($a)*),
            Show::Silent => {}
        }
    };
}

enum Line {
    Out(String),
    Err(String),
}

const GRACE: Duration = Duration::from_secs(5);

/// Run the agent and supervise it; its stream is shown where `show` says.
#[allow(clippy::too_many_arguments)]
pub fn execute(
    adapter: &dyn Adapter,
    launch: &Launch,
    cwd: &Path,
    verbose: bool,
    interrupted: &AtomicBool,
    on_session: &mut dyn FnMut(&str),
    on_running: &mut dyn FnMut(),
    acp: Option<crate::acp_client::Params>,
    show: Show,
) -> Outcome {
    let st = Style::detect();
    let start = Instant::now();
    let mut out = Outcome {
        agent: launch.profile.agent,
        status: Status::Failed,
        exit_code: None,
        duration_ms: 0,
        usage: Usage::default(),
        summary: None,
        blockers: vec![],
        error: None,
        session: None,
        model: None,
        limits: vec![],
        failure: None,
        tools_seen: false,
        final_text: None,
        tools: vec![],
    };

    let mut cmd = adapter.command(launch);
    cmd.current_dir(cwd).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if adapter.prompt_on_stdin() { Stdio::piped() } else { Stdio::null() });
    // the agent leads its own process group: an interrupt or a kill reaches its descendants too
    // (the terminal's Ctrl-C no longer does, so it is forwarded below)
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);

    let (tx, rx) = mpsc::channel::<Line>();
    // ACP: a driver speaks the protocol with the agent and forwards its messages as lines
    let mut acp_ctl = None;
    let spawned = match acp {
        Some(params) => {
            let otx = tx.clone();
            crate::acp_client::spawn(
                cmd,
                params,
                crate::acp_client::Hooks {
                    out: Box::new(move |l| {
                        let _ = otx.send(Line::Out(l));
                    }),
                    approve: None,
                    eof: Box::new(|| {}),
                },
            )
            .map(|(c, ctl)| {
                acp_ctl = Some(ctl);
                c
            })
        }
        None => cmd.spawn(),
    };
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            out.error = Some(if e.kind() == std::io::ErrorKind::NotFound {
                format!("CLI not found: \"{}\" (check [cli] in the configuration and PATH)", launch.exe)
            } else {
                format!("cannot start \"{}\": {e}", launch.exe)
            });
            out.duration_ms = start.elapsed().as_millis() as u64;
            return out;
        }
    };
    on_running();

    if let Some(mut stdin) = child.stdin.take() {
        let prompt = launch.prompt.to_string();
        std::thread::spawn(move || {
            let _ = stdin.write_all(prompt.as_bytes());
        });
    }
    if let Some(stdout) = child.stdout.take() {
        let tx = tx.clone();
        std::thread::spawn(move || read_lines(stdout, |l| tx.send(Line::Out(l)).is_ok()));
    }
    if let Some(stderr) = child.stderr.take() {
        let tx = tx.clone();
        std::thread::spawn(move || read_lines(stderr, |l| tx.send(Line::Err(l)).is_ok()));
    }
    drop(tx);

    let mut tool_ids: Vec<(String, usize)> = vec![];
    let mut stderr_tail: VecDeque<String> = VecDeque::new();
    let mut at_line_start = true;
    let mut last_text: Option<String> = None;
    let mut delta_buf = String::new();
    let mut result: Option<(bool, Option<String>)> = None;
    let mut interrupt_at: Option<Instant> = None;
    let mut exited_at: Option<Instant> = None;
    let mut exit_status = None;

    let newline = |at: &mut bool| {
        if !*at {
            say!(show,);
            *at = true;
        }
    };

    loop {
        match rx.recv_timeout(Duration::from_millis(150)) {
            Ok(Line::Out(line)) => {
                let events = adapter.parse_line(&line);
                if events.is_empty() {
                    let is_json = line.trim_start().starts_with('{');
                    if !is_json && !line.trim().is_empty() {
                        newline(&mut at_line_start);
                        say!(show, "{line}");
                    } else if verbose && is_json {
                        newline(&mut at_line_start);
                        say!(show, "{}", st.dim(&crate::adapters::short(&line, 200)));
                    }
                }
                for ev in events {
                    match ev {
                        Event::Model(m) => out.model = Some(m),
                        Event::RateLimits(w) => {
                            out.limits = w;
                            crate::limits::invalidate();
                        }
                        Event::Session(id) => {
                            if out.session.is_none() {
                                on_session(&id);
                                out.session = Some(id);
                            }
                        }
                        Event::Text(t) => {
                            newline(&mut at_line_start);
                            say!(show, "{}", t.trim_end());
                            last_text = Some(t);
                        }
                        Event::TextDelta(d) => {
                            match show {
                                Show::Stdout => {
                                    print!("{d}");
                                    let _ = std::io::stdout().flush();
                                }
                                Show::Stderr => eprint!("{d}"),
                                Show::Silent => {}
                            }
                            at_line_start = d.ends_with('\n');
                            delta_buf.push_str(&d);
                        }
                        Event::Tool(t) => {
                            out.tools_seen = true;
                            out.tools.push((t.clone(), serde_json::Value::Null));
                            newline(&mut at_line_start);
                            say!(show, "{}", st.dim(&format!("  ▸ {t}")));
                        }
                        Event::Warning(w) => {
                            newline(&mut at_line_start);
                            say!(show, "{}", st.yellow(&format!("  ! {w}")));
                        }
                        Event::ToolCall { id, title, input } => {
                            out.tools_seen = true;
                            tool_ids.push((id.clone(), out.tools.len()));
                            out.tools.push((title.clone(), input));
                            newline(&mut at_line_start);
                            say!(show, "{}", st.dim(&format!("  ▸ {title}")));
                        }
                        Event::ToolResult { ok: false, id, output } => {
                            out.tools_seen = true;
                            // a call the stream says failed (a denied write) wrote nothing: it names no file
                            if let Some(i) = tool_ids.iter().find(|(t, _)| *t == id).map(|(_, i)| *i) {
                                out.tools[i].0.clear();
                            }
                            newline(&mut at_line_start);
                            let first = output.lines().find(|l| !l.trim().is_empty()).unwrap_or("failed");
                            say!(show, "{}", st.yellow(&format!("    └ {}", crate::adapters::short(first, 200))));
                        }
                        Event::ToolResult { .. } => out.tools_seen = true,
                        Event::Plan(_) | Event::Context { .. } => {}
                        Event::SubagentStart { .. }
                        | Event::SubagentProgress { .. }
                        | Event::SubagentEnd { .. }
                        | Event::UserText { .. }
                        | Event::Steered { .. }
                        | Event::Approval(_)
                        | Event::ApprovalCancelled { .. }
                        | Event::ApprovalResolved { .. }
                        | Event::Tick => {}
                        Event::Denials(n) => {
                            newline(&mut at_line_start);
                            let b = format!("{n} permission request(s) denied in headless mode");
                            say!(show, "{}", st.yellow(&format!("  ✗ {b}")));
                            out.blockers.push(b);
                        }
                        Event::Blocked(b) => {
                            newline(&mut at_line_start);
                            say!(show, "{}", st.yellow(&format!("  ✗ {b}")));
                            out.blockers.push(b);
                        }
                        Event::CachedInput(n) => out.usage.cached_input_tokens = Some(out.usage.cached_input_tokens.unwrap_or(0) + n),
                        Event::Usage { input_tokens, output_tokens, cost_usd } => {
                            let add = |a: Option<u64>, b: Option<u64>| match (a, b) {
                                (None, None) => None,
                                (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
                            };
                            out.usage.input_tokens = add(out.usage.input_tokens, input_tokens);
                            out.usage.output_tokens = add(out.usage.output_tokens, output_tokens);
                            if let Some(c) = cost_usd {
                                out.usage.cost_usd = Some(out.usage.cost_usd.unwrap_or(0.0) + c);
                            }
                        }
                        Event::Result { ok, detail, final_text } => {
                            result = Some((ok, detail));
                            if let Some(t) = final_text {
                                last_text = Some(t);
                            }
                        }
                    }
                }
            }
            Ok(Line::Err(line)) => {
                if verbose {
                    newline(&mut at_line_start);
                    eprintln!("{}", st.dim(&format!("[stderr] {line}")));
                }
                stderr_tail.push_back(line);
                if stderr_tail.len() > 20 {
                    stderr_tail.pop_front();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        // cancel: the terminal already sent SIGINT to the agent (same process group);
        // kill it if it does not stop within the grace period.
        if interrupted.load(Ordering::SeqCst) && interrupt_at.is_none() {
            interrupt_at = Some(Instant::now());
            if let Some(c) = &acp_ctl {
                c.interrupt();
            }
            signal_group(child.id(), libc::SIGINT);
            newline(&mut at_line_start);
            eprintln!("{}", st.yellow("■ interrupt requested — stopping the agent…"));
        }
        if interrupt_at.is_some_and(|t| t.elapsed() > GRACE) {
            signal_group(child.id(), libc::SIGKILL);
            let _ = child.kill();
        }
        if exit_status.is_none() {
            if let Ok(Some(s)) = child.try_wait() {
                exit_status = Some(s);
                exited_at = Some(Instant::now());
            }
        }
        // a grandchild may keep the pipes open after the CLI exited
        if exited_at.is_some_and(|t| t.elapsed() > Duration::from_secs(2)) {
            break;
        }
    }
    newline(&mut at_line_start);

    let status = match exit_status {
        Some(s) => s,
        None => match child.wait() {
            Ok(s) => s,
            Err(e) => {
                out.error = Some(format!("cannot wait for the process: {e}"));
                out.duration_ms = start.elapsed().as_millis() as u64;
                return out;
            }
        },
    };
    out.exit_code = status.code();
    out.duration_ms = start.elapsed().as_millis() as u64;
    if last_text.is_none() && !delta_buf.trim().is_empty() {
        last_text = Some(delta_buf);
    }
    out.tools.retain(|(t, _)| !t.is_empty());
    out.summary = last_text.as_ref().map(|t| crate::adapters::short(t.trim(), 300));
    out.final_text = last_text.map(|t| t.trim().to_string());

    let stderr_hint = || {
        let tail: Vec<_> = stderr_tail.iter().rev().take(5).rev().cloned().collect();
        if tail.is_empty() {
            String::new()
        } else {
            format!("; stderr: {}", crate::adapters::short(&tail.join(" | "), 400))
        }
    };

    let result_detail = result.as_ref().and_then(|(ok, d)| if *ok { None } else { d.clone() });
    (out.status, out.error) = classify(interrupted.load(Ordering::SeqCst), status.success(), out.exit_code, result, &stderr_hint());
    match out.status {
        Status::Finished => crate::fusion::health::note_outcome(launch.profile.agent, None),
        Status::Failed => {
            let tail = stderr_tail.iter().cloned().collect::<Vec<_>>().join("\n");
            let ev = crate::fusion::failure::EventsSummary { result_detail, limits: out.limits.clone(), timed_out: false };
            let f = crate::fusion::failure::classify_failure(launch.profile.agent, out.exit_code, &tail, &ev);
            crate::fusion::health::note_outcome(launch.profile.agent, Some(&f));
            out.failure = Some(f);
        }
        _ => {}
    }
    out
}

/// Final state of a run, and the note to show. Exit 0 without any recognized end event is
/// `Suspect`: the process ended cleanly but nothing proves the agent finished its work.
fn classify(
    interrupted: bool,
    success: bool,
    exit_code: Option<i32>,
    result: Option<(bool, Option<String>)>,
    stderr_hint: &str,
) -> (Status, Option<String>) {
    if interrupted {
        (Status::Interrupted, Some("interrupted by the user".into()))
    } else if !success {
        let e = match result {
            Some((false, Some(d))) => format!("{d}{stderr_hint}"),
            _ => format!("the CLI exited with {}{stderr_hint}", exit_code.map(|c| format!("code {c}")).unwrap_or("a signal".into())),
        };
        (Status::Failed, Some(e))
    } else {
        match result {
            Some((true, _)) => (Status::Finished, None),
            Some((false, d)) => (Status::Failed, Some(d.unwrap_or_else(|| "the agent reported an error".into()))),
            None => (Status::Suspect, Some(format!("code 0 but no recognized end event{stderr_hint}"))),
        }
    }
}

/// Send `sig` to the whole process group the agent leads.
fn signal_group(pid: u32, sig: i32) {
    // SAFETY: plain kill(2) on a group we created with process_group(0)
    unsafe {
        libc::kill(-(pid as i32), sig);
    }
}

fn read_lines(r: impl std::io::Read, mut send: impl FnMut(String) -> bool) {
    let mut reader = BufReader::new(r);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r']).to_string();
                if !send(line) {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_zero_without_end_event_is_suspect_with_a_note() {
        let (st, note) = classify(false, true, Some(0), None, "; stderr: x");
        assert_eq!(st, Status::Suspect);
        assert!(note.unwrap().contains("no recognized end event; stderr: x"));
    }

    #[test]
    fn other_outcomes_are_unchanged() {
        assert_eq!(classify(false, true, Some(0), Some((true, None)), "").0, Status::Finished);
        assert_eq!(classify(false, true, Some(0), Some((false, Some("d".into()))), "").1.as_deref(), Some("d"));
        assert_eq!(classify(false, false, Some(2), None, "").0, Status::Failed);
        assert_eq!(classify(true, false, None, None, "").0, Status::Interrupted);
    }

    #[test]
    fn old_task_files_still_load_and_suspect_round_trips() {
        let old: Status = serde_json::from_str("\"finished\"").unwrap();
        assert_eq!(old, Status::Finished);
        let s: Status = serde_json::from_str(&serde_json::to_string(&Status::Suspect).unwrap()).unwrap();
        assert_eq!(s, Status::Suspect);
    }
}
