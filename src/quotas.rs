//! Usage / quota status per agent, scraped from what each CLI exposes locally.
//!
//! - claude : `claude -p "/usage"` — answered locally, no model turn, cost 0.
//! - agy    : `agy -p "/quota" --output-format json` and `"/credits"` — read-only
//!   print-mode commands, no agent turn, no quota spent.
//! - codex  : `codex exec` has no such command (`/status` starts a paid turn), so the
//!   latest `rate_limits` Codex wrote in its local session journal
//!   (`$CODEX_HOME/sessions/**/rollout-*.jsonl`) is scraped. Auth files are never read.
//!
//! Data is language-neutral; labels are translated when drawn.

use crate::sessions::{now, LimitSnapshot};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum Window {
    /// Claude's "current session" window (5 h).
    Session,
    FiveHour,
    Day,
    Week,
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SourceKind {
    ClaudeUsage,
    ClaudeEvents,
    AgyQuota,
    CodexJournal,
    CodexAppServer,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Extra {
    Subscription,
    Credits(String),
    Plan(String),
    LimitReached(String),
    /// agy model group and the models it contains
    Group(String, String),
    /// Codex "full reset" credits the account can spend
    ResetCredits(u32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaRow {
    /// e.g. "Gemini Models", "codex", "all models"
    pub scope: String,
    pub window: Window,
    /// Fraction used, 0.0–1.0.
    pub used: Option<f64>,
    pub resets_at: Option<u64>,
    /// Reset as printed by the CLI when it is not machine-readable.
    pub reset_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentQuota {
    pub agent: String,
    pub source: SourceKind,
    pub observed_at: u64,
    pub rows: Vec<QuotaRow>,
    pub extra: Vec<Extra>,
    pub error: Option<String>,
}

impl AgentQuota {
    fn empty(agent: &str, source: SourceKind) -> AgentQuota {
        AgentQuota { agent: agent.into(), source, observed_at: now(), rows: vec![], extra: vec![], error: None }
    }
}

/// Run a read-only CLI command with a timeout, from a neutral cwd (temp dir) so it does
/// not touch the user's project history.
fn run(exe: &Path, args: &[&str], secs: u64) -> Result<String, String> {
    let mut cmd = Command::new(exe);
    cmd.args(args).current_dir(std::env::temp_dir());
    let o = crate::proc::run_with_timeout(&mut cmd, None, Duration::from_secs(secs)).map_err(|e| e.to_string())?;
    if o.timed_out {
        return Err(format!("timeout {secs}s"));
    }
    if o.success() {
        Ok(o.stdout)
    } else {
        Err(format!("exit {}", o.code()))
    }
}

// ---------------- claude ----------------

pub fn claude_live(exe: &Path) -> AgentQuota {
    let mut q = AgentQuota::empty("claude", SourceKind::ClaudeUsage);
    match run(exe, &["-p", "/usage", "--output-format", "json"], 45) {
        Err(e) => q.error = Some(e),
        Ok(out) => {
            let text =
                serde_json::from_str::<serde_json::Value>(&out).ok().and_then(|v| v["result"].as_str().map(String::from)).unwrap_or(out);
            q.rows = parse_claude_usage(&text);
            if text.contains("using your subscription") {
                q.extra.push(Extra::Subscription);
            }
            if q.rows.is_empty() {
                q.error = Some("/usage ?".into());
            }
        }
    }
    q
}

/// Lines like `Current session: 6% used · resets Nov 17, 7:30pm (Europe/Paris)`.
pub fn parse_claude_usage(text: &str) -> Vec<QuotaRow> {
    let mut rows = vec![];
    for line in text.lines().map(str::trim) {
        let Some(rest) = line.strip_prefix("Current ") else { continue };
        let Some((label, tail)) = rest.split_once(':') else { continue };
        let Some(pct) = tail.trim().split('%').next().and_then(|p| p.trim().parse::<f64>().ok()) else { continue };
        let reset_text = tail.split_once("resets").map(|(_, r)| r.trim().to_string());
        let (window, scope) = match label.split_once('(') {
            Some((w, s)) => (w.trim().to_string(), s.trim_end_matches(')').trim().to_string()),
            None => (label.trim().to_string(), String::new()),
        };
        let window = match window.as_str() {
            "session" => Window::Session,
            "week" => Window::Week,
            w => Window::Other(w.to_string()),
        };
        let resets_at = reset_text.as_deref().and_then(|t| parse_claude_reset(t, crate::sessions::now()));
        rows.push(QuotaRow { scope, window, used: Some(pct / 100.0), resets_at, reset_text });
    }
    rows
}

/// The reset Claude prints, `Nov 17, 7:30pm (Europe/Paris)` or `4pm (Europe/Paris)`, as a Unix
/// time. The zone in brackets is the user's own, so the date is read in local time; a time with
/// no date is the next one to come, a date with no year the next one too.
pub fn parse_claude_reset(text: &str, now: u64) -> Option<u64> {
    let text = text.split('(').next()?.trim().trim_end_matches(',');
    let (date, time) = match text.rsplit_once(',') {
        Some((d, t)) => (Some(d.trim()), t.trim()),
        None => match text.rsplit_once(" at ") {
            Some((d, t)) => (Some(d.trim()), t.trim()),
            None => (None, text),
        },
    };
    let time = time.to_ascii_lowercase();
    let (clock, pm) = if let Some(c) = time.strip_suffix("pm") {
        (c.trim(), true)
    } else if let Some(c) = time.strip_suffix("am") {
        (c.trim(), false)
    } else {
        return None;
    };
    let (h, m) = match clock.split_once(':') {
        Some((h, m)) => (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?),
        None => (clock.parse::<i32>().ok()?, 0),
    };
    if !(1..=12).contains(&h) || !(0..60).contains(&m) {
        return None;
    }
    let hour = h % 12 + if pm { 12 } else { 0 };
    let today = local_tm(now)?;
    let (mut year, mon, day) = match date {
        Some(d) => {
            let mut it = d.split_whitespace();
            let word = it.next().filter(|w| w.len() >= 3 && w.is_char_boundary(3))?;
            let mon = MONTHS.iter().position(|x| word[..3].eq_ignore_ascii_case(x))? as i32;
            let day = it.next()?.trim_end_matches(',').parse::<i32>().ok()?;
            (today.tm_year, mon, day)
        }
        None => (today.tm_year, today.tm_mon, today.tm_mday),
    };
    let mut at = local_time(year, mon, day, hour, m)?;
    if date.is_none() && at <= now {
        at = local_time(year, mon, day + 1, hour, m)?;
    } else if date.is_some() && at + 86_400 < now {
        year += 1;
        at = local_time(year, mon, day, hour, m)?;
    }
    Some(at)
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];

fn local_tm(t: u64) -> Option<libc::tm> {
    let t = t as libc::time_t;
    // SAFETY: localtime_r only writes the tm we hand it.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        (!libc::localtime_r(&t, &mut tm).is_null()).then_some(tm)
    }
}

/// `year` counts from 1900 and `mon` from 0, as in `struct tm`; mktime normalises overflows.
fn local_time(year: i32, mon: i32, day: i32, hour: i32, min: i32) -> Option<u64> {
    // SAFETY: mktime reads and normalises the tm we own.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = year;
        tm.tm_mon = mon;
        tm.tm_mday = day;
        tm.tm_hour = hour;
        tm.tm_min = min;
        tm.tm_isdst = -1;
        let t = libc::mktime(&mut tm);
        (t >= 0).then_some(t as u64)
    }
}

/// Attach exact reset times from the last `rate_limit_event` seen by `miso` (same windows).
pub fn merge_claude_snapshots(q: &mut AgentQuota, snaps: &[LimitSnapshot]) {
    for r in &mut q.rows {
        let key = match r.window {
            Window::Session => "five_hour",
            Window::Week if r.scope == "all models" || r.scope.is_empty() => "seven_day",
            _ => continue,
        };
        if let Some(s) = snaps.iter().find(|s| s.agent == "claude" && s.window.window == key) {
            if s.window.resets_at.is_some_and(|t| t > now()) {
                r.resets_at = s.window.resets_at;
            }
        }
    }
}

/// Fallback when the live query is disabled/fails: snapshots recorded during `miso` runs.
pub fn claude_from_snapshots(snaps: &[LimitSnapshot]) -> Option<AgentQuota> {
    let mine: Vec<&LimitSnapshot> = snaps.iter().filter(|s| s.agent == "claude").collect();
    if mine.is_empty() {
        return None;
    }
    let mut q = AgentQuota::empty("claude", SourceKind::ClaudeEvents);
    q.observed_at = mine.iter().map(|s| s.observed_at).max().unwrap_or(0);
    for s in mine {
        q.rows.push(QuotaRow {
            scope: String::new(),
            window: match s.window.window.as_str() {
                "five_hour" => Window::FiveHour,
                "seven_day" => Window::Week,
                w => Window::Other(w.replace('_', " ")),
            },
            used: s.window.utilization,
            resets_at: s.window.resets_at,
            reset_text: None,
        });
    }
    Some(q)
}

// ---------------- agy ----------------

pub fn agy_live(exe: &Path) -> AgentQuota {
    let mut q = agy_quota_live(exe);
    if let Ok(out) = run(exe, &["-p", "/credits"], 30) {
        for l in out.lines() {
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() >= 2 && f[0].to_lowercase().contains("credit") {
                q.extra.push(Extra::Credits(f[1].trim().to_string()));
            }
        }
    }
    q
}

/// `agy -p /quota` only (no credits): what routing needs.
pub fn agy_quota_live(exe: &Path) -> AgentQuota {
    let mut q = AgentQuota::empty("antigravity", SourceKind::AgyQuota);
    match run(exe, &["-p", "/quota", "--output-format", "json"], 45) {
        Err(e) => q.error = Some(e),
        Ok(out) => {
            let (rows, groups) = parse_agy_quota_json(&out).unwrap_or_else(|| {
                // older agy: plain tab-separated records
                let text = serde_json::from_str::<serde_json::Value>(&out)
                    .ok()
                    .and_then(|v| v["response"].as_str().map(String::from))
                    .unwrap_or(out);
                (parse_agy_quota(&text), vec![])
            });
            q.rows = rows;
            q.extra.extend(groups);
            if q.rows.is_empty() {
                q.error = Some("/quota ?".into());
            }
        }
    }
    q
}

/// Structured payload: `command.data.groups[].buckets[]` with exact `remaining_fraction`.
pub fn parse_agy_quota_json(out: &str) -> Option<(Vec<QuotaRow>, Vec<Extra>)> {
    let v: serde_json::Value = serde_json::from_str(out).ok()?;
    let groups = v["command"]["data"]["groups"].as_array()?;
    let mut rows = vec![];
    let mut info = vec![];
    for g in groups {
        let name = g["name"].as_str().unwrap_or("?").to_string();
        if let Some(d) = g["description"].as_str() {
            info.push(Extra::Group(name.clone(), d.trim_start_matches("Models within this group:").trim().to_string()));
        }
        for b in g["buckets"].as_array().into_iter().flatten() {
            let window = match b["window"].as_str() {
                Some("5h") => Window::FiveHour,
                Some("weekly") => Window::Week,
                Some("daily") => Window::Day,
                Some(w) => Window::Other(w.to_string()),
                None => Window::Other(b["name"].as_str().unwrap_or("?").replace(" Limit Remaining", "")),
            };
            rows.push(QuotaRow {
                scope: name.clone(),
                window,
                used: b["remaining_fraction"].as_f64().map(|r| (1.0 - r).clamp(0.0, 1.0)),
                resets_at: b["reset_time"].as_str().and_then(parse_rfc3339),
                reset_text: None,
            });
        }
    }
    (!rows.is_empty()).then_some((rows, info))
}

/// `Gemini Models\tFive Hour Limit Remaining\t100%\t2026-11-17T18:39:09Z`
pub fn parse_agy_quota(text: &str) -> Vec<QuotaRow> {
    let mut rows = vec![];
    for l in text.lines() {
        let f: Vec<&str> = l.split('\t').map(str::trim).collect();
        if f.len() < 3 {
            continue;
        }
        let Some(remaining) = f[2].trim_end_matches('%').parse::<f64>().ok() else { continue };
        let lw = f[1].to_lowercase();
        let window = if lw.contains("five hour") {
            Window::FiveHour
        } else if lw.contains("weekly") {
            Window::Week
        } else if lw.contains("daily") {
            Window::Day
        } else {
            Window::Other(f[1].replace(" Limit Remaining", ""))
        };
        let resets_at = f.get(3).and_then(|s| parse_rfc3339(s));
        rows.push(QuotaRow {
            scope: f[0].to_string(),
            window,
            used: Some((100.0 - remaining).clamp(0.0, 100.0) / 100.0),
            resets_at,
            reset_text: if resets_at.is_none() { f.get(3).map(|s| s.to_string()) } else { None },
        });
    }
    rows
}

// ---------------- codex ----------------

pub fn codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".codex"))
}

