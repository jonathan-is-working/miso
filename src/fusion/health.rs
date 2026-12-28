//! Agent health: cooldowns after a failure, persisted in `health.json` next to `tasks.json`.
//! The store is pure data plus a clock passed by the caller; only `load` / `save` touch disk.

use crate::registry::AgentKind;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};

/// Why a run failed, as far as routing cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailKind {
    RateLimit,
    Auth,
    Crash,
    Timeout,
    Other,
}

impl fmt::Display for FailKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FailKind::RateLimit => "rate limit",
            FailKind::Auth => "not authenticated",
            FailKind::Crash => "crash",
            FailKind::Timeout => "timeout",
            FailKind::Other => "error",
        })
    }
}

/// An agent kept out of the routing until `until` (unix seconds; `u64::MAX` = until cleared).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cooldown {
    pub agent: AgentKind,
    pub until: u64,
    pub reason: FailKind,
    #[serde(default)]
    pub detail: String,
}

impl Cooldown {
    /// "until 14:05 (rate limit)" or "until cleared (not authenticated)".
    pub fn describe(&self) -> String {
        if self.until == u64::MAX {
            format!("until cleared ({})", self.reason)
        } else {
            format!("until {} ({})", hhmm(self.until), self.reason)
        }
    }
}

/// `HH:MM` (local time) of a unix timestamp.
pub fn hhmm(ts: u64) -> String {
    // fmt_ts gives "YYYY-MM-DD HH:MM:SS"
    let full = crate::sessions::fmt_ts(ts);
    full.split_whitespace().nth(1).map(|t| t.chars().take(5).collect()).unwrap_or(full)
}

