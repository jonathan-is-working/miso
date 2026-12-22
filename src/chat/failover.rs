//! When an agent fails a turn (rate limit, login, crash), run the message again on another
//! one. The decision (`fusion::failover`) is pure; this file takes the snapshots, creates the
//! linked retry entry and implements `/retry`.
//!
//! The retry is a new entry (the failed attempt stays in the conversation, marked
//! `superseded` so the next agent is not handed it): what the failed attempt streamed is
//! already in the scrollback and cannot be taken back, so reusing its reply would show two
//! attempts mixed in one. The new entry has the same message and the same start snapshot, so
//! `/undo` puts back everything either attempt did.

use super::*;
use crate::fusion::failover::{failover_action, FailoverAction};
use crate::fusion::failure::Failure;
use crate::fusion::health::FailKind;

/// Put back what the failed attempt changed (`start` to `end`), keeping files edited since by
/// the user.
pub(super) fn restore_attempt(cwd: &std::path::Path, start: &str, end: &str) -> Result<snapshot::Undone, String> {
    snapshot::restore_turn(cwd, start, end, false)
}

impl Chat {
    /// A turn failed: look at what it left in the working tree (off the UI thread), then decide.
    pub(super) fn failover_check(&mut self, entry: usize, failure: Failure, env: &Env) {
        if !matches!(failure.kind, FailKind::RateLimit | FailKind::Auth | FailKind::Crash) {
            return;
        }
        if self.route_ctx.as_ref().is_none_or(|c| c.entry != entry) {
            return;
        }
        let Some(Entry::Turn { reply, .. }) = self.entries.get(entry) else { return };
        let (snap, read_only) = (reply.snap.clone(), reply.read_only);
        self.pending_failure = Some((entry, failure));
        match snap {
            // a read-only turn changes nothing
            _ if read_only => self.failover_decided(entry, Some(0), env),
            // no snapshot (not a git repository): there is no telling, so assume files changed
            None => self.failover_decided(entry, None, env),
            Some(s) => {
                self.gen += 1;
                let gen = self.gen;
                self.phase = Phase::Routing { gen, entry };
                let (cwd, tx) = (self.cwd(env), self.tx.clone());
                std::thread::spawn(move || {
                    let n = snapshot::changed(&cwd, &s).ok().map(|c| c.len());
                    let _ = tx.send(Msg::Failover(gen, entry, n));
                });
            }
        }
    }

    /// `changed`: files the failed attempt changed (`None`: could not be told).
    pub(super) fn failover_decided(&mut self, entry: usize, changed: Option<usize>, env: &Env) {
        let Some((e, failure)) = self.pending_failure.take() else { return };
        let Some(ctx) = self.route_ctx.clone().filter(|c| c.entry == entry && e == entry) else { return };
        let label = match self.entries.get(entry) {
            Some(Entry::Turn { reply, .. }) => reply.decision.as_ref().map(|d| d.profile.agent_name()).unwrap_or_default(),
            _ => String::new(),
        };
        let why = format!("{label} failed ({})", failure.kind);
        match failover_action(failure.kind, changed.unwrap_or(1), ctx.forced, ctx.retried) {
            FailoverAction::None => {}
            FailoverAction::Auto => self.reroute(entry, env, why),
            FailoverAction::Offer => {
                let what = match (changed, ctx.forced, ctx.retried) {
                    (_, true, _) => "you chose this agent, so miso did not switch".to_string(),
                    (_, _, true) => "this message was already retried once".to_string(),
                    (None, ..) => "miso cannot tell whether files changed (no snapshot): left as they are".to_string(),
                    (Some(n), ..) => format!("it had changed {n} file(s): left as they are"),
                };
                self.retry_offer = Some((entry, why.clone()));
                self.offer_retry(entry, &what);
            }
        }
    }

    /// Tell the user `/retry` exists for the failed turn `entry`.
    pub(super) fn offer_retry(&mut self, entry: usize, what: &str) {
        let why = match self.retry_offer.as_ref().filter(|(e, _)| *e == entry) {
            Some((_, why)) => why.clone(),
            None => {
                let label = match self.entries.get(entry) {
                    Some(Entry::Turn { reply, .. }) => reply.decision.as_ref().map(|d| d.profile.agent_name()).unwrap_or_default(),
                    _ => String::new(),
                };
                let why = format!("{label} failed");
                self.retry_offer = Some((entry, why.clone()));
                why
            }
        };
        self.info(vec![
            Line::styled(format!("  ⚠ {why}: {what}"), Style::default().fg(th::due())),
            Line::styled("    /retry puts its changes back (what you edited since is kept) and runs the message on another agent · /undo only puts them back", dim()),
        ]);
    }

