//! The passes that follow a main turn, as a pure state machine: no I/O, no profile choice. The
//! chat feeds it what ended and carries out the `Step` it answers (launching a pass, putting a
//! draft back). Which profile takes a role was decided beforehand (`roles`), so the machine only
//! needs to know what is available (`Roster`).
//!
//! Cascade: a judge reads the change; accept (or nothing worth acting on, see
//! `Verdict::actionable`) ends the turn; revise hands the
//! draft to a stronger agent; reject puts the draft back and the stronger agent starts over. With
//! no stronger agent the main revises its own work. Critique: the critics read one after the
//! other, their verdicts are merged, and the main revises when one of them calls for it.
//! One round only: nothing reviews the revision. A pass that fails or answers without a
//! structured verdict never fails the turn; it ends the review with a note.

use super::verdict::{self, Issue, MergedIssue, Parsed, Severity, Verdict};
use super::{Pattern, Role};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Passes of the turn at most, the main one included.
    pub max_passes: usize,
    /// 0 turns the review off; one round is all there is.
    pub review_rounds: usize,
}

/// What the chat found available for this turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Roster {
    /// A judge exists (cascade).
    pub judge: bool,
    /// A stronger agent exists to escalate to.
    pub escalate: bool,
    /// How many critics exist (critique).
    pub critics: usize,
}

