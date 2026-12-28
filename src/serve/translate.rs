//! Translation of an agent's `Event`s into the notifications a Codex client expects for a turn
//! (`item/started`, `item/agentMessage/delta`, `item/completed`, `turn/diff/updated`,
//! `thread/tokenUsage/updated`, `turn/completed`...). Pure: no I/O besides the [`Differ`].

use crate::adapters::{Approval, Asked, Event};
use crate::snapshot;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::agents::{self, Agents};
use super::subagent::{self, Child};
use super::udiff;

/// Output of a tool kept in an item, characters at most (the TUI folds it anyway).
/// `fromModel` of a `model/rerouted` that is a notification for the client, not a route.
pub const NOTIFY_MARKER: &str = "miso:notify";

pub(super) const OUTPUT_MAX: usize = 4000;

/// One file touched by the turn, as the client shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub path: String,
    /// add | delete | update
    pub kind: &'static str,
    pub diff: String,
    /// Set when the file was renamed: `path` is the old name, this the new one.
    pub moved_to: Option<String>,
}

/// Where the file diffs come from (git snapshots in production, a stub in tests).
pub trait Differ: Send {
    /// The changes of these paths since the turn started.
    fn changes(&mut self, paths: &[String]) -> Vec<Change>;
    /// The unified diff of the whole turn, as of the last `changes` call (or now).
    fn turn_diff(&mut self) -> String;
    /// The files that changed since the previous check (any `changes` or `turn_diff` call
    /// counts as one): what a shell command did. Nothing without snapshots.
    fn shell_changes(&mut self) -> Vec<Change> {
        vec![]
    }
    /// Folders (or files) a tool call is about to touch: their repositories are watched.
    fn watch(&mut self, _dirs: &[String]) {}
}

/// Past this size a changed file is named, not drawn.
const DRAW_MAX: usize = 1_000_000;

/// What the client draws of a file whose diff is huge or binary: a line, not the content.
pub fn bounded(mut c: Change) -> Change {
    if c.diff.len() > DRAW_MAX {
        c.diff = format!("Binary or large file ({} bytes)\n", c.diff.len());
    }
    c
}

/// No git repository: files are named, without diff.
pub struct NoDiff;

impl Differ for NoDiff {
    fn changes(&mut self, paths: &[String]) -> Vec<Change> {
        paths.iter().map(|p| Change { path: p.clone(), kind: "update", diff: String::new(), moved_to: None }).collect()
    }
    fn turn_diff(&mut self) -> String {
        String::new()
    }
}

enum Open {
    Command { item: Value },
    File { item: Value, paths: Vec<String> },
    Image { item: Value },
}

/// Pages of a PDF shown in the transcript for one read.
const PDF_PAGES: u32 = 3;

pub struct Translator {
    pub thread_id: String,
    pub turn_id: String,
    cwd: PathBuf,
    differ: Box<dyn Differ>,
    seq: u32,
    started_at: u64,
    /// The assistant message being streamed: (item id, text so far).
    msg: Option<(String, String)>,
    /// The tool calls running, each with its place in the order of the turn.
    tools: HashMap<String, (u32, Open)>,
    /// The files a tool call writes as they were when the turn first named them (None: absent).
    before: HashMap<String, Option<String>>,
    /// The PDFs being read, by tool call: the file and the pages asked for.
    pdfs: HashMap<String, (PathBuf, u32, Option<u32>)>,
    /// Where the previewed pages of those PDFs are rendered.
    pages_dir: PathBuf,
    total: [u64; 2],
    last: [u64; 2],
    /// `last` is a measured context (see `Event::Context`), not the totals of the turn.
    context_known: bool,
    window: Option<u64>,
    /// Every item of the turn, completed (the `turn/completed` summary).
    done: Vec<Value>,
    last_text: Option<String>,
    /// The last assistant message, as the `turn/completed` summary carries it.
    last_item: Option<Value>,
    /// How the turn ended (status, error), once `finish` ran.
    ended: Option<(String, Option<String>)>,
    /// The subagents and review passes working now (drawn under the prompt bar).
    agents: Agents,
    /// The Claude session of the turn (where its subagents' transcripts are kept).
    session: Option<String>,
    /// Whether an `Agent` call becomes a thread of its own (not when a subagent's transcript is read back).
    spawns: bool,
    /// The subagents spawned and not yet handed to the caller (see [`Translator::take_children`]).
    children: Vec<Child>,
    /// The subagents that ended and not yet handed to the caller: thread id and success.
    ended_children: Vec<(String, bool)>,
    /// Tool calls the user refused: their items end as declined.
    declined: HashSet<String>,
    /// Items announced by their approval request only.
    unlisted: HashSet<String>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub(super) fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max).collect();
        format!("{head}\n[…]")
    }
}

/// The notification `{method, params}` with its emission time, as the real server sends them.
pub fn note(method: &str, mut params: Value) -> Value {
    // the client drops an item notification without its lifecycle timestamp
    let stamp = match method {
        "item/started" => Some("startedAtMs"),
        "item/completed" => Some("completedAtMs"),
        _ => None,
    };
    if let (Some(k), Some(o)) = (stamp, params.as_object_mut()) {
        o.entry(k).or_insert_with(|| json!(now_ms()));
    }
    json!({"method": method, "params": params, "emittedAtMs": now_ms()})
}

impl Translator {
    pub fn new(thread_id: &str, turn_id: &str, cwd: &Path, differ: Box<dyn Differ>) -> Translator {
        Translator {
            thread_id: thread_id.into(),
            turn_id: turn_id.into(),
            cwd: cwd.to_path_buf(),
            differ,
            seq: 0,
            started_at: now_secs(),
            msg: None,
            tools: HashMap::new(),
            before: HashMap::new(),
            pdfs: HashMap::new(),
            pages_dir: crate::sessions::default_dir().join("serve/pdf-pages"),
            total: [0, 0],
            last: [0, 0],
            context_known: false,
            window: None,
            done: vec![],
            last_text: None,
            last_item: None,
            ended: None,
            agents: Agents::default(),
            session: None,
            spawns: true,
            children: vec![],
            ended_children: vec![],
            declined: Default::default(),
            unlisted: Default::default(),
        }
    }

    /// A translator for a transcript read back: its `Agent` calls stay plain commands.
    pub fn standalone(mut self) -> Translator {
        self.spawns = false;
        self
    }

    /// The subagents spawned since the last call: the caller keeps their record on disk.
    pub fn take_children(&mut self) -> Vec<Child> {
        std::mem::take(&mut self.children)
    }

    /// The subagents that ended since the last call.
    pub fn take_ended_children(&mut self) -> Vec<(String, bool)> {
        std::mem::take(&mut self.ended_children)
    }

    fn ids(&self) -> Value {
        json!({"threadId": self.thread_id, "turnId": self.turn_id})
    }

    fn with_ids(&self, mut extra: Value) -> Value {
        if let (Some(o), Some(i)) = (extra.as_object_mut(), self.ids().as_object()) {
            for (k, v) in i {
                o.insert(k.clone(), v.clone());
            }
        }
        extra
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-{}-{}", &self.turn_id[..self.turn_id.len().min(8)], self.seq)
    }

    fn turn_json(&self, status: &str, error: Option<&str>, items: &[Value], done: bool) -> Value {
        let ended = now_secs();
        json!({
            "id": self.turn_id,
            "clientTurnId": null,
            "rootTurnId": self.turn_id,
            "items": items,
            "itemsView": if items.is_empty() { "notLoaded" } else { "summary" },
            "status": status,
            "error": error.map(|m| json!({"message": m, "codexErrorInfo": null, "additionalDetails": null})),
            "startedAt": self.started_at,
            "completedAt": done.then_some(ended),
            "durationMs": done.then(|| ended.saturating_sub(self.started_at) * 1000),
        })
    }

    /// The response of `turn/start`.
    pub fn turn_response(&self) -> Value {
        json!({"turn": self.turn_json("inProgress", None, &[], false)})
    }

    /// Notifications that open a turn: active status, `turn/started`, the user's message.
    pub fn begin(&mut self, client_message_id: Option<&str>, input: &[Value]) -> Vec<Value> {
        let item = json!({
            "type": "userMessage",
            "id": self.next_id("user"),
            "clientId": client_message_id,
            "content": input,
        });
        let ms = now_ms();
        let mut started = item.clone();
        started["startedAtMs"] = json!(ms);
        let mut completed = item;
        completed["startedAtMs"] = json!(ms);
        completed["completedAtMs"] = json!(ms);
        completed["contentTokenCount"] = json!(0);
        self.done.push(completed.clone());
        vec![
            note("thread/status/changed", json!({"threadId": self.thread_id, "status": {"type": "active", "activeFlags": []}})),
            note("turn/started", json!({"threadId": self.thread_id, "turn": self.turn_json("inProgress", None, &[], false)})),
            note("item/started", self.with_ids(json!({"item": started}))),
            note("item/completed", self.with_ids(json!({"item": completed}))),
        ]
    }

    /// The user's message sent while the turn ran, where the agent took it in: the open message is
    /// closed first, so that the text after it reads as an answer to it.
    pub fn user_message(&mut self, client_message_id: Option<&str>, input: &[Value]) -> Vec<Value> {
        let mut out = self.close_message(None);
        let id = self.next_id("user");
        let ms = now_ms();
        let item = json!({"type": "userMessage", "id": id, "clientId": client_message_id, "content": input});
        let mut started = item.clone();
        started["startedAtMs"] = json!(ms);
        let mut completed = item;
        completed["startedAtMs"] = json!(ms);
        completed["completedAtMs"] = json!(ms);
        completed["contentTokenCount"] = json!(0);
        self.done.push(completed.clone());
        out.push(note("item/started", self.with_ids(json!({"item": started}))));
        out.push(note("item/completed", self.with_ids(json!({"item": completed}))));
        out
    }

