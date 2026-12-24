//! `miso dash`: keyboard-driven terminal dashboard with a vim feel, in the style of
//! second-brain's `sb dash` (views 1–5, rounded panels, mode pill footer, `:` palette,
//! `?` help, `T` theme).
//!
//! Views: 1 overview · 2 quotas · 3 models · 4 runs · 5 routing.
//! Data: the router's own records (tasks.json) + quota status scraped from each CLI
//! (see `quotas.rs`). Nothing is estimated.

use crate::quotas::{self, AgentQuota, Extra, SourceKind, Window};
use crate::registry::{AgentKind, CliPaths, Profile};
use crate::selector::Source;
use crate::sessions::{fmt_ts, now, LimitSnapshot, Status, Store, Task};
use crate::theme as th;
use ratatui::crossterm::event::{self, Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

// ======================= aggregation (pure) =======================

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Period {
    Day,
    Week,
    Month,
    All,
}

impl Period {
    fn secs(self) -> Option<u64> {
        match self {
            Period::Day => Some(86_400),
            Period::Week => Some(7 * 86_400),
            Period::Month => Some(30 * 86_400),
            Period::All => None,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Period::Day => "24 h",
            Period::Week => "7 days",
            Period::Month => "30 days",
            Period::All => "all time",
        }
    }
    fn next(self) -> Period {
        match self {
            Period::Day => Period::Week,
            Period::Week => Period::Month,
            Period::Month => Period::All,
            Period::All => Period::Day,
        }
    }
    fn parse(s: &str) -> Option<Period> {
        match s {
            "24h" | "1d" | "1j" | "day" | "jour" => Some(Period::Day),
            "7d" | "7j" | "week" | "semaine" => Some(Period::Week),
            "30d" | "30j" | "month" | "mois" => Some(Period::Month),
            "all" | "tout" => Some(Period::All),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SortKey {
    Runs,
    Cost,
    Tokens,
    Recent,
}

impl SortKey {
    fn label(self) -> &'static str {
        match self {
            SortKey::Runs => "runs",
            SortKey::Cost => "cost",
            SortKey::Tokens => "tokens",
            SortKey::Recent => "recent",
        }
    }
    fn next(self) -> SortKey {
        match self {
            SortKey::Runs => SortKey::Cost,
            SortKey::Cost => SortKey::Tokens,
            SortKey::Tokens => SortKey::Recent,
            SortKey::Recent => SortKey::Runs,
        }
    }
    fn parse(s: &str) -> Option<SortKey> {
        match s {
            "runs" | "exec" => Some(SortKey::Runs),
            "cost" | "coût" | "cout" => Some(SortKey::Cost),
            "tokens" | "tok" => Some(SortKey::Tokens),
            "recent" | "last" => Some(SortKey::Recent),
            _ => None,
        }
    }
}

#[derive(Default, Debug, Clone, PartialEq)]
pub struct ModelRow {
    pub profile: String,
    /// Profile present in the current configuration.
    pub configured: bool,
    pub enabled: bool,
    pub agent: String,
    /// Empty = CLI default.
    pub model: String,
    /// Empty = CLI default.
    pub effort: String,
    pub runs: usize,
    pub finished: usize,
    pub failed: usize,
    pub interrupted: usize,
    pub in_tok: u64,
    pub out_tok: u64,
    /// Sum of reported costs; None if no run of this row reported a cost.
    pub cost: Option<f64>,
    pub total_ms: u64,
    pub last_at: u64,
}

#[derive(Debug, Clone)]
pub struct RecentRun {
    pub at: u64,
    pub project: String,
    pub project_full: String,
    pub task_id: String,
    pub profile: String,
    pub agent: String,
    pub model: String,
    pub kind: String,
    pub status: Status,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub tokens: Option<u64>,
    pub cost: Option<f64>,
    pub session: Option<String>,
    pub source: Source,
    pub reason: String,
    pub error: Option<String>,
    pub blockers: Vec<String>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DecisionRow {
    pub at: u64,
    pub project: String,
    pub task_id: String,
    pub profile: String,
    pub agent: String,
    pub model: String,
    pub effort: String,
    pub source: Source,
    pub reason: String,
    pub called: bool,
    pub sel_tokens: Option<(u64, u64)>,
    pub sel_cost: Option<f64>,
    pub runs: usize,
    pub status: Status,
}

#[derive(Default, Debug)]
pub struct Summary {
    pub tasks: usize,
    pub runs: usize,
    pub finished: usize,
    pub failed: usize,
    pub interrupted: usize,
    pub in_tok: u64,
    pub out_tok: u64,
    pub cost_known: f64,
    pub runs_without_cost: usize,
    pub total_ms: u64,
    pub manual: usize,
    pub single: usize,
    pub llm: usize,
    pub fallback: usize,
    pub selector_calls: usize,
    pub selector_in: u64,
    pub selector_out: u64,
    pub selector_cost: Option<f64>,
    pub rows: Vec<ModelRow>,
    pub recent: Vec<RecentRun>,
    pub decisions: Vec<DecisionRow>,
}

fn basename(p: &str) -> String {
    Path::new(p).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string())
}

/// Pure aggregation over the stored tasks. Configured profiles without runs
/// in the period are listed too (0 runs), so every model is visible.
pub fn summarize(tasks: &[Task], configured: &[Profile], project: Option<&str>, since: Option<u64>) -> Summary {
    let mut s = Summary::default();
    let mut rows: BTreeMap<(String, String), ModelRow> = BTreeMap::new();
    let in_period = |ts: u64| since.is_none_or(|x| ts >= x);
    for t in tasks.iter().filter(|t| project.is_none_or(|p| t.project == p)) {
        if in_period(t.created_at) {
            s.tasks += 1;
            match t.decision.source {
                Source::Manual => s.manual += 1,
                Source::SingleCandidate | Source::Continue | Source::Rule | Source::Quota => s.single += 1,
                Source::Llm => s.llm += 1,
                Source::Fallback(_) => s.fallback += 1,
            }
            if t.decision.selector_called {
                s.selector_calls += 1;
            }
            if let Some(u) = &t.decision.selector_usage {
                s.selector_in += u.input_tokens;
                s.selector_out += u.output_tokens;
                if let Some(c) = u.cost_usd {
                    s.selector_cost = Some(s.selector_cost.unwrap_or(0.0) + c);
                }
            }
            s.decisions.push(DecisionRow {
                at: t.created_at,
                project: basename(&t.project),
                task_id: t.id.clone(),
                profile: t.profile.id.clone(),
                agent: t.profile.agent.to_string(),
                model: t.runs.iter().rev().find_map(|r| r.model.clone()).or_else(|| t.profile.model.clone()).unwrap_or_default(),
                effort: t.profile.effort.clone().unwrap_or_default(),
                source: t.decision.source.clone(),
                reason: t.decision.reason.clone(),
                called: t.decision.selector_called,
                sel_tokens: t.decision.selector_usage.as_ref().map(|u| (u.input_tokens, u.output_tokens)),
                sel_cost: t.decision.selector_usage.as_ref().and_then(|u| u.cost_usd),
                runs: t.runs.len(),
                status: t.status,
            });
        }
        for r in t.runs.iter().filter(|r| in_period(r.started_at)) {
            let model = r.model.clone().or_else(|| t.profile.model.clone()).unwrap_or_default();
            let effort = t.profile.effort.clone().unwrap_or_default();
            let row = rows.entry((t.profile.id.clone(), model.clone())).or_insert_with(|| ModelRow {
                profile: t.profile.id.clone(),
                configured: configured.iter().any(|p| p.id == t.profile.id),
                enabled: true,
                agent: t.profile.agent.to_string(),
                model: model.clone(),
                effort,
                ..Default::default()
            });
            row.runs += 1;
            s.runs += 1;
            match r.status {
                Status::Finished | Status::Suspect => {
                    row.finished += 1;
                    s.finished += 1
                }
                Status::Failed => {
                    row.failed += 1;
                    s.failed += 1
                }
                Status::Interrupted => {
                    row.interrupted += 1;
                    s.interrupted += 1
                }
                _ => {}
            }
            let (i, o) = (r.usage.input_tokens.unwrap_or(0), r.usage.output_tokens.unwrap_or(0));
            row.in_tok += i;
            row.out_tok += o;
            s.in_tok += i;
            s.out_tok += o;
            match r.usage.cost_usd {
                Some(c) => {
                    row.cost = Some(row.cost.unwrap_or(0.0) + c);
                    s.cost_known += c;
                }
                None => s.runs_without_cost += 1,
            }
            row.total_ms += r.duration_ms;
            s.total_ms += r.duration_ms;
            row.last_at = row.last_at.max(r.started_at);
            s.recent.push(RecentRun {
                at: r.started_at,
                project: basename(&t.project),
                project_full: t.project.clone(),
                task_id: t.id.clone(),
                profile: t.profile.id.clone(),
                agent: t.profile.agent.to_string(),
                model,
                kind: r.kind.clone(),
                status: r.status,
                exit_code: r.exit_code,
                duration_ms: r.duration_ms,
                tokens: match (r.usage.input_tokens, r.usage.output_tokens) {
                    (None, None) => None,
                    (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
                },
                cost: r.usage.cost_usd,
                session: t.native_session_id.clone(),
                source: t.decision.source.clone(),
                reason: t.decision.reason.clone(),
                error: r.error.clone(),
                blockers: r.blockers.clone(),
                summary: r.summary.clone(),
            });
        }
    }
    s.rows = rows.into_values().collect();
    for p in configured {
        if let Some(r) = s.rows.iter_mut().find(|r| r.profile == p.id) {
            r.enabled = p.enabled;
        } else {
            s.rows.push(ModelRow {
                profile: p.id.clone(),
                configured: true,
                enabled: p.enabled,
                agent: p.agent.to_string(),
                model: p.model.clone().unwrap_or_default(),
                effort: p.effort.clone().unwrap_or_default(),
                ..Default::default()
            });
        }
    }
    s.rows.sort_by(|a, b| b.runs.cmp(&a.runs).then(b.last_at.cmp(&a.last_at)).then(a.profile.cmp(&b.profile)));
    s.recent.sort_by_key(|a| std::cmp::Reverse(a.at));
    s.decisions.sort_by_key(|a| std::cmp::Reverse(a.at));
    s
}

fn sort_rows(rows: &mut [ModelRow], key: SortKey) {
    match key {
        SortKey::Runs => {}
        SortKey::Cost => rows.sort_by(|a, b| b.cost.unwrap_or(-1.0).total_cmp(&a.cost.unwrap_or(-1.0))),
        SortKey::Tokens => rows.sort_by_key(|a| std::cmp::Reverse(a.in_tok + a.out_tok)),
        SortKey::Recent => rows.sort_by_key(|a| std::cmp::Reverse(a.last_at)),
    }
}

// ======================= labels & formatting =======================

pub fn num(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

pub fn dur(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs} s"),
        60..=3599 => format!("{} min", secs / 60),
        3600..=86_399 => format!("{} h {:02}", secs / 3600, secs % 3600 / 60),
        _ => format!("{} d {} h", secs / 86_400, secs % 86_400 / 3600),
    }
}

fn ago(ts: u64, now: u64) -> String {
    if ts == 0 {
        return "—".into();
    }
    format!("{} ago", dur(now.saturating_sub(ts)))
}

fn money(c: Option<f64>) -> String {
    c.map(|c| format!("{c:.4} $")).unwrap_or_else(|| "unknown".into())
}

fn model_label(m: &str) -> String {
    if m.is_empty() {
        "(CLI default)".into()
    } else {
        m.into()
    }
}

fn effort_label(e: &str) -> String {
    if e.is_empty() {
        "default".into()
    } else {
        e.into()
    }
}

fn window_label(w: &Window) -> String {
    match w {
        Window::Session => "session (5 h)".into(),
        Window::FiveHour => "5 h".into(),
        Window::Day => "24 h".into(),
        Window::Week => "7 days".into(),
        Window::Other(s) => s.clone(),
    }
}

fn scope_label(s: &str) -> String {
    match s {
        "all models" => "all models".into(),
        s => s.into(),
    }
}

fn source_label(k: SourceKind) -> String {
    match k {
        SourceKind::ClaudeUsage => format!("claude -p /usage · {}", "live, no model turn"),
        SourceKind::ClaudeEvents => "last rate_limit_event seen by miso".into(),
        SourceKind::AgyQuota => format!("agy -p /quota · {}", "live, no agent turn"),
        SourceKind::CodexJournal => "local journal ~/.codex/sessions".into(),
        SourceKind::CodexAppServer => "codex app-server · live, no model turn".into(),
    }
}

fn extra_label(e: &Extra) -> String {
    match e {
        Extra::Subscription => "subscription (no API billing)".into(),
        Extra::Credits(c) => format!("credits: {}", c),
        Extra::Plan(p) => format!("{} plan", p),
        Extra::LimitReached(r) => format!("LIMIT REACHED: {}", r),
        Extra::Group(g, m) => format!("{g}: {m}"),
        Extra::ResetCredits(n) => format!("{n} full reset credit(s) available"),
    }
}

/// Older history stored some fixed routing reasons in French: show them in English.
fn reason_label(r: &str) -> String {
    match r {
        "configuration demandée explicitement" => "explicitly requested configuration",
        "seule configuration admissible" => "only admissible configuration",
        "sélecteur LLM non configuré ou clé API absente" => "LLM selector not configured or API key missing",
        _ => return r.into(),
    }
    .into()
}

fn source_short(s: &Source) -> &'static str {
    match s {
        Source::Manual => "manual",
        Source::SingleCandidate => "single",
        Source::Continue => "continued",
        Source::Rule => "rule",
        Source::Quota => "quota",
        Source::Llm => "selector",
        Source::Fallback(_) => "reference",
    }
}

fn source_long(s: &Source) -> String {
    match s {
        Source::Manual => "manual choice (no selector call)".into(),
        Source::SingleCandidate => "single admissible candidate".into(),
        Source::Continue => "same configuration as the previous message".into(),
        Source::Rule => "configured rule (no selector call)".into(),
        Source::Quota => "quota dominance (no selector call)".into(),
        Source::Llm => "LLM selector (1 call)".into(),
        Source::Fallback(_) => "reference configuration (fallback)".into(),
    }
}

fn status_style(s: Status) -> Style {
    Style::new().fg(match s {
        Status::Finished => th::ok(),
        Status::Failed => th::due(),
        Status::Interrupted | Status::Suspect => th::warn(),
        _ => th::accent(),
    })
}

fn profile_label(r: &ModelRow) -> String {
    if r.profile.starts_with("manual:") {
        "(manual)".into()
    } else if !r.configured {
        format!("{} (not in config)", r.profile)
    } else if !r.enabled {
        format!("{} (disabled)", r.profile)
    } else {
        r.profile.clone()
    }
}

/// Bar of the REMAINING share (like `/status` in codex and `/quota` in agy).
fn remaining_bar(used: f64, width: usize) -> Vec<Span<'static>> {
    let rem = (1.0 - used).clamp(0.0, 1.0);
    let filled = (rem * width as f64).round() as usize;
    let color = if rem > 0.4 {
        th::ok()
    } else if rem > 0.15 {
        th::warn()
    } else {
        th::due()
    };
    vec![
        Span::styled("█".repeat(filled), Style::new().fg(color)),
        Span::styled("░".repeat(width.saturating_sub(filled)), Style::new().fg(th::faint())),
        Span::styled(format!(" {:>6.2} % left", rem * 100.0), Style::new().fg(color).add_modifier(Modifier::BOLD)),
    ]
}

fn reset_label(r: &quotas::QuotaRow, now: u64) -> String {
    if r.used.is_some_and(|u| u <= 0.0) {
        return "quota available".into();
    }
    match (r.resets_at, &r.reset_text) {
        (Some(t), _) if t > now => format!("resets in {} ({} UTC)", dur(t - now), &fmt_ts(t)[5..16]),
        (Some(_), _) => "window reset since measured".into(),
        (None, Some(t)) => format!("resets {}", t),
        (None, None) => String::new(),
    }
}

// ======================= app state =======================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum View {
    Overview,
    Quotas,
    Models,
    Runs,
    Routing,
}

