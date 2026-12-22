//! Fusion routing policy: which class a request needs and which candidates may serve it.
//! Pure functions over the candidate list, the signals and the quota readings: no I/O.

use super::signals::{Kind, Risk, Scope, Signals};
use super::{Class, Tier};

/// The class a request needs at this tier.
pub fn required_class(s: &Signals, tier: Tier) -> Class {
    if tier == Tier::Max {
        return Class::Frontier;
    }
    let base = if s.risk == Risk::High || (matches!(s.kind, Kind::Refactor | Kind::Feature) && s.scope == Scope::Multi) {
        Class::Frontier
    } else if matches!(s.kind, Kind::Question | Kind::Explain) && s.risk == Risk::Low {
        Class::Fast
    } else {
        Class::Balanced
    };
    if tier == Tier::High {
        base.max(Class::Balanced)
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(kind: Kind, scope: Scope, risk: Risk) -> Signals {
        Signals { kind, scope, risk, continuation: false, paths: vec![] }
    }

    #[test]
    fn required_class_table() {
        use Class::*;
        use Kind::*;
        use Risk::{High as Hi, Low};
        use Scope::{Multi, Small};
        let table = [
            // (signals, standard, high, max)
            (s(Question, Small, Low), Fast, Balanced, Frontier),
            (s(Explain, Multi, Low), Fast, Balanced, Frontier),
            (s(Question, Small, Hi), Frontier, Frontier, Frontier),
            (s(Edit, Small, Low), Balanced, Balanced, Frontier),
            (s(Bugfix, Small, Low), Balanced, Balanced, Frontier),
            (s(Review, Multi, Low), Balanced, Balanced, Frontier),
            (s(Ops, Small, Low), Balanced, Balanced, Frontier),
            (s(Refactor, Small, Low), Balanced, Balanced, Frontier),
            (s(Refactor, Multi, Low), Frontier, Frontier, Frontier),
            (s(Feature, Multi, Low), Frontier, Frontier, Frontier),
            (s(Feature, Small, Low), Balanced, Balanced, Frontier),
            (s(Edit, Small, Hi), Frontier, Frontier, Frontier),
            (s(Bugfix, Multi, Low), Balanced, Balanced, Frontier),
        ];
        for (sig, std, high, max) in table {
            assert_eq!(required_class(&sig, Tier::Standard), std, "{sig:?} standard");
            assert_eq!(required_class(&sig, Tier::High), high, "{sig:?} high");
            assert_eq!(required_class(&sig, Tier::Max), max, "{sig:?} max");
        }
    }
}
