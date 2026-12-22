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

/// What the failover decision counts as "changed": the files the working-tree comparison found
/// (`None`: it could not tell, counted as one), plus one when the agent ran any tool. A snapshot
/// sees neither ignored files, other directories, git refs nor network actions (git push,
/// migrations, curl), so an agent that did anything is never re-run on its own.
pub fn effective_changes(files: Option<usize>, tools_used: bool) -> usize {
    files.unwrap_or(1) + usize::from(tools_used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use FailKind::*;
    use FailoverAction::*;

    #[test]
    fn any_tool_use_counts_as_a_change() {
        assert_eq!(effective_changes(Some(0), false), 0);
        assert_eq!(effective_changes(Some(0), true), 1);
        assert_eq!(effective_changes(Option::None, false), 1);
        assert_eq!(effective_changes(Some(2), true), 3);
        // a crash after a tool call (a `git push`, say) is offered, never re-run
        assert_eq!(failover_action(FailKind::Crash, effective_changes(Some(0), true), false, false), Offer);
        assert_eq!(failover_action(FailKind::Crash, effective_changes(Some(0), false), false, false), Auto);
    }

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