const VIEWS: [View; 5] = [View::Overview, View::Quotas, View::Models, View::Runs, View::Routing];

impl View {
    fn label(self) -> &'static str {
        match self {
            View::Overview => "overview",
            View::Quotas => "quotas",
            View::Models => "models",
            View::Runs => "runs",
            View::Routing => "routing",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Panel {
    Quotas,
    Models,
    Runs,
    Card(usize),
    Decisions,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Mode {
    Normal,
    Command(String),
    Search(String),
}

pub struct Pager {
    pub title: String,
    pub lines: Vec<Line<'static>>,
    pub scroll: usize,
}

pub struct ThemePicker {
    /// 0 = follow second-brain, i+1 = themes()[i]
    pub sel: usize,
    original: usize,
    original_follow: bool,
}

pub struct App {
    pub view: View,
    pub focus: Panel,
    pub cursor: HashMap<Panel, usize>,
    pub period: Period,
    pub all_projects: bool,
    pub project: String,
    pub tasks: Vec<Task>,
    pub limits: Vec<LimitSnapshot>,
    pub profiles: Vec<Profile>,
    pub error: Option<String>,
    pub mode: Mode,
    pub search: Option<String>,
    pub status: Option<(String, bool)>,
    pending: Option<char>,
    pub help: bool,
    pub pager: Option<Pager>,
    pub theme_picker: Option<ThemePicker>,
    pub follow_sb: bool,
    pub sort: SortKey,
    pub live: bool,
    pub quotas: Vec<AgentQuota>,
    pub loading: usize,
    pub quit: bool,
    page: usize,
    cli: CliPaths,
    rx: Option<mpsc::Receiver<AgentQuota>>,
    live_at: Option<Instant>,
    history: Vec<String>,
    hist_pos: Option<usize>,
    palette: usize,
    last_cmd: Option<String>,
    settings: Option<PathBuf>,
    started: Instant,
}

/// Palette entries: (command, args, description).
const COMMANDS: &[(&str, &str, &str)] = &[
    ("q", "", "quit"),
    ("refresh", "", "reload everything, quotas included"),
    ("sync", "", "re-query quotas (claude, agy), re-read codex"),
    ("view", "1-5", "switch view"),
    ("period", "24h|7d|30d|all", "time window"),
    ("project", "", "current project only"),
    ("all", "", "all projects"),
    ("sort", "runs|cost|tokens|recent", "sort models"),
    ("theme", "<name>|follow", "theme (also T)"),
    ("live", "on|off", "live quota queries"),
    ("noh", "", "clear search highlight"),
    ("help", "", "help (also ?)"),
];

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Settings {
    /// theme name, or "follow" (second-brain's theme)
    theme: Option<String>,
    /// vim keys in `miso`'s input box (default on)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vim: Option<bool>,
    /// `miso`'s companion next to the input box (default on) and its name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    companion: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    companion_name: Option<String>,
    /// sprout (archived pets: wisp, penguin, slime, hop → sprout)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    companion_pet: Option<String>,
    /// items of `miso`'s status line, in order (`/statusline`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    statusline: Option<Vec<String>>,
    /// Miso's verb on `miso`'s working line (default on)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spinner: Option<bool>,
    /// `miso`: every tool call in full instead of one summary line per group (default off)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tools_full: Option<bool>,
}

fn apply_theme_setting(follow: bool, name: Option<&str>) {
    let i = if follow { th::second_brain() } else { name.and_then(th::by_name) };
    th::set(i.or_else(|| th::by_name("github-dark")).unwrap_or(0));
}

impl App {
    pub fn new(project: String, profiles: Vec<Profile>, cli: CliPaths, live: bool, settings: Option<PathBuf>) -> App {
        let st: Settings =
            settings.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let follow_sb = st.theme.as_deref().is_none_or(|t| t == "follow");
        if settings.is_some() {
            apply_theme_setting(follow_sb, st.theme.as_deref());
        }
        let mut a = App {
            view: View::Overview,
            focus: Panel::Runs,
            cursor: HashMap::new(),
            period: Period::Week,
            all_projects: true,
            project,
            tasks: vec![],
            limits: vec![],
            profiles,
            error: None,
            mode: Mode::Normal,
            search: None,
            status: None,
            pending: None,
            help: false,
            pager: None,
            theme_picker: None,
            follow_sb,
            sort: SortKey::Runs,
            live,
            quotas: vec![],
            loading: 0,
            quit: false,
            page: 10,
            cli,
            rx: None,
            live_at: None,
            history: vec![],
            hist_pos: None,
            palette: 0,
            last_cmd: None,
            settings,
            started: Instant::now(),
        };
        a.reload();
        a.reload_codex();
        a
    }

    fn save_settings(&self) {
        let Some(p) = &self.settings else { return };
        // keep the other settings (e.g. `miso`'s vim mode)
        let mut st: Settings = std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        st.theme = Some(if self.follow_sb { "follow".into() } else { th::current().name.to_string() });
        if let Ok(s) = serde_json::to_string_pretty(&st) {
            let _ = std::fs::write(p, s);
        }
    }

    pub fn reload(&mut self) {
        match Store::open(&crate::sessions::default_dir()) {
            Ok(s) => {
                self.tasks = s.tasks().to_vec();
                self.limits = s.limits().to_vec();
                self.error = s.warning.clone();
            }
            Err(e) => self.error = Some(e),
        }
        if !self.quotas.iter().any(|q| q.agent == "claude") {
            if let Some(q) = quotas::claude_from_snapshots(&self.limits) {
                self.set_quota(q);
            }
        }
    }

    /// Journal reading between live queries; a recent live reading is kept.
    fn reload_codex(&mut self) {
        let live = self.quotas.iter().any(|q| {
            q.agent == "codex" && q.source == SourceKind::CodexAppServer && crate::sessions::now().saturating_sub(q.observed_at) < 300
        });
        if !live {
            self.set_quota(quotas::codex_journal(&quotas::codex_home()));
        }
    }

    fn set_quota(&mut self, mut q: AgentQuota) {
        if q.agent == "claude" {
            if q.rows.is_empty() {
                // live query failed: keep the last snapshot seen by `miso`, flag the error
                if let Some(mut snap) = quotas::claude_from_snapshots(&self.limits) {
                    snap.error = q.error.take();
                    q = snap;
                }
            } else {
                quotas::merge_claude_snapshots(&mut q, &self.limits);
            }
        }
        let order = |a: &str| ["claude", "codex", "antigravity"].iter().position(|x| *x == a).unwrap_or(9);
        self.quotas.retain(|x| x.agent != q.agent);
        self.quotas.push(q);
        self.quotas.sort_by_key(|x| order(&x.agent));
    }

    /// Query `claude -p /usage`, `codex app-server` and `agy -p /quota` in the background.
    pub fn refresh_live(&mut self) {
        self.reload_codex();
        if !self.live || self.loading > 0 {
            return;
        }
        type Fetch = fn(&Path) -> AgentQuota;
        let jobs: [(AgentKind, Fetch); 3] =
            [(AgentKind::Claude, quotas::claude_live), (AgentKind::Codex, quotas::codex_live), (AgentKind::Antigravity, quotas::agy_live)];
        let (tx, rx) = mpsc::channel();
        for (kind, f) in jobs {
            let Some(exe) = crate::registry::resolve_exe(self.cli.for_agent(kind)) else { continue };
            let tx = tx.clone();
            self.loading += 1;
            std::thread::spawn(move || {
                let _ = tx.send(f(&exe));
            });
        }
        self.rx = Some(rx);
        self.live_at = Some(Instant::now());
    }

    /// Blocking variant for `--once`.
    pub fn refresh_live_blocking(&mut self) {
        self.refresh_live();
        while self.loading > 0 {
            match self.rx.as_ref().map(|r| r.recv_timeout(Duration::from_secs(60))) {
                Some(Ok(q)) => {
                    self.loading -= 1;
                    self.set_quota(q);
                }
                _ => break,
            }
        }
        self.loading = 0;
    }

    fn poll_live(&mut self) {
        let mut got = vec![];
        if let Some(rx) = &self.rx {
            while let Ok(q) = rx.try_recv() {
                got.push(q);
            }
        }
        for q in got {
            self.loading = self.loading.saturating_sub(1);
            self.set_quota(q);
            if self.loading == 0 {
                self.ok("quotas updated");
            }
        }
    }

    pub fn summary(&self) -> Summary {
        let since = self.period.secs().map(|p| now().saturating_sub(p));
        let mut s = summarize(&self.tasks, &self.profiles, (!self.all_projects).then_some(self.project.as_str()), since);
        sort_rows(&mut s.rows, self.sort);
        s
    }

    fn panels(&self) -> Vec<Panel> {
        match self.view {
            View::Overview => vec![Panel::Quotas, Panel::Models, Panel::Runs],
            View::Quotas => (0..self.quotas.len().max(1)).map(Panel::Card).collect(),
            View::Models => vec![Panel::Models],
            View::Runs => vec![Panel::Runs],
            View::Routing => vec![Panel::Decisions],
        }
    }

    pub fn set_view(&mut self, v: View) {
        self.view = v;
        let p = self.panels();
        if !p.contains(&self.focus) {
            self.focus = if v == View::Quotas { p[0] } else { *p.last().unwrap_or(&Panel::Runs) };
        }
    }

    fn cycle_panel(&mut self, delta: isize) {
        let p = self.panels();
        let i = p.iter().position(|x| *x == self.focus).unwrap_or(0) as isize;
        self.focus = p[(i + delta).rem_euclid(p.len() as isize) as usize];
    }

    fn cur(&self) -> usize {
        self.cursor.get(&self.focus).copied().unwrap_or(0)
    }

    /// Searchable text of each line of a panel.
    fn texts(&self, panel: Panel, s: &Summary) -> Vec<String> {
        match panel {
            Panel::Quotas => self.quota_lines(true).into_iter().map(|l| l.text).collect(),
            Panel::Card(i) => self
                .quotas
                .get(i)
                .map(|q| q.rows.iter().map(|r| format!("{} {} {}", q.agent, r.scope, window_label(&r.window))).collect())
                .unwrap_or_default(),
            Panel::Models => s.rows.iter().map(|r| format!("{} {} {} {}", r.profile, r.agent, r.model, r.effort)).collect(),
            Panel::Runs => s
                .recent
                .iter()
                .map(|r| {
                    format!(
                        "{} {} {} {} {} {}",
                        r.project,
                        r.agent,
                        r.model,
                        r.status,
                        r.kind,
                        r.error.clone().or(r.summary.clone()).unwrap_or_default()
                    )
                })
                .collect(),
            Panel::Decisions => s
                .decisions
                .iter()
                .map(|d| format!("{} {} {} {} {}", d.project, d.profile, d.model, source_short(&d.source), d.reason))
                .collect(),
        }
    }

    fn ok(&mut self, m: impl Into<String>) {
        self.status = Some((m.into(), false));
    }
    fn err(&mut self, m: impl Into<String>) {
        self.status = Some((m.into(), true));
    }

    fn move_to(&mut self, pos: isize, len: usize) {
        let v = if len == 0 { 0 } else { pos.clamp(0, len as isize - 1) as usize };
        self.cursor.insert(self.focus, v);
    }

    fn reset_cursors(&mut self) {
        self.cursor.retain(|k, _| matches!(k, Panel::Quotas | Panel::Card(_)));
    }

    fn search_jump(&mut self, forward: bool, skip_current: bool) {
        let Some(pat) = self.search.clone() else {
            self.err("E35: No previous regular expression");
            return;
        };
        let s = self.summary();
        let texts = self.texts(self.focus, &s);
        let n = texts.len();
        let pl = pat.to_lowercase();
        if n > 0 {
            let cur = self.cur().min(n - 1);
            for k in (if skip_current { 1 } else { 0 })..=n {
                let i = if forward { (cur + k) % n } else { (cur + n * 2 - k) % n };
                if texts[i].to_lowercase().contains(&pl) {
                    let wrapped = (forward && i < cur) || (!forward && i > cur);
                    self.cursor.insert(self.focus, i);
                    if wrapped {
                        self.ok("search hit BOTTOM, continuing at TOP");
                    } else {
                        self.ok(format!("/{pat}"));
                    }
                    return;
                }
            }
        }
        self.err(format!("E486: Pattern not found: {}", pat));
    }

    fn palette_matches(&self, buf: &str) -> Vec<(&'static str, &'static str, &'static str)> {
        let word = buf.split_whitespace().next().unwrap_or("");
        COMMANDS.iter().filter(|(c, ..)| c.starts_with(word)).map(|(c, a, d)| (*c, *a, *d)).collect()
    }

    fn run_command(&mut self, cmd: &str) {
        let cmd = cmd.trim();
        if cmd.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(cmd) {
            self.history.push(cmd.to_string());
        }
        let (name, arg) = cmd.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((cmd, ""));
        if let Ok(n) = name.parse::<usize>() {
            let s = self.summary();
            let len = self.texts(self.focus, &s).len();
            self.move_to(n as isize - 1, len);
            return;
        }
        if !matches!(name, "q" | "q!" | "qa" | "qa!" | "quit" | "x" | "wq") {
            self.last_cmd = Some(cmd.to_string());
        }
        match name {
            "q" | "q!" | "qa" | "qa!" | "quit" | "x" | "wq" => self.quit = true,
            "e" | "e!" | "refresh" | "reload" => {
                self.reload();
                self.refresh_live();
                self.ok("refreshed");
            }
            "sync" | "S" => self.sync(),
            "view" | "v" => match arg.parse::<usize>().ok().and_then(|i| VIEWS.get(i.wrapping_sub(1))) {
                Some(v) => self.set_view(*v),
                None => self.err("E474: Invalid argument (1-5)"),
            },
            "period" => match Period::parse(arg) {
                Some(p) => {
                    self.period = p;
                    self.reset_cursors();
                }
                None => self.err("E474: Invalid argument (24h | 7d | 30d | all)"),
            },
            "project" => {
                self.all_projects = false;
                self.reset_cursors();
            }
            "all" => {
                self.all_projects = true;
                self.reset_cursors();
            }
            "sort" => match SortKey::parse(arg) {
                Some(k) => self.sort = k,
                None if arg.is_empty() => self.sort = self.sort.next(),
                None => self.err("E474: Invalid argument (runs | cost | tokens | recent)"),
            },
            "theme" | "colorscheme" | "colo" => {
                if arg.is_empty() {
                    self.open_themes();
                } else if arg == "follow" || arg == "suivre" {
                    self.follow_sb = true;
                    apply_theme_setting(true, None);
                    self.save_settings();
                } else if let Some(i) = th::by_name(arg) {
                    self.follow_sb = false;
                    th::set(i);
                    self.save_settings();
                } else {
                    self.err(format!("E185: Cannot find color scheme '{}'", arg));
                }
            }
            "live" => match arg {
                "on" | "" => {
                    self.live = true;
                    self.refresh_live();
                }
                "off" => self.live = false,
                _ => self.err("E474: Invalid argument (on | off)"),
            },
            "noh" | "nohl" | "nohlsearch" => self.search = None,
            "h" | "help" | "aide" => self.help = true,
            other => self.err(format!("E492: Not an editor command: {}", other)),
        }
    }

    fn sync(&mut self) {
        self.refresh_live();
        if self.live {
            self.ok("querying quotas…");
        } else {
            self.ok("codex re-read · live is off (:live on)");
        }
    }

    fn open_themes(&mut self) {
        let cur = th::index();
        self.theme_picker =
            Some(ThemePicker { sel: if self.follow_sb { 0 } else { cur + 1 }, original: cur, original_follow: self.follow_sb });
    }

    fn preview_theme(sel: usize) {
        if sel == 0 {
            apply_theme_setting(true, None);
        } else {
            th::set(sel - 1);
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.help {
            self.help = false;
            return;
        }
        if let Some(p) = &mut self.pager {
            let max = p.lines.len().saturating_sub(1);
            match k.code {
                KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => self.pager = None,
                KeyCode::Char('j') | KeyCode::Down => p.scroll = (p.scroll + 1).min(max),
                KeyCode::Char('k') | KeyCode::Up => p.scroll = p.scroll.saturating_sub(1),
                KeyCode::Char('d') if ctrl => p.scroll = (p.scroll + 10).min(max),
                KeyCode::Char('u') if ctrl => p.scroll = p.scroll.saturating_sub(10),
                KeyCode::Char('g') | KeyCode::Home => p.scroll = 0,
                KeyCode::Char('G') | KeyCode::End => p.scroll = max,
                _ => {}
            }
            return;
        }
        if let Some(tp) = &mut self.theme_picker {
            let n = th::themes().len() + 1;
            match k.code {
                KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => {
                    tp.sel = (tp.sel + 1) % n;
                    App::preview_theme(tp.sel);
                }
                KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => {
                    tp.sel = (tp.sel + n - 1) % n;
                    App::preview_theme(tp.sel);
                }
                KeyCode::Enter => {
                    self.follow_sb = tp.sel == 0;
                    App::preview_theme(tp.sel);
                    self.theme_picker = None;
                    self.save_settings();
                    let msg = format!("theme: {}", th::current().label);
                    self.ok(msg);
                }
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.follow_sb = tp.original_follow;
                    th::set(tp.original);
                    self.theme_picker = None;
                }
                _ => {}
            }
            return;
        }
        if !matches!(self.mode, Mode::Normal) {
            self.line_key(k);
            return;
        }
        self.normal_key(k);
    }

    fn line_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let is_cmd = matches!(self.mode, Mode::Command(_));
        let matches = match &self.mode {
            Mode::Command(b) => self.palette_matches(b),
            _ => vec![],
        };
        let (Mode::Command(buf) | Mode::Search(buf)) = &mut self.mode else { return };
        match k.code {
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Backspace => {
                if buf.pop().is_none() {
                    self.mode = Mode::Normal;
                }
                self.palette = 0;
            }
            KeyCode::Char('u') if ctrl => buf.clear(),
            KeyCode::Char('w') if ctrl => {
                let t = buf.trim_end().rfind(' ').map(|i| i + 1).unwrap_or(0);
                buf.truncate(t);
            }
            KeyCode::Tab | KeyCode::BackTab if is_cmd && !matches.is_empty() => {
                let n = matches.len();
                // first Tab completes the highlighted entry, the next ones cycle
                let already = buf.trim_end() == matches[self.palette.min(n - 1)].0;
                if already {
                    self.palette = if k.code == KeyCode::BackTab { (self.palette + n - 1) % n } else { (self.palette + 1) % n };
                }
                let (c, a, _) = matches[self.palette.min(n - 1)];
                *buf = if a.is_empty() { c.to_string() } else { format!("{c} ") };
            }
            KeyCode::Char('n') | KeyCode::Char('p') if ctrl && !matches.is_empty() => {
                let n = matches.len();
                self.palette = if k.code == KeyCode::Char('n') { (self.palette + 1) % n } else { (self.palette + n - 1) % n };
            }
            KeyCode::Up | KeyCode::Down if is_cmd && !self.history.is_empty() => {
                let n = self.history.len();
                let pos = match (self.hist_pos, k.code) {
                    (None, KeyCode::Up) => Some(n - 1),
                    (Some(p), KeyCode::Up) => Some(p.saturating_sub(1)),
                    (Some(p), KeyCode::Down) if p + 1 < n => Some(p + 1),
                    _ => None,
                };
                self.hist_pos = pos;
                *buf = pos.map(|p| self.history[p].clone()).unwrap_or_default();
            }
            KeyCode::Char(c) => {
                buf.push(c);
                self.palette = 0;
            }
            KeyCode::Enter => {
                let mode = std::mem::replace(&mut self.mode, Mode::Normal);
                self.hist_pos = None;
                self.palette = 0;
                match mode {
                    Mode::Command(c) => self.run_command(&c),
                    Mode::Search(p) => {
                        let p = if p.is_empty() { self.search.clone().unwrap_or_default() } else { p };
                        if !p.is_empty() {
                            self.search = Some(p);
                            self.search_jump(true, true);
                        }
                    }
                    Mode::Normal => {}
                }
            }
            _ => {}
        }
    }

    fn normal_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(p) = self.pending.take() {
            let s = self.summary();
            let len = self.texts(self.focus, &s).len();
            match (p, k.code) {
                ('g', KeyCode::Char('g')) => self.move_to(0, len),
                ('Z', KeyCode::Char('Z' | 'Q')) => self.quit = true,
                ('w', KeyCode::Char('w' | 'j' | 'l') | KeyCode::Down | KeyCode::Right) => self.cycle_panel(1),
                ('w', KeyCode::Char('W' | 'k' | 'h' | 'p') | KeyCode::Up | KeyCode::Left) => self.cycle_panel(-1),
                _ => {}
            }
            return;
        }
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char(c @ '1'..='5') => self.set_view(VIEWS[c as usize - '1' as usize]),
            KeyCode::Char(':') => {
                self.mode = Mode::Command(String::new());
                self.hist_pos = None;
                self.palette = 0;
            }
            KeyCode::Char('/') => self.mode = Mode::Search(String::new()),
            KeyCode::Char('?') | KeyCode::F(1) => self.help = true,
            KeyCode::Char('T') => self.open_themes(),
            KeyCode::Char('S') | KeyCode::Char('R') => self.sync(),
            KeyCode::Char('r') if !ctrl => {
                self.reload();
                self.reload_codex();
                self.ok("refreshed");
            }
            KeyCode::Char('t') => {
                self.period = self.period.next();
                self.reset_cursors();
                let m = format!("period: {}", self.period.label());
                self.ok(m);
            }
            KeyCode::Char('p') => {
                self.all_projects = !self.all_projects;
                self.reset_cursors();
                let m = if self.all_projects { "all projects".to_string() } else { format!("project: {}", basename(&self.project)) };
                self.ok(m);
            }
            KeyCode::Char('s') => {
                self.sort = self.sort.next();
                let m = format!("sort: {}", self.sort.label());
                self.ok(m);
            }
            KeyCode::Char('.') => match self.last_cmd.clone() {
                Some(c) => self.run_command(&c),
                None => self.err("no command to repeat"),
            },
            KeyCode::Char('n') => self.search_jump(true, true),
            KeyCode::Char('N') => self.search_jump(false, true),
            KeyCode::Tab => self.cycle_panel(1),
            KeyCode::BackTab => self.cycle_panel(-1),
            KeyCode::Char('w') if ctrl => self.pending = Some('w'),
            KeyCode::Char('Z') => self.pending = Some('Z'),
            KeyCode::Enter => self.open_detail(),
            KeyCode::Esc => {
                self.status = None;
                self.search = None;
            }
            _ => self.move_key(k, ctrl),
        }
    }

