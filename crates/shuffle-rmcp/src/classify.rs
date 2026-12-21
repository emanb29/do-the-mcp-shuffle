//! Sorts rmcp and HTTP errors into Shuffle's failure classes (issue #11).
//!
//! - Not delivered: DNS, refused, TLS, connect timeout, HTTP 429, other 4xx, and
//!   anything that went wrong before the `tools/call` left Shuffle.
//! - Maybe executed: HTTP 5xx, reset mid-stream, malformed response, idle timeout.
//! - A JSON-RPC "unknown tool" answer is Not delivered, so the core fails over.

use std::error::Error as StdError;
use std::time::Duration;

use rmcp::ServiceError;
use rmcp::model::{ErrorCode, ErrorData};
use rmcp::transport::streamable_http_client::{HttpStatusError, StreamableHttpError};
use shuffle_core::call::{FailureKind, TransportFailure};

type HttpError = StreamableHttpError<reqwest::Error>;

/// What the error chain says about the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Facts {
    kind: FailureKind,
    status: Option<u16>,
    retry_after: Option<Duration>,
}

impl Facts {
    const fn maybe() -> Self {
        Self {
            kind: FailureKind::MaybeExecuted,
            status: None,
            retry_after: None,
        }
    }

    fn from_status(status: u16, retry_after: Option<Duration>) -> Self {
        let kind = if status == 429 || (400..500).contains(&status) {
            FailureKind::NotDelivered
        } else {
            FailureKind::MaybeExecuted
        };
        Self {
            kind,
            status: Some(status),
            retry_after,
        }
    }

    fn into_failure(self, detail: String) -> TransportFailure {
        let mut failure = TransportFailure::new(self.kind, detail);
        if let Some(status) = self.status {
            failure = failure.with_status(status);
        }
        if let Some(after) = self.retry_after {
            failure = failure.with_retry_after(after);
        }
        failure
    }
}