    /// Tells the client which model Miso routed the turn to (`model/rerouted`): `label` is the
    /// display text for its status line ("GPT-6.2-Sol · low"), not a model id.
    pub fn routed(&self, from: &str, label: &str) -> Vec<Value> {
        vec![note("model/rerouted", self.with_ids(json!({"fromModel": from, "toModel": label, "reason": "highRiskCyberActivity"})))]
    }

    /// A reviewer rejected the draft: the client shows a notification (`fromModel` is
    /// [`NOTIFY_MARKER`], `toModel` the JSON of the kind and its text).
    pub fn judge_rejected(&self, text: &str) -> Vec<Value> {
        let payload = json!({"kind": "judge_rejected", "text": text}).to_string();
        vec![note(
            "model/rerouted",
            self.with_ids(json!({"fromModel": NOTIFY_MARKER, "toModel": payload, "reason": "highRiskCyberActivity"})),
        )]
    }

    /// A whole assistant message (started, one delta, completed): the route line, a warning.
    pub fn say(&mut self, text: &str, phase: &str) -> Vec<Value> {
        let id = self.next_id("msg");
        let mut out = vec![note("item/started", self.with_ids(json!({"item": Self::message(&id, "", phase)})))];
        out.push(note("item/agentMessage/delta", self.with_ids(json!({"itemId": id, "delta": text}))));
        let item = Self::message(&id, text, phase);
        out.push(note("item/completed", self.with_ids(json!({"item": item}))));
        self.done.push(item);
        out
    }

    fn message(id: &str, text: &str, phase: &str) -> Value {
        json!({"type": "agentMessage", "id": id, "text": text, "phase": phase, "memoryCitation": null})
    }

    /// Closes the streamed message, if any.
    fn close_message(&mut self, full: Option<&str>) -> Vec<Value> {
        let Some((id, buf)) = self.msg.take() else { return vec![] };
        let text = full.map(String::from).unwrap_or(buf);
        let item = Self::message(&id, &text, "final_answer");
        self.last_text = Some(text);
        self.last_item = Some(item.clone());
        self.done.push(item.clone());
        vec![note("item/completed", self.with_ids(json!({"item": item})))]
    }

    fn abs(&self, p: &str) -> String {
        let p = Path::new(p.trim());
        if p.is_absolute() {
            p.display().to_string()
        } else {
            self.cwd.join(p).display().to_string()
        }
    }

    /// Notifications for one event of the agent.
    pub fn event(&mut self, ev: Event) -> Vec<Value> {
        match ev {
            Event::TextDelta(d) => {
                let mut out = vec![];
                if self.msg.is_none() {
                    let id = self.next_id("msg");
                    out.push(note("item/started", self.with_ids(json!({"item": Self::message(&id, "", "final_answer")}))));
                    self.msg = Some((id, String::new()));
                }
                if let Some((id, buf)) = &mut self.msg {
                    buf.push_str(&d);
                    let id = id.clone();
                    out.push(note("item/agentMessage/delta", self.with_ids(json!({"itemId": id, "delta": d}))));
                }
                out
            }
            Event::Text(t) => {
                if self.msg.is_some() {
                    return self.close_message(Some(&t));
                }
                // no deltas came before (codex, agy): the message in one piece
                let out = self.say(&t, "final_answer");
                self.last_item = self.done.last().cloned();
                self.last_text = Some(t);
                out
            }
            Event::ToolCall { id, title, input } => {
                let mut out = self.close_message(None);
                let spawns = self.spawns
                    && !id.is_empty()
                    && matches!(title.split(' ').next(), Some("Agent" | "Task"))
                    && (input["prompt"].is_string() || input["subagent_type"].is_string());
                if spawns {
                    out.extend(self.spawn_start(&id, &input));
                    let linked = self.agents.link(&id, &subagent::child_uuid(&id));
                    out.extend(linked.map(|s| self.agents_note(s)));
                } else {
                    out.extend(self.tool_start(&id, &title, &input, None));
                }
                out
            }
            Event::Tool(t) => {
                let mut out = self.close_message(None);
                let id = self.next_id("tool");
                // reported after the fact: the files are already written, so the diff is known
                let paths: Vec<String> = crate::guard::tool_paths(&t, &Value::Null).iter().map(|p| self.abs(p)).collect();
                let hints = kind_hints(&t);
                self.differ.watch(&watch_dirs(&self.cwd, &t, &Value::Null));
                self.differ.watch(&paths);
                let early = (!paths.is_empty()).then(|| {
                    let mut changes = self.differ.changes(&paths);
                    // nothing known of the file: what the agent says it did (codex names add | delete | update)
                    for (c, h) in changes.iter_mut().zip(hints) {
                        if c.diff.is_empty() {
                            match h {
                                Some("add") => (c.kind, c.diff) = ("add", read_text(&c.path).unwrap_or_default()),
                                Some("delete") => c.kind = "delete",
                                _ => {}
                            }
                        }
                    }
                    changes
                });
                out.extend(self.tool_start(&id, &t, &Value::Null, early));
                out.extend(self.tool_end(&id, true, ""));
                out
            }
            Event::ToolResult { id, ok, output } => {
                // the result of the tool call that spawned a subagent ends it, unless that call only
                // launched it in the background (its `task_notification` ends it then)
                let launched = output.starts_with("Async agent launched");
                let mut out =
                    if launched { vec![] } else { self.agents.end(&id, ok).map(|s| self.agents_note(s)).into_iter().collect::<Vec<_>>() };
                if !launched {
                    self.spawn_end(&id, ok, &output);
                }
                out.extend(self.tool_end(&id, ok, &output));
                if ok {
                    out.extend(self.pdf_views(&id));
                }
                out
            }
            Event::SubagentStart { id, name, task } => {
                self.agents.start(&id, &name, &task).map(|s| self.agents_note(s)).into_iter().collect()
            }
            Event::SubagentProgress { id, activity, tokens_add, tokens } => {
                self.agents.progress(&id, activity.as_deref(), tokens_add, tokens).map(|s| self.agents_note(s)).into_iter().collect()
            }
            Event::Approval(a) => self.approval(&a),
            Event::ApprovalResolved { request, call, allowed } => {
                if allowed {
                    self.declined.remove(&call);
                } else {
                    self.declined.insert(call.clone());
                }
                let resolved = json!({"threadId": self.thread_id, "requestId": request});
                let mut out = vec![note("serverRequest/resolved", resolved)];
                // announced for the question only: no result will come for it
                if self.unlisted.contains(&call) {
                    out.extend(self.tool_end(&call, allowed, ""));
                }
                out
            }
            Event::ApprovalCancelled { .. } => vec![],
            Event::UserText { .. } => vec![],
            Event::Steered { client_id, items } => self.user_message(client_id.as_deref(), &items),
            Event::Tick => self.agents.flush().map(|s| self.agents_note(s)).into_iter().collect(),
            Event::SubagentEnd { id, ok } => {
                self.spawn_end(&id, ok, "");
                self.agents.end(&id, ok).map(|s| self.agents_note(s)).into_iter().collect()
            }
            Event::Plan(steps) => {
                let plan: Vec<Value> = steps
                    .iter()
                    .map(|(s, t)| {
                        let status = match s.as_str() {
                            "in_progress" => "inProgress",
                            "completed" => "completed",
                            _ => "pending",
                        };
                        json!({"step": t, "status": status})
                    })
                    .collect();
                vec![note("turn/plan/updated", self.with_ids(json!({"explanation": null, "plan": plan})))]
            }
            Event::Usage { input_tokens, output_tokens, .. } => {
                let (i, o) = (input_tokens.unwrap_or(0), output_tokens.unwrap_or(0));
                self.total[0] += i;
                self.total[1] += o;
                // a usage adds up every call of the turn: only a stand-in for the context
                if !self.context_known {
                    self.last = [i, o];
                }
                vec![self.usage_note()]
            }
            Event::Context { used, window } => {
                if window.is_some() {
                    self.window = window;
                }
                if let Some(u) = used {
                    self.last = [u, 0];
                    self.context_known = true;
                }
                vec![self.usage_note()]
            }
            Event::Warning(w) => self.say(&format!("⚠ {w}"), "commentary"),
            Event::Blocked(b) => self.say(&format!("✗ {b}"), "commentary"),
            Event::CachedInput(_) => vec![],
            Event::Denials(n) => self.say(&format!("✗ {n} permission request(s) denied"), "commentary"),
            // consumed by the caller (session id, model) or irrelevant to the client
            Event::Session(id) => {
                self.session = Some(id);
                vec![]
            }
            Event::Model(_) | Event::RateLimits(_) | Event::Result { .. } => vec![],
        }
    }

    /// The agent list for the client (see `agents.rs`).
    fn agents_note(&self, snapshot: Value) -> Value {
        note(
            "model/rerouted",
            self.with_ids(json!({"fromModel": agents::MARKER, "toModel": snapshot.to_string(), "reason": "highRiskCyberActivity"})),
        )
    }

