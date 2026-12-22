use super::*;

/// A tool call and, once known, its result (success, output or error).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Tool {
    pub(super) id: Option<String>,
    pub(super) title: String,
    pub(super) result: Option<(bool, String)>,
    /// The call's arguments (Claude), used to show an edit's diff.
    pub(super) input: serde_json::Value,
    /// Diff of a file edit, once it is done.
    pub(super) diff: Vec<diff::DiffLine>,
}

impl Tool {
    pub(super) fn plain(title: &str) -> Tool {
        Tool { id: None, title: title.to_string(), result: None, input: serde_json::Value::Null, diff: vec![] }
    }
    pub(super) fn name(&self) -> &str {
        self.title.split(' ').next().unwrap_or("")
    }
    /// Still waiting for its result (only calls with an id get one).
    pub(super) fn pending(&self) -> bool {
        self.id.is_some() && self.result.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Part {
    Text(String),
    Tool(Tool),
    Warn(String),
    Blocked(String),
    /// A message the user added while the agent worked (Codex `turn/steer`).
    Steer(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum State {
    Routing,
    Running,
    Done,
    Failed,
    Interrupted,
}

pub(super) struct Reply {
    pub(super) decision: Option<Decision>,
    pub(super) notes: Vec<String>,
    pub(super) parts: Vec<Part>,
    pub(super) state: State,
    pub(super) error: Option<String>,
    pub(super) model: Option<String>,
    pub(super) started: Instant,
    pub(super) elapsed: Option<Duration>,
    pub(super) usage: Usage,
    /// Exchanges handed to the agent as an excerpt.
    pub(super) handed: usize,
    pub(super) session: Option<String>,
    /// Last stderr lines, shown when the agent ends without any text.
    pub(super) stderr: Vec<String>,
    /// Approvals were asked to the user (Claude's permission prompts go to miso).
    pub(super) asked: bool,
    /// The last Text part is being built from deltas (claude then repeats it whole).
    pub(super) streaming: bool,
    /// Rendering already written to the scrollback.
    /// When it ended in this run (not for resumed replies): the companion reacts to it.
    pub(super) ended_at: Option<Instant>,
    pub(super) head_done: bool,
    pub(super) committed: usize,
    /// Lines of the text being streamed (part `committed`) already in the scrollback: its
    /// finished paragraphs go up as they come, the screen scrolls like a real terminal.
    pub(super) text_lines: usize,
    pub(super) foot_done: bool,
    /// The agent's plan / to-do list (status, step), replaced at each update.
    pub(super) plan: Vec<(String, String)>,
    /// Tokens in the agent's context after its latest call, and its window when known.
    pub(super) context: (Option<u64>, Option<u64>),
    /// Snapshot of the working tree taken before this turn (`/undo`), and whether it was undone.
    pub(super) snap: Option<String>,
    /// Snapshot taken when the turn ended: `/undo` puts back only what the turn changed.
    pub(super) snap_end: Option<String>,
    /// The end-of-turn snapshot is being taken in the background (not persisted).
    pub(super) end_slot: Option<snapshot::EndSlot>,
    /// This reply records end snapshots (false: restored from an older version's file).
    pub(super) snap_v2: bool,
    pub(super) undone: bool,
    /// Images sent with the message.
    pub(super) images: Vec<PathBuf>,
    /// Side question (`/ask`): fresh session, kept out of what the other turns are handed.
    pub(super) aside: bool,
    /// This turn runs read-only whatever `/permissions` says (`/review`, `/ask`).
    pub(super) read_only: bool,
    /// The message as typed, when it differs from what was sent (large pastes as markers).
    pub(super) display: Option<String>,
    /// This failed attempt was retried on another agent (a later entry holds the new attempt):
    /// the next agent is not handed it.
    pub(super) superseded: bool,
    /// A review pass: its text (the verdict JSON) is not shown as it streams, the formatted
    /// verdict is. Not saved.
    pub(super) review: bool,
    /// One line about a finished review ("review by claude: revise, 2 issues"): the only part
    /// of it later agents are handed (saved).
    pub(super) review_note: Option<String>,
    /// The reviewed turn this entry belongs to (main pass and review passes share it): `/undo`
    /// on any of them undoes them all. Saved.
    pub(super) chain_id: Option<String>,
    /// How a fusion tier handled this turn (pattern, reason, reviewers), for `/why`. Saved.
    pub(super) fusion_note: Option<String>,
    /// How the reviewed turn ended, one line ("◆ fusion·high · cascade · a → judge b ✓ accept"). Saved.
    pub(super) fusion_summary: Option<String>,
    /// Verdict of a reviewer pass (accept, revise, reject, unknown) and its number of issues. Saved.
    pub(super) verdict: Option<(String, usize)>,
    /// The verdict as shown in full (first line, issues, summary), kept for the expanded view. Saved.
    pub(super) verdict_lines: Vec<String>,
    /// A reviewer pass written as one line (see `Chat::passes_open`): no label, head or foot of
    /// its own in the scrollback. Not saved.
    pub(super) collapsed: bool,
    /// The pass wrote files although it was read-only: they were put back. Not saved.
    pub(super) wrote: bool,
    /// The task this pass was recorded under (for the marks set after it ended). Not saved.
    pub(super) task_id: Option<String>,
    /// Part of this pass in a reviewed turn (None: a plain main turn). Saved.
    pub(super) role: Option<crate::fusion::Role>,
    /// Pattern of the reviewed turn this pass belongs to. Saved.
    pub(super) pattern: Option<String>,
}

impl Reply {
    pub(super) fn new() -> Reply {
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
            end_slot: None,
            snap_v2: true,
            undone: false,
            images: vec![],
            aside: false,
            display: None,
            read_only: false,
            superseded: false,
            review: false,
            review_note: None,
            chain_id: None,
            fusion_note: None,
            fusion_summary: None,
            collapsed: false,
            verdict: None,
            verdict_lines: vec![],
            wrote: false,
            task_id: None,
            role: None,
            pattern: None,
        }
    }
    /// A pass of a reviewed turn that never started (stopped first, or its snapshots failed):
    /// there is nothing of it to undo, and it must not stand in the way of `/undo`.
    pub(super) fn never_ran(&self) -> bool {
        self.chain_id.is_some()
            && matches!(self.state, State::Failed | State::Interrupted)
            && self.snap_end.is_none()
            && self.end_slot.is_none()
            && self.parts.is_empty()
            && self.session.is_none()
    }
    /// What a fusion tier recorded on this entry, for the saved conversation (None: nothing).
    pub(super) fn save_fusion(&self) -> Option<store::SavedFusion> {
        let f = store::SavedFusion {
            note: self.fusion_note.clone(),
            summary: self.fusion_summary.clone(),
            role: self.role.map(|r| r.to_string()),
            pattern: self.pattern.clone(),
            verdict: self.verdict.as_ref().map(|v| v.0.clone()),
            issues: self.verdict.as_ref().map_or(0, |v| v.1),
            lines: self.verdict_lines.clone(),
            cost_usd: self.usage.cost_usd,
        };
        (f != store::SavedFusion::default()).then_some(f)
    }
    pub(super) fn load_fusion(&mut self, f: &store::SavedFusion) {
        self.fusion_note = f.note.clone();
        self.fusion_summary = f.summary.clone();
        self.role = f.role.as_deref().and_then(crate::fusion::Role::parse);
        self.pattern = f.pattern.clone();
        self.verdict = f.verdict.clone().map(|v| (v, f.issues));
        self.verdict_lines = f.lines.clone();
        self.usage.cost_usd = f.cost_usd;
    }
    pub(super) fn text(&self) -> String {
        let t: Vec<&str> = self.parts.iter().filter_map(|p| if let Part::Text(t) = p { Some(t.trim()) } else { None }).collect();
        t.join("\n\n")
    }
    pub(super) fn end(&mut self, state: State) {
        self.state = state;
        self.elapsed = Some(self.started.elapsed());
        self.ended_at = Some(Instant::now());
    }
    pub(super) fn ended(&self) -> bool {
        matches!(self.state, State::Done | State::Failed | State::Interrupted)
    }
}

impl Part {
    pub(super) fn save(&self) -> store::SavedPart {
        match self {
            Part::Text(t) => store::SavedPart::Text(t.clone()),
            Part::Tool(t) => store::SavedPart::Tool(t.title.clone()),
            Part::Warn(t) => store::SavedPart::Warn(t.clone()),
            Part::Blocked(t) => store::SavedPart::Blocked(t.clone()),
            Part::Steer(t) => store::SavedPart::Steer(t.clone()),
        }
    }
    pub(super) fn load(p: &store::SavedPart) -> Part {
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
pub(super) enum Entry {
    Turn {
        user: String,
        skill: Option<Skill>,
        reply: Reply,
    },
    /// `!command` run by the user; handed to the agents as context.
    Shell {
        cmd: String,
        output: String,
        code: Option<i32>,
    },
}

/// Native session of one agent in this conversation.
pub(super) struct AgentSession {
    pub(super) id: String,
    pub(super) profile: Profile,
    /// Entries `[0, seen)` are known by this agent.
    pub(super) seen: usize,
    /// Tokens in its context after its last turn, and its window when known (`/context`).
    pub(super) ctx: (Option<u64>, Option<u64>),
}

#[allow(clippy::large_enum_variant)]
pub(super) enum Msg {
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
    /// What a failed turn left in the working tree (files changed since its snapshot, None when
    /// it could not be told), for the failover decision.
    Failover(u64, usize, Option<usize>),
    /// The snapshots a queued pass needed are taken (off the UI thread): the guard's start
    /// snapshot (or why it failed), and the snapshot of a pass that writes.
    PassReady(u64, usize, Option<Result<String, String>>, Option<String>),
    /// A review pass was checked for writes (and what it wrote put back), or why it could not be:
    /// entry, the snapshot from before the pass, the report.
    Guarded(u64, usize, String, Result<super::review::GuardReport, String>),
    /// The guard snapshot of a fan-out is taken (or why it failed): the entries of its critics.
    /// A critic of a fan-out exited: the tree at that moment (pass id, snapshot).
    FanEnd(u64, Result<String, String>),
    FanReady(u64, Vec<usize>, Result<String, String>),
    /// The single end check of a fan-out: the entries, the snapshot from before, the report.
    FanGuarded(u64, Vec<usize>, String, Result<super::fanout::FanReport, String>),
    /// A finished turn was read (diff, pattern, reviewers) off the UI thread.
    FusionPlanned(u64, usize, Box<Result<super::fusionrun::FusionPlan, String>>),
    /// The rejected draft was put back: the files put back, the files kept (edited since).
    Restored(u64, usize, Result<super::fusionrun::RestoreDone, String>),
}

pub(super) struct Job {
    pub(super) gen: u64,
    pub(super) entry: usize,
    pub(super) kind: AgentKind,
    pub(super) child: Child,
    pub(super) task_id: Option<String>,
    pub(super) started_at: u64,
    pub(super) stderr: VecDeque<String>,
    pub(super) result: Option<(bool, Option<String>)>,
    pub(super) limits: Vec<LimitWindow>,
    pub(super) open_streams: u8,
    pub(super) exit: Option<(ExitStatus, Instant)>,
    pub(super) interrupt: Option<Instant>,
    /// The user answered "no, I'll say what to do" to an approval: the turn stops on purpose.
    pub(super) declined: bool,
    /// codex through app-server (its own line format), and its control of the running turn
    pub(super) app: bool,
    pub(super) ctl: Option<codex_app::Control>,
    /// an ACP agent's control of the running turn (interrupt only)
    pub(super) acp_ctl: Option<crate::acp_client::Control>,
    /// Last line received from the agent (stdout or stderr), for the stall warning.
    pub(super) last_event: Instant,
    pub(super) stall_warned: bool,
    /// Review pass: snapshot of the tree before it, to check that it wrote nothing.
    pub(super) guard: Option<String>,
}

/// Silence after which a running agent is flagged (a warning only: nothing is stopped), and the
/// longer one when a tool call is in progress (builds and test suites are quiet for a while).
pub(super) const STALL_IDLE: Duration = Duration::from_secs(300);
pub(super) const STALL_TOOL: Duration = Duration::from_secs(900);

/// Whether `idle` of silence deserves a warning, given a tool call in progress or not.
pub(super) fn stall_due(idle: Duration, in_tool: bool) -> bool {
    idle >= if in_tool { STALL_TOOL } else { STALL_IDLE }
}

pub(super) struct ShellJob {
    pub(super) gen: u64,
    pub(super) cmd: String,
    pub(super) child: Child,
    pub(super) output: String,
    pub(super) open_streams: u8,
    pub(super) exit: Option<(ExitStatus, Instant)>,
    pub(super) started: Instant,
    pub(super) interrupted: bool,
}

pub(super) enum Phase {
    Idle,
    Routing {
        gen: u64,
        entry: usize,
    },
    Running(Box<Job>),
    Shell(Box<ShellJob>),
    /// Between two passes of a chain: snapshots being taken before a pass, or the end check of a
    /// review pass running. Nothing else may touch the working tree meanwhile.
    Guard {
        gen: u64,
    },
    /// Several read-only critics running at once (see `fanout`).
    Fan(Box<super::fanout::Fan>),
    /// Waiting for an informational command (e.g. /usage).
    Info {
        gen: u64,
        what: String,
        started: Instant,
    },
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum PopKind {
    Command,
    Skill,
    File,
    Arg,
}

#[derive(Clone)]
pub(super) struct PopItem {
    pub(super) insert: String,
    pub(super) label: String,
    pub(super) detail: String,
}

pub(super) struct Popup {
    pub(super) kind: PopKind,
    /// Replaced range of the input: [start, cursor).
    pub(super) start: usize,
    pub(super) items: Vec<PopItem>,
    pub(super) sel: usize,
}

pub(super) struct Chat {
    pub(super) entries: Vec<Entry>,
    pub(super) sessions: [Option<AgentSession>; 4],
    pub(super) phase: Phase,
    pub(super) gen: u64,
    pub(super) tx: Sender<Msg>,
    pub(super) rx: Receiver<Msg>,
    pub(super) input: Vec<char>,
    pub(super) cursor: usize,
    pub(super) history: Vec<String>,
    pub(super) hist_pos: Option<usize>,
    /// None = automatic routing, Some(i) = profile i forced for every message.
    pub(super) profile: Option<usize>,
    /// Or a free native choice from `/model agent/model[/effort]` (any model × effort the CLI offers).
    pub(super) triplet: Option<(AgentKind, String, Option<String>)>,
    /// Or an ACP agent chosen by name, with its model (the same override as `--agent acp:<name>`).
    pub(super) acp: Option<(String, Option<String>)>,
    /// Native model catalogue (loaded in the background at start).
    pub(super) catalog: std::sync::Arc<std::sync::Mutex<Option<crate::catalog::Catalog>>>,
    pub(super) permissions: String,
    /// Routing mode of this session (`eco` or a fusion tier), and the last fusion tier for `/eco` to go back to.
    pub(super) tier: crate::fusion::Tier,
    pub(super) fusion_tier: crate::fusion::Tier,
    pub(super) flash: Option<(String, bool)>,
    pub(super) popup: Option<Popup>,
    /// Input for which the user closed the popup with Esc.
    pub(super) popup_dismissed: Option<String>,
    pub(super) skills: Vec<Skill>,
    pub(super) files: FileIndex,
    pub(super) root: String,
    /// Lines waiting to be written into the scrollback.
    pub(super) pending: Vec<Line<'static>>,
    pub(super) width: u16,
    /// Saved conversation id (assigned at the first save) and creation time.
    pub(super) chat_id: Option<String>,
    pub(super) created_at: u64,
    /// Vim keys in the input box (`/vim`), and the cursor shape last sent to the terminal.
    pub(super) vim_on: bool,
    pub(super) vim: vim::Vim,
    pub(super) cursor_block: Option<bool>,
    /// `/theme` picker: selected row (0 = follow second-brain), theme to restore on Esc.
    pub(super) theme_pick: Option<ThemePick>,
    /// Permission requests waiting for an answer (the first one is shown), the selected option
    /// and the "don't ask again" rules of this conversation.
    pub(super) approvals: VecDeque<approve::Request>,
    pub(super) approval_sel: usize,
    pub(super) allow_rules: Vec<(String, Option<String>)>,
    pub(super) approve_sock: Option<PathBuf>,
    /// Messages typed while an agent works, sent one by one when it is done (as in Codex).
    pub(super) queue: VecDeque<String>,
    /// Frame of the companion's kitty image currently shown (None: no image).
    pub(super) img_key: Option<String>,
    /// companion next to the input box
    pub(super) buddy_on: bool,
    pub(super) buddy_kind: companion::Kind,
    /// name given with `/companion name` (else the pet's own)
    pub(super) buddy_name: Option<String>,
    pub(super) buddy_born: Instant,
    pub(super) petted: Option<Instant>,
    pub(super) last_key: Instant,
    /// Next free row at the top of a freshly cleared screen: the conversation starts there and
    /// flows down until it reaches the input area (None afterwards: lines scroll up).
    pub(super) fill: Option<u16>,
    /// Screen row of the header (companion + banner) while it is still visible: it is repainted
    /// there so the companion stays animated; follows the scrolling, None once scrolled away.
    pub(super) header: Option<i32>,
    pub(super) term_h: u16,
    /// Ctrl-R: reverse search in the history.
    pub(super) search: Option<Search>,
    /// Prompt commands (`.miso/commands`, `.sr/commands`, `~/.config/miso/commands`, `~/.codex/prompts`).
    pub(super) commands: Vec<extras::PromptCommand>,
    /// How the next message is routed and run (`/review`, `/ask`).
    pub(super) oneshot: Option<OneShot>,
    /// For `/redo`, per `/undo`: (tree before it, tree right after it, turn undone).
    pub(super) redo: Vec<(String, String, usize)>,
    /// The files were put back with `/undo`: the next agent is told.
    pub(super) undo_note: bool,
    /// `/undo` asked while the end snapshot was being taken: (all), run when it arrives.
    pub(super) undo_wait: Option<UndoWait>,
    /// What the local history taught, read at most once a minute (`routing.learn`).
    pub(super) learned_cache: Option<(Instant, crate::fusion::learn::Learned)>,
    /// How the last message was routed, kept to route it again after a failure.
    pub(super) route_ctx: Option<RouteCtx>,
    /// The failure of the turn whose working tree is being compared (failover decision).
    pub(super) pending_failure: Option<(usize, crate::fusion::failure::Failure)>,
    /// Passes still to run after the one running: `/review` today, the fusion orchestrator later.
    pub(super) chain: Option<super::review::Chain>,
    /// The pass waiting for its snapshots (`Phase::Guard`), with the generation it waits for.
    pub(super) prepared: Option<(u64, PassSpec)>,
    /// The critics of a fan-out waiting for their guard snapshot.
    pub(super) prepared_fan: Option<(u64, Vec<PassSpec>)>,
    /// A finished turn being read for review (`Phase::Guard`): generation and entry.
    pub(super) fusion_wait: Option<(u64, usize)>,
    /// The end checks of the last `/review` (for `/review revert`).
    pub(super) last_guards: Vec<super::review::GuardRecord>,
    /// A failed turn `/retry` applies to.
    pub(super) retry_offer: Option<(usize, String)>,
    /// Shown when the re-routing of a failed turn answers: "claude failed (rate limit)".
    pub(super) failover_notice: Option<(u64, String)>,
    /// Title given with `/rename`.
    pub(super) title: Option<String>,
    /// More directories the agents may work in (`/add-dir`).
    pub(super) add_dirs: Vec<PathBuf>,
    /// Images attached to the next message (Ctrl-V, dropped files).
    pub(super) images: Vec<PathBuf>,
    /// The terminal window has the focus (None until the terminal reports it).
    pub(super) focused: Option<bool>,
    /// The folder was trusted (else agents are read-only until `/trust`).
    pub(super) trusted: bool,
    /// First run in an untrusted folder: the question is shown, with the selected answer.
    pub(super) trust_ask: Option<usize>,
    /// Items of the status line, in order (`/statusline`).
    pub(super) status_items: Vec<String>,
    /// `/statusline` editor: selected row and the items being edited.
    pub(super) status_pick: Option<StatusPick>,
    /// Git branch of the folder (refreshed after each turn).
    pub(super) branch: Option<String>,
    /// Miso's verb on the working line (`/spinner`), and the seed that picks it for each turn.
    pub(super) spinner_on: bool,
    /// `/tools full`: every tool call in full, not one summary line per group
    pub(super) tools_full: bool,
    /// Ctrl-T: the reviewer passes of a reviewed turn are written in full, not as one line each
    /// (what is already in the scrollback stays as it was written).
    pub(super) passes_open: bool,
    pub(super) verb_seed: u64,
    /// A conversation was reopened: clear the terminal, scrollback included, before showing it.
    pub(super) wipe: bool,
    /// The window has the focus, for the clipboard watcher (unknown counts as focused).
    pub(super) clip_focus: std::sync::Arc<AtomicBool>,
    /// Agents that have not been told about the extra directories yet (`/add-dir`).
    pub(super) dirs_untold: [bool; 4],
    /// Agents whose permission-level warning was already shown in this conversation.
    pub(super) perm_warned: [bool; 4],
    /// `/lock`: the router keeps this model family (agent, model; None = the CLI default).
    pub(super) lock: Option<(AgentKind, Option<String>)>,
    /// A model change to confirm: the context windows differ.
    pub(super) switch_ask: Option<SwitchAsk>,
    /// The model change to make once `/compact` is done.
    pub(super) after_compact: Option<Switch>,
    /// `/model`: the model menu.
    pub(super) model_pick: Option<modelpick::ModelPick>,
    /// The startup / `/agent` panel.
    pub(super) agent_pick: Option<agentpick::AgentPick>,
    /// The conversation's git worktree, if it runs in one (`/worktree`).
    pub(super) work: Option<worktree::Wt>,
    /// The worktree question waits for the agent panel to close.
    pub(super) wt_pending: bool,
    /// The worktree question (`chat.worktree = "ask"`): selected answer.
    pub(super) wt_ask: Option<usize>,
    /// The model menu was opened from the agent panel: its choice is remembered.
    pub(super) picker_flow: bool,
    /// Remaining quotas, read in the background when the agent panel opens.
    pub(super) quotas: std::sync::Arc<std::sync::Mutex<Option<Vec<crate::quotas::AgentQuota>>>>,
    /// the conversation scrolled back, full screen (mouse wheel, PgUp)
    pub(super) hist: Option<history::History>,
    /// the message being sent, as typed (large pastes still as markers)
    pub(super) display_once: Option<String>,
}

/// A model change asked with `/model` or `/lock`.
#[derive(Clone)]
pub(super) enum Switch {
    Auto,
    Profile(usize),
    Triplet(AgentKind, String, Option<String>, String),
    /// an ACP agent by `[[acp]]` name, with a model (None: its default)
    Acp(String, Option<String>),
    Lock(AgentKind, Option<String>),
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum SwitchOpt {
    Compact,
    Go,
    Cancel,
}

pub(super) struct SwitchAsk {
    pub(super) to: Switch,
    pub(super) sel: usize,
    pub(super) text: Vec<String>,
    pub(super) opts: Vec<(SwitchOpt, String)>,
}

pub(super) fn family_label(a: AgentKind, m: Option<&str>) -> String {
    format!("{}/{}", agents_text(&[a]), m.unwrap_or("default"))
}

pub(super) struct StatusPick {
    pub(super) sel: usize,
    /// every item, in display order, with whether it is shown
    pub(super) rows: Vec<(String, bool)>,
}

pub(super) struct Search {
    pub(super) query: String,
    /// history index of the match shown
    pub(super) at: Option<usize>,
    /// input before the search (Esc gives it back)
    pub(super) saved: String,
}

/// Routing and run options of the next message only.
#[derive(Clone, Default)]
pub(super) struct OneShot {
    /// only these agents (empty: any)
    pub(super) agents: Vec<AgentKind>,
    pub(super) read_only: bool,
    pub(super) aside: bool,
    /// hint for the selector
    pub(super) hint: &'static str,
}

pub(super) struct ThemePick {
    pub(super) sel: usize,
    pub(super) original: usize,
    pub(super) original_follow: bool,
}

pub(super) enum Act {
    None,
    Quit,
    Native,
    Dashboard,
    Sessions,
}

// ───────────────────────── terminal ─────────────────────────

/// Everything needed to route a message again.
#[derive(Clone)]
pub(super) struct RouteCtx {
    /// The turn it belongs to.
    pub(super) entry: usize,
    pub(super) cfg: Config,
    pub(super) request: String,
    pub(super) manual: ManualChoice,
    pub(super) prefer: Option<crate::Prefer>,
    pub(super) tier: crate::fusion::Tier,
    pub(super) input: crate::fusion::Input,
    /// The user chose the agent (profile, `/model`, `/lock`): never failed over on its own.
    pub(super) forced: bool,
    /// This message was already re-routed after a failure.
    pub(super) retried: bool,
    /// Agents that failed on this message.
    pub(super) failed: Vec<AgentKind>,
}

/// An `/undo` waiting for the end snapshot of one turn.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct UndoWait {
    pub(super) entry: usize,
    /// The turn's start snapshot, which identifies it.
    pub(super) snap: String,
    pub(super) all: bool,
}

#[derive(Debug, PartialEq)]
pub(super) enum WaitVerdict {
    /// Not the awaited snapshot: keep waiting.
    Keep,
    /// The awaited snapshot arrived and nothing else is running: undo now.
    Run,
    /// The awaited snapshot arrived but a turn started meanwhile: drop the undo.
    Cancel,
}

impl UndoWait {
    /// What to do when the end snapshot of (`entry`, start snapshot `snap`) arrives.
    pub(super) fn on_end_snap(&self, entry: usize, snap: &str, busy: bool) -> WaitVerdict {
        match (self.entry == entry && self.snap == snap, busy) {
            (false, _) => WaitVerdict::Keep,
            (true, false) => WaitVerdict::Run,
            (true, true) => WaitVerdict::Cancel,
        }
    }
}

#[cfg(test)]
mod undo_wait_tests {
    use super::*;

    #[test]
    fn undo_wait_fires_only_for_its_turn_and_when_idle() {
        let w = UndoWait { entry: 3, snap: "abc".into(), all: false };
        assert_eq!(w.on_end_snap(3, "abc", false), WaitVerdict::Run);
        assert_eq!(w.on_end_snap(3, "abc", true), WaitVerdict::Cancel);
        assert_eq!(w.on_end_snap(2, "abc", false), WaitVerdict::Keep);
        assert_eq!(w.on_end_snap(3, "other", false), WaitVerdict::Keep, "a new conversation reusing the index");
    }
}

#[cfg(test)]
mod never_ran_tests {
    use super::*;

    #[test]
    fn a_chain_pass_that_never_started_is_recognised() {
        let mut r = Reply::new();
        r.chain_id = Some("c".into());
        r.snap = Some("abc".into());
        r.end(State::Interrupted);
        assert!(r.never_ran());
        // it ran: parts, a session, an end snapshot (or one being taken) say so
        let mut ran = Reply::new();
        ran.chain_id = Some("c".into());
        ran.parts.push(Part::Text("hi".into()));
        ran.end(State::Failed);
        assert!(!ran.never_ran());
        let mut done = Reply::new();
        done.chain_id = Some("c".into());
        done.end(State::Done);
        assert!(!done.never_ran());
        // an ordinary turn is never a stub
        let mut plain = Reply::new();
        plain.end(State::Failed);
        assert!(!plain.never_ran());
        let mut with_end = Reply::new();
        with_end.chain_id = Some("c".into());
        with_end.snap_end = Some("e".into());
        with_end.end(State::Failed);
        assert!(!with_end.never_ran());
    }
}