/// A failure before the `tools/call` request left Shuffle (connecting,
/// `server/discover`, a credential): always Not delivered, keeping any status.
pub(crate) fn before_send(
    backend: &str,
    what: &str,
    err: &(dyn StdError + 'static),
) -> TransportFailure {
    let facts = Facts {
        kind: FailureKind::NotDelivered,
        ..facts_of(err)
    };
    facts.into_failure(format!("Backend {backend}: {what}: {}", chain(err)))
}

/// A failure while the `tools/call` request was in flight.
pub(crate) fn in_flight(backend: &str, err: &ServiceError) -> TransportFailure {
    let facts = match err {
        ServiceError::TransportSend(e) => facts_of(e.error.as_ref()),
        _ => Facts::maybe(),
    };
    facts.into_failure(format!("Backend {backend}: {}", chain(err)))
}

/// A JSON-RPC error answer to `tools/call`.
pub(crate) fn error_answer(backend: &str, err: &ErrorData) -> TransportFailure {
    let kind = if is_unknown_tool(err) {
        FailureKind::NotDelivered
    } else {
        FailureKind::MaybeExecuted
    };
    let detail = format!(
        "Backend {backend} answered with error {}: {}",
        err.code.0, err.message
    );
    TransportFailure::new(kind, detail)
}

/// Whether a JSON-RPC error means the Backend does not have the tool.
pub(crate) fn is_unknown_tool(err: &ErrorData) -> bool {
    if err.code == ErrorCode::METHOD_NOT_FOUND {
        return true;
    }
    let message = err.message.to_ascii_lowercase();
    err.code == ErrorCode::INVALID_PARAMS
        && (message.contains("unknown tool")
            || message.contains("tool not found")
            || (message.contains("tool") && message.contains("not found")))
}

/// Walks the source chain for the first error that tells us something.
fn facts_of(err: &(dyn StdError + 'static)) -> Facts {
    let mut current = Some(err);
    while let Some(e) = current {
        if let Some(facts) = facts_of_one(e) {
            return facts;
        }
        current = e.source();
    }
    Facts::maybe()
}

fn facts_of_one(e: &(dyn StdError + 'static)) -> Option<Facts> {
    if let Some(s) = e.downcast_ref::<HttpStatusError>() {
        return Some(status_facts(s));
    }
    if let Some(r) = e.downcast_ref::<reqwest::Error>() {
        return Some(reqwest_facts(r));
    }
    let http = e.downcast_ref::<HttpError>()?;
    match http {
        StreamableHttpError::HttpStatus(s) => Some(status_facts(s)),
        StreamableHttpError::Client(r) => Some(reqwest_facts(r)),
        StreamableHttpError::AuthRequired(_) => Some(Facts::from_status(401, None)),
        StreamableHttpError::InsufficientScope(_) => Some(Facts::from_status(403, None)),
        StreamableHttpError::UnexpectedServerResponse(msg) => {
            Some(leading_status(msg).map_or_else(Facts::maybe, |s| Facts::from_status(s, None)))
        }
        _ => None,
    }
}

fn status_facts(s: &HttpStatusError) -> Facts {
    let retry_after = s.retry_after.as_deref().and_then(parse_retry_after);
    Facts::from_status(s.status, retry_after)
}

fn reqwest_facts(r: &reqwest::Error) -> Facts {
    if let Some(status) = r.status() {
        return Facts::from_status(status.as_u16(), None);
    }
    if r.is_connect() || r.is_builder() || r.is_redirect() {
        Facts {
            kind: FailureKind::NotDelivered,
            ..Facts::maybe()
        }
    } else {
        Facts::maybe()
    }
}

/// `HTTP 404: ...` as produced by rmcp for non-success responses.
fn leading_status(msg: &str) -> Option<u16> {
    let rest = msg.strip_prefix("HTTP ")?;
    rest.get(..3)?.parse().ok()
}

/// `Retry-After` in delta-seconds. The HTTP-date form is not interpreted.
fn parse_retry_after(value: &str) -> Option<Duration> {
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// The error and its sources, joined with ": ", without repeats.
fn chain(err: &(dyn StdError + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current = Some(err);
    while let Some(e) = current {
        let text = e.to_string();
        if !parts.iter().any(|p| p.contains(&text)) {
            parts.push(text);
        }
        current = e.source();
    }
    parts.join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_classes() {
        assert_eq!(
            Facts::from_status(429, None).kind,
            FailureKind::NotDelivered
        );
        assert_eq!(
            Facts::from_status(401, None).kind,
            FailureKind::NotDelivered
        );
        assert_eq!(
            Facts::from_status(503, None).kind,
            FailureKind::MaybeExecuted
        );
    }

    #[test]
    fn http_status_error_keeps_status_and_retry_after() {
        let err = HttpError::HttpStatus(HttpStatusError::new(429, Some("17".into())));
        let f = before_send("a", "call", &err);
        assert_eq!(f.kind, FailureKind::NotDelivered);
        assert_eq!(f.http_status, Some(429));
        assert_eq!(f.retry_after, Some(Duration::from_secs(17)));
        let err = HttpError::HttpStatus(HttpStatusError::new(502, None));
        let facts = facts_of(&err);
        assert_eq!(facts.kind, FailureKind::MaybeExecuted);
        assert_eq!(facts.status, Some(502));
    }

    #[test]
    fn unexpected_response_reads_leading_status() {
        let err = HttpError::UnexpectedServerResponse("HTTP 400 Bad Request: nope".into());
        let facts = facts_of(&err);
        assert_eq!(facts.status, Some(400));
        assert_eq!(facts.kind, FailureKind::NotDelivered);
        assert_eq!(leading_status("garbage"), None);
    }

    #[test]
    fn unknown_tool_answers_are_not_delivered() {
        let e = ErrorData::invalid_params("Unknown tool: firecrawl_x", None);
        assert!(is_unknown_tool(&e));
        assert_eq!(error_answer("a", &e).kind, FailureKind::NotDelivered);
        let e = ErrorData::invalid_params("url must be absolute", None);
        assert!(!is_unknown_tool(&e));
        let e = ErrorData::internal_error("boom", None);
        assert_eq!(error_answer("a", &e).kind, FailureKind::MaybeExecuted);
    }

    #[test]
    fn retry_after_seconds_only() {
        assert_eq!(parse_retry_after(" 5 "), Some(Duration::from_secs(5)));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
    }
}