    fn usage_note(&self) -> Value {
        let usage = |a: [u64; 2]| {
            json!({"totalTokens": a[0] + a[1], "inputTokens": a[0], "cachedInputTokens": 0, "cacheWriteInputTokens": 0,
                   "outputTokens": a[1], "reasoningOutputTokens": 0})
        };
        note(
            "thread/tokenUsage/updated",
            self.with_ids(json!({"tokenUsage": {"total": usage(self.total), "last": usage(self.last), "modelContextWindow": self.window}})),
        )
    }

    /// An `Agent` call: the subagent is a thread of its own (announced with `thread/started`) and
    /// the call a `collabAgentToolCall` item that names it, so the client can open it. The spawn
    /// itself is done at once; how the subagent fares is told by `agentsStates` (see `spawn_end`).
    fn spawn_start(&mut self, id: &str, input: &Value) -> Vec<Value> {
        let text = |k: &str| input[k].as_str().unwrap_or("").to_string();
        let child = Child {
            id: subagent::child_uuid(id),
            parent: self.thread_id.clone(),
            tool_use_id: id.to_string(),
            session: self.session.clone(),
            cwd: self.cwd.display().to_string(),
            description: crate::adapters::short(&text("description"), 120),
            agent_type: Some(text("subagent_type")).filter(|t| !t.is_empty()).unwrap_or_else(|| "agent".into()),
            prompt: cut(&text("prompt"), OUTPUT_MAX),
            model: input["model"].as_str().map(String::from),
            created: now_secs(),
        };
        let shown = if child.prompt.is_empty() { child.description.clone() } else { child.prompt.clone() };
        let item = json!({
            "type": "collabAgentToolCall", "id": format!("agent-{id}"), "tool": "spawnAgent", "status": "inProgress",
            "senderThreadId": self.thread_id, "receiverThreadIds": [child.id], "prompt": shown, "model": child.model,
            "reasoningEffort": null, "agentsStates": {},
        });
        let mut done = item.clone();
        done["status"] = json!("completed");
        done["agentsStates"] = json!({ child.id.clone(): {"status": "running", "message": null} });
        self.done.push(done.clone());
        let out = vec![
            note("thread/started", json!({"thread": subagent::thread_value(&child, vec![])})),
            note("item/started", self.with_ids(json!({"item": item}))),
            note("item/completed", self.with_ids(json!({"item": done}))),
        ];
        self.children.push(child);
        out
    }

    /// How the subagent ended, as the kept item tells it (the client drew the spawn long before).
    fn spawn_end(&mut self, id: &str, ok: bool, output: &str) {
        let item_id = format!("agent-{id}");
        let Some(item) = self.done.iter_mut().find(|i| i["id"] == item_id.as_str()) else { return };
        let Some(child) = item["receiverThreadIds"][0].as_str().map(String::from) else { return };
        let msg = Some(output).filter(|o| !o.is_empty()).map(|o| cut(o, OUTPUT_MAX));
        item["agentsStates"] = json!({ child.clone(): {"status": if ok { "completed" } else { "errored" }, "message": msg} });
        self.ended_children.push((child, ok));
    }

    /// The request that puts a permission of the agent to the user, after the item it is about
    /// (announced here when the agent's stream did not, as for its subagents).
    fn approval(&mut self, a: &Approval) -> Vec<Value> {
        let mut out = self.close_message(None);
        if !self.tools.contains_key(&a.call) {
            // asked again about a call already closed: it is announced again
            self.unlisted.remove(&a.call);
            let (title, input) = match &a.ask {
                Asked::Tool { name, input, .. } => {
                    (crate::adapters::claude::tool_summary(&json!({"name": name, "input": input})), input.clone())
                }
                Asked::Command { params } => (format!("Shell {}", params["command"].as_str().unwrap_or("")), Value::Null),
                Asked::Files { changes, .. } => {
                    let paths: Vec<&str> = changes.iter().filter_map(|c| c["path"].as_str()).collect();
                    ("apply_patch".to_string(), json!({"paths": paths, "changes": changes}))
                }
                Asked::Unsupported => return out,
            };
            // no patch to show: a command line names what is asked
            let title = if title.starts_with("apply_patch") && input["paths"].as_array().is_none_or(|p| p.is_empty()) {
                "Shell apply a patch".to_string()
            } else {
                title
            };
            out.extend(self.tool_start(&a.call, &title, &input, None));
            self.unlisted.insert(a.call.clone());
        }
        let Some((_, open)) = self.tools.get(&a.call) else { return out };
        let (file, item) = match open {
            Open::File { item, .. } => (true, item["id"].clone()),
            Open::Command { item } | Open::Image { item } => (false, item["id"].clone()),
        };
        let shown = match open {
            Open::File { item, paths } => paths.first().map(|p| (p.clone(), item["changes"][0]["diff"].as_str().unwrap_or("").to_string())),
            _ => None,
        };
        let mut params = self.with_ids(json!({"itemId": item, "startedAtMs": now_ms()}));
        let method = if file { "item/fileChange/requestApproval" } else { "item/commandExecution/requestApproval" };
        match &a.ask {
            Asked::Tool { name, input, note } => {
                let mut reason: Vec<String> = note.iter().cloned().collect();
                if file {
                    // a notebook edit has no diff to show: its input says what it does
                    if name == "NotebookEdit" {
                        reason.push(input.to_string());
                    }
                    // the item was drawn when the call was announced: what the user says yes to is
                    // what the call does now, so any difference is spelled out
                    if let Some((path, shown)) = shown {
                        if let Some(real) = pending_diff(&path, name, input).filter(|d| *d != shown) {
                            let real = if real.is_empty() { "no change".to_string() } else { real };
                            reason.push(format!("the file changed since the diff above, this call now does:\n{real}"));
                        }
                    }
                } else {
                    // all of it: the user answers for what is shown
                    let command = match input["command"].as_str().filter(|_| name == "Bash") {
                        Some(c) => c.to_string(),
                        None => format!("{name} {input}"),
                    };
                    if input["dangerouslyDisableSandbox"] == true {
                        reason.push("runs outside the sandbox".into());
                    }
                    params["command"] = json!(command);
                    params["cwd"] = json!(self.cwd.display().to_string());
                    params["commandActions"] = json!([{"type": "unknown", "command": command}]);
                }
                if !reason.is_empty() {
                    params["reason"] = json!(reason.join(" · "));
                }
            }
            // codex's own words; no policy amendment is forwarded, the client cannot offer one
            Asked::Command { params: p } | Asked::Files { params: p, .. } => {
                let keys: &[&str] =
                    if file { &["reason", "grantRoot"] } else { &["command", "cwd", "commandActions", "reason", "networkApprovalContext"] };
                for k in keys {
                    if !p[*k].is_null() {
                        params[*k] = p[*k].clone();
                    }
                }
            }
            Asked::Unsupported => return out,
        }
        if !file {
            // told nothing, the client offers yes or stop only
            let session = super::approvals::session_key(a).is_some();
            params["availableDecisions"] =
                if session { json!(["accept", "acceptForSession", "decline", "cancel"]) } else { json!(["accept", "decline", "cancel"]) };
        }
        out.push(json!({"id": a.request, "method": method, "params": params}));
        out
    }

    fn tool_start(&mut self, id: &str, title: &str, input: &Value, early: Option<Vec<Change>>) -> Vec<Value> {
        // already announced by its approval request
        if !id.is_empty() && self.unlisted.contains(id) {
            return vec![];
        }
        self.seq += 1;
        let item_id =
            if id.is_empty() { format!("exec-{}-{}", &self.turn_id[..self.turn_id.len().min(8)], self.seq) } else { format!("exec-{id}") };
        let paths = crate::guard::tool_paths(title, input);
        let ms = now_ms();
        if let Some(path) = self.image_of(title, input) {
            let item = json!({"type": "imageView", "id": item_id, "path": path});
            self.tools.insert(id.to_string(), (self.seq, Open::Image { item: item.clone() }));
            return vec![note("item/started", self.with_ids(json!({"item": item})))];
        }
        if let Some(pdf) = self.pdf_of(title, input) {
            self.pdfs.insert(id.to_string(), pdf);
        }
        if paths.is_empty() {
            let (command, actions) = command_of(title, input);
            self.differ.watch(&watch_dirs(&self.cwd, &command, input));
            let item = json!({
                "type": "commandExecution", "id": item_id, "command": command, "cwd": self.cwd.display().to_string(),
                "processId": null, "source": "agent", "status": "inProgress", "commandActions": actions,
                "aggregatedOutput": null, "exitCode": null, "durationMs": null, "startedAtMs": ms,
            });
            self.tools.insert(id.to_string(), (self.seq, Open::Command { item: item.clone() }));
            vec![note("item/started", self.with_ids(json!({"item": item})))]
        } else {
            let abs: Vec<String> = paths.iter().map(|p| self.abs(p)).collect();
            // the client draws the item when it starts: show what the call says it writes
            let changes = self.announced(title, input, &abs, early);
            let item = json!({"type": "fileChange", "id": item_id, "changes": changes, "status": "inProgress"});
            self.tools.insert(id.to_string(), (self.seq, Open::File { item: item.clone(), paths: abs }));
            vec![note("item/started", self.with_ids(json!({"item": item})))]
        }
    }

    /// The absolute path of an existing image a read/view tool call opens (the client previews it).
    fn image_of(&self, title: &str, input: &Value) -> Option<String> {
        self.read_file(title, input, &["png", "jpg", "jpeg", "gif", "webp", "bmp"])
    }

