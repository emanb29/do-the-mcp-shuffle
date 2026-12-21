//! Sorts one attempt's outcome into a [`Verdict`] that drives routing.
//!
//! Matchers are tried in order, first match wins. Unmatched outcomes fall back to
//! the failure classes from the non-Quota failure decision.

use std::time::Duration;

use crate::call::{Attempt, FailureKind, ToolResult, TransportFailure};
use crate::config::{MatchCondition, MatchOutcome, Matcher};

const HTTP_TOO_MANY_REQUESTS: u16 = 429;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// A non-error result.
    Success,
    /// An `isError` result no matcher claims: the tool itself answered.
    ToolAnswered,
    /// Quota spent. `cooldown_guess` is the matcher's pre-data Reset guess.
    Exhausted { cooldown_guess: Option<Duration> },
    /// Refused this time; try the next Backend without marking this one.
    RefusedTransient,
    /// Never reached the tool. Mark Unhealthy and fail over.
    NotDelivered,
    /// May have run. Mark Unhealthy; fail over only if the tool is retry-safe.
    MaybeExecuted,
}

pub fn classify(attempt: &Attempt, matchers: &[Matcher]) -> Verdict {
    match attempt {
        Attempt::Answered(result) if !result.is_error() => Verdict::Success,
        Attempt::Answered(result) => matchers
            .iter()
            .find(|m| matches_result(&m.when, result))
            .map_or(Verdict::ToolAnswered, to_verdict),
        Attempt::Failed(failure) => matchers
            .iter()
            .find(|m| matches_failure(&m.when, failure))
            .map_or_else(|| default_failure_verdict(failure), to_verdict),
    }
}

fn matches_result(cond: &MatchCondition, result: &ToolResult) -> bool {
    match cond {
        MatchCondition::IsErrorPrefix(prefix) => result.text().starts_with(prefix.as_str()),
        MatchCondition::IsErrorContains(needle) => result.text().contains(needle.as_str()),
        MatchCondition::ErrorCode(code) => result.error_code() == Some(code.as_str()),
        MatchCondition::HttpStatus(_) => false,
    }
}

fn matches_failure(cond: &MatchCondition, failure: &TransportFailure) -> bool {
    matches!(cond, MatchCondition::HttpStatus(s) if failure.http_status == Some(*s))
}

fn to_verdict(m: &Matcher) -> Verdict {
    match m.outcome {
        MatchOutcome::Exhausted => Verdict::Exhausted {
            cooldown_guess: m.cooldown_guess,
        },
        MatchOutcome::RefusedTransient => Verdict::RefusedTransient,
        MatchOutcome::NotDelivered => Verdict::NotDelivered,
    }
}

fn default_failure_verdict(failure: &TransportFailure) -> Verdict {
    if failure.http_status == Some(HTTP_TOO_MANY_REQUESTS) {
        return Verdict::NotDelivered;
    }
    match failure.kind {
        FailureKind::NotDelivered => Verdict::NotDelivered,
        FailureKind::MaybeExecuted => Verdict::MaybeExecuted,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn matcher(name: &str, when: MatchCondition, outcome: MatchOutcome) -> Matcher {
        Matcher {
            name: name.into(),
            when,
            outcome,
            cooldown_guess: Some(Duration::from_secs(60)),
        }
    }

    fn error_result(text: &str, code: Option<&str>) -> Attempt {
        let mut v = json!({ "content": [{ "type": "text", "text": text }], "isError": true });
        if let Some(code) = code {
            v["structuredContent"] = json!({ "error": { "code": code } });
        }
        Attempt::Answered(ToolResult::new(v))
    }

    #[test]
    fn non_error_result_is_success_regardless_of_matchers() {
        let ok = Attempt::Answered(ToolResult::new(json!({ "content": [] })));
        let m = [matcher(
            "x",
            MatchCondition::IsErrorPrefix(String::new()),
            MatchOutcome::Exhausted,
        )];
        assert_eq!(classify(&ok, &m), Verdict::Success);
    }

    #[test]
    fn unmatched_error_result_is_tool_answered() {
        assert_eq!(
            classify(&error_result("bad url", None), &[]),
            Verdict::ToolAnswered
        );
    }

    #[test]
    fn prefix_contains_and_code_matchers_apply_in_order() {
        let ms = [
            matcher(
                "p",
                MatchCondition::IsErrorPrefix("Daily".into()),
                MatchOutcome::Exhausted,
            ),
            matcher(
                "c",
                MatchCondition::IsErrorContains("limited".into()),
                MatchOutcome::RefusedTransient,
            ),
            matcher(
                "k",
                MatchCondition::ErrorCode("rate_limited".into()),
                MatchOutcome::NotDelivered,
            ),
        ];
        assert_eq!(
            classify(&error_result("Daily cap hit; limited", None), &ms),
            Verdict::Exhausted {
                cooldown_guess: Some(Duration::from_secs(60))
            }
        );
        assert_eq!(
            classify(&error_result("you were limited", None), &ms),
            Verdict::RefusedTransient
        );
        assert_eq!(
            classify(&error_result("slow down", Some("rate_limited")), &ms),
            Verdict::NotDelivered
        );
    }

    #[test]
    fn http_status_matcher_claims_transport_failures_only() {
        let ms = [matcher(
            "s",
            MatchCondition::HttpStatus(402),
            MatchOutcome::Exhausted,
        )];
        let failed = Attempt::Failed(
            TransportFailure::new(FailureKind::MaybeExecuted, "payment").with_status(402),
        );
        assert!(matches!(classify(&failed, &ms), Verdict::Exhausted { .. }));
        assert_eq!(
            classify(&error_result("402", None), &ms),
            Verdict::ToolAnswered
        );
    }

    #[test]
    fn unmatched_failures_follow_their_kind_and_429_is_not_delivered() {
        let nd = Attempt::Failed(TransportFailure::new(FailureKind::NotDelivered, "refused"));
        let me = Attempt::Failed(TransportFailure::new(FailureKind::MaybeExecuted, "reset"));
        let throttled = Attempt::Failed(
            TransportFailure::new(FailureKind::MaybeExecuted, "429").with_status(429),
        );
        assert_eq!(classify(&nd, &[]), Verdict::NotDelivered);
        assert_eq!(classify(&me, &[]), Verdict::MaybeExecuted);
        assert_eq!(classify(&throttled, &[]), Verdict::NotDelivered);
    }
}
