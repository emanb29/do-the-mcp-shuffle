//! SDK-free shapes for a tool call and what came back from one Backend attempt.
//!
//! Results are kept as MCP `CallToolResult` JSON so Shuffle can pass them through
//! untouched; accessors read only the fields routing needs.

use std::time::Duration;

use serde_json::{Map, Value, json};

/// A `tools/call` request from a Client.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub name: String,
    pub arguments: Map<String, Value>,
}

impl ToolCall {
    pub fn new(name: impl Into<String>, arguments: Map<String, Value>) -> Self {
        Self {
            name: name.into(),
            arguments,
        }
    }

    /// The call's arguments as one JSON value, for JSON Pointer lookups.
    pub fn arguments_value(&self) -> Value {
        Value::Object(self.arguments.clone())
    }
}

/// A `CallToolResult` as JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult(Value);

impl ToolResult {
    pub fn new(json: Value) -> Self {
        Self(json)
    }

    /// A result Shuffle wrote itself: `isError: true` with one text block.
    pub fn synthesized_error(text: impl Into<String>) -> Self {
        Self(json!({
            "content": [{ "type": "text", "text": text.into() }],
            "isError": true,
        }))
    }

    pub fn json(&self) -> &Value {
        &self.0
    }

    pub fn into_json(self) -> Value {
        self.0
    }

    pub fn is_error(&self) -> bool {
        self.0.get("isError").and_then(Value::as_bool) == Some(true)
    }

    /// All text blocks, joined by newlines.
    pub fn text(&self) -> String {
        self.0
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `structuredContent.error.code`, when present.
    pub fn error_code(&self) -> Option<&str> {
        self.0.pointer("/structuredContent/error/code")?.as_str()
    }
}

/// Why an attempt produced no result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The request never reached the tool (DNS, refused, TLS, connect timeout, 429).
    NotDelivered,
    /// Sent, but no complete answer (idle timeout, 5xx, reset mid-stream, malformed).
    MaybeExecuted,
}

/// A transport-level failure talking to one Backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportFailure {
    pub kind: FailureKind,
    pub http_status: Option<u16>,
    /// Human-readable reason, passed through to the Client when Shuffle is transparent.
    pub detail: String,
    /// A `Retry-After`-style hint, when the Backend sent one.
    pub retry_after: Option<Duration>,
}

impl TransportFailure {
    pub fn new(kind: FailureKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            http_status: None,
            detail: detail.into(),
            retry_after: None,
        }
    }

    #[must_use]
    pub fn with_status(self, status: u16) -> Self {
        Self {
            http_status: Some(status),
            ..self
        }
    }

    #[must_use]
    pub fn with_retry_after(self, after: Duration) -> Self {
        Self {
            retry_after: Some(after),
            ..self
        }
    }
}

/// One progress notification from a Backend, to be re-emitted toward the Client.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub progress: f64,
    pub total: Option<f64>,
    pub message: Option<String>,
}

/// Receives a call's progress notifications.
pub type ProgressSink = std::sync::Arc<dyn Fn(Progress) + Send + Sync>;

/// A sink that drops progress, for callers that don't forward it.
pub fn ignore_progress() -> ProgressSink {
    std::sync::Arc::new(|_| {})
}

/// What one attempt on one Backend produced.
#[derive(Debug, Clone, PartialEq)]
pub enum Attempt {
    Answered(ToolResult),
    Failed(TransportFailure),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_error_flag_text_and_code() {
        let r = ToolResult::new(json!({
            "content": [
                { "type": "text", "text": "a" },
                { "type": "image", "data": "x" },
                { "type": "text", "text": "b" }
            ],
            "isError": true,
            "structuredContent": { "error": { "code": "insufficient_credits" } }
        }));
        assert!(r.is_error());
        assert_eq!(r.text(), "a\nb");
        assert_eq!(r.error_code(), Some("insufficient_credits"));
    }

    #[test]
    fn missing_fields_read_as_absent() {
        let r = ToolResult::new(json!({ "content": [] }));
        assert!(!r.is_error());
        assert_eq!(r.text(), "");
        assert_eq!(r.error_code(), None);
    }

    #[test]
    fn synthesized_error_is_an_error_with_text() {
        let r = ToolResult::synthesized_error("nope");
        assert!(r.is_error());
        assert_eq!(r.text(), "nope");
    }
}
