//! The live side of the subagent threads: while a Claude subagent runs, its transcript is followed
//! and its turns are streamed to the client, and `thread/read` answers from the same state.

use super::subagent::{self, Builder, Child};
use super::{lock, Shared};
use crate::attach::Tail;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(300);
/// Claude writes its last lines around the event that ends the agent: the file is read until it
/// has been quiet this long after the end, and at most `LATE_MAX`.
const QUIET: Duration = Duration::from_millis(600);
const LATE_MAX: Duration = Duration::from_secs(3);

struct Run {
    /// The parent turn that spawned it.
    turn: String,
    child: Child,
    tx: Sender<Value>,
    state: Mutex<State>,
    /// Set once: how it ended.
    end: OnceLock<&'static str>,
}

struct State {
    builder: Builder,
    tail: Option<Tail>,
    /// `turn/completed` went out: nothing follows.
    closed: bool,
}

impl Run {
    fn new(turn: &str, child: &Child, tx: &Sender<Value>, builder: Builder) -> Arc<Run> {
        let state = Mutex::new(State { builder, tail: None, closed: false });
        Arc::new(Run { turn: turn.into(), child: child.clone(), tx: tx.clone(), state, end: OnceLock::new() })
    }

    fn send(&self, notes: Vec<Value>) {
        notes.into_iter().for_each(|n| drop(self.tx.send(n)));
    }

    /// Sends what the transcript gained; whether it did. The caller holds [`Children::order`].
    fn pump(&self, s: &mut State) -> bool {
        if s.tail.is_none() {
            s.tail = subagent::transcript(&self.child).map(|p| Tail::from_start(&p));
        }
        let lines = s.tail.as_mut().map(Tail::poll).unwrap_or_default();
        for l in &lines {
            self.send(s.builder.line(l));
        }
        !lines.is_empty()
    }
}

#[derive(Default)]
pub struct Children {
    /// Held while the state of a child changes and its notifications are queued, and while a reply
    /// made from that state is: the client never sees one out of step with the other.
    order: Mutex<()>,
    running: Mutex<HashMap<String, Arc<Run>>>,
}

impl Children {
    pub fn order(&self) -> MutexGuard<'_, ()> {
        lock(&self.order)
    }

    /// The child's thread as it is now: running ones from the live state, the others from disk.
    pub fn thread(&self, c: &Child, with_turns: bool) -> Value {
        let run = lock(&self.running).get(&c.id).cloned();
        let turns = match &run {
            _ if !with_turns => vec![],
            Some(r) => lock(&r.state).builder.turns(),
            None => subagent::turns(c, subagent::transcript(c).as_deref()),
        };
        let mut thread = subagent::thread_value(c, turns);
        if run.is_some() {
            thread["status"] = json!({"type": "active", "activeFlags": []});
        }
        thread
    }

    pub fn end(&self, id: &str, status: &'static str) {
        if let Some(r) = lock(&self.running).get(id) {
            let _ = r.end.set(status);
        }
    }

    /// Ends what the parent turn `turn` spawned and is still followed. Its CLI is gone, so the
    /// transcripts are complete: they are closed at once, before the parent turn is.
    pub fn end_turn(&self, turn: &str, status: &'static str) {
        let runs: Vec<Arc<Run>> = lock(&self.running).values().filter(|r| r.turn == turn).cloned().collect();
        for r in runs {
            let _ = r.end.set(status);
            self.close(&self.order(), &r);
        }
    }

    /// Reads what is left and ends the child's turn.
    fn close(&self, _order: &MutexGuard<'_, ()>, run: &Run) {
        let mut s = lock(&run.state);
        if !std::mem::replace(&mut s.closed, true) {
            run.pump(&mut s);
            run.send(s.builder.finish(run.end.get().copied().unwrap_or("interrupted")));
            lock(&self.running).remove(&run.child.id);
        }
    }
}

/// Opens the child's turn and follows it until it ends. The caller holds [`Children::order`].
pub fn start(sh: &Arc<Shared>, tx: &Sender<Value>, turn: &str, child: &Child) {
    let (builder, opened) = Builder::new(child);
    let run = Run::new(turn, child, tx, builder);
    lock(&sh.children.running).insert(child.id.clone(), run.clone());
    run.send(opened);
    let sh = sh.clone();
    std::thread::spawn(move || follow(&sh, &run));
}

fn follow(sh: &Shared, run: &Run) {
    let (mut ended_at, mut grown_at) = (None::<Instant>, Instant::now());
    while !sh.stop.load(Ordering::SeqCst) {
        {
            let _order = sh.children.order();
            let mut s = lock(&run.state);
            if s.closed {
                return;
            }
            if run.pump(&mut s) {
                grown_at = Instant::now();
            }
        }
        if run.end.get().is_some() {
            let at = *ended_at.get_or_insert_with(Instant::now);
            if at.elapsed() >= LATE_MAX || at.elapsed() >= QUIET && grown_at.elapsed() >= QUIET {
                break;
            }
        }
        std::thread::sleep(POLL);
    }
    sh.children.close(&sh.children.order(), run);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_child_reads_as_active_with_its_turn_in_progress() {
        let c = Child {
            id: subagent::child_uuid("toolu_live"),
            parent: "p".into(),
            tool_use_id: "toolu_live".into(),
            session: None,
            cwd: "/tmp".into(),
            description: "count".into(),
            agent_type: "Explore".into(),
            prompt: "Count the files".into(),
            model: None,
            created: 1,
        };
        let all = Children::default();
        let (builder, _) = Builder::new(&c);
        let (tx, rx) = std::sync::mpsc::channel();
        let run = Run::new("turn", &c, &tx, builder);
        lock(&all.running).insert(c.id.clone(), run.clone());
        let t = all.thread(&c, true);
        assert_eq!((t["status"]["type"].as_str(), t["turns"][0]["status"].as_str()), (Some("active"), Some("inProgress")));
        all.end_turn("another", "failed");
        all.end(&c.id, "completed");
        all.end_turn("turn", "interrupted");
        assert_eq!(run.end.get(), Some(&"completed"), "the first end stands");
        assert!(all.thread(&c, false)["turns"].as_array().unwrap().is_empty());
        all.end_turn("turn", "interrupted");
        let last = rx.try_iter().last().unwrap();
        assert_eq!((last["method"].as_str(), last["params"]["turn"]["status"].as_str()), (Some("turn/completed"), Some("completed")));
        let t = all.thread(&c, true);
        assert_eq!((t["status"]["type"].as_str(), t["turns"][0]["status"].as_str()), (Some("idle"), Some("completed")));
    }
}