    fn move_key(&mut self, k: KeyEvent, ctrl: bool) {
        let s = self.summary();
        let len = self.texts(self.focus, &s).len();
        let cur = self.cur() as isize;
        let half = (self.page / 2).max(1) as isize;
        match k.code {
            KeyCode::Char('j') | KeyCode::Down => self.move_to(cur + 1, len),
            KeyCode::Char('k') | KeyCode::Up => self.move_to(cur - 1, len),
            KeyCode::Char('l') | KeyCode::Right if self.view == View::Quotas => self.cycle_panel(1),
            KeyCode::Char('h') | KeyCode::Left if self.view == View::Quotas => self.cycle_panel(-1),
            KeyCode::Char('d') if ctrl => self.move_to(cur + half, len),
            KeyCode::Char('u') if ctrl => self.move_to(cur - half, len),
            KeyCode::Char('f') if ctrl => self.move_to(cur + self.page as isize, len),
            KeyCode::Char('b') if ctrl => self.move_to(cur - self.page as isize, len),
            KeyCode::PageDown => self.move_to(cur + self.page as isize, len),
            KeyCode::PageUp => self.move_to(cur - self.page as isize, len),
            KeyCode::Char('G') | KeyCode::End => self.move_to(len as isize - 1, len),
            KeyCode::Home => self.move_to(0, len),
            KeyCode::Char('g') => self.pending = Some('g'),
            _ => {}
        }
    }

