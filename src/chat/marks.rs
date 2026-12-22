//! Implicit signals kept for the local learning (`miso stats`, `routing.learn`).
//!
//! - `undone`: the user put a turn's files back with `/undo` while at most `UNDO_WINDOW` user
//!   turns had been sent after it. Later undos say nothing about the routing.
//! - `overridden`: the user switched agent or model by hand (`/agent`, `/model`, `/lock`, Maj-Tab)
//!   before sending any other message after an automatically routed turn.
//!
//! Marks go on the `Task` of the pass (`Reply.task_id`). Nothing here changes what the chat does.

use super::*;

/// How many user turns may follow a turn for its `/undo` to count against the routing.
pub(super) const UNDO_WINDOW: usize = 2;

/// How long what was learned is reused before `tasks.json` is read again.
const LEARNED_TTL: Duration = Duration::from_secs(60);

/// Whether the entry is a message the user sent (not a pass of a reviewed turn, not a side question).
fn user_turn(e: &Entry) -> bool {
    match e {
        Entry::Turn { user, reply, .. } => {
            !reply.aside && !reply.review && reply.role.is_none() && !user.starts_with('◇') && !user.starts_with('◆')
        }
        _ => false,
    }
}

/// True when at most `window` of the flags after `from` are user turns.
pub(super) fn within_window(user_turns: &[bool], from: usize, window: usize) -> bool {
    user_turns.iter().skip(from + 1).filter(|u| **u).count() <= window
}

impl Chat {
    /// Entries of the turn that `/undo` just put back: mark the passes that wrote.
    pub(super) fn mark_undone(&self, members: &[usize]) {
        let flags: Vec<bool> = self.entries.iter().map(user_turn).collect();
        let Some(last) = members.iter().max() else { return };
        if !within_window(&flags, *last, UNDO_WINDOW) {
            return;
        }
        for &m in members {
            if let Some(Entry::Turn { reply, .. }) = self.entries.get(m) {
                if reply.read_only || reply.aside {
                    continue;
                }
                if let Some(id) = reply.task_id.as_deref() {
                    Store::annotate(&sessions::default_dir(), id, |t| t.undone = true);
                }
            }
        }
    }

    /// The lessons of the local history for this decision: read from `tasks.json` at most once
    /// every `LEARNED_TTL`, nothing when `routing.learn` is off.
    pub(super) fn learned_now(&mut self, env: &Env) -> Option<crate::fusion::learn::Learned> {
        if !env.cfg.routing.learn {
            return None;
        }
        if let Some((at, l)) = &self.learned_cache {
            if at.elapsed() < LEARNED_TTL {
                return Some(l.clone());
            }
        }
        let l = crate::load_learned()?;
        self.learned_cache = Some((Instant::now(), l.clone()));
        Some(l)
    }

    /// The user is switching by hand: if the last message was routed automatically and nothing
    /// else was sent since, that routing is marked as overridden.
    pub(super) fn mark_overridden(&self) {
        let Some(i) = self.entries.iter().rposition(user_turn) else { return };
        let Some(Entry::Turn { reply, .. }) = self.entries.get(i) else { return };
        let auto = reply.decision.as_ref().is_some_and(|d| !matches!(d.source, Source::Manual));
        if let (true, Some(id)) = (auto, reply.task_id.as_deref()) {
            Store::annotate(&sessions::default_dir(), id, |t| t.overridden = true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_counts_only_within_the_next_two_user_turns() {
        // entries: 0 user, 1 user, 2 pass, 3 user, 4 user
        let flags = [true, true, false, true, true];
        assert!(within_window(&flags, 4, UNDO_WINDOW));
        assert!(within_window(&flags, 3, UNDO_WINDOW));
        assert!(within_window(&flags, 1, UNDO_WINDOW));
        assert!(!within_window(&flags, 0, UNDO_WINDOW));
        // passes of a chain never count as user turns
        assert!(within_window(&[true, false, false, false, false], 0, UNDO_WINDOW));
    }
}
