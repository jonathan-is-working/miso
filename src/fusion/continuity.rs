//! Continuity: for each new message of a conversation, keep the agent that holds it (it can
//! delegate to the cheap native subagents of its own CLI) or switch to another one. Keeping is
//! the default: a switch loses the native session and the prompt cache, hands the next agent an
//! excerpt and costs a selector call. The rules are data (`[[continuity_rule]]` of the table);
//! this module holds their types, their evaluation and the native-router detection. Eco never
//! goes through it.

use super::signals::{Risk, Scope};
use crate::registry::AgentKind;
use serde::{Deserialize, Serialize};
use std::fmt;

/// What the continuity step decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Stay on the agent holding the conversation (no selector call).
    Keep,
    /// The task needs a class the holder cannot reach.
    SwitchCapability,
    /// The holder is under the minimum quota (or out of it).
    SwitchQuota,
    /// The holder failed or is cooling down.
    SwitchFailure,
}

impl Outcome {
    /// The word after "switched:" in the status line, and the row of the stats.
    pub fn reason_word(self) -> &'static str {
        match self {
            Outcome::Keep => "kept",
            Outcome::SwitchCapability => "capability",
            Outcome::SwitchQuota => "quota",
            Outcome::SwitchFailure => "failure",
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Outcome::Keep => "keep",
            Outcome::SwitchCapability => "switch-capability",
            Outcome::SwitchQuota => "switch-quota",
            Outcome::SwitchFailure => "switch-failure",
        })
    }
}

impl std::str::FromStr for Outcome {
    type Err = String;
    fn from_str(s: &str) -> Result<Outcome, String> {
        match s.trim() {
            "keep" => Ok(Outcome::Keep),
            "switch_capability" => Ok(Outcome::SwitchCapability),
            "switch_quota" => Ok(Outcome::SwitchQuota),
            "switch_failure" => Ok(Outcome::SwitchFailure),
            other => Err(format!("unknown outcome \"{other}\": expected keep | switch_capability | switch_quota | switch_failure")),
        }
    }
}

/// What a continuity rule looks at.
#[derive(Debug, Clone)]
pub struct Ctx {
    /// The holder failed on this message, is cooling down or is not installed.
    pub holder_failed: bool,
    /// The holder is under the minimum quota (or was dropped for lack of it).
    pub quota_low: bool,
    /// A short follow-up ("ok", "continue").
    pub continuation: bool,
    /// The holder has a configuration of the class the task requires.
    pub holder_capable: bool,
    /// The holder's last configuration is above the required class (a downgrade).
    pub overqualified: bool,
    /// Another agent has a configuration of the required class.
    pub better_elsewhere: bool,
    /// The conversation is big and still in the holder's prompt cache: leaving it is a loss. (Once
    /// the cache expired the holder would pay for all of it again, another agent only for an excerpt.)
    pub large: bool,
    /// The holder's CLI has the native router (it can delegate to cheap subagents).
    pub native_router: bool,
    pub risk: Risk,
    pub scope: Scope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawRule {
    id: String,
    #[serde(default)]
    when: RawWhen,
    outcome: String,
    reason: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawWhen {
    holder_failed: Option<bool>,
    quota_low: Option<bool>,
    continuation: Option<bool>,
    holder_capable: Option<bool>,
    overqualified: Option<bool>,
    better_elsewhere: Option<bool>,
    large: Option<bool>,
    native_router: Option<bool>,
    risk: Option<String>,
    scope: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub id: String,
    holder_failed: Option<bool>,
    quota_low: Option<bool>,
    continuation: Option<bool>,
    holder_capable: Option<bool>,
    overqualified: Option<bool>,
    better_elsewhere: Option<bool>,
    large: Option<bool>,
    native_router: Option<bool>,
    risk: Option<Risk>,
    scope: Option<Scope>,
    pub outcome: Outcome,
    reason: String,
}

/// The rule that fired and what it decided.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub outcome: Outcome,
    pub rule: String,
    pub reason: String,
}

impl Rule {
    pub(super) fn parse(r: RawRule) -> Result<Rule, String> {
        let outcome: Outcome = r.outcome.parse().map_err(|e| format!("rule \"{}\": {e}", r.id))?;
        let w = r.when;
        let risk = match &w.risk {
            None => None,
            Some(s) => Some(Risk::parse(s).ok_or_else(|| format!("rule \"{}\": unknown risk \"{s}\" (expected low | high)", r.id))?),
        };
        let scope = match &w.scope {
            None => None,
            Some(s) => Some(Scope::parse(s).ok_or_else(|| format!("rule \"{}\": unknown scope \"{s}\" (expected small | multi)", r.id))?),
        };
        Ok(Rule {
            holder_failed: w.holder_failed,
            quota_low: w.quota_low,
            continuation: w.continuation,
            holder_capable: w.holder_capable,
            overqualified: w.overqualified,
            better_elsewhere: w.better_elsewhere,
            large: w.large,
            native_router: w.native_router,
            risk,
            scope,
            outcome,
            reason: r.reason.unwrap_or_else(|| r.id.clone()),
            id: r.id,
        })
    }