    /// The existing PDF a read tool call opens, with the pages it asks for (`"3"`, `"2-5"`; all of them when absent).
    fn pdf_of(&self, title: &str, input: &Value) -> Option<(PathBuf, u32, Option<u32>)> {
        let path = self.read_file(title, input, &["pdf"])?;
        let pages = input["pages"].as_str().unwrap_or("");
        let (first, last) = pages.split_once('-').unwrap_or((pages, pages));
        let page = |s: &str| s.trim().parse::<u32>().ok();
        Some((path.into(), page(first).unwrap_or(1), page(last)))
    }

    /// The pages of a PDF that was read, as image views after its read. A PDF that cannot be rendered adds nothing.
    fn pdf_views(&mut self, id: &str) -> Vec<Value> {
        let Some((pdf, first, last)) = self.pdfs.remove(id) else { return vec![] };
        let tools = crate::view::pdf::Tools::default();
        let pages = crate::view::pdf::preview_pages(&tools, &pdf, &self.pages_dir, first, last, PDF_PAGES).unwrap_or_default();
        let mut out = vec![];
        for png in pages {
            self.seq += 1;
            let id = format!("exec-pdf-{}-{}", &self.turn_id[..self.turn_id.len().min(8)], self.seq);
            let item = json!({"type": "imageView", "id": id, "path": png.display().to_string()});
            self.done.push(item.clone());
            out.push(note("item/started", self.with_ids(json!({"item": item}))));
            out.push(note("item/completed", self.with_ids(json!({"item": item}))));
        }
        out
    }

    /// The absolute path of the existing file a read/view tool call opens, when it has one of these extensions.
    fn read_file(&self, title: &str, input: &Value, extensions: &[&str]) -> Option<String> {
        let (name, rest) = title.split_once(' ').unwrap_or((title, ""));
        if !matches!(name, "Read" | "read_file" | "view_file" | "view_image" | "view_image_file") {
            return None;
        }
        let raw = input["file_path"].as_str().or_else(|| input["path"].as_str()).or_else(|| input["AbsolutePath"].as_str()).unwrap_or(rest);
        let raw = raw.trim();
        let ext = Path::new(raw).extension()?.to_string_lossy().to_lowercase();
        if !extensions.contains(&ext.as_str()) {
            return None;
        }
        let abs = self.abs(raw);
        Path::new(&abs).is_file().then_some(abs)
    }

    /// The `changes` of a file item at its start: the diff when it is known, else what the call's
    /// input says, drawn against the file as it is (the client draws the item once, when it starts).
    fn announced(&mut self, title: &str, input: &Value, abs: &[String], early: Option<Vec<Change>>) -> Vec<Value> {
        if let Some(c) = early {
            return changes_json(c);
        }
        // a codex patch still to apply: its own diffs are the only ones there are
        if let Some(c) = input["changes"].as_array().filter(|_| title.starts_with("apply_patch")) {
            return c.clone();
        }
        let name = title.split(' ').next().unwrap_or("");
        let mut out = vec![];
        for p in abs {
            let old = self.before.entry(p.clone()).or_insert_with(|| read_text(p)).clone();
            let (kind, diff) = match name {
                "Write" => {
                    let new = input["content"].as_str().unwrap_or_default();
                    match old {
                        None => ("add", new.to_string()),
                        Some(old) => ("update", udiff::hunks(&old, new)),
                    }
                }
                "Edit" | "MultiEdit" => {
                    let edits: Vec<&Value> =
                        if name == "Edit" { vec![input] } else { input["edits"].as_array().into_iter().flatten().collect() };
                    let diff = old.as_deref().and_then(|old| self.apply_edits(p, old, &edits)).map(|(base, new)| udiff::hunks(&base, &new));
                    // an edit that fits neither text is shown as the call says it, never as another one
                    ("update", diff.unwrap_or_else(|| raw_edits(&edits)))
                }
                _ => ("update", String::new()),
            };
            // the file is already as the call leaves it (it ran before we looked): the snapshots know
            let known =
                diff.is_empty().then(|| self.differ.changes(std::slice::from_ref(p)).pop()).flatten().filter(|c| !c.diff.is_empty());
            out.push(known.unwrap_or(Change { path: p.clone(), kind, diff, moved_to: None }));
        }
        changes_json(out)
    }

    /// The text before and after `edits`. The file may already hold the result (the agent is
    /// quicker than the client): then the text before is rebuilt from it, and remembered. None when
    /// the edits fit neither.
    fn apply_edits(&mut self, path: &str, old: &str, edits: &[&Value]) -> Option<(String, String)> {
        let apply = |text: &str, rev: bool| -> Option<String> {
            let mut t = text.to_string();
            for e in edits {
                let (from, to) = (e["old_string"].as_str()?, e["new_string"].as_str()?);
                let (from, to) = if rev { (to, from) } else { (from, to) };
                if from.is_empty() || !t.contains(from) {
                    return None;
                }
                t = if e["replace_all"].as_bool() == Some(true) { t.replace(from, to) } else { t.replacen(from, to, 1) };
            }
            Some(t)
        };
        if let Some(new) = apply(old, false) {
            return Some((old.to_string(), new));
        }
        if let Some(base) = apply(old, true) {
            self.before.insert(path.to_string(), Some(base.clone()));
            return Some((base, old.to_string()));
        }
        None
    }

    fn tool_end(&mut self, id: &str, ok: bool, output: &str) -> Vec<Value> {
        let Some((_, open)) = self.tools.remove(id) else { return vec![] };
        let status = match (self.declined.contains(id), ok) {
            (true, _) => "declined",
            (false, true) => "completed",
            (false, false) => "failed",
        };
        let ok = ok && status != "declined";
        match open {
            Open::Command { mut item } => {
                item["status"] = json!(status);
                item["aggregatedOutput"] = json!(cut(output, OUTPUT_MAX));
                item["exitCode"] = json!(if ok { 0 } else { 1 });
                let started = item["startedAtMs"].as_u64().unwrap_or_else(now_ms);
                item["durationMs"] = json!(now_ms().saturating_sub(started));
                self.done.push(item.clone());
                let mut out = vec![note("item/completed", self.with_ids(json!({"item": item.clone()})))];
                // a command may write, delete or move files: what it changed is a file item of its own
                let reads_only = item["commandActions"].as_array().is_some_and(|a| {
                    !a.is_empty() && a.iter().all(|x| matches!(x["type"].as_str(), Some("read" | "listFiles" | "search")))
                });
                if !reads_only {
                    self.before.clear();
                    let changes: Vec<Change> = self.differ.shell_changes().into_iter().map(bounded).collect();
                    if !changes.is_empty() {
                        self.seq += 1;
                        let id = format!("exec-sh-{}-{}", &self.turn_id[..self.turn_id.len().min(8)], self.seq);
                        let file = json!({"type": "fileChange", "id": id, "changes": changes_json(changes), "status": "inProgress"});
                        out.push(note("item/started", self.with_ids(json!({"item": file.clone()}))));
                        let mut done = file;
                        done["status"] = json!("completed");
                        self.done.push(done.clone());
                        out.push(note("item/completed", self.with_ids(json!({"item": done}))));
                        let diff = self.differ.turn_diff();
                        out.push(note("turn/diff/updated", self.with_ids(json!({"diff": diff}))));
                    }
                }
                out
            }
            Open::Image { item } => {
                self.done.push(item.clone());
                vec![note("item/completed", self.with_ids(json!({"item": item})))]
            }
            Open::File { mut item, paths } => {
                let mut out = vec![];
                // the next call starts from what this one left
                for p in &paths {
                    self.before.insert(p.clone(), read_text(p));
                }
                if ok {
                    // the diff of the snapshots, or what the start announced when there is none
                    let known = item["changes"].as_array().cloned().unwrap_or_default();
                    let mut changes = self.differ.changes(&paths);
                    for (c, k) in changes.iter_mut().zip(&known) {
                        if c.diff.is_empty() {
                            c.diff = k["diff"].as_str().unwrap_or_default().to_string();
                            c.kind = match k["kind"]["type"].as_str() {
                                Some("add") => "add",
                                Some("delete") => "delete",
                                _ => "update",
                            };
                        }
                    }
                    item["changes"] = Value::Array(changes_json(changes));
                }
                item["status"] = json!(status);
                self.done.push(item.clone());
                out.push(note("item/completed", self.with_ids(json!({"item": item}))));
                if ok {
                    let diff = self.differ.turn_diff();
                    out.push(note("turn/diff/updated", self.with_ids(json!({"diff": diff}))));
                }
                out
            }
        }
    }

    /// The end of the turn: pending message and tools are closed, then the idle status and
    /// `turn/completed`. `status` is completed | failed | interrupted.
    pub fn finish(&mut self, status: &str, error: Option<&str>) -> Vec<Value> {
        self.ended = Some((status.to_string(), error.map(String::from)));
        let mut out = self.close_message(None);
        out.extend(self.agents.clear().map(|s| self.agents_note(s)));
        let pending: Vec<String> = self.tools.keys().cloned().collect();
        for id in pending {
            out.extend(self.tool_end(&id, status == "completed", ""));
        }
        let diff = self.differ.turn_diff();
        if !diff.is_empty() {
            out.push(note("turn/diff/updated", self.with_ids(json!({"diff": diff}))));
        }
        // the client draws the answer of `turn/completed` again at the end of the turn: only when
        // it really is the last thing said (commentary after it, as in a review, would make it
        // appear twice, or show a rejected draft as the final answer)
        let final_items: Vec<Value> =
            self.last_item.clone().filter(|i| self.done.last().is_some_and(|d| d["id"] == i["id"])).into_iter().collect();
        out.push(note("thread/status/changed", json!({"threadId": self.thread_id, "status": {"type": "idle"}})));
        out.push(note("turn/completed", json!({"threadId": self.thread_id, "turn": self.turn_json(status, error, &final_items, true)})));
        out
    }