    fn quota_detail(&self, q: &AgentQuota) -> Pager {
        let mut l = vec![
            kv("Agent", q.agent.clone()),
            kv("Source", source_label(q.source)),
            kv("Measured", if q.observed_at > 0 { fmt_ts(q.observed_at) } else { "—".into() }),
        ];
        if let Some(e) = &q.error {
            l.push(kvc("Error", e.clone(), th::due()));
        }
        l.push(Line::from(""));
        for r in &q.rows {
            l.push(kv(
                format!("{} {}", scope_label(&r.scope), window_label(&r.window)).trim(),
                format!(
                    "{} · {}",
                    r.used.map(|u| format!("{:.2} % left", (1.0 - u) * 100.0)).unwrap_or("?".into()),
                    r.resets_at.map(fmt_ts).or(r.reset_text.clone()).unwrap_or("reset unknown".into())
                ),
            ));
        }
        for e in &q.extra {
            l.push(Line::from(Span::styled(extra_label(e), Style::new().fg(th::muted()))));
        }
        Pager { title: format!("quotas {}", q.agent), lines: l, scroll: 0 }
    }

    fn open_detail(&mut self) {
        let s = self.summary();
        let cur = self.cur();
        let pager = match self.focus {
            Panel::Runs => s.recent.get(cur).map(|r| {
                let mut l = vec![
                    kv("Task", r.task_id.clone()),
                    kv("Project", r.project_full.clone()),
                    kv("Profile", r.profile.clone()),
                    kv("Agent / model", format!("{} / {}", r.agent, model_label(&r.model))),
                    kv("Type", r.kind.clone()),
                    kv("Started", fmt_ts(r.at)),
                    kv("Duration", dur(r.duration_ms / 1000)),
                    kvc("Status", r.status.to_string(), status_style(r.status).fg.unwrap_or(th::text())),
                    kv("Exit code", r.exit_code.map(|c| c.to_string()).unwrap_or("—".into())),
                    kv("Tokens", r.tokens.map(num).unwrap_or("unknown".into())),
                    kv("Cost", money(r.cost)),
                    kv("Native session", r.session.clone().unwrap_or("(none)".into())),
                ];
                if let (Some(sid), Some(kind)) = (&r.session, AgentKind::parse(&r.agent)) {
                    l.push(kv(
                        "Resume interactively",
                        crate::adapters::for_agent(kind).interactive_resume_hint(self.cli.for_agent(kind), sid),
                    ));
                }
                l.push(kv("Routing", format!("{} — {}", source_long(&r.source), reason_label(&r.reason))));
                if let Some(e) = &r.error {
                    l.push(kvc("Error", e.clone(), th::due()));
                }
                for b in &r.blockers {
                    l.push(kvc("Blocked", b.clone(), th::warn()));
                }
                l.push(Line::from(""));
                l.push(Line::from(Span::styled("Last message", Style::new().fg(th::accent()))));
                for line in r.summary.clone().unwrap_or("(none)".into()).lines() {
                    l.push(Line::from(Span::styled(line.to_string(), Style::new().fg(th::text()))));
                }
                l.push(Line::from(""));
                l.push(Line::from(Span::styled("Technical end only: does not prove the task was done.", Style::new().fg(th::faint()))));
                Pager { title: format!("run {}", r.task_id), lines: l, scroll: 0 }
            }),
            Panel::Models => s.rows.get(cur).map(|r| {
                let in_cfg = match (r.configured, r.enabled) {
                    (true, true) => "yes",
                    (true, false) => "yes (disabled)",
                    _ => "no",
                };
                let mut l = vec![
                    kv("Profile", r.profile.clone()),
                    kv("Agent", r.agent.clone()),
                    kv("Model", model_label(&r.model)),
                    kv("Effort", effort_label(&r.effort)),
                    kv("In config", in_cfg.into()),
                    kv("Runs", format!("{}  ({} ✓  {} ✗  {} ■)", r.runs, r.finished, r.failed, r.interrupted)),
                    kv("Tokens", format!("{} in / {} out", num(r.in_tok), num(r.out_tok))),
                    kv("Reported cost", money(r.cost)),
                    kv("Average duration", if r.runs > 0 { dur(r.total_ms / 1000 / r.runs as u64) } else { "—".into() }),
                    kv("Last used", if r.last_at > 0 { fmt_ts(r.last_at) } else { "—".into() }),
                ];
                if let Some(p) = self.profiles.iter().find(|p| p.id == r.profile) {
                    l.push(kv("Declared", if p.strengths.is_empty() { "unknown".into() } else { p.strengths.join(", ") }));
                    l.push(kv("Cost estimate", p.cost_tier.clone().unwrap_or("unknown".into())));
                    if !p.extra_args.is_empty() {
                        l.push(kv("extra_args", p.extra_args.join(" ")));
                    }
                }
                Pager { title: format!("model {}", model_label(&r.model)), lines: l, scroll: 0 }
            }),
            Panel::Quotas => {
                let ql = self.quota_lines(false);
                ql.get(cur).and_then(|l| self.quotas.get(l.agent)).map(|q| self.quota_detail(q))
            }
            Panel::Card(i) => self.quotas.get(i).map(|q| self.quota_detail(q)),
            Panel::Decisions => s.decisions.get(cur).map(|d| {
                let mut l = vec![
                    kv("Task", d.task_id.clone()),
                    kv("Created", fmt_ts(d.at)),
                    kv("Project", d.project.clone()),
                    kv("Profile", d.profile.clone()),
                    kv("Configuration", format!("{} / {} / {}", d.agent, model_label(&d.model), effort_label(&d.effort))),
                    kv("Source", source_long(&d.source)),
                    kv("Reason", reason_label(&d.reason)),
                    kv("Selector called", if d.called { "yes" } else { "no" }.into()),
                ];
                if let Some((i, o)) = d.sel_tokens {
                    l.push(kv("Selector tokens", format!("{i} / {o}")));
                }
                if d.called {
                    l.push(kv("Selector cost", money(d.sel_cost)));
                }
                l.push(kv("Runs", d.runs.to_string()));
                l.push(kvc("Status", d.status.to_string(), status_style(d.status).fg.unwrap_or(th::text())));
                Pager { title: format!("decision {}", d.task_id), lines: l, scroll: 0 }
            }),
        };
        match pager {
            Some(p) => self.pager = Some(p),
            None => self.err("nothing to show here"),
        }
    }

