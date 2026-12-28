//! Progress of Codex subagents, from their rollout files (see `adapters::codex_rollout`): while
//! one is working its latest call and token total are read at most once a second.

use crate::adapters::codex_rollout as rollout;
use crate::adapters::Event;
use std::time::{Duration, Instant};

const EVERY: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct Watch {
    live: Vec<String>,
    last: Option<Instant>,
}

impl Watch {
    /// The extra events a stream event leads to: the type of a new subagent is given as soon as
    /// its thread exists, and on a quiet moment the live ones report their activity and tokens.
    pub fn on_event(&mut self, ev: &Event) -> Vec<Event> {
        let Some(dir) = rollout::sessions_dir() else { return vec![] };
        self.step(&dir, ev, Instant::now())
    }

    fn step(&mut self, dir: &std::path::Path, ev: &Event, now: Instant) -> Vec<Event> {
        let mut out = vec![];
        match ev {
            Event::SubagentStart { id, .. } => {
                if !self.live.contains(id) {
                    self.live.push(id.clone());
                }
                // the start is already on its way as "agent": the first reading renames nothing but
                // fills the activity; the role shows in the activity until the row is renamed
                if let Some(i) = rollout::read(dir, id) {
                    out.push(progress(id, &i, true));
                }
            }
            Event::SubagentEnd { id, .. } => self.live.retain(|l| l != id),
            Event::Tick if self.last.is_none_or(|t| now.duration_since(t) >= EVERY) => {
                self.last = Some(now);
                for id in &self.live {
                    if let Some(i) = rollout::read(dir, id) {
                        out.push(progress(id, &i, false));
                    }
                }
            }
            _ => {}
        }
        out
    }
}

fn progress(id: &str, i: &rollout::SubInfo, with_role: bool) -> Event {
    let activity = match (with_role, i.name(), &i.activity) {
        (true, Some(n), Some(a)) => Some(format!("{n} · {a}")),
        (true, Some(n), None) => Some(n),
        (_, _, a) => a.clone(),
    };
    Event::SubagentProgress { id: id.into(), activity, tokens_add: 0, tokens: i.tokens }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_subagent_reports_once_a_second_and_stops_when_it_ends() {
        let dir = std::env::temp_dir().join(format!("miso-watch-{}", std::process::id()));
        let day = dir.join("2026/12/23");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("rollout-x-0a1b2c3d-1.jsonl"),
            r#"{"type":"session_meta","payload":{"agent_role":"fast_explorer","agent_nickname":"Ohm"}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":500}}}}"#,
        )
        .unwrap();
        let mut w = Watch::default();
        let t0 = Instant::now();
        let start = Event::SubagentStart { id: "0a1b2c3d-1".into(), name: "agent".into(), task: "t".into() };
        let first = w.step(&dir, &start, t0);
        assert_eq!(
            first,
            vec![Event::SubagentProgress {
                id: "0a1b2c3d-1".into(),
                activity: Some("fast_explorer Ohm".into()),
                tokens_add: 0,
                tokens: Some(500)
            }]
        );
        let tick = w.step(&dir, &Event::Tick, t0);
        assert_eq!(tick.len(), 1, "first tick reads");
        assert!(w.step(&dir, &Event::Tick, t0 + Duration::from_millis(300)).is_empty(), "at most once a second");
        assert_eq!(w.step(&dir, &Event::Tick, t0 + Duration::from_millis(1200)).len(), 1);
        w.step(&dir, &Event::SubagentEnd { id: "0a1b2c3d-1".into(), ok: true }, t0);
        assert!(w.step(&dir, &Event::Tick, t0 + Duration::from_secs(5)).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
