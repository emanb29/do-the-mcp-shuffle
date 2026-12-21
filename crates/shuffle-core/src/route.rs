//! The `ordered_fallback` Routing Rule: which Backends to try for a call, in order.
//!
//! Only Backends offering the tool are eligible. Available ones go first in Pool
//! order; Unhealthy ones follow as a last resort; Exhausted ones are skipped.

use crate::health::{Availability, ResetPrediction};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// Backends to try, in order.
    pub order: Vec<String>,
    /// Eligible Backends skipped because they are Exhausted.
    pub skipped: Vec<(String, ResetPrediction)>,
}

impl Plan {
    /// No Backend in the Pool offers the tool.
    pub fn no_offer(&self) -> bool {
        self.order.is_empty() && self.skipped.is_empty()
    }
}

pub fn plan(
    pool_order: &[String],
    offers: impl Fn(&str) -> bool,
    availability: impl Fn(&str) -> Availability,
) -> Plan {
    let eligible: Vec<(&String, Availability)> = pool_order
        .iter()
        .filter(|b| offers(b))
        .map(|b| (b, availability(b)))
        .collect();
    let pick = |want: fn(&Availability) -> bool| {
        eligible
            .iter()
            .filter(|(_, a)| want(a))
            .map(|(b, _)| (*b).clone())
            .collect::<Vec<_>>()
    };
    let available = pick(|a| matches!(a, Availability::Available));
    let unhealthy = pick(|a| matches!(a, Availability::Unhealthy { .. }));
    let skipped = eligible
        .iter()
        .filter_map(|(b, a)| match a {
            Availability::Exhausted(r) => Some(((*b).clone(), *r)),
            _ => None,
        })
        .collect();
    Plan {
        order: available.into_iter().chain(unhealthy).collect(),
        skipped,
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::*;
    use crate::health::ResetSource;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn orders_available_then_unhealthy_and_skips_exhausted() {
        let reset = ResetPrediction {
            at: Timestamp::UNIX_EPOCH,
            source: ResetSource::Guessed,
        };
        let p = plan(
            &names(&["a", "b", "c", "d", "e"]),
            |b| b != "e",
            |b| match b {
                "a" => Availability::Unhealthy {
                    until: Timestamp::UNIX_EPOCH,
                },
                "b" => Availability::Exhausted(reset),
                _ => Availability::Available,
            },
        );
        assert_eq!(p.order, names(&["c", "d", "a"]));
        assert_eq!(p.skipped, [("b".to_owned(), reset)]);
        assert!(!p.no_offer());
    }

    #[test]
    fn no_offer_when_nothing_offers_the_tool() {
        let p = plan(&names(&["a"]), |_| false, |_| Availability::Available);
        assert!(p.no_offer());
    }
}