pub(crate) fn rollouts(dir: &Path, out: &mut Vec<(std::time::SystemTime, PathBuf)>, depth: u8) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(md) = e.metadata() else { continue };
        if md.is_dir() && depth < 4 {
            rollouts(&p, out, depth + 1);
        } else if md.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
        {
            if let Ok(m) = md.modified() {
                out.push((m, p));
            }
        }
    }
}

fn tail(path: &Path, bytes: u64) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(bytes))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub fn codex_journal(home: &Path) -> AgentQuota {
    let mut files = vec![];
    rollouts(&home.join("sessions"), &mut files, 0);
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    let texts: Vec<String> = files.iter().take(8).filter_map(|(_, p)| tail(p, 512 * 1024)).collect();
    let mut q = codex_from_lines(texts.iter().flat_map(|t| t.lines()));
    if q.rows.is_empty() && q.error.is_none() {
        q.error = Some(if files.is_empty() { "~/.codex/sessions ∅".into() } else { "rate_limits ∅".into() });
    }
    q
}

/// Latest usable `rate_limits` snapshot among journal lines. Codex also writes snapshots for
/// other limits (e.g. `limit_id: "premium"`) whose windows are null, right after the real
/// one: those are skipped, otherwise the quota would read as unknown.
pub fn codex_from_lines<'a>(lines: impl Iterator<Item = &'a str>) -> AgentQuota {
    let mut q = AgentQuota::empty("codex", SourceKind::CodexJournal);
    let mut best: Option<(u64, &'a str)> = None;
    for line in lines.filter(|l| l.contains("\"rate_limits\"")) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let rl = &v["payload"]["rate_limits"];
        if !rl["primary"].is_object() && !rl["secondary"].is_object() {
            continue;
        }
        let ts = v["timestamp"].as_str().and_then(parse_rfc3339).unwrap_or(0);
        if best.is_none_or(|(t, _)| ts >= t) {
            best = Some((ts, line));
        }
    }
    let Some((ts, line)) = best else { return q };
    let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
    let rl = &v["payload"]["rate_limits"];
    q.observed_at = ts;
    q.rows = parse_codex_limits(rl);
    if let Some(plan) = rl["plan_type"].as_str() {
        q.extra.push(Extra::Plan(plan.into()));
    }
    if let Some(b) = rl["credits"]["balance"].as_str() {
        q.extra.push(Extra::Credits(b.into()));
    }
    if let Some(r) = rl["rate_limit_reached_type"].as_str() {
        q.extra.push(Extra::LimitReached(r.into()));
    }
    q
}