    pub(super) fn is_catch_all(&self) -> bool {
        self.holder_failed.is_none()
            && self.quota_low.is_none()
            && self.continuation.is_none()
            && self.holder_capable.is_none()
            && self.overqualified.is_none()
            && self.better_elsewhere.is_none()
            && self.large.is_none()
            && self.native_router.is_none()
            && self.risk.is_none()
            && self.scope.is_none()
    }

    pub(super) fn matches(&self, c: &Ctx) -> bool {
        self.holder_failed.is_none_or(|v| v == c.holder_failed)
            && self.quota_low.is_none_or(|v| v == c.quota_low)
            && self.continuation.is_none_or(|v| v == c.continuation)
            && self.holder_capable.is_none_or(|v| v == c.holder_capable)
            && self.overqualified.is_none_or(|v| v == c.overqualified)
            && self.better_elsewhere.is_none_or(|v| v == c.better_elsewhere)
            && self.large.is_none_or(|v| v == c.large)
            && self.native_router.is_none_or(|v| v == c.native_router)
            && self.risk.is_none_or(|v| v == c.risk)
            && self.scope.is_none_or(|v| v == c.scope)
    }

    pub(super) fn hit(&self) -> Hit {
        Hit { outcome: self.outcome, rule: self.id.clone(), reason: self.reason.clone() }
    }
}

/// What a task records of its continuity step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub outcome: Outcome,
    pub rule: String,
    /// Tokens a switch would make the next agent read again (the conversation so far), when known.
    #[serde(default)]
    pub switch_cost_tokens: Option<u64>,
    /// The selector would have been called without this step.
    #[serde(default)]
    pub selector_saved: bool,
}

impl Record {
    /// The suffix of the status line: `kept`, `switched: quota`.
    pub fn marker(&self) -> String {
        match self.outcome {
            Outcome::Keep => "kept".into(),
            o => format!("switched: {}", o.reason_word()),
        }
    }
}

/// How long the prompt cache of an agent's session lasts after its last answer, in seconds, when
/// known. Claude Code writes its cache with a one-hour lifetime; the others do not tell.
pub fn cache_lifetime(agent: AgentKind) -> Option<u64> {
    (agent == AgentKind::Claude).then_some(3600)
}

/// Whether `agent`'s cache is certainly gone after `idle` seconds.
pub fn cache_expired(agent: AgentKind, idle: Option<u64>) -> bool {
    matches!((cache_lifetime(agent), idle), (Some(life), Some(idle)) if idle > life)
}

// ───── native router detection

/// The standing-rule file and the agents directory of a CLI's native router.
fn native_paths(agent: AgentKind, home: &std::path::Path) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    match agent {
        AgentKind::Claude => Some((home.join(".claude/CLAUDE.md"), home.join(".claude/agents"))),
        AgentKind::Codex => Some((home.join(".codex/AGENTS.md"), home.join(".codex/agents"))),
        AgentKind::Antigravity => Some((home.join(".gemini/config/AGENTS.md"), home.join(".gemini/config/agents"))),
        AgentKind::Acp => None,
    }
}

/// The native router of `agent` is installed under `home`: its standing rule carries the
/// `ROUTER_MODE` marker and its agents directory holds at least one agent file.
pub fn detect_native_router(agent: AgentKind, home: &std::path::Path) -> bool {
    let Some((rule, agents)) = native_paths(agent, home) else { return false };
    let marked = std::fs::read_to_string(rule).is_ok_and(|t| t.contains("ROUTER_MODE"));
    marked && std::fs::read_dir(agents).is_ok_and(|d| d.flatten().any(|e| e.path().is_file()))
}