    /// Compact quota lines (overview panel).
    fn quota_lines(&self, include_loading: bool) -> Vec<QLine> {
        let now = now();
        let mut out = vec![];
        for (i, q) in self.quotas.iter().enumerate() {
            let mut head = vec![
                Span::styled(format!("{:<12}", q.agent), Style::new().fg(th::agent(&q.agent)).add_modifier(Modifier::BOLD)),
                Span::styled(source_label(q.source), Style::new().fg(th::faint())),
            ];
            if q.observed_at > 0 {
                head.push(Span::styled(format!(" · {}", ago(q.observed_at, now)), Style::new().fg(th::faint())));
            }
            if let Some(e) = &q.error {
                head.push(Span::styled(format!("  ! {e}"), Style::new().fg(th::warn())));
            }
            out.push(QLine { text: format!("{} {}", q.agent, q.error.clone().unwrap_or_default()), line: Line::from(head), agent: i });
            for r in &q.rows {
                let mut sp = vec![
                    Span::styled(format!("  {:<22}", scope_label(&r.scope)), Style::new().fg(th::muted())),
                    Span::styled(format!("{:<14}", window_label(&r.window)), Style::new().fg(th::text()).add_modifier(Modifier::BOLD)),
                ];
                match r.used {
                    Some(u) => sp.extend(remaining_bar(u, 20)),
                    None => sp.push(Span::styled("usage not reported", Style::new().fg(th::faint()))),
                }
                sp.push(Span::styled(format!("   {}", reset_label(r, now)), Style::new().fg(th::muted())));
                out.push(QLine { text: format!("{} {} {}", q.agent, r.scope, window_label(&r.window)), line: Line::from(sp), agent: i });
            }
            let extras: Vec<String> = q.extra.iter().filter(|e| !matches!(e, Extra::Group(..))).map(extra_label).collect();
            if !extras.is_empty() {
                out.push(QLine {
                    text: format!("{} {}", q.agent, extras.join(" ")),
                    line: Line::from(Span::styled(format!("  {}", extras.join(" · ")), Style::new().fg(th::faint()))),
                    agent: i,
                });
            }
        }
        if include_loading && self.loading > 0 && self.quotas.len() < 3 {
            out.push(QLine {
                text: String::new(),
                line: Line::from(Span::styled("  … querying the CLIs", Style::new().fg(th::faint()))),
                agent: usize::MAX,
            });
        }
        out
    }
}

struct QLine {
    line: Line<'static>,
    text: String,
    agent: usize,
}

fn kv(k: &str, v: String) -> Line<'static> {
    Line::from(vec![Span::styled(format!("{k:<22}"), Style::new().fg(th::muted())), Span::styled(v, Style::new().fg(th::text()))])
}

fn kvc(k: &str, v: String, c: ratatui::style::Color) -> Line<'static> {
    Line::from(vec![Span::styled(format!("{k:<22}"), Style::new().fg(th::muted())), Span::styled(v, Style::new().fg(c))])
}

// ======================= drawing =======================

fn panel(title: String, focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(if focused { th::accent() } else { th::faint() }))
        .style(Style::new().bg(th::bg()).fg(th::text()))
        .title(Span::styled(
            format!(" {title} "),
            if focused { Style::new().fg(th::accent()).add_modifier(Modifier::BOLD) } else { Style::new().fg(th::muted()) },
        ))
}

fn sel_style() -> Style {
    Style::new().bg(th::sel()).add_modifier(Modifier::BOLD)
}

fn hit_style() -> Style {
    Style::new().fg(th::warn()).add_modifier(Modifier::BOLD)
}

fn header_style() -> Style {
    Style::new().fg(th::muted()).add_modifier(Modifier::BOLD)
}

fn matches_search(app: &App, text: &str) -> bool {
    app.search.as_ref().is_some_and(|p| text.to_lowercase().contains(&p.to_lowercase()))
}

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn draw(f: &mut Frame, app: &mut App) {
    f.render_widget(Block::new().style(Style::new().bg(th::bg()).fg(th::text())), f.area());
    let [head, body, foot] = Layout::vertical([Constraint::Length(1), Constraint::Min(4), Constraint::Length(1)]).areas(f.area());
    let s = app.summary();
    draw_header(f, app, head);
    match app.view {
        View::Overview => draw_overview(f, app, &s, body),
        View::Quotas => draw_quota_cards(f, app, body),
        View::Models => draw_models(f, app, &s, body),
        View::Runs => draw_runs(f, app, &s, body),
        View::Routing => draw_routing(f, app, &s, body),
    }
    draw_footer(f, app, foot);
    draw_prompt(f, app);
    if let Some(p) = &app.pager {
        draw_pager(f, p);
    }
    if app.theme_picker.is_some() {
        draw_theme_picker(f, app);
    }
    if app.help {
        draw_help(f);
    }
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![Span::styled(" Miso    ", Style::new().fg(th::text()).add_modifier(Modifier::BOLD))];
    for (i, v) in VIEWS.iter().enumerate() {
        let on = app.view == *v;
        spans.push(Span::styled(format!("{} ", i + 1), Style::new().fg(th::faint())));
        spans.push(Span::styled(
            format!("{}    ", v.label()),
            if on { Style::new().fg(th::accent()).add_modifier(Modifier::BOLD) } else { Style::new().fg(th::muted()) },
        ));
    }
    let scope = if app.all_projects { "all projects".to_string() } else { basename(&app.project) };
    let right = format!("{} · {} ", app.period.label(), scope);
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let pad = (area.width as usize).saturating_sub(used + right.chars().count());
    spans.push(Span::raw(" ".repeat(pad)));
    spans.push(Span::styled(right, Style::new().fg(th::muted())));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let (mode, color) = match &app.mode {
        Mode::Command(_) => (" COMMAND ", th::ok()),
        Mode::Search(_) => (" SEARCH ", th::ok()),
        Mode::Normal if app.loading > 0 => (" SYNC ", th::warn()),
        Mode::Normal => (" NORMAL ", th::accent()),
    };
    let mut spans = vec![Span::styled(mode, Style::new().fg(th::bg()).bg(color).add_modifier(Modifier::BOLD))];
    match &app.status {
        Some((m, true)) => spans.push(Span::styled(format!(" {m}"), Style::new().fg(th::due()).add_modifier(Modifier::BOLD))),
        Some((m, false)) => spans.push(Span::styled(format!(" {m}"), Style::new().fg(th::text()))),
        None => spans.push(Span::styled(format!(" {}", "ready"), Style::new().fg(th::text()))),
    }
    let keys = match (app.view, app.focus) {
        (View::Quotas, _) => "   h/l agent · Enter details · S re-query · T theme · ? help",
        (_, Panel::Quotas) => "   Tab panel · Enter details · S re-query · 2 quotas view · ? help",
        (_, Panel::Models) => "   j/k · Enter details · s sort · t period · / search · ? help",
        (_, Panel::Runs) => "   j/k gg G · Enter details · / search n N · p project · ? help",
        (_, Panel::Decisions) => "   j/k · Enter details · t period · p project · ? help",
        _ => "   Tab panel · : command · / search · ? help",
    };
    let right = if !app.live {
        "live off ".to_string()
    } else if app.loading > 0 {
        let i = (app.started.elapsed().as_millis() / 100) as usize % SPIN.len();
        format!("{} live ", SPIN[i])
    } else {
        format!("live {} ", app.live_at.map(|t| dur(t.elapsed().as_secs())).unwrap_or("—".into()))
    };
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let room = (area.width as usize).saturating_sub(used + right.chars().count());
    let k: String = keys.chars().take(room).collect();
    let pad = room.saturating_sub(k.chars().count());
    spans.push(Span::styled(k, Style::new().fg(th::muted())));
    spans.push(Span::raw(" ".repeat(pad)));
    spans.push(Span::styled(right, Style::new().fg(if app.live { th::ok() } else { th::faint() })));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn centered(r: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(r.width.saturating_sub(2));
    let h = h.min(r.height.saturating_sub(2));
    Rect { x: r.x + r.width.saturating_sub(w) / 2, y: r.y + r.height.saturating_sub(h) / 3, width: w, height: h }
}

/// Centered command / search box: the input line on top, matching commands below.
fn draw_prompt(f: &mut Frame, app: &App) {
    let (prefix, buf, is_cmd) = match &app.mode {
        Mode::Command(b) => (":", b.as_str(), true),
        Mode::Search(b) => ("/", b.as_str(), false),
        _ => return,
    };
    let m = if is_cmd { app.palette_matches(buf) } else { vec![] };
    let rows = m.len().min(8);
    let w = 76u16.min(f.area().width.saturating_sub(4));
    let h = 3 + if rows > 0 { rows as u16 + 1 } else { 0 };
    let area = centered(f.area(), w, h);
    f.render_widget(Clear, area);
    let title = if is_cmd { "command · Tab complete · ↑↓ history" } else { "search · Enter · then n/N" };
    let block = panel(title.into(), true);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [input_a, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(format!(" {prefix} "), Style::new().fg(th::accent()).add_modifier(Modifier::BOLD)),
            Span::styled(buf.to_string(), Style::new().fg(th::text())),
            Span::styled("▏", Style::new().fg(th::accent())),
        ])),
        input_a,
    );
    if rows == 0 {
        return;
    }
    let [sep_a, list_a] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(rest);
    f.render_widget(Paragraph::new(Span::styled("─".repeat(inner.width as usize), Style::new().fg(th::faint()))), sep_a);
    let sel = app.palette.min(m.len() - 1);
    let start = sel.saturating_sub(rows - 1);
    let items: Vec<ListItem> = m
        .iter()
        .enumerate()
        .skip(start)
        .take(rows)
        .map(|(i, (c, a, d))| {
            let st = if i == sel { Style::new().bg(th::sel()) } else { Style::new() };
            ListItem::new(Line::from(vec![
                Span::styled(format!(" {c:<9}"), st.fg(th::text()).add_modifier(Modifier::BOLD)),
                Span::styled(format!("{a:<25}"), st.fg(th::faint())),
                Span::styled(d.to_string(), st.fg(th::muted())),
            ]))
        })
        .collect();
    f.render_widget(List::new(items), list_a);
}

fn draw_pager(f: &mut Frame, p: &Pager) {
    let a = f.area();
    let area = centered(a, a.width.saturating_sub(8).clamp(40, 110), (p.lines.len() as u16 + 2).min(a.height.saturating_sub(4)));
    f.render_widget(Clear, area);
    let title = format!("{} · {}/{} · j/k scroll · q close", p.title, (p.scroll + 1).min(p.lines.len()), p.lines.len());
    let lines: Vec<Line> = p.lines.iter().skip(p.scroll).cloned().collect();
    f.render_widget(Paragraph::new(lines).block(panel(title, true)).wrap(Wrap { trim: false }), area);
}

fn draw_theme_picker(f: &mut Frame, app: &App) {
    let Some(tp) = &app.theme_picker else { return };
    let sb = th::second_brain().map(|i| th::themes()[i].label.as_ref()).unwrap_or("—");
    let mut items = vec![ListItem::new(Line::from(vec![
        Span::styled(format!(" {}", "follow second-brain"), Style::new().fg(th::text())),
        Span::styled(format!("  ({sb})"), Style::new().fg(th::faint())),
    ]))];
    for t in th::themes() {
        items.push(ListItem::new(Line::from(vec![
            Span::styled(" ■ ", Style::new().fg(th::hex(&t.accent)).bg(th::hex(&t.bg))),
            Span::styled(format!(" {}", t.label), Style::new().fg(th::text())),
        ])));
    }
    let max_h = f.area().height.saturating_sub(2);
    let area = centered(f.area(), 56, (items.len() as u16 + 2).min(max_h));
    f.render_widget(Clear, area);
    let mut st = ListState::default().with_selected(Some(tp.sel));
    f.render_stateful_widget(
        List::new(items)
            .block(panel("theme · j/k preview · Enter pick · Esc cancel".into(), true))
            .highlight_style(sel_style())
            .highlight_symbol("› "),
        area,
        &mut st,
    );
}

fn draw_help(f: &mut Frame) {
    let rows: Vec<(&str, &str)> = vec![
        ("Everywhere", ""),
        ("1 2 3 4 5", "overview · quotas · models · runs · routing"),
        ("Tab  Shift-Tab  ^w w", "next · previous panel"),
        ("j k  gg G  ^d ^u  ^f ^b", "move"),
        ("Enter", "row details (session, resume command, error…)"),
        (":", "command (palette, Tab to complete, ↑↓ history)"),
        ("/  n N", "search the panel · next · previous"),
        ("S", "re-query quotas (claude, agy), re-read codex"),
        ("r", "reload history"),
        ("t  p  s", "period · current project ↔ all · sort models"),
        ("T", "theme (second-brain's by default)"),
        (".", "repeat the last command"),
        ("q  ZZ  :q  ^c", "quit"),
        ("", ""),
        ("Quotas (2)", ""),
        ("h l", "previous · next agent"),
        ("", ""),
        ("Commands", ""),
        (":period 24h|7d|30d|all", "time window"),
        (":sort runs|cost|tokens|recent", "sort models"),
        (":project  :all", "current project · all"),
        (":theme <name>|follow", "theme"),
        (":live on|off  :noh  :{n}", "live quotas · clear search · line n"),
        ("", ""),
        ("Quota sources", ""),
        ("claude", "claude -p /usage (no model turn)"),
        ("antigravity", "agy -p /quota and /credits (no agent turn)"),
        ("codex", "latest rate_limits in ~/.codex/sessions"),
    ];
    let area = centered(f.area(), 88, rows.len() as u16 + 2);
    f.render_widget(Clear, area);
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, v)| {
            if v.is_empty() {
                Line::from(Span::styled(*k, Style::new().fg(th::accent()).add_modifier(Modifier::BOLD)))
            } else {
                Line::from(vec![
                    Span::styled(format!("  {k:<30}"), Style::new().fg(th::text())),
                    Span::styled(*v, Style::new().fg(th::muted())),
                ])
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(panel("help · any key to close".into(), true)), area);
}