/// A pass to run.
#[derive(Debug, Clone, PartialEq)]
pub enum Launch {
    Judge,
    /// The n-th critic of the roster.
    Critic(usize),
    /// A stronger agent takes the draft over; `rejected`: the draft was put back, start over.
    Escalate {
        issues: Vec<Issue>,
        rejected: bool,
    },
    /// The main agent fixes its own work.
    Revise {
        issues: Vec<Issue>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Launch(Launch),
    /// Put the draft back (`restore_turn(draft_start, draft_end, all=false)`), then call `restored`.
    Restore,
    Done(Outcome),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Outcome {
    /// What to tell the user (review skipped, a pass that gave nothing...).
    pub notes: Vec<String>,
    /// What the reviewers found and nobody acts on (nit, low, or medium beside an accept).
    pub remarks: Vec<MergedIssue>,
}

/// How a pass ended.
#[derive(Debug, Clone, PartialEq)]
pub struct PassOutcome {
    /// Who ran it (profile id), for the merge attribution.
    pub who: String,
    pub verdict: Parsed,
    /// It wrote files.
    pub wrote: bool,
    /// The CLI failed: there is no verdict.
    pub failed: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Phase {
    Start,
    Judging,
    Restoring(Vec<Issue>),
    /// A stronger agent or the main is fixing; `rejected`: the draft was put back first.
    Fixing {
        rejected: bool,
    },
    Critiquing(usize),
    Over,
}

#[derive(Debug, Clone)]
pub struct Orchestrator {
    pattern: Pattern,
    limits: Limits,
    roster: Roster,
    passes: usize,
    phase: Phase,
    verdicts: Vec<(String, Verdict)>,
    notes: Vec<String>,
}

/// What the fixing pass is told: the issues of medium or more, and the summary of every verdict
/// that calls for a revision without listing one (it must not be lost behind another's).
fn briefing<'a>(issues: impl Iterator<Item = &'a Issue>, verdicts: &[(String, Verdict)]) -> Vec<Issue> {
    let mut out: Vec<Issue> = issues.filter(|i| i.severity >= Severity::Medium).cloned().collect();
    for (who, v) in verdicts {
        if !v.actionable() || v.max_severity() >= Some(Severity::Medium) {
            continue;
        }
        let (severity, silent) = match v.verdict {
            verdict::Decision::Reject => (Severity::High, "rejected the change"),
            _ => (Severity::Medium, "asked for a revision"),
        };
        let m = if v.summary.is_empty() { silent } else { &v.summary };
        out.push(Issue { severity, file: None, line: None, message: format!("{who}: {m}") });
    }
    out
}

impl Orchestrator {
    pub fn new(pattern: Pattern, limits: Limits, roster: Roster) -> Orchestrator {
        Orchestrator { pattern, limits, roster, passes: 1, phase: Phase::Start, verdicts: vec![], notes: vec![] }
    }

    /// Passes started so far, the main one included.
    #[cfg(test)]
    pub fn passes(&self) -> usize {
        self.passes
    }

    fn done(&mut self, remarks: Vec<MergedIssue>) -> Step {
        self.phase = Phase::Over;
        Step::Done(Outcome { notes: std::mem::take(&mut self.notes), remarks })
    }

    fn done_note(&mut self, note: impl Into<String>) -> Step {
        self.notes.push(note.into());
        self.done(vec![])
    }

    /// Start a pass unless the pass limit is reached.
    fn launch(&mut self, l: Launch, next: Phase) -> Option<Step> {
        if self.passes >= self.limits.max_passes {
            return None;
        }
        self.passes += 1;
        self.phase = next;
        Some(Step::Launch(l))
    }

    fn limit_note(&self) -> String {
        format!("pass limit reached ({}): the review stops here", self.limits.max_passes)
    }

    /// The main pass ended with the change written.
    pub fn on_main_done(&mut self) -> Step {
        if self.limits.review_rounds == 0 {
            return self.done_note("review off (review_rounds = 0)");
        }
        let none = "review skipped: no independent agent available";
        match self.pattern {
            Pattern::Single => self.done(vec![]),
            Pattern::Cascade if !self.roster.judge => self.done_note(none),
            Pattern::Critique if self.roster.critics == 0 => self.done_note(none),
            Pattern::Cascade => match self.launch(Launch::Judge, Phase::Judging) {
                Some(s) => s,
                None => self.done_note(self.limit_note()),
            },
            Pattern::Critique => match self.launch(Launch::Critic(0), Phase::Critiquing(0)) {
                Some(s) => s,
                None => self.done_note(self.limit_note()),
            },
        }
    }

    /// A pass of the review ended.
    pub fn on_pass_end(&mut self, role: Role, out: PassOutcome) -> Step {
        match (self.phase.clone(), role) {
            (Phase::Judging, Role::Judge) => self.judged(out),
            (Phase::Critiquing(i), Role::Critic) => self.critiqued(i, out),
            (Phase::Fixing { rejected }, Role::Escalate | Role::Revise) => {
                if out.failed {
                    self.notes.push(format!(
                        "{} failed: {}",
                        if role == Role::Escalate { "escalation" } else { "revision" },
                        if rejected { "the rejected draft was put back, /redo restores it" } else { "the draft stays as it is" }
                    ));
                }
                self.done(vec![])
            }
            _ => self.done_note("unexpected pass: the review stops here"),
        }
    }

    fn judged(&mut self, out: PassOutcome) -> Step {
        if out.failed {
            return self.done_note(format!("judge {} failed: no verdict, the change is kept as it is", out.who));
        }
        let Parsed::Ok(v) = out.verdict else {
            return self.done_note(format!("judge {} gave no structured verdict (its text is shown): nothing more done", out.who));
        };
        if !v.actionable() {
            let remarks = v.issues.iter().map(|i| MergedIssue { issue: i.clone(), reported_by: vec![out.who.clone()] }).collect();
            return self.done(remarks);
        }
        let reject = v.verdict == verdict::Decision::Reject;
        let issues = briefing(v.issues.iter(), &[(out.who.clone(), v.clone())]);
        if !self.roster.escalate {
            self.notes.push("no stronger agent to escalate to: the main revises its own change".into());
            return match self.launch(Launch::Revise { issues }, Phase::Fixing { rejected: false }) {
                Some(s) => s,
                None => self.done_note(self.limit_note()),
            };
        }
        if reject {
            // the draft goes back before the stronger agent starts over; the pass is counted
            // when it launches, but the limit is checked now so nothing is undone for nothing
            if self.passes >= self.limits.max_passes {
                return self.done_note(self.limit_note());
            }
            self.phase = Phase::Restoring(issues);
            return Step::Restore;
        }
        match self.launch(Launch::Escalate { issues, rejected: false }, Phase::Fixing { rejected: false }) {
            Some(s) => s,
            None => self.done_note(self.limit_note()),
        }
    }

    /// The draft was put back: the stronger agent starts over.
    pub fn restored(&mut self) -> Step {
        let Phase::Restoring(issues) = self.phase.clone() else {
            return self.done_note("unexpected restore: the review stops here");
        };
        match self.launch(Launch::Escalate { issues, rejected: true }, Phase::Fixing { rejected: true }) {
            Some(s) => s,
            None => self.done_note(self.limit_note()),
        }
    }

    fn critiqued(&mut self, i: usize, out: PassOutcome) -> Step {
        match (&out.verdict, out.failed) {
            (_, true) => self.notes.push(format!("critic {} failed: no verdict from it", out.who)),
            (Parsed::Unknown(_), _) => self.notes.push(format!("critic {} gave no structured verdict (its text is shown)", out.who)),
            (Parsed::Ok(v), _) => self.verdicts.push((out.who.clone(), v.clone())),
        }
        if i + 1 < self.roster.critics {
            if let Some(s) = self.launch(Launch::Critic(i + 1), Phase::Critiquing(i + 1)) {
                return s;
            }
            self.notes.push(self.limit_note());
        }
        self.finalize_critique()
    }

    fn finalize_critique(&mut self) -> Step {
        if self.verdicts.is_empty() {
            return self.done_note("no critic gave a structured verdict: nothing more done");
        }
        let merged = verdict::merge(&self.verdicts);
        // one critic asking is enough
        if !self.verdicts.iter().any(|(_, v)| v.actionable()) {
            return self.done(merged);
        }
        let issues = briefing(merged.iter().map(|m| &m.issue), &self.verdicts);
        match self.launch(Launch::Revise { issues }, Phase::Fixing { rejected: false }) {
            Some(s) => s,
            None => {
                self.notes.push(self.limit_note());
                self.done(merged)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::verdict::Decision;
    use super::*;

    const LIM: Limits = Limits { max_passes: 4, review_rounds: 1 };
    const ALL: Roster = Roster { judge: true, escalate: true, critics: 2 };

    fn iss(sev: Severity, msg: &str) -> Issue {
        Issue { severity: sev, file: Some("a.rs".into()), line: Some(1), message: msg.into() }
    }
    fn v(d: Decision, issues: Vec<Issue>) -> Parsed {
        Parsed::Ok(Verdict { verdict: d, issues, summary: "sum".into() })
    }
    fn out(who: &str, verdict: Parsed) -> PassOutcome {
        PassOutcome { who: who.into(), verdict, wrote: false, failed: false }
    }
    fn failed(who: &str) -> PassOutcome {
        PassOutcome { who: who.into(), verdict: Parsed::Unknown(String::new()), wrote: false, failed: true }
    }
    fn orch(p: Pattern, roster: Roster) -> Orchestrator {
        Orchestrator::new(p, LIM, roster)
    }
    fn notes(s: &Step) -> Vec<String> {
        match s {
            Step::Done(o) => o.notes.clone(),
            other => panic!("not done: {other:?}"),
        }
    }

    // ───── cascade

    #[test]
    fn cascade_starts_with_the_judge() {
        let mut o = orch(Pattern::Cascade, ALL);
        assert_eq!(o.on_main_done(), Step::Launch(Launch::Judge));
        assert_eq!(o.passes(), 2);
    }

    #[test]
    fn cascade_accept_ends_the_turn() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        let s = o.on_pass_end(Role::Judge, out("j", v(Decision::Accept, vec![])));
        assert_eq!(s, Step::Done(Outcome::default()));
    }

    #[test]
    fn cascade_accept_with_small_remarks_shows_them() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        let s = o.on_pass_end(Role::Judge, out("j", v(Decision::Revise, vec![iss(Severity::Low, "meh"), iss(Severity::Nit, "hm")])));
        let Step::Done(d) = s else { panic!("{s:?}") };
        assert_eq!(d.remarks.len(), 2);
        assert_eq!(d.remarks[0].reported_by, vec!["j".to_string()]);
    }

    #[test]
    fn a_revise_with_a_medium_issue_is_acted_upon_without_its_small_ones() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        let s = o.on_pass_end(Role::Judge, out("j", v(Decision::Revise, vec![iss(Severity::Low, "meh"), iss(Severity::Medium, "hm")])));
        assert_eq!(s, Step::Launch(Launch::Escalate { issues: vec![iss(Severity::Medium, "hm")], rejected: false }));
    }

    #[test]
    fn a_revise_without_issues_is_acted_upon_through_its_summary() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        let s = o.on_pass_end(Role::Judge, out("j", v(Decision::Revise, vec![])));
        let Step::Launch(Launch::Escalate { issues, rejected: false }) = s else { panic!("{s:?}") };
        assert_eq!((issues.len(), issues[0].severity, issues[0].message.as_str()), (1, Severity::Medium, "j: sum"));
    }

    #[test]
    fn one_critic_asking_for_a_revision_is_enough() {
        let mut o = orch(Pattern::Critique, ALL);
        o.on_main_done();
        o.on_pass_end(Role::Critic, out("c1", v(Decision::Accept, vec![])));
        let asked = vec![iss(Severity::Medium, "hm"), Issue { line: Some(40), ..iss(Severity::Nit, "style") }];
        let s = o.on_pass_end(Role::Critic, out("c2", v(Decision::Revise, asked)));
        assert_eq!(s, Step::Launch(Launch::Revise { issues: vec![iss(Severity::Medium, "hm")] }));
    }

    #[test]
    fn cascade_revise_escalates_on_top_of_the_draft() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        let issues = vec![iss(Severity::High, "bug")];
        let s = o.on_pass_end(Role::Judge, out("j", v(Decision::Revise, issues.clone())));
        assert_eq!(s, Step::Launch(Launch::Escalate { issues, rejected: false }));
        assert_eq!(o.passes(), 3);
        assert_eq!(o.on_pass_end(Role::Escalate, out("e", Parsed::Unknown(String::new()))), Step::Done(Outcome::default()));
    }