/// `detect_native_router` for the current user, read once a minute at most.
pub fn native_router(agent: AgentKind) -> bool {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Vec<(AgentKind, Instant, bool)>> = Mutex::new(Vec::new());
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, at, v)) = c.iter().find(|(a, ..)| *a == agent) {
        if at.elapsed() < Duration::from_secs(60) {
            return *v;
        }
    }
    let v = std::env::var_os("HOME").is_some_and(|h| detect_native_router(agent, std::path::Path::new(&h)));
    c.retain(|(a, ..)| *a != agent);
    c.push((agent, Instant::now(), v));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fusion::table::Table;

    fn ctx() -> Ctx {
        Ctx {
            holder_failed: false,
            quota_low: false,
            continuation: false,
            holder_capable: true,
            overqualified: false,
            better_elsewhere: true,
            large: false,
            native_router: true,
            risk: Risk::Low,
            scope: Scope::Small,
        }
    }

    #[test]
    fn each_case_has_its_rule_and_outcome() {
        let t = Table::embedded();
        type Edit = fn(&mut Ctx);
        let cases: Vec<(&str, Edit, Outcome, &str)> = vec![
            ("default", |_| {}, Outcome::Keep, "keep-default"),
            ("failed", |c| c.holder_failed = true, Outcome::SwitchFailure, "switch-failure"),
            ("quota", |c| c.quota_low = true, Outcome::SwitchQuota, "switch-quota"),
            ("failed beats quota", |c| (c.holder_failed, c.quota_low) = (true, true), Outcome::SwitchFailure, "switch-failure"),
            ("continuation", |c| c.continuation = true, Outcome::Keep, "keep-continuation"),
            ("downgrade", |c| c.overqualified = true, Outcome::Keep, "keep-downgrade"),
            ("too weak", |c| c.holder_capable = false, Outcome::SwitchCapability, "switch-capability"),
            (
                "too weak, high risk, large",
                |c| (c.holder_capable, c.risk, c.large) = (false, Risk::High, true),
                Outcome::SwitchCapability,
                "switch-capability-risk",
            ),
            ("too weak, large, delegates", |c| (c.holder_capable, c.large) = (false, true), Outcome::Keep, "keep-cost-guard"),
            (
                "too weak, large, multi",
                |c| (c.holder_capable, c.large, c.scope) = (false, true, Scope::Multi),
                Outcome::SwitchCapability,
                "switch-capability",
            ),
            (
                "too weak, large, no router",
                |c| (c.holder_capable, c.large, c.native_router) = (false, true, false),
                Outcome::SwitchCapability,
                "switch-capability",
            ),
            ("too weak, nobody better", |c| (c.holder_capable, c.better_elsewhere) = (false, false), Outcome::Keep, "keep-no-better"),
        ];
        for (name, edit, outcome, rule) in cases {
            let mut c = ctx();
            edit(&mut c);
            let h = t.continuity(&c);
            assert_eq!((h.outcome, h.rule.as_str()), (outcome, rule), "{name}");
        }
    }

    #[test]
    fn the_marker_names_the_outcome() {
        let r = |o| Record { outcome: o, rule: "x".into(), switch_cost_tokens: None, selector_saved: false };
        assert_eq!(r(Outcome::Keep).marker(), "kept");
        assert_eq!(r(Outcome::SwitchQuota).marker(), "switched: quota");
        assert_eq!(r(Outcome::SwitchCapability).marker(), "switched: capability");
    }

    #[test]
    fn the_native_router_needs_its_marker_and_an_agent_file() {
        let home = std::env::temp_dir().join(format!("miso-nr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for (agent, rule, dir) in [
            (AgentKind::Claude, ".claude/CLAUDE.md", ".claude/agents"),
            (AgentKind::Codex, ".codex/AGENTS.md", ".codex/agents"),
            (AgentKind::Antigravity, ".gemini/config/AGENTS.md", ".gemini/config/agents"),
        ] {
            assert!(!detect_native_router(agent, &home), "{agent:?}: nothing installed");
            std::fs::create_dir_all(home.join(dir)).unwrap();
            std::fs::create_dir_all(home.join(rule).parent().unwrap()).unwrap();
            std::fs::write(home.join(rule), "# Model routing\nROUTER_MODE: AUTO\n").unwrap();
            assert!(!detect_native_router(agent, &home), "{agent:?}: no agent file");
            std::fs::write(home.join(dir).join("worker.md"), "x").unwrap();
            assert!(detect_native_router(agent, &home), "{agent:?}: installed");
            std::fs::write(home.join(rule), "# something else\n").unwrap();
            assert!(!detect_native_router(agent, &home), "{agent:?}: no marker");
        }
        assert!(!detect_native_router(AgentKind::Acp, &home));
        let _ = std::fs::remove_dir_all(&home);
    }
}
