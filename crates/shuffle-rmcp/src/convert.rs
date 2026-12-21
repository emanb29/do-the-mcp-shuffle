//! JSON (the core's representation) to and from rmcp model types.

use rmcp::model::{CallToolResult, ErrorData, ProgressNotificationParam, ProgressToken, Tool};
use serde_json::{Value, json};
use shuffle_core::call::{Progress, ToolResult, TransportFailure};

/// MCP `Tool` objects as rmcp types; a tool that does not convert is skipped.
pub(crate) fn tools_from_json(tools: Vec<Value>) -> Vec<Tool> {
    tools
        .into_iter()
        .filter_map(|t| {
            let name = t.get("name").and_then(Value::as_str).map(str::to_owned);
            serde_json::from_value::<Tool>(t)
                .inspect_err(|e| {
                    tracing::warn!(tool = ?name, error = %e, "skipping a Backend tool that is not a valid MCP Tool");
                })
                .ok()
        })
        .collect()
}

/// A passed-through or synthesized result.
pub(crate) fn call_result(result: &ToolResult) -> Result<CallToolResult, ErrorData> {
    serde_json::from_value(result.json().clone()).map_err(|e| {
        ErrorData::internal_error(
            format!("Backend returned a malformed tool result: {e}"),
            None,
        )
    })
}

/// A Backend's transport failure, passed through transparently.
pub(crate) fn backend_failure(backend: &str, failure: &TransportFailure) -> ErrorData {
    let mut data = json!({ "backend": backend });
    if let Some(status) = failure.http_status {
        data["httpStatus"] = json!(status);
    }
    let message = if failure.detail.contains(backend) {
        failure.detail.clone()
    } else {
        format!("Backend {backend}: {}", failure.detail)
    };
    ErrorData::internal_error(message, Some(data))
}

/// A Backend progress update, re-addressed to the Client's token.
pub(crate) fn progress_param(token: ProgressToken, p: Progress) -> ProgressNotificationParam {
    let mut param = ProgressNotificationParam::new(token, p.progress);
    if let Some(total) = p.total {
        param = param.with_total(total);
    }
    if let Some(message) = p.message {
        param = param.with_message(message);
    }
    param
}

#[cfg(test)]
mod tests {
    use super::*;
    use shuffle_core::call::FailureKind;

    #[test]
    fn bad_tools_are_skipped() {
        let tools = tools_from_json(vec![
            json!({ "name": "ok", "inputSchema": { "type": "object" } }),
            json!({ "name": 3 }),
        ]);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "ok");
    }

    #[test]
    fn results_round_trip() {
        let r = ToolResult::synthesized_error("nope");
        let c = call_result(&r).expect("valid result");
        assert_eq!(c.is_error, Some(true));
    }

    #[test]
    fn failures_name_the_backend() {
        let f = TransportFailure::new(FailureKind::MaybeExecuted, "HTTP 502").with_status(502);
        let e = backend_failure("keyless", &f);
        assert_eq!(e.message, "Backend keyless: HTTP 502");
        assert_eq!(
            e.data,
            Some(json!({ "backend": "keyless", "httpStatus": 502 }))
        );
    }
}