pub const RATE_LIMIT_DEFAULT_SECS: u64 = 15 * 60;
pub const AUTH_COOLDOWN_SECS: u64 = 15 * 60;
pub const CRASH_WINDOW_SECS: u64 = 10 * 60;
pub const CRASH_LIMIT: usize = 3;
pub const CRASH_COOLDOWN_SECS: u64 = 5 * 60;
pub const TIMEOUT_COOLDOWN_SECS: u64 = 2 * 60;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
struct CrashLog {
    agent: Option<AgentKind>,
    at: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Health {
    #[serde(default)]
    cooldowns: Vec<Cooldown>,
    #[serde(default)]
    crashes: Vec<CrashLog>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Health {
    /// Read `dir/health.json`; a missing or corrupt file gives an empty store.
    pub fn load(dir: &Path) -> Health {
        let path = dir.join("health.json");
        let mut h = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Health>(&t).ok()).unwrap_or_default();
        h.path = Some(path);
        // earlier versions held an agent out until `miso doctor` cleared it
        let latest = crate::sessions::now() + AUTH_COOLDOWN_SECS;
        for c in h.cooldowns.iter_mut().filter(|c| c.reason == FailKind::Auth && c.until == u64::MAX) {
            c.until = latest;
        }
        h
    }

    /// `load` from the state directory.
    pub fn load_default() -> Health {
        Health::load(&crate::sessions::default_dir())
    }

    /// Atomic write (temp file + rename). A store without a path (tests) does nothing.
    pub fn save(&self) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let tmp = path.with_extension(format!("json.tmp{}", std::process::id()));
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    /// Note a failure and open the cooldown its kind calls for.
    pub fn record_failure(&mut self, agent: AgentKind, kind: FailKind, reset_at: Option<u64>, detail: &str, now: u64) {
        let until = match kind {
            FailKind::RateLimit => Some(reset_at.filter(|r| *r > now).unwrap_or(now + RATE_LIMIT_DEFAULT_SECS)),
            // tried again now and then: the user may have logged in meanwhile
            FailKind::Auth => Some(now + AUTH_COOLDOWN_SECS),
            FailKind::Timeout => Some(now + TIMEOUT_COOLDOWN_SECS),
            FailKind::Crash => {
                let log = match self.crashes.iter().position(|c| c.agent == Some(agent)) {
                    Some(i) => &mut self.crashes[i],
                    None => {
                        self.crashes.push(CrashLog { agent: Some(agent), at: vec![] });
                        self.crashes.last_mut().expect("just pushed")
                    }
                };
                log.at.retain(|t| now.saturating_sub(*t) <= CRASH_WINDOW_SECS);
                log.at.push(now);
                (log.at.len() >= CRASH_LIMIT).then(|| {
                    log.at.clear();
                    now + CRASH_COOLDOWN_SECS
                })
            }
            FailKind::Other => None,
        };
        if let Some(until) = until {
            // never shorten a cooldown that is already longer (e.g. auth until cleared)
            if let Some(c) = self.cooldowns.iter_mut().find(|c| c.agent == agent) {
                if c.until >= until && c.until > now {
                    return;
                }
                *c = Cooldown { agent, until, reason: kind, detail: detail.to_string() };
            } else {
                self.cooldowns.push(Cooldown { agent, until, reason: kind, detail: detail.to_string() });
            }
        }
    }

    /// The agent worked: it is available again and its crash history is forgotten.
    pub fn record_success(&mut self, agent: AgentKind, _now: u64) {
        self.clear(agent);
    }

    /// The cooldown holding `agent` out at `now`, if any.
    pub fn cooling(&self, agent: AgentKind, now: u64) -> Option<&Cooldown> {
        self.cooldowns.iter().find(|c| c.agent == agent && c.until > now)
    }

    /// Drop the cooldown and the crash history of `agent`.
    pub fn clear(&mut self, agent: AgentKind) {
        self.cooldowns.retain(|c| c.agent != agent);
        self.crashes.retain(|c| c.agent != Some(agent));
    }

    /// Cooldowns still running at `now`.
    pub fn active(&self, now: u64) -> Vec<&Cooldown> {
        self.cooldowns.iter().filter(|c| c.until > now).collect()
    }

    /// Cooldowns of one reason (e.g. the auth ones `miso doctor` may clear).
    pub fn agents_cooling_for(&self, reason: FailKind, now: u64) -> Vec<AgentKind> {
        self.active(now).into_iter().filter(|c| c.reason == reason).map(|c| c.agent).collect()
    }
}

/// Record how a run ended in the state directory: `None` is a success (the agent is available
/// again), `Some` a failure. Best effort: health is advice for the routing, never a reason to
/// fail a run.
pub fn note_outcome(agent: AgentKind, failure: Option<&super::failure::Failure>) {
    let mut h = Health::load_default();
    let before = h.clone();
    let now = crate::sessions::now();
    match failure {
        None => h.record_success(agent, now),
        Some(f) => h.record_failure(agent, f.kind, f.reset_at, &f.detail, now),
    }
    if h != before {
        let _ = h.save();
    }
}

/// The profiles whose agent is not cooling down at `now` (reviewer and critic selection).
#[allow(dead_code)] // used by the judge and critic selection (lot E)
pub fn healthy<'a>(profiles: &'a [crate::registry::Profile], health: &Health, now: u64) -> Vec<&'a crate::registry::Profile> {
    profiles.iter().filter(|p| health.cooling(p.agent, now).is_none()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use AgentKind::*;

    const NOW: u64 = 1_000_000;

    #[test]
    fn rate_limit_lasts_until_the_known_reset_or_fifteen_minutes() {
        let mut h = Health::default();
        h.record_failure(Claude, FailKind::RateLimit, Some(NOW + 3600), "429", NOW);
        assert_eq!(h.cooling(Claude, NOW).unwrap().until, NOW + 3600);
        assert!(h.cooling(Claude, NOW + 3600).is_none());
        h.record_failure(Codex, FailKind::RateLimit, None, "", NOW);
        assert_eq!(h.cooling(Codex, NOW).unwrap().until, NOW + 900);
        // a reset time in the past is not trusted
        h.record_failure(Antigravity, FailKind::RateLimit, Some(NOW - 5), "", NOW);
        assert_eq!(h.cooling(Antigravity, NOW).unwrap().until, NOW + 900);
    }

    #[test]
    fn auth_lasts_a_quarter_of_an_hour_or_until_a_success() {
        let mut h = Health::default();
        h.record_failure(Codex, FailKind::Auth, None, "401", NOW);
        assert!(h.cooling(Codex, NOW + AUTH_COOLDOWN_SECS - 1).is_some());
        assert!(h.cooling(Codex, NOW + AUTH_COOLDOWN_SECS).is_none());
        assert!(h.cooling(Claude, NOW).is_none());
        h.record_success(Codex, NOW + 1);
        assert!(h.cooling(Codex, NOW + 2).is_none());
    }

    #[test]
    fn three_crashes_in_ten_minutes_cool_for_five() {
        let mut h = Health::default();
        h.record_failure(Claude, FailKind::Crash, None, "", NOW);
        h.record_failure(Claude, FailKind::Crash, None, "", NOW + 60);
        assert!(h.cooling(Claude, NOW + 60).is_none());
        h.record_failure(Claude, FailKind::Crash, None, "", NOW + 120);
        assert_eq!(h.cooling(Claude, NOW + 120).unwrap().until, NOW + 120 + 300);
        assert!(h.cooling(Claude, NOW + 120 + 300).is_none());
    }

    #[test]
    fn old_crashes_fall_out_of_the_window_and_success_forgets_them() {
        let mut h = Health::default();
        h.record_failure(Claude, FailKind::Crash, None, "", NOW);
        h.record_failure(Claude, FailKind::Crash, None, "", NOW + 60);
        h.record_failure(Claude, FailKind::Crash, None, "", NOW + 700);
        assert!(h.cooling(Claude, NOW + 700).is_none());
        h.record_success(Claude, NOW + 710);
        h.record_failure(Claude, FailKind::Crash, None, "", NOW + 720);
        h.record_failure(Claude, FailKind::Crash, None, "", NOW + 730);
        assert!(h.cooling(Claude, NOW + 730).is_none());
    }

    #[test]
    fn timeout_is_two_minutes_and_other_is_free() {
        let mut h = Health::default();
        h.record_failure(Codex, FailKind::Timeout, None, "", NOW);
        assert_eq!(h.cooling(Codex, NOW).unwrap().until, NOW + 120);
        h.record_failure(Claude, FailKind::Other, None, "boom", NOW);
        assert!(h.cooling(Claude, NOW).is_none());
    }

    #[test]
    fn a_shorter_failure_never_shortens_a_cooldown() {
        let mut h = Health::default();
        h.record_failure(Codex, FailKind::Auth, None, "", NOW);
        h.record_failure(Codex, FailKind::Timeout, None, "", NOW + 5);
        assert_eq!(h.cooling(Codex, NOW + 5).unwrap().reason, FailKind::Auth);
    }

    #[test]
    fn persists_atomically_and_tolerates_missing_or_corrupt_files() {
        let dir = std::env::temp_dir().join(format!("miso-health-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut h = Health::load(&dir);
        assert!(h.active(NOW).is_empty());
        h.record_failure(Claude, FailKind::RateLimit, Some(NOW + 100), "usage limit", NOW);
        h.save().unwrap();
        let back = Health::load(&dir);
        assert_eq!(back.cooling(Claude, NOW).unwrap().detail, "usage limit");
        std::fs::write(dir.join("health.json"), "{nope").unwrap();
        assert!(Health::load(&dir).active(NOW).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn healthy_drops_the_profiles_of_cooling_agents() {
        let cfg = crate::registry::Config::parse(crate::registry::tests::SAMPLE).unwrap();
        let mut h = Health::default();
        let all = healthy(&cfg.profiles, &h, NOW);
        assert_eq!(all.len(), cfg.profiles.len());
        h.record_failure(Codex, FailKind::Timeout, None, "", NOW);
        let ok = healthy(&cfg.profiles, &h, NOW);
        assert!(ok.iter().all(|p| p.agent != Codex));
        assert!(ok.len() < cfg.profiles.len());
        assert_eq!(healthy(&cfg.profiles, &h, NOW + 500).len(), cfg.profiles.len());
    }
}
