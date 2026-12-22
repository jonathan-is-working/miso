//! What to do when an agent fails a turn: retry elsewhere on its own, offer `/retry`, or leave
//! it. Pure decision, no I/O; the chat does the snapshots and the re-routing.

use super::health::FailKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverAction {
    /// Re-route the same message to another agent now: nothing was touched, nothing to lose.
    Auto,
    /// Tell the user `/retry` exists (it puts the failed attempt's files back first).
    Offer,
    /// A failure another agent would not fix (a plain error of the task): nothing to do.
    None,
}

/// `changed_files`: files the failed attempt changed (a snapshot that could not be compared
/// counts as changed). `manual_lock`: the user chose the agent (profile, `/model`, `/lock`).
/// `already_retried`: this message was already failed over once.
pub fn failover_action(kind: FailKind, changed_files: usize, manual_lock: bool, already_retried: bool) -> FailoverAction {
    if !matches!(kind, FailKind::RateLimit | FailKind::Auth | FailKind::Crash) {
        return FailoverAction::None;
    }
    if manual_lock || already_retried || changed_files > 0 {
        return FailoverAction::Offer;
    }
    FailoverAction::Auto
}

#[cfg(test)]
mod tests {
    use super::*;
    use FailKind::*;
    use FailoverAction::*;

    #[test]
    fn failover_table() {
        // (kind, changed, manual_lock, already_retried) -> action
        let table = [
            (RateLimit, 0, false, false, Auto),
            (Auth, 0, false, false, Auto),
            (Crash, 0, false, false, Auto),
            // files were touched: never silently, offer /retry
            (RateLimit, 1, false, false, Offer),
            (Crash, 12, false, false, Offer),
            // the user chose the agent
            (RateLimit, 0, true, false, Offer),
            (Auth, 3, true, false, Offer),
            // one automatic failover per message
            (Crash, 0, false, true, Offer),
            (RateLimit, 0, false, true, Offer),
            // not an availability problem
            (Timeout, 0, false, false, None),
            (Other, 0, false, false, None),
            (Other, 5, true, true, None),
        ];
        for (kind, changed, lock, retried, want) in table {
            assert_eq!(failover_action(kind, changed, lock, retried), want, "{kind:?} changed={changed} lock={lock} retried={retried}");
        }
    }
}
