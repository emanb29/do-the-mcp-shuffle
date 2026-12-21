//! Text of the `isError` results Shuffle writes itself. One format for every
//! "no Backend could serve this" case, so agents learn one shape.

use std::fmt::Write as _;
use std::time::Duration;

use jiff::Timestamp;

use crate::health::{ResetPrediction, ResetSource};

/// What happened on one Backend during a call, for the synthesized report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Report {
    Exhausted(ResetPrediction),
    Refused,
    NotDelivered(String),
    /// Maybe executed, then retried elsewhere because the tool is retry-safe.
    MaybeExecutedRetried(String),
    /// Still running when Shuffle's deadline passed.
    DeadlineInFlight,
}

pub(crate) struct NoBackend<'a> {
    pub tool: &'a str,
    pub skipped: &'a [(String, ResetPrediction)],
    pub tried: &'a [(String, Report)],
    /// Shuffle's own deadline passed during the last attempt.
    pub deadline: Option<Duration>,
    pub last_message: Option<&'a str>,
}

pub(crate) fn no_backend(r: &NoBackend<'_>) -> String {
    let mut out = format!("Shuffle: no Backend could serve `{}`.\n", r.tool);
    for (name, reset) in r.skipped {
        let _ = writeln!(out, "- {name}: skipped, {}", exhausted(reset));
    }
    for (name, report) in r.tried {
        let _ = writeln!(out, "- {name}: {}", describe(report));
    }
    if let Some(d) = r.deadline {
        let _ = writeln!(
            out,
            "- Shuffle's {} deadline for this call passed; the last attempt may have taken effect.",
            humantime_serde::re::humantime::format_duration(d)
        );
    }
    if let Some(msg) = r.last_message.filter(|m| !m.is_empty()) {
        let _ = write!(out, "Last Backend message: {msg}");
    }
    out.trim_end().to_owned()
}

/// The Backend that issued a Backend Session ID can't take the follow-up.
pub(crate) fn affinity_unavailable(tool: &str, backend: &str, why: &str) -> String {
    format!(
        "Shuffle: `{tool}` refers to state held by Backend {backend}, which {why}. \
         The state can't be moved to another Backend: restart the sequence from its \
         first step (for example, upload the file again) and it will be routed normally."
    )
}

pub(crate) fn unknown_tool(tool: &str) -> String {
    format!("Shuffle: no Backend in this Pool offers the tool `{tool}`.")
}

pub(crate) fn unknown_pool(pool: &str) -> String {
    format!("Shuffle: Pool `{pool}` is not configured.")
}

pub(crate) fn exhausted(reset: &ResetPrediction) -> String {
    format!(
        "Exhausted until {} ({})",
        round(reset.at),
        source(reset.source)
    )
}

pub(crate) fn unhealthy(until: Timestamp) -> String {
    format!("Unhealthy until {}", round(until))
}

fn describe(report: &Report) -> String {
    match report {
        Report::Exhausted(reset) => exhausted(reset),
        Report::Refused => "refused this request (transient)".to_owned(),
        Report::NotDelivered(why) => format!("not delivered ({why})"),
        Report::DeadlineInFlight => {
            "no answer before Shuffle's deadline; may have taken effect".to_owned()
        }
        Report::MaybeExecutedRetried(why) => {
            format!("may have taken effect ({why}); retried elsewhere as the tool is retry-safe")
        }
    }
}

fn source(s: ResetSource) -> &'static str {
    match s {
        ResetSource::Learned => "learned",
        ResetSource::Configured => "configured",
        ResetSource::Hinted => "Backend hint",
        ResetSource::Guessed => "guessed",
        ResetSource::Probe => "probing",
    }
}

fn round(t: Timestamp) -> Timestamp {
    t.round(jiff::Unit::Second).unwrap_or(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_every_backend_and_the_last_message() {
        let at: Timestamp = "2026-01-01T11:00:00.4Z".parse().unwrap();
        let reset = ResetPrediction {
            at,
            source: ResetSource::Learned,
        };
        let text = no_backend(&NoBackend {
            tool: "scrape",
            skipped: &[("a".into(), reset)],
            tried: &[("b".into(), Report::NotDelivered("refused".into()))],
            deadline: None,
            last_message: Some("boom"),
        });
        assert_eq!(
            text,
            "Shuffle: no Backend could serve `scrape`.\n\
             - a: skipped, Exhausted until 2026-01-01T11:00:00Z (learned)\n\
             - b: not delivered (refused)\n\
             Last Backend message: boom"
        );
    }
}