// ---------- views ----------

fn draw_overview(f: &mut Frame, app: &mut App, s: &Summary, body: Rect) {
    let ql = app.quota_lines(true);
    let top_h = (ql.len().max(9) + 2).min(18) as u16;
    let models_h = (s.rows.len().clamp(1, 10) + 3) as u16;
    let [top, mid, bottom] = Layout::vertical([Constraint::Length(top_h), Constraint::Length(models_h), Constraint::Min(5)]).areas(body);
    let [qa, ta] = Layout::horizontal([Constraint::Min(60), Constraint::Length(36)]).areas(top);
    draw_quota_list(f, app, ql, qa);
    draw_totals(f, s, ta);
    draw_models(f, app, s, mid);
    draw_runs(f, app, s, bottom);
}

fn draw_quota_list(f: &mut Frame, app: &App, ql: Vec<QLine>, area: Rect) {
    let focused = app.focus == Panel::Quotas;
    let items: Vec<ListItem> = ql
        .into_iter()
        .map(|l| {
            let hit = matches_search(app, &l.text);
            let it = ListItem::new(l.line);
            if hit {
                it.style(hit_style())
            } else {
                it
            }
        })
        .collect();
    let mut st = ListState::default();
    if focused && !items.is_empty() {
        st.select(Some(app.cursor.get(&Panel::Quotas).copied().unwrap_or(0).min(items.len() - 1)));
    }
    f.render_stateful_widget(
        List::new(items).block(panel("quotas · left per window".into(), focused)).highlight_style(sel_style()),
        area,
        &mut st,
    );
}

fn stat(label: &str, value: String, color: ratatui::style::Color) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!(" {label:<18}"), Style::new().fg(th::muted())),
        Span::styled(value, Style::new().fg(color).add_modifier(Modifier::BOLD)),
    ])
}

fn draw_totals(f: &mut Frame, s: &Summary, area: Rect) {
    let avg = if s.runs > 0 { dur(s.total_ms / 1000 / s.runs as u64) } else { "—".into() };
    let mut lines = vec![
        stat("tasks", s.tasks.to_string(), th::text()),
        Line::from(vec![
            Span::styled(format!(" {:<18}", "runs"), Style::new().fg(th::muted())),
            Span::styled(format!("{} ", s.runs), Style::new().fg(th::text()).add_modifier(Modifier::BOLD)),
            Span::styled(format!("{}✓ ", s.finished), Style::new().fg(th::ok())),
            Span::styled(format!("{}✗ ", s.failed), Style::new().fg(th::due())),
            Span::styled(format!("{}■", s.interrupted), Style::new().fg(th::warn())),
        ]),
        stat("average time", avg, th::text()),
        stat("tokens", format!("{} / {}", num(s.in_tok), num(s.out_tok)), th::text()),
        stat("reported cost", format!("{:.4} $", s.cost_known), th::text()),
    ];
    if s.runs_without_cost > 0 {
        lines.push(Line::from(Span::styled(format!("   + {} without known cost", s.runs_without_cost), Style::new().fg(th::faint()))));
    }
    lines.push(Line::from(""));
    lines.push(stat("LLM / ref / man.", format!("{} / {} / {}", s.llm, s.fallback, s.manual), th::text()));
    lines.push(stat("selector calls", s.selector_calls.to_string(), th::text()));
    if s.tasks > 0 && s.fallback * 2 > s.tasks {
        lines.push(Line::from(Span::styled(" ! mostly fallback", Style::new().fg(th::warn()))));
    }
    f.render_widget(Paragraph::new(lines).block(panel("summary".into(), false)), area);
}

fn draw_quota_cards(f: &mut Frame, app: &App, body: Rect) {
    if app.quotas.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(" … querying the CLIs", Style::new().fg(th::faint()))).block(panel("quotas".into(), true)),
            body,
        );
        return;
    }
    let n = app.quotas.len();
    let areas: Vec<Rect> = if body.width >= 120 {
        Layout::horizontal(vec![Constraint::Ratio(1, n as u32); n]).split(body).to_vec()
    } else {
        Layout::vertical(vec![Constraint::Ratio(1, n as u32); n]).split(body).to_vec()
    };
    let now = now();
    for (i, (q, area)) in app.quotas.iter().zip(areas).enumerate() {
        let focused = app.focus == Panel::Card(i);
        let inner_w = area.width.saturating_sub(4) as usize;
        let bar_w = inner_w.saturating_sub(18).clamp(8, 60);
        let mut lines = vec![Line::from(Span::styled(source_label(q.source), Style::new().fg(th::faint())))];
        if q.observed_at > 0 {
            lines.push(Line::from(Span::styled(format!("measured {}", ago(q.observed_at, now)), Style::new().fg(th::faint()))));
        }
        if let Some(e) = &q.error {
            lines.push(Line::from(Span::styled(format!("! {e}"), Style::new().fg(th::warn()))));
        }
        let mut last_scope: Option<String> = None;
        for (j, r) in q.rows.iter().enumerate() {
            let sel = focused && app.cursor.get(&Panel::Card(i)).copied().unwrap_or(0) == j;
            if !r.scope.is_empty() && last_scope.as_deref() != Some(r.scope.as_str()) {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    scope_label(&r.scope).to_uppercase(),
                    Style::new().fg(th::agent(&q.agent)).add_modifier(Modifier::BOLD),
                )));
                last_scope = Some(r.scope.clone());
            } else if r.scope.is_empty() {
                lines.push(Line::from(""));
            }
            let title_style = if sel {
                Style::new().fg(th::accent()).add_modifier(Modifier::BOLD).bg(th::sel())
            } else {
                Style::new().fg(th::text()).add_modifier(Modifier::BOLD)
            };
            lines.push(Line::from(Span::styled(format!("{}{}", if sel { "› " } else { "  " }, window_label(&r.window)), title_style)));
            let mut bar = vec![Span::raw("  ")];
            match r.used {
                Some(u) => bar.extend(remaining_bar(u, bar_w)),
                None => bar.push(Span::styled("usage not reported", Style::new().fg(th::faint()))),
            }
            lines.push(Line::from(bar));
            lines.push(Line::from(Span::styled(format!("  {}", reset_label(r, now)), Style::new().fg(th::muted()))));
        }
        if !q.extra.is_empty() {
            lines.push(Line::from(""));
            for e in &q.extra {
                lines.push(Line::from(Span::styled(extra_label(e), Style::new().fg(th::faint()))));
            }
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(panel(q.agent.clone(), focused)), area);
    }
}

fn draw_models(f: &mut Frame, app: &App, s: &Summary, area: Rect) {
    let focused = app.focus == Panel::Models;
    let now = now();
    let header =
        Row::new(vec!["Profile", "Agent", "Model", "Effort", "Runs", "✓", "✗", "■", "Tokens in", "Tokens out", "Cost", "Avg", "Last used"])
            .style(header_style());
    let rows: Vec<Row> = s
        .rows
        .iter()
        .map(|r| {
            let text = format!("{} {} {} {}", r.profile, r.agent, r.model, r.effort);
            let dim = r.runs == 0;
            let base = if dim { th::faint() } else { th::text() };
            let row = Row::new(vec![
                Span::styled(profile_label(r), Style::new().fg(base)),
                Span::styled(r.agent.clone(), Style::new().fg(if dim { th::faint() } else { th::agent(&r.agent) })),
                Span::styled(model_label(&r.model), Style::new().fg(base).add_modifier(Modifier::BOLD)),
                Span::styled(effort_label(&r.effort), Style::new().fg(base)),
                Span::styled(r.runs.to_string(), Style::new().fg(base)),
                Span::styled(r.finished.to_string(), Style::new().fg(if dim { base } else { th::ok() })),
                Span::styled(r.failed.to_string(), Style::new().fg(if dim { base } else { th::due() })),
                Span::styled(r.interrupted.to_string(), Style::new().fg(if dim { base } else { th::warn() })),
                Span::styled(num(r.in_tok), Style::new().fg(base)),
                Span::styled(num(r.out_tok), Style::new().fg(base)),
                Span::styled(if dim { "—".into() } else { money(r.cost) }, Style::new().fg(base)),
                Span::styled(if dim { "—".into() } else { dur(r.total_ms / 1000 / r.runs as u64) }, Style::new().fg(base)),
                Span::styled(ago(r.last_at, now), Style::new().fg(th::faint())),
            ]);
            if matches_search(app, &text) {
                row.style(hit_style())
            } else {
                row
            }
        })
        .collect();
    let widths = [
        Constraint::Length(20),
        Constraint::Length(11),
        Constraint::Min(18),
        Constraint::Length(7),
        Constraint::Length(5),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(11),
        Constraint::Length(11),
        Constraint::Length(10),
        Constraint::Length(8),
        Constraint::Length(15),
    ];
    let mut st = TableState::default();
    if focused && !rows.is_empty() {
        st.select(Some(app.cursor.get(&Panel::Models).copied().unwrap_or(0).min(rows.len() - 1)));
    }
    let title = format!("models · sort {} · dimmed = unused in period", app.sort.label());
    f.render_stateful_widget(
        Table::new(rows, widths)
            .header(header)
            .block(panel(title, focused))
            .column_spacing(1)
            .row_highlight_style(sel_style())
            .highlight_symbol("› "),
        area,
        &mut st,
    );
}

fn draw_runs(f: &mut Frame, app: &mut App, s: &Summary, area: Rect) {
    let focused = app.focus == Panel::Runs;
    app.page = area.height.saturating_sub(3).max(1) as usize;
    let now = now();
    let header = Row::new(vec!["When", "Project", "Agent / model", "Type", "Status", "Time", "Tokens", "Cost", "Last message / error"])
        .style(header_style());
    let rows: Vec<Row> = s
        .recent
        .iter()
        .map(|r| {
            let msg = r.error.clone().or(r.summary.clone()).unwrap_or_default();
            let text = format!("{} {} {} {} {} {msg}", r.project, r.agent, r.model, r.status, r.kind);
            let row = Row::new(vec![
                Line::from(Span::styled(ago(r.at, now), Style::new().fg(th::faint()))),
                Line::from(Span::styled(r.project.clone(), Style::new().fg(th::text()))),
                Line::from(vec![
                    Span::styled(r.agent.clone(), Style::new().fg(th::agent(&r.agent))),
                    Span::styled(format!(" / {}", model_label(&r.model)), Style::new().fg(th::text())),
                ]),
                Line::from(Span::styled(r.kind.clone(), Style::new().fg(th::muted()))),
                Line::from(Span::styled(r.status.to_string(), status_style(r.status))),
                Line::from(Span::styled(dur(r.duration_ms / 1000), Style::new().fg(th::text()))),
                Line::from(Span::styled(r.tokens.map(num).unwrap_or("?".into()), Style::new().fg(th::text()))),
                Line::from(Span::styled(money(r.cost), Style::new().fg(th::text()))),
                Line::from(Span::styled(
                    crate::adapters::short(&msg, 200),
                    Style::new().fg(if r.error.is_some() { th::due() } else { th::muted() }),
                )),
            ]);
            if matches_search(app, &text) {
                row.style(hit_style())
            } else {
                row
            }
        })
        .collect();
    let widths = [
        Constraint::Length(15),
        Constraint::Length(14),
        Constraint::Length(34),
        Constraint::Length(8),
        Constraint::Length(11),
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Length(9),
        Constraint::Min(10),
    ];
    let n = rows.len();
    let mut st = TableState::default();
    let cur = app.cursor.get(&Panel::Runs).copied().unwrap_or(0);
    if n > 0 {
        st.select(Some(cur.min(n - 1)));
    }
    let pos = if n == 0 { "0".to_string() } else { format!("{}/{}", cur.min(n - 1) + 1, n) };
    let title = format!("runs · {}", pos);
    let hl = if focused { sel_style() } else { Style::new() };
    f.render_stateful_widget(
        Table::new(rows, widths)
            .header(header)
            .block(panel(title, focused))
            .column_spacing(1)
            .row_highlight_style(hl)
            .highlight_symbol(if focused { "› " } else { "  " }),
        area,
        &mut st,
    );
}