/// Live Codex limits through `codex app-server` (`account/rateLimits/read`): the source of
/// Codex's own `/status`, answered by the backend without any model turn (~1 s). `codex exec
/// "/status"` is NOT a slash command: it starts a model turn. Falls back to the journal.
pub fn codex_live(exe: &Path) -> AgentQuota {
    match codex_app_server(exe, Duration::from_secs(10)) {
        Ok(q) if !q.rows.is_empty() => q,
        other => {
            let mut q = codex_journal(&codex_home());
            if let Err(e) = other {
                if q.rows.is_empty() {
                    q.error = Some(format!("app-server: {e}; journal: {}", q.error.clone().unwrap_or_default()));
                }
            }
            q
        }
    }
}

fn codex_app_server(exe: &Path, timeout: Duration) -> Result<AgentQuota, String> {
    codex_rpc(exe, "account/rateLimits/read", timeout).map(|r| parse_codex_app_limits(&r))
}

/// One read-only JSON-RPC call to `codex app-server` (initialize, then `method`); returns its result.
pub fn codex_rpc(exe: &Path, method: &str, timeout: Duration) -> Result<serde_json::Value, String> {
    codex_rpc_params(exe, method, serde_json::json!({}), timeout)
}

/// Like [`codex_rpc`] with explicit request params.
pub fn codex_rpc_params(exe: &Path, method: &str, params: serde_json::Value, timeout: Duration) -> Result<serde_json::Value, String> {
    use std::io::{BufRead, Write};
    use std::process::Command;
    let mut child = Command::new(exe)
        .arg("app-server")
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let msgs = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"miso","version":"0.1"}}}"#,
        r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#,
    ];
    for m in msgs {
        let _ = writeln!(stdin, "{m}");
    }
    let _ = writeln!(stdin, "{}", serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params}));
    let _ = stdin.flush();
    let end = std::time::Instant::now() + timeout;
    let res = loop {
        let left = end.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) => {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                if v["id"] == 2 {
                    break match v.get("result") {
                        Some(r) => Ok(r.clone()),
                        None => Err(v["error"]["message"].as_str().unwrap_or("error").to_string()),
                    };
                }
            }
            Err(_) => break Err(format!("no answer within {} s", timeout.as_secs())),
        }
    };
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    res
}