    #[test]
    fn cascade_reject_restores_then_escalates_from_scratch() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        let issues = vec![iss(Severity::Critical, "wrong approach")];
        assert_eq!(o.on_pass_end(Role::Judge, out("j", v(Decision::Reject, issues.clone()))), Step::Restore);
        assert_eq!(o.restored(), Step::Launch(Launch::Escalate { issues, rejected: true }));
        assert_eq!(o.passes(), 3);
    }

    #[test]
    fn a_failed_escalation_after_a_reject_says_the_draft_can_be_redone() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        o.on_pass_end(Role::Judge, out("j", v(Decision::Reject, vec![iss(Severity::High, "bad")])));
        o.restored();
        let n = notes(&o.on_pass_end(Role::Escalate, failed("e")));
        assert!(n.iter().any(|x| x.contains("/redo")), "{n:?}");
        // without a reject the draft simply stays
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        o.on_pass_end(Role::Judge, out("j", v(Decision::Revise, vec![iss(Severity::High, "bad")])));
        let n = notes(&o.on_pass_end(Role::Escalate, failed("e")));
        assert!(n.iter().any(|x| x.contains("stays as it is")), "{n:?}");
    }

    #[test]
    fn a_critic_reject_without_issues_survives_another_critics_nits() {
        let mut o = orch(Pattern::Critique, ALL);
        o.on_main_done();
        o.on_pass_end(Role::Critic, out("c1", v(Decision::Revise, vec![iss(Severity::Nit, "style")])));
        let s = o.on_pass_end(Role::Critic, out("c2", v(Decision::Reject, vec![])));
        let Step::Launch(Launch::Revise { issues }) = s else { panic!("{s:?}") };
        assert!(issues.iter().any(|i| i.severity == Severity::High && i.message.contains("c2")), "{issues:?}");
    }

    #[test]
    fn cascade_reject_without_issues_uses_the_summary() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        assert_eq!(o.on_pass_end(Role::Judge, out("j", v(Decision::Reject, vec![]))), Step::Restore);
        let Step::Launch(Launch::Escalate { issues, rejected: true }) = o.restored() else { panic!() };
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].severity, Severity::High);
        assert!(issues[0].message.contains("sum"));
    }

    #[test]
    fn accept_with_a_serious_issue_is_still_acted_upon() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        let s = o.on_pass_end(Role::Judge, out("j", v(Decision::Accept, vec![iss(Severity::Critical, "x")])));
        assert!(matches!(s, Step::Launch(Launch::Escalate { rejected: false, .. })));
    }

    #[test]
    fn cascade_without_a_stronger_agent_has_the_main_revise() {
        let roster = Roster { escalate: false, ..ALL };
        let mut o = orch(Pattern::Cascade, roster);
        o.on_main_done();
        let issues = vec![iss(Severity::High, "bug")];
        let s = o.on_pass_end(Role::Judge, out("j", v(Decision::Revise, issues.clone())));
        assert_eq!(s, Step::Launch(Launch::Revise { issues }));
        // a reject too: nothing is put back, the main fixes it
        let mut o = orch(Pattern::Cascade, roster);
        o.on_main_done();
        let s = o.on_pass_end(Role::Judge, out("j", v(Decision::Reject, vec![iss(Severity::High, "bad")])));
        assert!(matches!(s, Step::Launch(Launch::Revise { .. })));
        let Step::Done(d) = o.on_pass_end(Role::Revise, out("m", Parsed::Unknown(String::new()))) else { panic!() };
        assert!(d.notes[0].contains("no stronger agent"));
    }

    #[test]
    fn cascade_judge_failure_or_unknown_verdict_ends_with_a_note() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        assert!(notes(&o.on_pass_end(Role::Judge, failed("j")))[0].contains("failed"));
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        let s = o.on_pass_end(Role::Judge, out("j", Parsed::Unknown("looks fine".into())));
        assert!(notes(&s)[0].contains("no structured verdict"));
    }

    #[test]
    fn a_failed_escalation_is_noted_not_fatal() {
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        o.on_pass_end(Role::Judge, out("j", v(Decision::Revise, vec![iss(Severity::High, "b")])));
        let s = o.on_pass_end(Role::Escalate, failed("e"));
        assert!(notes(&s)[0].contains("escalation failed"));
    }

    // ───── critique

    #[test]
    fn critique_runs_the_critics_in_turn_then_merges_and_revises() {
        let mut o = orch(Pattern::Critique, ALL);
        assert_eq!(o.on_main_done(), Step::Launch(Launch::Critic(0)));
        let a = v(Decision::Revise, vec![iss(Severity::High, "same problem here")]);
        let b = v(Decision::Revise, vec![iss(Severity::Medium, "same problem here too")]);
        assert_eq!(o.on_pass_end(Role::Critic, out("c1", a)), Step::Launch(Launch::Critic(1)));
        let s = o.on_pass_end(Role::Critic, out("c2", b));
        let Step::Launch(Launch::Revise { issues }) = s else { panic!("{s:?}") };
        assert_eq!(issues.len(), 1, "merged");
        assert_eq!(issues[0].severity, Severity::High);
        assert_eq!(o.passes(), 4);
        assert_eq!(o.on_pass_end(Role::Revise, out("m", Parsed::Unknown(String::new()))), Step::Done(Outcome::default()));
    }

    #[test]
    fn critique_with_only_small_issues_shows_remarks_and_stops() {
        let mut o = orch(Pattern::Critique, Roster { critics: 1, ..ALL });
        o.on_main_done();
        let s = o.on_pass_end(Role::Critic, out("c1", v(Decision::Revise, vec![iss(Severity::Nit, "n"), iss(Severity::Low, "l")])));
        let Step::Done(d) = s else { panic!("{s:?}") };
        assert_eq!(d.remarks.len(), 2);
        assert!(d.notes.is_empty());
    }

    #[test]
    fn critique_with_nothing_parsed_ends_with_a_note() {
        let mut o = orch(Pattern::Critique, ALL);
        o.on_main_done();
        assert!(matches!(o.on_pass_end(Role::Critic, failed("c1")), Step::Launch(Launch::Critic(1))));
        let s = o.on_pass_end(Role::Critic, out("c2", Parsed::Unknown("text".into())));
        let n = notes(&s);
        assert!(n.iter().any(|x| x.contains("critic c1 failed")));
        assert!(n.iter().any(|x| x.contains("no structured verdict")));
        assert!(n.iter().any(|x| x.contains("no critic gave")));
    }

    #[test]
    fn critique_goes_on_with_one_verdict_when_the_other_critic_failed() {
        let mut o = orch(Pattern::Critique, ALL);
        o.on_main_done();
        o.on_pass_end(Role::Critic, failed("c1"));
        let s = o.on_pass_end(Role::Critic, out("c2", v(Decision::Reject, vec![])));
        assert!(matches!(s, Step::Launch(Launch::Revise { .. })), "{s:?}");
    }

    // ───── availability and limits

    #[test]
    fn no_reviewer_means_no_review_and_a_note() {
        let mut o = orch(Pattern::Cascade, Roster { judge: false, ..ALL });
        assert_eq!(notes(&o.on_main_done()), ["review skipped: no independent agent available"]);
        let mut o = orch(Pattern::Critique, Roster { critics: 0, ..ALL });
        assert_eq!(notes(&o.on_main_done()), ["review skipped: no independent agent available"]);
    }

    #[test]
    fn single_and_zero_rounds_never_review() {
        let mut o = orch(Pattern::Single, ALL);
        assert_eq!(o.on_main_done(), Step::Done(Outcome::default()));
        let mut o = Orchestrator::new(Pattern::Cascade, Limits { max_passes: 4, review_rounds: 0 }, ALL);
        assert!(notes(&o.on_main_done())[0].contains("review_rounds"));
    }

    #[test]
    fn the_pass_limit_counts_the_main_pass() {
        // max 1: the main only
        let mut o = Orchestrator::new(Pattern::Cascade, Limits { max_passes: 1, review_rounds: 1 }, ALL);
        assert!(notes(&o.on_main_done())[0].contains("pass limit"));
        // max 2: judge but no escalation, and a reject does not restore for nothing
        let mut o = Orchestrator::new(Pattern::Cascade, Limits { max_passes: 2, review_rounds: 1 }, ALL);
        assert!(matches!(o.on_main_done(), Step::Launch(Launch::Judge)));
        let s = o.on_pass_end(Role::Judge, out("j", v(Decision::Reject, vec![iss(Severity::High, "x")])));
        assert!(notes(&s)[0].contains("pass limit"), "{s:?}");
        let mut o = Orchestrator::new(Pattern::Cascade, Limits { max_passes: 2, review_rounds: 1 }, ALL);
        o.on_main_done();
        let s = o.on_pass_end(Role::Judge, out("j", v(Decision::Revise, vec![iss(Severity::High, "x")])));
        assert!(notes(&s)[0].contains("pass limit"));
    }

    #[test]
    fn the_pass_limit_cuts_the_critics_and_still_merges() {
        let mut o = Orchestrator::new(Pattern::Critique, Limits { max_passes: 2, review_rounds: 1 }, ALL);
        o.on_main_done();
        let s = o.on_pass_end(Role::Critic, out("c1", v(Decision::Revise, vec![iss(Severity::High, "x")])));
        // no room for the second critic nor for the revision: the issue is only shown
        let Step::Done(d) = s else { panic!("{s:?}") };
        assert_eq!(d.remarks.len(), 1);
        assert!(d.notes.iter().any(|n| n.contains("pass limit")));
    }

    #[test]
    fn the_default_limit_fits_two_critics_and_a_revision() {
        let mut o = orch(Pattern::Critique, ALL);
        o.on_main_done();
        o.on_pass_end(Role::Critic, out("c1", v(Decision::Reject, vec![])));
        let s = o.on_pass_end(Role::Critic, out("c2", v(Decision::Reject, vec![])));
        assert!(matches!(s, Step::Launch(Launch::Revise { .. })));
        assert_eq!(o.passes(), 4);
    }

    #[test]
    fn unexpected_events_end_the_review_safely() {
        let mut o = orch(Pattern::Cascade, ALL);
        assert!(notes(&o.on_pass_end(Role::Judge, out("j", Parsed::Unknown(String::new()))))[0].contains("unexpected"));
        let mut o = orch(Pattern::Cascade, ALL);
        o.on_main_done();
        assert!(notes(&o.on_pass_end(Role::Critic, out("c", Parsed::Unknown(String::new()))))[0].contains("unexpected"));
        let mut o = orch(Pattern::Cascade, ALL);
        assert!(notes(&o.restored())[0].contains("unexpected"));
    }
}