/// Period of the fusion panel, in days.
const FUSION_DAYS: u64 = 30;

/// The fusion panel: per pattern the turns, the share of reviewer verdicts that accepted, the
/// escalations and revisions, and the average extra cost of a turn. Fits 34 columns.
fn fusion_lines(st: &crate::fusion::stats::Stats) -> Vec<Line<'static>> {
    let mut out = vec![];
    for p in &st.patterns {
        out.push(Line::from(vec![
            Span::styled(format!(" {:<9}", p.pattern), Style::new().fg(th::text()).add_modifier(Modifier::BOLD)),
            Span::styled(format!("{} turn{}", p.turns, if p.turns == 1 { "" } else { "s" }), Style::new().fg(th::muted())),
        ]));
        if p.pattern == "single" {
            continue;
        }
        let accept = p.accept_pct.map_or("—".to_string(), |a| format!("{a:.0} %"));
        out.push(Line::styled(format!("   accepted {accept} · esc {} · rev {}", p.escalations, p.revisions), Style::new().fg(th::text())));
        let extra = if p.turns > 0 && p.extra_cost_usd > 0.0 {
            format!("${:.3} / turn", p.extra_cost_usd / p.turns as f64)
        } else {
            "—".to_string()
        };
        out.push(Line::styled(format!("   extra cost {extra}"), Style::new().fg(th::muted())));
    }
    if out.is_empty() {
        out.push(Line::styled(" no reviewed turn yet", Style::new().fg(th::muted())));
    }
    out
}

fn draw_routing(f: &mut Frame, app: &mut App, s: &Summary, body: Rect) {
    let [left, right] = Layout::horizontal([Constraint::Length(36), Constraint::Min(40)]).areas(body);
    let mut lines = vec![
        stat("LLM selector", s.llm.to_string(), th::text()),
        stat("reference", s.fallback.to_string(), th::text()),
        stat("manual choice", s.manual.to_string(), th::text()),
        stat("single candidate", s.single.to_string(), th::text()),
        Line::from(""),
        stat("selector calls", s.selector_calls.to_string(), th::text()),
        stat("selector tokens", format!("{} / {}", num(s.selector_in), num(s.selector_out)), th::text()),
        stat("selector cost", if s.selector_calls == 0 { "—".into() } else { money(s.selector_cost) }, th::text()),
    ];
    if s.tasks > 0 && s.fallback * 2 > s.tasks {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(" ! mostly fallback: check the", Style::new().fg(th::warn()))));
        lines.push(Line::from(Span::styled("   selector key (miso doctor)", Style::new().fg(th::warn()))));
    }
    // the fusion panel goes under the counters when the terminal is tall enough for both
    let fusion =
        fusion_lines(&crate::fusion::stats::aggregate(&app.tasks, now(), FUSION_DAYS, (!app.all_projects).then_some(app.project.as_str())));
    let want = fusion.len() as u16 + 2;
    let need = lines.len() as u16 + 2;
    let left = if left.height >= need + want {
        let [top, bottom] = Layout::vertical([Constraint::Length(need), Constraint::Min(want)]).areas(left);
        f.render_widget(Paragraph::new(fusion).block(panel(format!("fusion · {FUSION_DAYS} d"), false)), bottom);
        top
    } else {
        left
    };
    f.render_widget(Paragraph::new(lines).block(panel("routing".into(), false)), left);

    let focused = app.focus == Panel::Decisions;
    app.page = right.height.saturating_sub(3).max(1) as usize;
    let now = now();
    let header = Row::new(vec!["When", "Project", "Source", "Configuration", "Runs", "Reason"]).style(header_style());
    let rows: Vec<Row> = s
        .decisions
        .iter()
        .map(|d| {
            let text = format!("{} {} {} {} {}", d.project, d.profile, d.model, source_short(&d.source), d.reason);
            let src_color = match d.source {
                Source::Llm => th::accent(),
                Source::Fallback(_) => th::warn(),
                _ => th::muted(),
            };
            let row = Row::new(vec![
                Line::from(Span::styled(ago(d.at, now), Style::new().fg(th::faint()))),
                Line::from(Span::styled(d.project.clone(), Style::new().fg(th::text()))),
                Line::from(Span::styled(source_short(&d.source), Style::new().fg(src_color))),
                Line::from(vec![
                    Span::styled(d.agent.clone(), Style::new().fg(th::agent(&d.agent))),
                    Span::styled(format!(" / {} / {}", model_label(&d.model), effort_label(&d.effort)), Style::new().fg(th::text())),
                ]),
                Line::from(Span::styled(d.runs.to_string(), Style::new().fg(th::text()))),
                Line::from(Span::styled(crate::adapters::short(&reason_label(&d.reason), 200), Style::new().fg(th::muted()))),
            ]);
            if matches_search(app, &text) {
                row.style(hit_style())
            } else {
                row
            }
        })
        .collect();
    let widths = [
        Constraint::Length(15),
        Constraint::Length(14),
        Constraint::Length(10),
        Constraint::Length(40),
        Constraint::Length(5),
        Constraint::Min(10),
    ];
    let mut st = TableState::default();
    if !rows.is_empty() {
        st.select(Some(app.cursor.get(&Panel::Decisions).copied().unwrap_or(0).min(rows.len() - 1)));
    }
    f.render_stateful_widget(
        Table::new(rows, widths)
            .header(header)
            .block(panel("decisions".into(), focused))
            .column_spacing(1)
            .row_highlight_style(sel_style())
            .highlight_symbol("› "),
        right,
        &mut st,
    );
}

// ======================= entry points =======================

