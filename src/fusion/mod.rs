//! Fusion routing: modes, tiers and the shape of a turn. Pure types, no I/O.

pub mod failover;
pub mod failure;
pub mod health;
pub mod learn;
pub mod orchestrator;
pub mod policy;
pub mod preview;
pub mod prompts;
pub mod roles;
pub mod signals;
pub mod staffing;
pub mod stats;
pub mod table;
pub mod verdict;

use crate::registry::RoutingConfig;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// How much review a turn gets. `Eco` is the quota-saving routing (one pass).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Eco,
    Standard,
    High,
    Max,
}

impl Tier {
    /// The fusion tiers in the order `Ctrl-F` cycles through them (then eco).
    pub const CYCLE: [Tier; 4] = [Tier::Standard, Tier::High, Tier::Max, Tier::Eco];

    /// `eco` mode wins; otherwise the configured tier.
    pub fn from_config(cfg: &RoutingConfig) -> Tier {
        if cfg.mode == "eco" {
            return Tier::Eco;
        }
        cfg.tier.parse().unwrap_or(Tier::Standard)
    }

    /// A fusion tier stays itself; eco falls back to standard (what `/eco` returns to).
    pub fn fusion_or_default(self) -> Tier {
        if self == Tier::Eco {
            Tier::Standard
        } else {
            self
        }
    }

    /// `/eco`: eco goes back to `last` (the last fusion tier), anything else goes to eco.
    pub fn toggle_eco(self, last: Tier) -> Tier {
        if self.is_eco() {
            last.fusion_or_default()
        } else {
            Tier::Eco
        }
    }

    pub fn is_eco(self) -> bool {
        self == Tier::Eco
    }

    /// The next tier in the cycle standard -> high -> max -> eco -> standard.
    pub fn next(self) -> Tier {
        let i = Tier::CYCLE.iter().position(|t| *t == self).unwrap_or(0);
        Tier::CYCLE[(i + 1) % Tier::CYCLE.len()]
    }

    /// Footer label: `eco` or `fusion·high`.
    pub fn label(self) -> String {
        match self {
            Tier::Eco => "eco".into(),
            t => format!("fusion·{t}"),
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Tier::Eco => "eco",
            Tier::Standard => "standard",
            Tier::High => "high",
            Tier::Max => "max",
        })
    }
}

impl FromStr for Tier {
    type Err = String;
    fn from_str(s: &str) -> Result<Tier, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "eco" => Ok(Tier::Eco),
            "standard" => Ok(Tier::Standard),
            "high" => Ok(Tier::High),
            "max" => Ok(Tier::Max),
            other => Err(format!("unknown tier \"{other}\": expected standard | high | max | eco")),
        }
    }
}

/// How capable a configuration is. Ordered: fast < balanced < frontier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    Fast,
    Balanced,
    Frontier,
}

impl Class {
    /// `cost_tier` (low | medium | high) read as a class.
    pub fn from_cost_tier(t: &str) -> Option<Class> {
        match t.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Class::Fast),
            "medium" => Some(Class::Balanced),
            "high" => Some(Class::Frontier),
            _ => None,
        }
    }
}

impl FromStr for Class {
    type Err = String;
    fn from_str(s: &str) -> Result<Class, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fast" => Ok(Class::Fast),
            "balanced" => Ok(Class::Balanced),
            "frontier" => Ok(Class::Frontier),
            other => Err(format!("unknown class \"{other}\": expected fast | balanced | frontier")),
        }
    }
}

impl fmt::Display for Class {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Class::Fast => "fast",
            Class::Balanced => "balanced",
            Class::Frontier => "frontier",
        })
    }
}

/// One finished exchange of the conversation, as the selector sees it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Exchange {
    pub user: String,
    pub reply: String,
    pub files: Vec<String>,
}

/// What the chat knows that routing may use in a fusion tier (eco ignores all of it).
#[derive(Debug, Clone, Default)]
pub struct Input {
    pub exchanges: Vec<Exchange>,
    /// Files changed by the previous turn.
    pub changed_files: usize,
    /// Characters of conversation a new agent would be handed as an excerpt.
    pub handoff_chars: Option<usize>,
    /// Context window of the holder's session: (used, size) in tokens.
    pub holder_ctx: (Option<u64>, Option<u64>),
    /// Agents this message must not go to (the one that just failed on it), whatever the tier.
    pub exclude: Vec<crate::registry::AgentKind>,
    /// What the local history taught (`routing.learn`); loaded by `decide_with` when absent.
    pub learned: Option<learn::Learned>,
}

/// How a turn is executed (used by the later passes of the plan).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pattern {
    /// One pass, no review.
    Single,
    /// A judge reads, then a stronger profile escalates if needed.
    Cascade,
    /// Critics read in parallel, then the main revises.
    Critique,
}

impl fmt::Display for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Pattern::Single => "single",
            Pattern::Cascade => "cascade",
            Pattern::Critique => "critique",
        })
    }
}

impl FromStr for Pattern {
    type Err = String;
    fn from_str(s: &str) -> Result<Pattern, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "single" => Ok(Pattern::Single),
            "cascade" => Ok(Pattern::Cascade),
            "critique" => Ok(Pattern::Critique),
            other => Err(format!("unknown pattern \"{other}\": expected single | cascade | critique")),
        }
    }
}

/// What a pass does within a turn.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Main,
    Judge,
    Escalate,
    Critic,
    Revise,
}

impl Role {
    /// The role named by its `Display` text (saved conversations).
    pub fn parse(s: &str) -> Option<Role> {
        [Role::Main, Role::Judge, Role::Escalate, Role::Critic, Role::Revise].into_iter().find(|r| r.to_string() == s)
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Role::Main => "main",
            Role::Judge => "judge",
            Role::Escalate => "escalate",
            Role::Critic => "critic",
            Role::Revise => "revise",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_round_trips_through_text_and_serde() {
        for t in Tier::CYCLE {
            assert_eq!(t.to_string().parse::<Tier>().unwrap(), t);
            assert_eq!(serde_json::to_string(&t).unwrap(), format!("\"{t}\""));
        }
        assert!("ultra".parse::<Tier>().unwrap_err().contains("expected standard"));
        assert_eq!("Single".parse::<Pattern>().unwrap(), Pattern::Single);
        assert_eq!(serde_json::to_string(&Role::Escalate).unwrap(), "\"escalate\"");
    }

    #[test]
    fn from_config_lets_eco_win() {
        let mut c = RoutingConfig::default();
        assert_eq!(Tier::from_config(&c), Tier::Standard);
        c.tier = "max".into();
        assert_eq!(Tier::from_config(&c), Tier::Max);
        c.mode = "eco".into();
        assert_eq!(Tier::from_config(&c), Tier::Eco);
    }

    #[test]
    fn the_cycle_goes_standard_high_max_eco() {
        let mut t = Tier::Standard;
        let seen: Vec<Tier> = (0..5)
            .map(|_| {
                let cur = t;
                t = t.next();
                cur
            })
            .collect();
        assert_eq!(seen, [Tier::Standard, Tier::High, Tier::Max, Tier::Eco, Tier::Standard]);
        assert_eq!(Tier::High.label(), "fusion·high");
        assert_eq!(Tier::Eco.label(), "eco");
        assert_eq!(Tier::High.toggle_eco(Tier::High), Tier::Eco);
        assert_eq!(Tier::Eco.toggle_eco(Tier::Max), Tier::Max);
        assert_eq!(Tier::Eco.toggle_eco(Tier::Eco), Tier::Standard);
    }
}
