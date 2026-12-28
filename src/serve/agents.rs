//! The agents working under the prompt bar: the subagents the main CLI spawns itself and Miso's
//! own review passes. The client draws them from a `model/rerouted` notification whose
//! `fromModel` is [`MARKER`] and whose `toModel` is the JSON of [`Agents::snapshot`]: the same
//! side channel as the routed model, so the stock protocol needs no new method.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// `fromModel` of the notification that carries the agent list.
pub const MARKER: &str = "miso:agents";

/// At most this often a progress update goes out (starts and ends always do).
const THROTTLE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq)]
enum State {
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone)]
struct Row {
    id: String,
    name: String,
    task: String,
    activity: String,
    tokens: u64,
    state: State,
    started: Instant,
    ended: Option<Instant>,
}

#[derive(Default)]
pub struct Agents {
    rows: Vec<Row>,
    /// The child thread of an agent, by row id. Kept apart: the row may come after the tool call.
    threads: HashMap<String, String>,
    last_sent: Option<Instant>,
    /// A progress update was held back by the throttle.
    dirty: bool,
}

impl Agents {
    /// Whether the snapshot should go out now: always for a change of the list, throttled for progress.
    fn due(&mut self, force: bool) -> bool {
        let now = Instant::now();
        if force || self.last_sent.is_none_or(|t| now.duration_since(t) >= THROTTLE) {
            self.last_sent = Some(now);
            self.dirty = false;
            true
        } else {
            self.dirty = true;
            false
        }
    }

    pub fn start(&mut self, id: &str, name: &str, task: &str) -> Option<Value> {
        if self.rows.iter().any(|r| r.id == id) {
            return None;
        }
        self.rows.push(Row {
            id: id.into(),
            name: if name.trim().is_empty() { "agent".into() } else { name.into() },
            task: task.into(),
            activity: String::new(),
            tokens: 0,
            state: State::Running,
            started: Instant::now(),
            ended: None,
        });
        self.due(true).then(|| self.snapshot())
    }

    /// The agent `id` can be opened as `thread`.
    pub fn link(&mut self, id: &str, thread: &str) -> Option<Value> {
        self.threads.insert(id.into(), thread.into());
        (self.rows.iter().any(|r| r.id == id) && self.due(true)).then(|| self.snapshot())
    }

    pub fn progress(&mut self, id: &str, activity: Option<&str>, add: u64, total: Option<u64>) -> Option<Value> {
        let r = self.rows.iter_mut().find(|r| r.id == id && r.state == State::Running)?;
        if let Some(a) = activity.filter(|a| !a.is_empty()) {
            r.activity = a.into();
        }
        r.tokens = total.unwrap_or(r.tokens + add);
        self.due(false).then(|| self.snapshot())
    }

    pub fn end(&mut self, id: &str, ok: bool) -> Option<Value> {
        let now = Instant::now();
        let mut any = false;
        // a handback that names nobody ends the longest-running one only
        let oldest = (id == crate::adapters::OLDEST_SUBAGENT)
            .then(|| self.rows.iter().find(|r| r.state == State::Running).map(|r| r.id.clone()))
            .flatten();
        let target = oldest.as_deref().unwrap_or(id);
        if id == crate::adapters::OLDEST_SUBAGENT && oldest.is_none() {
            return None;
        }
        for r in self.rows.iter_mut().filter(|r| r.state == State::Running && (target == crate::adapters::ALL_SUBAGENTS || r.id == target))
        {
            r.state = if ok { State::Done } else { State::Failed };
            r.ended = Some(now);
            any = true;
        }
        any.then(|| self.due(true)).and_then(|d| d.then(|| self.snapshot()))
    }

    /// The update the throttle held back, once it may go out.
    pub fn flush(&mut self) -> Option<Value> {
        (self.dirty && self.due(false)).then(|| self.snapshot())
    }

    /// Ends every agent still running and empties the list: the turn is over.
    pub fn clear(&mut self) -> Option<Value> {
        if self.rows.is_empty() {
            return None;
        }
        self.rows.clear();
        self.threads.clear();
        self.last_sent = None;
        Some(self.snapshot())
    }