/// Apply the theme saved by `miso dash` (`T`), following second-brain by default.
pub fn load_theme_setting() {
    let st: Settings = std::fs::read_to_string(settings_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    apply_theme_setting(st.theme.as_deref().is_none_or(|t| t == "follow"), st.theme.as_deref());
}

/// Save a theme choice ("follow" or a theme name) for `miso` and `miso dash`.
pub fn save_theme_setting(theme: &str) {
    let p = settings_path();
    let mut st: Settings = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    st.theme = Some(theme.to_string());
    if let Ok(s) = serde_json::to_string_pretty(&st) {
        let _ = std::fs::write(p, s);
    }
}

/// Whether the saved theme choice is "follow second-brain" (the default).
pub fn theme_follows() -> bool {
    std::fs::read_to_string(settings_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Settings>(&s).ok())
        .and_then(|st| st.theme)
        .is_none_or(|t| t == "follow")
}

/// Vim keys in `miso`'s input box: saved choice, on by default.
pub fn load_vim_setting() -> bool {
    std::fs::read_to_string(settings_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Settings>(&s).ok())
        .and_then(|st| st.vim)
        .unwrap_or(true)
}

pub fn save_vim_setting(on: bool) {
    let p = settings_path();
    let mut st: Settings = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    st.vim = Some(on);
    if let Ok(s) = serde_json::to_string_pretty(&st) {
        let _ = std::fs::write(p, s);
    }
}

/// (shown, pet, custom name) of `miso`'s companion.
pub fn load_companion_setting() -> (bool, Option<String>, Option<String>) {
    let st: Settings = std::fs::read_to_string(settings_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    (st.companion.unwrap_or(true), st.companion_pet, st.companion_name)
}

pub fn save_companion_setting(on: bool, pet: &str, name: Option<&str>) {
    let p = settings_path();
    let mut st: Settings = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    st.companion = Some(on);
    st.companion_pet = Some(pet.to_string());
    st.companion_name = name.map(String::from);
    if let Ok(s) = serde_json::to_string_pretty(&st) {
        let _ = std::fs::write(p, s);
    }
}

/// Items of `miso`'s status line (None: the default).
pub fn load_statusline_setting() -> Option<Vec<String>> {
    let st: Settings = std::fs::read_to_string(settings_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    st.statusline
}

pub fn save_statusline_setting(items: &[String]) {
    let p = settings_path();
    let mut st: Settings = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    st.statusline = Some(items.to_vec());
    if let Ok(s) = serde_json::to_string_pretty(&st) {
        let _ = std::fs::write(p, s);
    }
}

/// Miso's verb on `miso`'s working line: saved choice, on by default.
pub fn load_spinner_setting() -> bool {
    let st: Settings = std::fs::read_to_string(settings_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    st.spinner.unwrap_or(true)
}

pub fn load_tools_setting() -> bool {
    let st: Settings = std::fs::read_to_string(settings_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    st.tools_full.unwrap_or(false)
}

pub fn save_tools_setting(full: bool) {
    let p = settings_path();
    let mut st: Settings = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    st.tools_full = Some(full);
    if let Ok(s) = serde_json::to_string_pretty(&st) {
        let _ = std::fs::write(p, s);
    }
}

pub fn save_spinner_setting(on: bool) {
    let p = settings_path();
    let mut st: Settings = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    st.spinner = Some(on);
    if let Ok(s) = serde_json::to_string_pretty(&st) {
        let _ = std::fs::write(p, s);
    }
}

pub fn settings_path() -> PathBuf {
    crate::sessions::default_dir().join("dash.json")
}

/// Interactive loop. History reloaded every 2 s, Codex journal every 10 s,
/// live quotas (claude/agy) at start, every 5 min, and on `S` / `:sync`.
pub fn run(project: String, profiles: Vec<Profile>, cli: CliPaths, live: bool) -> Result<(), String> {
    let mut app = App::new(project, profiles, cli, live, Some(settings_path()));
    app.refresh_live();
    let mut terminal = ratatui::init();
    let result = (|| -> std::io::Result<()> {
        let (mut last_store, mut last_codex) = (Instant::now(), Instant::now());
        let mut tty_check = Instant::now();
        while !app.quit {
            if tty_check.elapsed() > Duration::from_secs(2) {
                tty_check = Instant::now();
                if crate::term_gone() {
                    break;
                }
            }
            app.poll_live();
            terminal.draw(|f| draw(f, &mut app))?;
            let timeout = if app.loading > 0 { Duration::from_millis(120) } else { Duration::from_millis(500) };
            if crate::poll_input(timeout)? {
                if let TermEvent::Key(k) = event::read()? {
                    if k.kind == KeyEventKind::Press {
                        app.on_key(k);
                    }
                }
            }
            if last_store.elapsed() > Duration::from_secs(2) {
                app.reload();
                last_store = Instant::now();
            }
            if last_codex.elapsed() > Duration::from_secs(10) {
                app.reload_codex();
                last_codex = Instant::now();
            }
            if app.live && app.live_at.is_some_and(|t| t.elapsed() > Duration::from_secs(300)) {
                app.refresh_live();
            }
        }
        Ok(())
    })();
    crate::restore_term();
    result.map_err(|e| format!("terminal: {e}"))
}

/// Non-interactive snapshot (plain text) of a view (1–5).
#[allow(clippy::too_many_arguments)]
pub fn snapshot(
    project: String,
    profiles: Vec<Profile>,
    cli: CliPaths,
    live: bool,
    width: u16,
    height: u16,
    all_time: bool,
    view: usize,
) -> String {
    let mut app = App::new(project, profiles, cli, live, Some(settings_path()));
    app.refresh_live_blocking();
    if all_time {
        app.period = Period::All;
    }
    app.set_view(VIEWS[view.clamp(1, 5) - 1]);
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).expect("test backend");
    term.draw(|f| draw(f, &mut app)).expect("draw");
    let buf = term.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..buf.area.height {
        let mut line = String::new();
        for x in 0..buf.area.width {
            line.push_str(buf[(x, y)].symbol());
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::SAMPLE;
    use crate::registry::Config;
    use crate::sessions::{DecisionRecord, RunRecord, Usage};

    fn task(profile: usize, project: &str, src: Source, runs: Vec<(Status, Option<f64>, Option<&str>, u64)>) -> Task {
        let cfg = Config::parse(SAMPLE).unwrap();
        Task {
            id: "t".into(),
            project: project.into(),
            created_at: 1000,
            updated_at: 1000,
            profile: cfg.profiles[profile].clone(),
            decision: DecisionRecord { selector_called: matches!(src, Source::Llm), source: src, reason: "r".into(), selector_usage: None },
            native_session_id: Some("sess".into()),
            status: Status::Finished,
            runs: runs
                .into_iter()
                .map(|(status, cost, model, at)| RunRecord {
                    kind: "run".into(),
                    started_at: at,
                    duration_ms: 4000,
                    status,
                    exit_code: Some(0),
                    usage: Usage { input_tokens: Some(100), output_tokens: Some(10), cost_usd: cost },
                    summary: Some(format!("msg {at}")),
                    blockers: vec![],
                    error: None,
                    model: model.map(String::from),
                    role: None,
                    verdict: None,
                    issues: None,
                    wrote_during_review: false,
                })
                .collect(),
            tier: None,
            pattern: None,
            kind: None,
            chain_id: None,
            undone: false,
            overridden: false,
            class_rule: None,
            pattern_rule: None,
            fallback: None,
            skipped_reviewers: vec![],
        }
    }

    fn app_with(tasks: Vec<Task>) -> App {
        let mut a = App::new("/a".into(), vec![], CliPaths::default(), false, None);
        a.tasks = tasks;
        a.limits = vec![];
        a.quotas = vec![];
        a.period = Period::All;
        a.set_view(View::Runs);
        a
    }

    fn key(app: &mut App, code: KeyCode, m: KeyModifiers) {
        app.on_key(KeyEvent::new(code, m));
    }

    fn keys(app: &mut App, s: &str) {
        for c in s.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                '\x1b' => KeyCode::Esc,
                '\t' => KeyCode::Tab,
                c => KeyCode::Char(c),
            };
            key(app, code, KeyModifiers::NONE);
        }
    }

    fn many_runs() -> Vec<Task> {
        let runs = (1..=20).map(|i| (Status::Finished, Some(0.1), Some(if i % 2 == 0 { "claude-x" } else { "opus-y" }), i * 100)).collect();
        vec![task(0, "/a", Source::Llm, runs)]
    }

    fn msg(a: &App) -> String {
        a.status.clone().map(|s| s.0).unwrap_or_default()
    }

    #[test]
    fn aggregates_by_reported_model_project_and_period() {
        let tasks = vec![
            task(
                0,
                "/a",
                Source::Llm,
                vec![(Status::Finished, Some(0.5), Some("claude-opus-x"), 1000), (Status::Failed, Some(0.25), Some("claude-opus-x"), 2000)],
            ),
            task(1, "/b", Source::Fallback("x".into()), vec![(Status::Interrupted, None, None, 3000)]),
        ];
        let cfg = Config::parse(SAMPLE).unwrap();
        let s = summarize(&tasks, &[], None, None);
        assert_eq!((s.tasks, s.runs, s.finished, s.failed, s.interrupted), (2, 3, 1, 1, 1));
        assert_eq!((s.llm, s.fallback, s.selector_calls), (1, 1, 1));
        assert!((s.cost_known - 0.75).abs() < 1e-9);
        assert_eq!(s.runs_without_cost, 1);
        assert_eq!(s.rows[0].model, "claude-opus-x");
        assert_eq!(s.rows[1].cost, None); // unknown stays unknown, never 0
        assert_eq!(s.decisions.len(), 2);
        assert_eq!(summarize(&tasks, &[], Some("/b"), None).runs, 1);
        assert_eq!(summarize(&tasks, &[], None, Some(2500)).runs, 1);
        let all = summarize(&tasks, &cfg.profiles, None, None);
        let unused = all.rows.iter().find(|r| r.profile == "agy-off").unwrap();
        assert_eq!((unused.runs, unused.enabled, unused.configured), (0, false, true));
    }

    #[test]
    fn views_panels_and_motions() {
        let mut a = app_with(many_runs());
        keys(&mut a, "j");
        assert_eq!(a.cur(), 1);
        keys(&mut a, "G");
        assert_eq!(a.cur(), 19);
        keys(&mut a, "gg");
        assert_eq!(a.cur(), 0);
        keys(&mut a, ":15\n");
        assert_eq!(a.cur(), 14);
        key(&mut a, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert!(a.cur() < 14);
        keys(&mut a, "1");
        assert_eq!((a.view, a.focus), (View::Overview, Panel::Runs));
        keys(&mut a, "\t");
        assert_eq!(a.focus, Panel::Quotas);
        key(&mut a, KeyCode::Char('w'), KeyModifiers::CONTROL);
        keys(&mut a, "w");
        assert_eq!(a.focus, Panel::Models);
        keys(&mut a, "5");
        assert_eq!((a.view, a.focus), (View::Routing, Panel::Decisions));
        keys(&mut a, "2");
        assert_eq!(a.focus, Panel::Card(0));
    }

    #[test]
    fn search_next_prev_and_errors() {
        let mut a = app_with(many_runs());
        // newest first: index 0 = claude-x (at 2000), 1 = opus-y, …
        keys(&mut a, "/opus\n");
        assert_eq!(a.cur(), 1);
        keys(&mut a, "n");
        assert_eq!(a.cur(), 3);
        keys(&mut a, "N");
        assert_eq!(a.cur(), 1);
        keys(&mut a, "/zzz\n");
        assert!(msg(&a).starts_with("E486"));
        keys(&mut a, ":noh\n");
        assert!(a.search.is_none());
        keys(&mut a, "n");
        assert!(msg(&a).starts_with("E35"));
    }

    #[test]
    fn commands_palette_history_repeat_and_quit() {
        let mut a = app_with(many_runs());
        keys(&mut a, ":period 24h\n");
        assert_eq!(a.period, Period::Day);
        keys(&mut a, ":period nope\n");
        assert!(msg(&a).starts_with("E474"));
        keys(&mut a, ":sort cost\n");
        assert_eq!(a.sort, SortKey::Cost);
        keys(&mut a, ":frobnicate\n");
        assert!(msg(&a).starts_with("E492"));
        // palette: Tab completes the highlighted match
        keys(&mut a, ":pro\t");
        assert_eq!(a.mode, Mode::Command("project".into()));
        keys(&mut a, "\n");
        assert!(!a.all_projects);
        // history
        keys(&mut a, ":");
        key(&mut a, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(a.mode, Mode::Command("project".into()));
        keys(&mut a, "\x1b");
        // . repeats the last command
        keys(&mut a, ":all\n");
        assert!(a.all_projects);
        a.all_projects = false;
        keys(&mut a, ".");
        assert!(a.all_projects);
        keys(&mut a, "?");
        assert!(a.help);
        keys(&mut a, "x");
        assert!(!a.help);
        keys(&mut a, "ZZ");
        assert!(a.quit);
        let mut b = app_with(vec![]);
        key(&mut b, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(b.quit);
    }

    #[test]
    fn theme_picker() {
        let mut a = app_with(many_runs());
        assert_eq!(View::Models.label(), "models");
        let before = th::index();
        keys(&mut a, "T");
        assert!(a.theme_picker.is_some());
        keys(&mut a, "jj\x1b");
        assert_eq!(th::index(), before, "Esc restores the previous theme");
        keys(&mut a, ":theme rose-pine\n");
        assert_eq!(th::current().name, "rose-pine");
        assert!(!a.follow_sb);
        keys(&mut a, ":theme nope\n");
        assert!(msg(&a).starts_with("E185"));
    }

    #[test]
    fn enter_opens_run_detail() {
        let mut a = app_with(many_runs());
        keys(&mut a, "\n");
        let p = a.pager.as_ref().unwrap();
        let text: String = p.lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("claude --resume sess"));
        keys(&mut a, "q");
        assert!(a.pager.is_none());
    }

    #[test]
    fn renders_every_view_and_tiny_terminals() {
        let mut a = app_with(many_runs());
        a.quotas = vec![
            AgentQuota {
                agent: "codex".into(),
                source: SourceKind::CodexJournal,
                observed_at: now(),
                rows: vec![quotas::QuotaRow {
                    scope: "codex".into(),
                    window: Window::FiveHour,
                    used: Some(0.59),
                    resets_at: Some(now() + 3600),
                    reset_text: None,
                }],
                extra: vec![Extra::Plan("plus".into())],
                error: None,
            },
            AgentQuota {
                agent: "antigravity".into(),
                source: SourceKind::AgyQuota,
                observed_at: now(),
                rows: vec![quotas::QuotaRow {
                    scope: "Gemini Models".into(),
                    window: Window::Week,
                    used: Some(0.0),
                    resets_at: None,
                    reset_text: None,
                }],
                extra: vec![],
                error: Some("timeout 45s".into()),
            },
        ];
        let render = |a: &mut App, w, h| {
            let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            t.draw(|f| draw(f, a)).unwrap();
            format!("{:?}", t.backend().buffer())
        };
        for v in VIEWS {
            a.set_view(v);
            assert!(render(&mut a, 170, 45).contains("Miso"));
            render(&mut a, 50, 12);
            render(&mut a, 10, 5);
        }
        a.set_view(View::Quotas);
        let out = render(&mut a, 170, 45);
        assert!(out.contains("41.00 %") && out.contains("timeout 45s"));
    }

    #[test]
    fn the_fusion_panel_lists_each_pattern_with_accept_rate_and_extra_cost() {
        use crate::fusion::stats::{PatternStats, Stats};
        let text = |ls: Vec<Line>| ls.iter().map(|l| l.spans.iter().map(|s| s.content.to_string()).collect::<String>()).collect::<Vec<_>>();
        let empty = Stats {
            days: 30,
            tasks: 0,
            profiles: vec![],
            patterns: vec![],
            rules: vec![],
            fallbacks: vec![],
            skipped_reviewers: vec![],
            kinds: vec![],
        };
        assert_eq!(text(fusion_lines(&empty)), vec![" no reviewed turn yet"]);
        let st = Stats {
            patterns: vec![
                PatternStats {
                    pattern: "cascade".into(),
                    turns: 4,
                    accept_pct: Some(75.0),
                    escalations: 1,
                    revisions: 0,
                    extra_cost_usd: 0.2,
                    main_cost_usd: 0.4,
                },
                PatternStats {
                    pattern: "single".into(),
                    turns: 9,
                    accept_pct: None,
                    escalations: 0,
                    revisions: 0,
                    extra_cost_usd: 0.0,
                    main_cost_usd: 0.0,
                },
            ],
            ..empty
        };
        let t = text(fusion_lines(&st));
        assert_eq!(t[0], " cascade  4 turns");
        assert_eq!(t[1], "   accepted 75 % · esc 1 · rev 0");
        assert_eq!(t[2], "   extra cost $0.050 / turn");
        assert_eq!(t[3], " single   9 turns");
        assert_eq!(t.len(), 4);
        assert!(t.iter().all(|l| l.chars().count() <= 34));
    }

    #[test]
    fn formats() {
        assert_eq!(num(1234), "1.2k");
        assert_eq!(num(2_500_000), "2.50M");
        assert_eq!(dur(6420), "1 h 47");
    }
}