    /// Run the message of `from` again on another agent, in a new entry linked to it.
    pub(super) fn reroute(&mut self, from: usize, env: &Env, why: String) {
        let Some(mut ctx) = self.route_ctx.clone().filter(|c| c.entry == from) else { return };
        let Some(Entry::Turn { user, skill, reply }) = self.entries.get_mut(from) else { return };
        reply.superseded = true;
        if let Some(a) = reply.decision.as_ref().map(|d| d.profile.agent) {
            if !ctx.failed.contains(&a) {
                ctx.failed.push(a);
            }
        }
        let mut next = Reply::new();
        next.images = reply.images.clone();
        next.aside = reply.aside;
        next.read_only = reply.read_only;
        next.display = reply.display.clone();
        let (user, skill, snap) = (user.clone(), skill.clone(), reply.snap.clone());
        self.entries.push(Entry::Turn { user, skill, reply: next });
        let entry = self.entries.len() - 1;
        self.gen += 1;
        let gen = self.gen;
        // the user's own choice of agent is what just failed: route freely among the others
        let (manual, prefer) = if ctx.forced { (ManualChoice::default(), None) } else { (ctx.manual.clone(), ctx.prefer.clone()) };
        let mut input = ctx.input.clone();
        input.exclude = ctx.failed.clone();
        let (cfg, request, tier, cwd, tx) = (ctx.cfg.clone(), ctx.request.clone(), ctx.tier, self.cwd(env), self.tx.clone());
        ctx.entry = entry;
        ctx.retried = true;
        ctx.forced = false;
        self.route_ctx = Some(ctx);
        self.retry_offer = None;
        self.failover_notice = Some((gen, why));
        std::thread::spawn(move || {
            let r = crate::decide_with(&cfg, &cwd, &request, &manual, false, prefer.as_ref(), tier, &input);
            let _ = tx.send(Msg::Routed(gen, r, snap));
        });
        self.phase = Phase::Routing { gen, entry };
    }

    /// `/retry`: put the failed attempt's files back, then run its message on another agent.
    pub(super) fn retry(&mut self, env: &Env) {
        let warn = Style::default().fg(th::due());
        let Some((entry, why)) = self.retry_offer.clone() else {
            self.info(vec![Line::styled("  nothing to retry: /retry follows a turn an agent failed (rate limit, login, crash)", dim())]);
            return;
        };
        let Some(Entry::Turn { reply, .. }) = self.entries.get(entry) else { return };
        let (snap, snap_end, slot, read_only) = (reply.snap.clone(), reply.snap_end.clone(), reply.end_slot.clone(), reply.read_only);
        let mut lines = vec![];
        if let (Some(start), false) = (snap, read_only) {
            match snapshot::plan_undo(snap_end.as_deref(), slot.as_ref(), false, false) {
                snapshot::UndoPlan::Turn(end) => match restore_attempt(&self.cwd(env), &start, &end) {
                    Ok(u) => {
                        if !u.files.is_empty() {
                            lines.push(Line::styled(
                                format!("  ↶ {} file(s) of the failed attempt put back", u.files.len()),
                                Style::default().fg(th::ok()),
                            ));
                            lines.extend(files_lines(&u.files));
                        }
                        if !u.kept.is_empty() {
                            lines
                                .push(Line::styled(format!("    kept (edited since): {}", adapters::short(&u.kept.join(", "), 200)), warn));
                        }
                    }
                    Err(e) => {
                        return self
                            .info(vec![Line::styled(format!("  /retry: could not put the files back ({e}); nothing was retried"), warn)])
                    }
                },
                snapshot::UndoPlan::Wait => {
                    return self.info(vec![Line::styled(
                        "  /retry: the failed attempt's end-of-turn snapshot is still being taken; run /retry again in a moment",
                        warn,
                    )]);
                }
                snapshot::UndoPlan::Refuse(why) => {
                    return self.info(vec![Line::styled(format!("  /retry: {why}; nothing was retried"), warn)]);
                }
                snapshot::UndoPlan::Full => {}
            }
        } else if !read_only {
            lines.push(Line::styled("  not a git repository: the failed attempt's files cannot be put back, they stay as they are", warn));
        }
        if !lines.is_empty() {
            self.info(lines);
        }
        self.reroute(entry, env, why);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn retry_restores_the_failed_attempt_and_keeps_what_the_user_edited() {
        let dir = std::env::temp_dir().join(format!("miso-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("b.txt"), "one\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "init"]);

        let start = snapshot::take(&dir).unwrap();
        // the failed attempt: edits two files and creates one, then the agent dies
        std::fs::write(dir.join("a.txt"), "agent\n").unwrap();
        std::fs::write(dir.join("b.txt"), "agent\n").unwrap();
        std::fs::write(dir.join("new.txt"), "agent\n").unwrap();
        let end = snapshot::take_end(&dir).unwrap();
        // afterwards the user edits one of those files
        std::fs::write(dir.join("b.txt"), "agent + human\n").unwrap();

        let u = restore_attempt(&dir, &start, &end).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "agent + human\n", "the human edit survives");
        assert!(!dir.join("new.txt").exists());
        assert_eq!(u.kept, vec!["b.txt".to_string()]);
        let mut files: Vec<_> = u.files.iter().map(|(_, p)| p.clone()).collect();
        files.sort();
        assert_eq!(files, vec!["a.txt".to_string(), "new.txt".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