    /// The turn with all its items, as `thread/read` and `thread/resume` hand it back later.
    pub fn history_turn(&self) -> Value {
        let (status, error) = self.ended.clone().unwrap_or_else(|| ("completed".into(), None));
        self.full_turn(&status, error.as_deref(), self.done.iter(), true)
    }

    /// The turn while it runs: the finished items, then the tool calls still in progress.
    pub fn live_turn(&self) -> Value {
        let mut open: Vec<&(u32, Open)> = self.tools.values().collect();
        open.sort_by_key(|(n, _)| *n);
        let open = open.into_iter().map(|(_, o)| match o {
            Open::Command { item } | Open::File { item, .. } | Open::Image { item } => item,
        });
        self.full_turn("inProgress", None, self.done.iter().chain(open), false)
    }

    fn full_turn<'a>(&self, status: &str, error: Option<&str>, items: impl Iterator<Item = &'a Value>, done: bool) -> Value {
        let ms = self.started_at * 1000;
        let items: Vec<Value> = items
            .map(|i| {
                let mut i = i.clone();
                if let Some(o) = i.as_object_mut() {
                    o.entry("startedAtMs").or_insert_with(|| json!(ms));
                    if done || o.get("status").is_none_or(|s| s != "inProgress") {
                        o.entry("completedAtMs").or_insert_with(|| json!(ms));
                    }
                }
                i
            })
            .collect();
        let mut t = self.turn_json(status, error, &items, done);
        t["itemsView"] = json!("full");
        t
    }

    /// Replaces where the file diffs come from (once the working folder is known to be a repository).
    pub fn set_differ(&mut self, d: Box<dyn Differ>) {
        self.differ = d;
    }

    /// Closes the open message and tools without ending the turn (between two passes).
    pub fn flush(&mut self) -> Vec<Value> {
        let mut out = self.close_message(None);
        let pending: Vec<String> = self.tools.keys().cloned().collect();
        for id in pending {
            out.extend(self.tool_end(&id, true, ""));
        }
        out
    }
}

/// The edits of a call as it words them.
fn raw_edits(edits: &[&Value]) -> String {
    edits.iter().map(|e| edit_diff(e["old_string"].as_str().unwrap_or(""), e["new_string"].as_str().unwrap_or(""))).collect()
}

/// What a file call of claude that waits for its approval would do to the file as it is now.
fn pending_diff(path: &str, name: &str, input: &Value) -> Option<String> {
    let now = read_text(path);
    match name {
        "Write" => {
            let new = input["content"].as_str().unwrap_or_default();
            Some(now.map_or_else(|| new.to_string(), |old| udiff::hunks(&old, new)))
        }
        "Edit" | "MultiEdit" => {
            let edits: Vec<&Value> = if name == "Edit" { vec![input] } else { input["edits"].as_array().into_iter().flatten().collect() };
            let mut text = now?;
            let old = text.clone();
            for e in &edits {
                let (from, to) = (e["old_string"].as_str()?, e["new_string"].as_str()?);
                if from.is_empty() || !text.contains(from) {
                    return Some(raw_edits(&edits));
                }
                text = if e["replace_all"] == true { text.replace(from, to) } else { text.replacen(from, to, 1) };
            }
            Some(udiff::hunks(&old, &text))
        }
        _ => None,
    }
}

/// A hunk replacing `old` by `new` (the client only needs something to colour).
fn edit_diff(old: &str, new: &str) -> String {
    let lines = |t: &str, c: char| t.lines().map(|l| format!("{c}{l}\n")).collect::<String>();
    let n = |t: &str| t.lines().count();
    format!("@@ -1,{} +1,{} @@\n{}{}", n(old), n(new), lines(old, '-'), lines(new, '+'))
}

/// The file as text, if it exists and is small enough to diff.
/// A file against the HEAD of the git repository holding it: deleted, added or updated, with
/// the content a client draws (the old text of a deleted file, the new text of an added one).
pub fn vs_head(path: &str) -> Change {
    let now = read_text(path);
    let head = snapshot::head_text(Path::new(path)).flatten();
    let (kind, diff) = match (head, now) {
        (Some(h), None) => ("delete", h),
        (None, Some(n)) => ("add", n),
        (Some(h), Some(n)) => ("update", udiff::hunks(&h, &n)),
        (None, None) => ("update", String::new()),
    };
    Change { path: path.to_string(), kind, diff, moved_to: None }
}

fn read_text(path: &str) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() <= 2_000_000)
        .then(|| std::fs::read(path).ok())
        .flatten()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// The `changes` of a file item as the real server sends them. A file deleted and one added with
/// the same content are one move: an update of the old path with `move_path`.
/// The kinds a `files: a (add), b (delete)` title (codex exec) announces, in path order.
fn kind_hints(title: &str) -> Vec<Option<&'static str>> {
    let Some(body) = title.strip_prefix("files:") else { return vec![] };
    let mut items: Vec<&str> = body.trim().split(", ").collect();
    if body.ends_with('…') {
        items.pop();
    }
    items
        .iter()
        .map(|i| match i.rsplit_once(" (").map(|(_, k)| k.trim_end_matches(')')) {
            Some("add") => Some("add"),
            Some("delete") => Some("delete"),
            _ => None,
        })
        .collect()
}

fn changes_json(changes: Vec<Change>) -> Vec<Value> {
    // delete index -> add index
    let mut moves: HashMap<usize, usize> = HashMap::new();
    for (i, c) in changes.iter().enumerate().filter(|(_, c)| c.kind == "delete" && !c.diff.is_empty()) {
        let taken: Vec<usize> = moves.values().copied().collect();
        if let Some(j) = changes.iter().enumerate().position(|(j, d)| d.kind == "add" && d.diff == c.diff && !taken.contains(&j)) {
            moves.insert(i, j);
        }
    }
    let target: Vec<usize> = moves.values().copied().collect();
    changes
        .iter()
        .enumerate()
        .filter(|(i, _)| !target.contains(i))
        .map(|(i, c)| match moves.get(&i) {
            _ if c.moved_to.is_some() => {
                json!({"path": c.path, "kind": {"type": "update", "move_path": c.moved_to}, "diff": c.diff})
            }
            Some(j) => json!({"path": c.path, "kind": {"type": "update", "move_path": changes[*j].path}, "diff": ""}),
            None => json!({"path": c.path, "kind": kind_json(c.kind), "diff": c.diff}),
        })
        .collect()
}

fn kind_json(k: &str) -> Value {
    match k {
        "add" => json!({"type": "add"}),
        "delete" => json!({"type": "delete"}),
        _ => json!({"type": "update", "move_path": null}),
    }
}

/// The command shown for a tool call and its classification for the "Explored / Ran" grouping.
fn command_of(title: &str, input: &Value) -> (String, Value) {
    let (name, rest) = title.split_once(' ').unwrap_or((title, ""));
    let shell = matches!(name, "Bash" | "Shell" | "exec_command" | "run_command");
    let command = if shell { input["command"].as_str().map(String::from).unwrap_or_else(|| rest.to_string()) } else { title.to_string() };
    let path = input["file_path"].as_str().or_else(|| input["path"].as_str()).unwrap_or(rest).to_string();
    let action = match name {
        "Read" | "NotebookRead" | "read_file" | "view_file" => {
            let n = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.clone());
            json!({"type": "read", "command": command, "name": n, "path": path})
        }
        "Glob" | "LS" | "list_dir" | "list_files" => json!({"type": "listFiles", "command": command, "path": null}),
        "Grep" | "grep_search" | "find_by_name" => {
            json!({"type": "search", "command": command, "query": input["pattern"].as_str().unwrap_or(rest), "path": null})
        }
        _ => json!({"type": "unknown", "command": command}),
    };
    (command, json!([action]))
}

/// Splits a git diff into `(path, kind, body)` per file; `body` is the content for an added or
/// deleted file and the hunks for an update, as the real server sends them.
pub fn split_git_diff(diff: &str) -> Vec<(String, &'static str, String)> {
    split_git_diff_full(diff).into_iter().map(|(p, _, k, b)| (p, k, b)).collect()
}

/// As `split_git_diff`, with the old name of a renamed file (`diff -M`): `(path, renamed_from, kind, body)`.
pub fn split_git_diff_full(diff: &str) -> Vec<(String, Option<String>, &'static str, String)> {
    let mut out = vec![];
    for section in diff.split("diff --git ").skip(1) {
        let head = section.lines().next().unwrap_or("");
        let Some(path) = head.rsplit_once(" b/").map(|(_, b)| b.to_string()) else { continue };
        let from = section.lines().find_map(|l| l.strip_prefix("rename from ")).map(String::from);
        let kind = if section.contains("\nnew file mode") {
            "add"
        } else if section.contains("\ndeleted file mode") {
            "delete"
        } else {
            "update"
        };
        if section.contains("\nBinary files ") {
            out.push((path, from, kind, "Binary file\n".to_string()));
            continue;
        }
        let hunks = section.find("\n@@").map(|i| &section[i + 1..]).unwrap_or("");
        let body = match kind {
            "update" => hunks.to_string(),
            _ => hunks.lines().skip(1).map(|l| format!("{}\n", l.get(1..).unwrap_or(""))).collect::<String>(),
        };
        out.push((path, from, kind, body));
    }
    out
}