    /// The list as the client reads it, the oldest first.
    pub fn snapshot(&self) -> Value {
        let rows: Vec<Value> = self
            .rows
            .iter()
            .map(|r| {
                let to = r.ended.unwrap_or_else(Instant::now);
                json!({
                    "id": r.id, "name": r.name, "task": r.task, "activity": r.activity, "tokens": r.tokens,
                    "state": match r.state { State::Running => "running", State::Done => "done", State::Failed => "failed" },
                    "elapsedMs": to.duration_since(r.started).as_millis() as u64,
                    "thread": self.threads.get(&r.id),
                })
            })
            .collect();
        json!({"agents": rows})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_and_an_end_always_go_out_progress_is_throttled() {
        let mut a = Agents::default();
        assert!(a.start("1", "Explore", "list files").is_some());
        assert!(a.start("1", "Explore", "again").is_none(), "same id twice is one agent");
        // right after a send: progress is kept but not sent
        assert!(a.progress("1", Some("Bash ls"), 10, None).is_none());
        let s = a.end("1", true).unwrap();
        assert_eq!(s["agents"][0]["state"], "done");
        assert_eq!(s["agents"][0]["activity"], "Bash ls");
        assert_eq!(s["agents"][0]["tokens"], 10);
    }

    #[test]
    fn a_row_names_its_child_thread_whichever_comes_first() {
        let mut a = Agents::default();
        assert_eq!(a.start("1", "w", "t").unwrap()["agents"][0]["thread"], Value::Null);
        assert_eq!(a.link("1", "child-1").unwrap()["agents"][0]["thread"], "child-1");
        assert!(a.link("2", "child-2").is_none(), "no row yet");
        assert_eq!(a.start("2", "w", "t").unwrap()["agents"][1]["thread"], "child-2");
    }

    #[test]
    fn a_held_back_update_goes_out_on_a_later_flush() {
        let mut a = Agents::default();
        a.start("1", "w", "t");
        assert!(a.progress("1", Some("Read x"), 1, None).is_none());
        assert!(a.flush().is_none(), "still inside the throttle");
        std::thread::sleep(THROTTLE);
        assert_eq!(a.flush().unwrap()["agents"][0]["activity"], "Read x");
        assert!(a.flush().is_none(), "sent once");
    }

    #[test]
    fn the_all_id_ends_every_running_agent() {
        let mut a = Agents::default();
        a.start("1", "research", "t");
        a.start("2", "research", "t");
        let s = a.end("*", true).unwrap();
        assert!(s["agents"].as_array().unwrap().iter().all(|r| r["state"] == "done"));
        assert!(a.end("*", true).is_none());
    }

    #[test]
    fn an_unnamed_handback_ends_only_the_oldest_running_agent() {
        let mut a = Agents::default();
        a.start("1", "research", "first");
        a.start("2", "research", "second");
        let s = a.end(crate::adapters::OLDEST_SUBAGENT, true).unwrap();
        let states: Vec<&str> = s["agents"].as_array().unwrap().iter().map(|r| r["state"].as_str().unwrap()).collect();
        assert_eq!(states, ["done", "running"]);
        let s = a.end(crate::adapters::OLDEST_SUBAGENT, true).unwrap();
        assert!(s["agents"].as_array().unwrap().iter().all(|r| r["state"] == "done"));
        assert!(a.end(crate::adapters::OLDEST_SUBAGENT, true).is_none(), "nobody left to end");
    }

    #[test]
    fn tokens_add_up_or_are_replaced() {
        let mut a = Agents::default();
        a.start("1", "w", "t");
        std::thread::sleep(THROTTLE);
        a.progress("1", None, 5, None);
        std::thread::sleep(THROTTLE);
        let s = a.progress("1", None, 7, None).unwrap();
        assert_eq!(s["agents"][0]["tokens"], 12);
        std::thread::sleep(THROTTLE);
        let s = a.progress("1", None, 0, Some(100)).unwrap();
        assert_eq!(s["agents"][0]["tokens"], 100);
    }

    #[test]
    fn clear_empties_the_list_once() {
        let mut a = Agents::default();
        a.start("1", "w", "t");
        assert_eq!(a.clear().unwrap()["agents"].as_array().unwrap().len(), 0);
        assert!(a.clear().is_none());
    }
}