/// `account/rateLimits/read` result → quota rows (camelCase fields).
pub fn parse_codex_app_limits(r: &serde_json::Value) -> AgentQuota {
    let mut q = AgentQuota::empty("codex", SourceKind::CodexAppServer);
    q.observed_at = now();
    let rl = &r["rateLimits"];
    for key in ["primary", "secondary"] {
        let w = &rl[key];
        if !w.is_object() {
            continue;
        }
        q.rows.push(QuotaRow {
            scope: rl["limitId"].as_str().unwrap_or("").to_string(),
            window: match w["windowDurationMins"].as_u64() {
                Some(300) => Window::FiveHour,
                Some(1440) => Window::Day,
                Some(10080) => Window::Week,
                Some(m) => Window::Other(format!("{m} min")),
                None => Window::Other(key.into()),
            },
            used: w["usedPercent"].as_f64().map(|p| p / 100.0),
            resets_at: w["resetsAt"].as_u64(),
            reset_text: None,
        });
    }
    if let Some(plan) = rl["planType"].as_str() {
        q.extra.push(Extra::Plan(plan.into()));
    }
    if let Some(r) = rl["rateLimitReachedType"].as_str() {
        q.extra.push(Extra::LimitReached(r.into()));
    }
    if rl["credits"]["hasCredits"] == true {
        if let Some(b) = rl["credits"]["balance"].as_str() {
            q.extra.push(Extra::Credits(b.into()));
        }
    }
    let n = r["rateLimitResetCredits"]["availableCount"].as_u64().unwrap_or(0);
    if n > 0 {
        q.extra.push(Extra::ResetCredits(n as u32));
    }
    q
}