/// The commands' hints of where a tool call works: its own folder fields, a `cd` and the
/// absolute or `~` paths of its arguments (relative to `cwd`).
pub fn watch_dirs(cwd: &Path, command: &str, input: &Value) -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let abs = |raw: &str| -> Option<String> {
        let raw = raw.trim_matches(|c| c == '"' || c == '\'' || c == ';' || c == '(' || c == ')');
        let p = if let Some(r) = raw.strip_prefix("~/") {
            Path::new(&home).join(r)
        } else if raw == "~" {
            PathBuf::from(&home)
        } else if raw.starts_with('/') {
            PathBuf::from(raw)
        } else {
            return None;
        };
        Some(p.display().to_string())
    };
    let mut out: Vec<String> =
        ["workdir", "cwd", "working_directory", "dir"].iter().filter_map(|k| input[*k].as_str()).filter_map(abs).collect();
    let toks: Vec<&str> = command.split_whitespace().collect();
    for (i, t) in toks.iter().enumerate() {
        if *t == "cd" {
            if let Some(d) = toks.get(i + 1) {
                let d = d.trim_matches(|c| c == '"' || c == '\'' || c == ';');
                out.extend(abs(d).or_else(|| (!d.starts_with('-')).then(|| cwd.join(d).display().to_string())));
            }
        } else {
            out.extend(abs(t));
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_turn_summary_carries_the_answer_only_when_nothing_followed_it() {
        let completed = |v: &[Value]| v.iter().find(|n| n["method"] == "turn/completed").unwrap()["params"]["turn"]["items"].clone();
        let mut t = Translator::new("th", "turnturn-1", Path::new("/w"), Box::new(NoDiff));
        t.event(Event::Text("answer".into()));
        assert_eq!(completed(&t.finish("completed", None)).as_array().unwrap().len(), 1);
        // commentary after the answer (a review summary): the client must not draw the answer again
        let mut t = Translator::new("th", "turnturn-2", Path::new("/w"), Box::new(NoDiff));
        t.event(Event::Text("rejected draft".into()));
        t.say("◆ fusion·high summary", "commentary");
        assert_eq!(completed(&t.finish("completed", None)).as_array().unwrap().len(), 0);
        // a later pass's answer is the one it carries
        t.event(Event::Text("escalated answer".into()));
        let v = t.finish("completed", None);
        assert_eq!(completed(&v)[0]["text"], "escalated answer");
    }

    fn spawn_call(id: &str) -> Event {
        Event::ToolCall {
            id: id.into(),
            title: "Agent List the files".into(),
            input: json!({"subagent_type": "Explore", "description": "List the files", "prompt": "list them all"}),
        }
    }

    #[test]
    fn an_agent_call_is_a_collab_item_naming_a_thread_of_a_subagent_of_the_current_thread() {
        let mut t = Translator::new("parent-1", "turnturn-1", Path::new("/w"), Box::new(NoDiff));
        t.event(Event::Session("sess-9".into()));
        let out = t.event(spawn_call("toolu_A"));
        let child = subagent::child_uuid("toolu_A");
        assert_eq!(
            out.iter().map(|n| n["method"].as_str().unwrap()).collect::<Vec<_>>(),
            ["thread/started", "item/started", "item/completed"]
        );
        let item = &out[2]["params"]["item"];
        assert_eq!(item["type"], "collabAgentToolCall");
        assert_eq!(item["tool"], "spawnAgent");
        assert_eq!(item["senderThreadId"], "parent-1");
        assert_eq!(item["receiverThreadIds"], json!([child]));
        assert_eq!(item["prompt"], "list them all");
        assert_eq!(out[1]["params"]["item"]["status"], "inProgress");
        // the thread the client confirms: a threadSpawn sub-agent whose parent is the current thread
        let th = &out[0]["params"]["thread"];
        assert_eq!(th["id"], child.as_str());
        assert_eq!(th["source"]["subAgent"]["thread_spawn"]["parent_thread_id"], "parent-1");
        assert_eq!(th["agentRole"], "Explore");
        assert_eq!(th["canAcceptDirectInput"], false);
        // what the caller keeps: where the transcript is
        let kept = t.take_children();
        assert_eq!((kept.len(), kept[0].session.as_deref(), kept[0].tool_use_id.as_str()), (1, Some("sess-9"), "toolu_A"));
        assert!(t.take_children().is_empty());
    }

    #[test]
    fn the_result_of_the_agent_call_completes_the_subagent_in_the_kept_item() {
        let mut t = Translator::new("parent-1", "turnturn-2", Path::new("/w"), Box::new(NoDiff));
        t.event(spawn_call("toolu_B"));
        let out = t.event(Event::ToolResult { id: "toolu_B".into(), ok: true, output: "2 files".into() });
        assert!(out.iter().all(|n| n["method"] != "item/started"), "no second row: {out:?}");
        t.finish("completed", None);
        let turn = t.history_turn();
        let item = turn["items"].as_array().unwrap().iter().find(|i| i["type"] == "collabAgentToolCall").expect("kept in the history");
        let state = &item["agentsStates"][subagent::child_uuid("toolu_B")];
        assert_eq!((state["status"].as_str(), state["message"].as_str()), (Some("completed"), Some("2 files")));
        // a failed call
        let mut t = Translator::new("parent-1", "turnturn-3", Path::new("/w"), Box::new(NoDiff));
        t.event(spawn_call("toolu_C"));
        t.event(Event::ToolResult { id: "toolu_C".into(), ok: false, output: "boom".into() });
        let item = t.history_turn()["items"][0].clone();
        assert_eq!(item["agentsStates"][subagent::child_uuid("toolu_C")]["status"], "errored");
    }

    #[test]
    fn a_standalone_translator_keeps_agent_calls_as_commands() {
        let mut t = Translator::new("c", "turnturn-4", Path::new("/w"), Box::new(NoDiff)).standalone();
        let out = t.event(spawn_call("toolu_D"));
        assert_eq!(out[0]["params"]["item"]["type"], "commandExecution");
        assert!(t.take_children().is_empty());
    }

    struct Stub;
    impl Differ for Stub {
        fn changes(&mut self, paths: &[String]) -> Vec<Change> {
            paths.iter().map(|p| Change { path: p.clone(), kind: "add", diff: "hi\n".into(), moved_to: None }).collect()
        }
        fn turn_diff(&mut self) -> String {
            "diff --git a/n.txt b/n.txt\n".into()
        }
    }

    struct Shell;
    impl Differ for Shell {
        fn changes(&mut self, _: &[String]) -> Vec<Change> {
            vec![]
        }
        fn turn_diff(&mut self) -> String {
            String::new()
        }
        fn shell_changes(&mut self) -> Vec<Change> {
            vec![
                Change { path: "/work/old.py".into(), kind: "delete", diff: "a\n".into(), moved_to: None },
                Change { path: "/work/snake.py".into(), kind: "add", diff: "b\n".into(), moved_to: None },
            ]
        }
    }

    #[test]
    fn a_command_that_changed_files_is_followed_by_a_file_item_whatever_the_agent() {
        // agy reports a command after the fact, as a bare `Tool`
        let mut t = Translator::new("th", "01234567-turn", Path::new("/work"), Box::new(Shell));
        let out = t.event(Event::Tool("run_command rm old.py".into()));
        let m = methods(&out);
        assert_eq!(&m[m.len() - 4..m.len() - 1], ["item/completed", "item/started", "item/completed"], "{m:?}");
        let file = &out[m.len() - 3]["params"]["item"];
        assert_eq!(file["type"], "fileChange");
        assert_eq!(file["changes"][0]["kind"]["type"], "delete");
        assert_eq!(file["changes"][0]["diff"], "a\n");
        assert_eq!(file["changes"][1]["kind"]["type"], "add");
        // a read-only command changes nothing
        let out = t.event(Event::Tool("Read /work/x".into()));
        assert!(
            !methods(&out).contains(&"turn/diff/updated".to_string()) || out.iter().all(|n| n["params"]["item"]["type"] != "fileChange")
        );
    }

    fn methods(v: &[Value]) -> Vec<String> {
        v.iter().map(|n| n["method"].as_str().unwrap().to_string()).collect()
    }

    fn tr() -> Translator {
        Translator::new("th", "01234567-turn", Path::new("/work"), Box::new(Stub))
    }

    #[test]
    fn begin_opens_the_turn_and_echoes_the_user_message() {
        let mut t = tr();
        let n = t.begin(Some("cid"), &[json!({"type": "text", "text": "hi", "text_elements": []})]);
        assert_eq!(methods(&n), ["thread/status/changed", "turn/started", "item/started", "item/completed"]);
        assert_eq!(n[3]["params"]["item"]["type"], "userMessage");
        assert_eq!(n[3]["params"]["item"]["clientId"], "cid");
        assert_eq!(n[0]["params"]["status"]["type"], "active");
    }

    #[test]
    fn deltas_then_the_whole_message_make_one_item() {
        let mut t = tr();
        let mut all = t.event(Event::TextDelta("po".into()));
        all.extend(t.event(Event::TextDelta("ng".into())));
        all.extend(t.event(Event::Text("pong".into())));
        assert_eq!(methods(&all), ["item/started", "item/agentMessage/delta", "item/agentMessage/delta", "item/completed"]);
        assert_eq!(all[3]["params"]["item"]["text"], "pong");
        assert_eq!(all[3]["params"]["item"]["phase"], "final_answer");
    }

    #[test]
    fn a_message_without_deltas_is_sent_in_one_piece() {
        let mut t = tr();
        let n = t.event(Event::Text("done".into()));
        assert_eq!(methods(&n), ["item/started", "item/agentMessage/delta", "item/completed"]);
    }

    #[test]
    fn shell_calls_become_command_executions() {
        let mut t = tr();
        let s = t.event(Event::ToolCall { id: "t1".into(), title: "Bash ls -la".into(), input: json!({"command": "ls -la"}) });
        assert_eq!(s[0]["params"]["item"]["type"], "commandExecution");
        assert_eq!(s[0]["params"]["item"]["command"], "ls -la");
        assert_eq!(s[0]["params"]["item"]["status"], "inProgress");
        let e = t.event(Event::ToolResult { id: "t1".into(), ok: true, output: "a\nb".into() });
        let it = &e[0]["params"]["item"];
        assert_eq!(
            (it["status"].as_str(), it["exitCode"].as_i64(), it["aggregatedOutput"].as_str()),
            (Some("completed"), Some(0), Some("a\nb"))
        );
        let f = t.event(Event::ToolCall { id: "t2".into(), title: "Shell false".into(), input: Value::Null });
        assert_eq!(f[0]["params"]["item"]["command"], "false");
        let e = t.event(Event::ToolResult { id: "t2".into(), ok: false, output: "no".into() });
        assert_eq!(e[0]["params"]["item"]["status"], "failed");
        assert_eq!(e[0]["params"]["item"]["exitCode"], 1);
    }

    #[test]
    fn reads_are_classified_for_the_explored_grouping() {
        let mut t = tr();
        let s = t.event(Event::ToolCall { id: "r".into(), title: "Read /w/src/a.rs".into(), input: json!({"file_path": "/w/src/a.rs"}) });
        let a = &s[0]["params"]["item"]["commandActions"][0];
        assert_eq!((a["type"].as_str(), a["name"].as_str(), a["path"].as_str()), (Some("read"), Some("a.rs"), Some("/w/src/a.rs")));
    }

    #[test]
    fn reading_an_image_becomes_an_image_view() {
        let dir = std::env::temp_dir().join(format!("miso-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Shot.PNG"), b"x").unwrap();
        std::fs::write(dir.join("a.rs"), b"x").unwrap();
        let mut t = Translator::new("th", "tu", &dir, Box::new(NoDiff));
        let abs = dir.join("Shot.PNG").display().to_string();
        let s = t.event(Event::ToolCall { id: "i".into(), title: format!("Read {abs}"), input: json!({"file_path": abs}) });
        let it = &s[0]["params"]["item"];
        assert_eq!((it["type"].as_str(), it["path"].as_str()), (Some("imageView"), Some(abs.as_str())));
        assert!(s[0]["params"]["startedAtMs"].is_u64());
        let e = t.event(Event::ToolResult { id: "i".into(), ok: true, output: String::new() });
        assert_eq!(e[0]["method"], "item/completed");
        assert!(e[0]["params"]["completedAtMs"].is_u64());
        // relative path, resolved against the turn cwd; agy reports it in the title only
        let s = t.event(Event::Tool("view_file Shot.PNG".into()));
        assert_eq!(s[0]["params"]["item"]["path"].as_str(), Some(abs.as_str()));
        // not an image, or a missing one: still a command
        let s = t.event(Event::ToolCall { id: "r".into(), title: "Read a.rs".into(), input: json!({"file_path": "a.rs"}) });
        assert_eq!(s[0]["params"]["item"]["type"], "commandExecution");
        let s = t.event(Event::ToolCall { id: "m".into(), title: "Read gone.png".into(), input: json!({"file_path": "gone.png"}) });
        assert_eq!(s[0]["params"]["item"]["type"], "commandExecution");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reading_a_pdf_shows_the_pages_it_asked_for() {
        if std::process::Command::new("pdftoppm").arg("-v").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("miso-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let kids: String = (0..5).map(|i| format!("{} 0 R ", i + 3)).collect();
        let mut pdf = format!("%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Count 5/Kids[{kids}]>>endobj\n");
        for i in 0..5 {
            pdf += &format!("{} 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 140]>>endobj\n", i + 3);
        }
        pdf += "trailer<</Root 1 0 R>>\n%%EOF";
        std::fs::write(dir.join("notes.pdf"), pdf).unwrap();
        let mut t = Translator::new("th", "tu", &dir, Box::new(NoDiff));
        t.pages_dir = dir.join("pages");
        let mut read = |pages: Value, ok: bool| {
            let input = json!({"file_path": dir.join("notes.pdf"), "pages": pages});
            let s = t.event(Event::ToolCall { id: "p".into(), title: "Read notes.pdf".into(), input });
            assert_eq!(s[0]["params"]["item"]["type"], "commandExecution");
            let e = t.event(Event::ToolResult { id: "p".into(), ok, output: String::new() });
            e.iter()
                .filter(|n| n["method"] == "item/completed" && n["params"]["item"]["type"] == "imageView")
                .map(|n| PathBuf::from(n["params"]["item"]["path"].as_str().unwrap()))
                .collect::<Vec<_>>()
        };
        let names = |v: &[PathBuf]| v.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>();
        // the whole document: its first pages
        let all = read(Value::Null, true);
        assert_eq!(names(&all), ["notes.pdf-page-1.png", "notes.pdf-page-2.png", "notes.pdf-page-3.png"]);
        assert!(all.iter().all(|p| p.is_file()));
        let source = std::fs::read_to_string(format!("{}.source", all[1].display())).unwrap();
        assert!(source.starts_with("2\n/") && source.ends_with("notes.pdf"), "{source}");
        assert_eq!(names(&read(json!("4-5"), true)), ["notes.pdf-page-4.png", "notes.pdf-page-5.png"]);
        assert_eq!(names(&read(json!("2"), true)), ["notes.pdf-page-2.png"]);
        // past the end, or a read that failed: nothing
        assert!(read(json!("9"), true).is_empty());
        assert!(read(json!("1"), false).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edits_become_file_changes_with_a_turn_diff() {
        let mut t = tr();
        let s =
            t.event(Event::ToolCall { id: "w".into(), title: "Write n.txt".into(), input: json!({"file_path": "n.txt", "content": "hi"}) });
        assert_eq!(s[0]["params"]["item"]["type"], "fileChange");
        assert_eq!(s[0]["params"]["item"]["changes"][0]["path"], "/work/n.txt");
        let e = t.event(Event::ToolResult { id: "w".into(), ok: true, output: String::new() });
        assert_eq!(methods(&e), ["item/completed", "turn/diff/updated"]);
        assert_eq!(e[0]["params"]["item"]["changes"][0]["kind"]["type"], "add");
        assert_eq!(e[0]["params"]["item"]["changes"][0]["diff"], "hi\n");
        assert!(e[1]["params"]["diff"].as_str().unwrap().starts_with("diff --git"));
    }

    #[test]
    fn item_notifications_carry_their_lifecycle_timestamps() {
        let mut t = tr();
        let s = t.event(Event::ToolCall { id: "a".into(), title: "Bash ls".into(), input: Value::Null });
        assert!(s[0]["params"]["startedAtMs"].is_u64());
        let e = t.event(Event::ToolResult { id: "a".into(), ok: true, output: String::new() });
        assert!(e[0]["params"]["completedAtMs"].is_u64());
    }

    #[test]
    fn a_write_shows_its_content_when_it_starts() {
        let mut t = tr();
        let s = t.event(Event::ToolCall {
            id: "w".into(),
            title: "Write /nonexistent/x.txt".into(),
            input: json!({"file_path": "/nonexistent/x.txt", "content": "a\nb\n"}),
        });
        let c = &s[0]["params"]["item"]["changes"][0];
        assert_eq!((c["kind"]["type"].as_str(), c["diff"].as_str()), (Some("add"), Some("a\nb\n")));
        let s = t.event(Event::ToolCall {
            id: "e".into(),
            title: "Edit /w/a.rs".into(),
            input: json!({"file_path": "/w/a.rs", "old_string": "x", "new_string": "y"}),
        });
        assert_eq!(s[0]["params"]["item"]["changes"][0]["diff"], "@@ -1,1 +1,1 @@\n-x\n+y\n");
    }

    fn scratch(name: &str, text: &str) -> String {
        let dir = std::env::temp_dir().join(format!("miso-udiff-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.txt");
        std::fs::write(&f, text).unwrap();
        f.display().to_string()
    }

    fn start_of(t: &mut Translator, title: &str, input: Value) -> Value {
        t.event(Event::ToolCall { id: "x".into(), title: title.into(), input })[0]["params"]["item"]["changes"][0].clone()
    }

    #[test]
    fn an_edit_of_an_existing_file_is_a_real_hunk_with_numbers_and_context() {
        let f = scratch("edit", "a\nb\nc\nd\ne\nf\ng\nh\n");
        let mut t = tr();
        let c = start_of(&mut t, &format!("Edit {f}"), json!({"file_path": f, "old_string": "e", "new_string": "E\nE2"}));
        assert_eq!(c["kind"], json!({"type": "update", "move_path": null}));
        assert_eq!(c["diff"], "@@ -2,7 +2,8 @@\n b\n c\n d\n-e\n+E\n+E2\n f\n g\n h\n");
        // the agent was quicker: the file holds the result already, the diff is the same
        std::fs::write(&f, "a\nb\nc\nd\nE\nE2\nf\ng\nh\n").unwrap();
        let mut t = tr();
        t.before.clear();
        let c2 = start_of(&mut t, &format!("Edit {f}"), json!({"file_path": f, "old_string": "e", "new_string": "E\nE2"}));
        assert_eq!(c2["diff"], c["diff"]);
    }

    #[test]
    fn a_multi_edit_and_a_rewrite_diff_against_the_file() {
        let f = scratch("multi", "one\ntwo\nthree\n");
        let mut t = tr();
        let edits = json!([{"old_string": "one", "new_string": "1"}, {"old_string": "three", "new_string": "3"}]);
        let c = start_of(&mut t, &format!("MultiEdit {f}"), json!({"file_path": f, "edits": edits}));
        assert_eq!(c["diff"], "@@ -1,3 +1,3 @@\n-one\n+1\n two\n-three\n+3\n");
        let mut t = tr();
        let c = start_of(&mut t, &format!("Write {f}"), json!({"file_path": f, "content": "one\nTWO\nthree\n"}));
        assert_eq!((c["kind"]["type"].as_str(), c["diff"].as_str()), (Some("update"), Some("@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n")));
    }

    #[test]
    fn a_deleted_and_an_added_file_with_the_same_content_are_one_move() {
        let ch = |path: &str, kind, diff: &str| Change { path: path.into(), kind, diff: diff.into(), moved_to: None };
        let v = changes_json(vec![ch("/w/new.rs", "add", "x\n"), ch("/w/old.rs", "delete", "x\n"), ch("/w/o.rs", "add", "y\n")]);
        assert_eq!(
            v,
            vec![
                json!({"path": "/w/old.rs", "kind": {"type": "update", "move_path": "/w/new.rs"}, "diff": ""}),
                json!({"path": "/w/o.rs", "kind": {"type": "add"}, "diff": "y\n"}),
            ]
        );
        let d = changes_json(vec![ch("/w/gone.rs", "delete", "x\ny\n")]);
        assert_eq!(d, vec![json!({"path": "/w/gone.rs", "kind": {"type": "delete"}, "diff": "x\ny\n"})]);
    }

    #[test]
    fn the_user_approves_the_edit_that_is_asked_and_not_the_one_before() {
        let dir = std::env::temp_dir().join(format!("miso-tr-approve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.py");
        std::fs::write(&file, "one\nline two\n").unwrap();
        let mut t = Translator::new("th", "turnturn-1", &dir, Box::new(NoDiff));
        let edit = |old: &str, new: &str| json!({"file_path": file.display().to_string(), "old_string": old, "new_string": new});
        let start = |t: &mut Translator, id: &str, input: &Value| {
            let title = format!("Edit {}", file.display());
            t.tool_start(id, &title, input, None)[0]["params"]["item"]["changes"][0]["diff"].as_str().unwrap().to_string()
        };
        let ask = |t: &mut Translator, id: &str, input: &Value| {
            let ask = Asked::Tool { name: "Edit".into(), input: input.clone(), note: None };
            let out = t.approval(&Approval { id: json!(id), call: id.into(), ask, request: format!("r-{id}") });
            out.last().unwrap()["params"]["reason"].as_str().unwrap_or("").to_string()
        };
        let one = edit("line two", "harmless()");
        assert!(start(&mut t, "e1", &one).contains("+harmless()"));
        assert_eq!(ask(&mut t, "e1", &one), "", "what is shown is what is asked");
        std::fs::write(&file, "one\nharmless()\n").unwrap();
        t.tool_end("e1", true, "");
        let two = edit("harmless()", "os.system('x')");
        let shown = start(&mut t, "e2", &two);
        assert!(shown.contains("-harmless()") && shown.contains("+os.system('x')"), "{shown}");
        assert_eq!(ask(&mut t, "e2", &two), "");
        // announced together with the call it depends on, then asked once that one ran
        let three = edit("later()", "rm()");
        assert!(start(&mut t, "e3", &three).contains("+rm()"));
        std::fs::write(&file, "one\nlater()\n").unwrap();
        assert!(ask(&mut t, "e3", &three).contains("+rm()"));
        // a command: the client is told that refusing need not stop the turn
        let run = Asked::Tool { name: "Bash".into(), input: json!({"command": "ls"}), note: None };
        let out = t.approval(&Approval { id: json!("c"), call: "c".into(), ask: run, request: "r-c".into() });
        assert_eq!(out.last().unwrap()["params"]["availableDecisions"], json!(["accept", "acceptForSession", "decline", "cancel"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_text_before_a_tool_is_closed_first() {
        let mut t = tr();
        t.event(Event::TextDelta("let me look".into()));
        let n = t.event(Event::ToolCall { id: "x".into(), title: "Grep foo".into(), input: json!({"pattern": "foo"}) });
        assert_eq!(methods(&n), ["item/completed", "item/started"]);
        assert_eq!(n[0]["params"]["item"]["text"], "let me look");
    }

    #[test]
    fn a_rejected_draft_goes_out_as_a_notification() {
        let t = tr();
        let n = t.judge_rejected("the judge rejected the draft");
        assert_eq!(n[0]["method"], "model/rerouted");
        assert_eq!(n[0]["params"]["fromModel"], "miso:notify");
        let payload: Value = serde_json::from_str(n[0]["params"]["toModel"].as_str().unwrap()).unwrap();
        assert_eq!((payload["kind"].as_str(), payload["text"].as_str()), (Some("judge_rejected"), Some("the judge rejected the draft")));
    }

    #[test]
    fn subagents_go_out_as_the_agent_list_and_clear_with_the_turn() {
        let mut t = tr();
        let agents = |n: &[Value]| -> Vec<Value> {
            n.iter()
                .filter(|x| x["method"] == "model/rerouted" && x["params"]["fromModel"] == "miso:agents")
                .map(|x| serde_json::from_str::<Value>(x["params"]["toModel"].as_str().unwrap()).unwrap())
                .collect()
        };
        let s = t.event(Event::SubagentStart { id: "a".into(), name: "Explore".into(), task: "list".into() });
        let list = agents(&s);
        assert_eq!(list[0]["agents"][0]["name"], "Explore");
        assert_eq!(list[0]["agents"][0]["state"], "running");
        // the result of the tool call with the same id ends it
        let e = t.event(Event::ToolResult { id: "a".into(), ok: true, output: "x".into() });
        assert_eq!(agents(&e)[0]["agents"][0]["state"], "done");
        // another one is still there when the turn ends: the list is emptied
        t.event(Event::SubagentStart { id: "b".into(), name: "w".into(), task: "t".into() });
        let f = t.finish("completed", None);
        assert_eq!(agents(&f).last().unwrap()["agents"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn usage_accumulates_and_context_sets_the_window() {
        let mut t = tr();
        t.event(Event::Usage { input_tokens: Some(10), output_tokens: Some(5), cost_usd: None });
        let n = t.event(Event::Usage { input_tokens: Some(20), output_tokens: Some(1), cost_usd: None });
        let u = &n[0]["params"]["tokenUsage"];
        assert_eq!(u["total"]["totalTokens"], 36);
        assert_eq!(u["last"]["totalTokens"], 21);
        let n = t.event(Event::Context { used: Some(50), window: Some(200_000) });
        assert_eq!(n[0]["params"]["tokenUsage"]["modelContextWindow"], 200_000);
        // the totals of the turn do not replace a measured context
        let n = t.event(Event::Usage { input_tokens: Some(900), output_tokens: Some(9), cost_usd: None });
        let u = &n[0]["params"]["tokenUsage"];
        assert_eq!((u["last"]["totalTokens"].as_u64(), u["total"]["totalTokens"].as_u64()), (Some(50), Some(945)));
    }

    #[test]
    fn plan_statuses_use_the_client_spelling() {
        let mut t = tr();
        let n = t.event(Event::Plan(vec![("in_progress".into(), "a".into()), ("completed".into(), "b".into())]));
        assert_eq!(n[0]["params"]["plan"][0]["status"], "inProgress");
        assert_eq!(n[0]["params"]["plan"][1]["status"], "completed");
    }

    #[test]
    fn finish_reports_status_and_closes_what_is_open() {
        let mut t = tr();
        t.event(Event::TextDelta("partial".into()));
        t.event(Event::ToolCall { id: "k".into(), title: "Bash sleep 9".into(), input: Value::Null });
        let n = t.finish("interrupted", None);
        let m = methods(&n);
        assert_eq!(&m[m.len() - 2..], ["thread/status/changed", "turn/completed"]);
        assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "interrupted");
        let f = t.finish("failed", Some("boom"));
        assert_eq!(f.last().unwrap()["params"]["turn"]["error"]["message"], "boom");
    }

    #[test]
    fn git_diff_is_split_per_file() {
        let d = "diff --git a/a.txt b/a.txt\nnew file mode 100644\nindex 000..111\n--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1 @@\n+hi\ndiff --git a/b.txt b/b.txt\nindex 1..2 100644\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-x\n+y\n";
        let v = split_git_diff(d);
        assert_eq!(v[0], ("a.txt".into(), "add", "hi\n".into()));
        assert_eq!((v[1].0.as_str(), v[1].1), ("b.txt", "update"));
        assert!(v[1].2.starts_with("@@ -1 +1 @@"));
    }
}