pub fn parse_codex_limits(rl: &serde_json::Value) -> Vec<QuotaRow> {
    let mut rows = vec![];
    for key in ["primary", "secondary"] {
        let w = &rl[key];
        if !w.is_object() {
            continue;
        }
        rows.push(QuotaRow {
            scope: rl["limit_id"].as_str().unwrap_or("").to_string(),
            window: match w["window_minutes"].as_u64() {
                Some(300) => Window::FiveHour,
                Some(1440) => Window::Day,
                Some(10080) => Window::Week,
                Some(m) => Window::Other(format!("{m} min")),
                None => Window::Other(key.into()),
            },
            used: w["used_percent"].as_f64().map(|p| p / 100.0),
            resets_at: w["resets_at"].as_u64(),
            reset_text: None,
        });
    }
    rows
}

// ---------------- helpers ----------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// `2026-11-17T18:39:09Z`, `2026-11-16T12:32:05.286Z`, `…+01:00` → unix seconds.
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (n(0, 4)?, n(5, 7)?, n(8, 10)?, n(11, 13)?, n(14, 16)?, n(17, 19)?);
    let rest = s[19..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match rest {
        "" | "Z" | "z" => 0,
        r if r.len() == 6 && (r.starts_with('+') || r.starts_with('-')) => {
            let sign = if r.starts_with('-') { -1 } else { 1 };
            sign * (r[1..3].parse::<i64>().ok()? * 3600 + r[4..6].parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    u64::try_from(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se - offset).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_app_server_limits() {
        let r: serde_json::Value = serde_json::from_str(r#"{"ordinaryUsageAllowed":false,"rateLimits":{"limitId":"codex","primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":1795028026},"secondary":{"usedPercent":38,"windowDurationMins":10080,"resetsAt":1795525418},"credits":{"hasCredits":false,"unlimited":false,"balance":"0"},"planType":"plus","rateLimitReachedType":"rate_limit_reached"},"rateLimitResetCredits":{"availableCount":3}}"#).unwrap();
        let q = parse_codex_app_limits(&r);
        assert_eq!(q.source, SourceKind::CodexAppServer);
        assert_eq!((&q.rows[0].window, q.rows[0].used, q.rows[0].resets_at), (&Window::FiveHour, Some(1.0), Some(1795028026)));
        assert_eq!((&q.rows[1].window, q.rows[1].used), (&Window::Week, Some(0.38)));
        assert_eq!(q.extra, vec![Extra::Plan("plus".into()), Extra::LimitReached("rate_limit_reached".into()), Extra::ResetCredits(3)]);
    }

    #[test]
    fn codex_skips_window_less_snapshots_and_keeps_the_latest() {
        let real = r#"{"timestamp":"2026-11-18T15:02:20.100Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":99.0,"window_minutes":300,"resets_at":1795000000},"secondary":{"used_percent":38.0,"window_minutes":10080,"resets_at":1795500000},"plan_type":"plus"}}}"#;
        let older = r#"{"timestamp":"2026-11-18T14:00:00.000Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":50.0,"window_minutes":300},"secondary":null}}}"#;
        let premium = r#"{"timestamp":"2026-11-18T15:02:20.200Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"premium","primary":null,"secondary":null,"plan_type":"plus"}}}"#;
        let q = codex_from_lines([older, real, premium].into_iter());
        assert_eq!(q.rows.len(), 2);
        assert_eq!((&q.rows[0].window, q.rows[0].used), (&Window::FiveHour, Some(0.99)));
        assert_eq!(q.rows[1].window, Window::Week);
        assert!(codex_from_lines([premium].into_iter()).rows.is_empty());
    }

    #[test]
    fn parses_claude_usage_text() {
        let t = "You are currently using your subscription to power your Claude Code usage\n\nCurrent session: 6% used · resets Nov 17, 7:30pm (Europe/Paris)\nCurrent week (all models): 26% used · resets Nov 20, 4pm (Europe/Paris)\n\nLast 24h · 10 requests";
        let r = parse_claude_usage(t);
        assert_eq!(r.len(), 2);
        assert_eq!((&r[0].window, r[0].used), (&Window::Session, Some(0.06)));
        assert_eq!(r[0].reset_text.as_deref(), Some("Nov 17, 7:30pm (Europe/Paris)"));
        assert_eq!((&r[1].window, r[1].scope.as_str(), r[1].used), (&Window::Week, "all models", Some(0.26)));
    }

    #[test]
    fn claude_reset_text_becomes_a_time_to_come() {
        let now = super::local_time(126, 10, 17, 12, 0).unwrap(); // Nov 17 2026, noon local
        assert_eq!(parse_claude_reset("Nov 17, 7:30pm (Europe/Paris)", now), super::local_time(126, 10, 17, 19, 30));
        assert_eq!(parse_claude_reset("Nov 20, 4pm (Europe/Paris)", now), super::local_time(126, 10, 20, 16, 0));
        // a time alone: today if still to come, else tomorrow
        assert_eq!(parse_claude_reset("3pm (Europe/Paris)", now), super::local_time(126, 10, 17, 15, 0));
        assert_eq!(parse_claude_reset("11am (Europe/Paris)", now), super::local_time(126, 10, 18, 11, 0));
        assert_eq!(parse_claude_reset("12am", now), super::local_time(126, 10, 18, 0, 0));
        // a date already gone by is next year's
        assert_eq!(parse_claude_reset("Jan 2, 9am (Europe/Paris)", now), super::local_time(127, 0, 2, 9, 0));
        assert_eq!(parse_claude_reset("soon", now), None);
        // the current wording, with the elapsed share of the window before the reset
        let r = parse_claude_usage("Current session: 8% used · 3h 53m of 5h · resets Dec 23, 12pm (Europe/Paris)");
        assert_eq!((r[0].used, r[0].reset_text.as_deref()), (Some(0.08), Some("Dec 23, 12pm (Europe/Paris)")));
        assert!(r[0].resets_at.is_some());
    }

    #[test]
    fn parses_agy_quota_tsv_and_json() {
        let t = "Gemini Models\tWeekly Limit Remaining\t100%\t2026-11-23T12:21:24Z\nClaude and GPT models\tFive Hour Limit Remaining\t25%\t2026-11-17T18:41:24Z\n";
        let r = parse_agy_quota(t);
        assert_eq!((r[0].scope.as_str(), &r[0].window, r[0].used), ("Gemini Models", &Window::Week, Some(0.0)));
        assert_eq!(r[1].used, Some(0.75));
        let out = r#"{"status":"SUCCESS","num_turns":0,"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","description":"Models within this group: Gemini 3.8 Flash","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0.9997590780258179,"reset_time":"2026-11-17T18:39:09Z"}]}]}}}"#;
        let (rows, info) = parse_agy_quota_json(out).unwrap();
        assert_eq!(rows[0].window, Window::FiveHour);
        assert!((rows[0].used.unwrap() - 0.000241).abs() < 1e-6);
        assert_eq!(info, vec![Extra::Group("Gemini Models".into(), "Gemini 3.8 Flash".into())]);
        assert!(parse_agy_quota_json("{}").is_none());
    }

    #[test]
    fn reads_codex_journal_latest_event() {
        let home = std::env::temp_dir().join(format!("sr-codex-{}", std::process::id()));
        let day = home.join("sessions/2026/11/16");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("rollout-x.jsonl"),
            "{\"timestamp\":\"2026-11-16T12:00:00Z\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex\",\"primary\":{\"used_percent\":10.0,\"window_minutes\":300,\"resets_at\":1}}}}\n\
             {\"timestamp\":\"2026-11-16T12:05:00Z\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"limit_id\":\"codex\",\"primary\":{\"used_percent\":12.0,\"window_minutes\":300,\"resets_at\":2},\"secondary\":{\"used_percent\":9.0,\"window_minutes\":10080,\"resets_at\":3},\"plan_type\":\"plus\"}}}\n",
        )
        .unwrap();
        let q = codex_journal(&home);
        assert_eq!(q.error, None);
        assert_eq!((q.rows[0].used, &q.rows[1].window), (Some(0.12), &Window::Week));
        assert_eq!(q.extra, vec![Extra::Plan("plus".into())]);
        assert_eq!(q.observed_at, parse_rfc3339("2026-11-16T12:05:00Z").unwrap());
        std::fs::remove_dir_all(&home).unwrap();
        assert!(codex_journal(&home).error.is_some());
    }

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-11-16T14:50:00Z"), Some(1794840600));
        assert_eq!(parse_rfc3339("2026-11-16T15:50:00.250+01:00"), Some(1794840600));
        assert_eq!(parse_rfc3339("nope"), None);
    }
}
