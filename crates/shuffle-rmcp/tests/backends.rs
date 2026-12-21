//! `RmcpBackends` against in-process mock Backends, through the real core.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Mock, TEST_KEY, TestSecrets, dead_url, two_backends};
use serde_json::{Map, Value};
use shuffle_core::call::{Attempt, FailureKind, Progress, ProgressSink, ToolCall, ignore_progress};
use shuffle_core::catalog::{Catalog, ToolSource};
use shuffle_core::dispatch::{Dispatcher, Outcome, SystemClock, Transport};
use shuffle_core::effective::Effective;
use shuffle_rmcp::RmcpBackends;

fn scrape() -> ToolCall {
    ToolCall::new("firecrawl_scrape", Map::new())
}

fn names(tools: &[Value]) -> Vec<&str> {
    tools.iter().filter_map(|t| t["name"].as_str()).collect()
}

fn text(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Result(r) => r.text(),
        Outcome::BackendFailure { failure, .. } => panic!("unexpected failure: {failure:?}"),
    }
}

fn failure(attempt: Attempt) -> shuffle_core::call::TransportFailure {
    match attempt {
        Attempt::Failed(f) => f,
        Attempt::Answered(r) => panic!("unexpected answer: {r:?}"),
    }
}

async fn routed(
    eff: Effective,
) -> (
    Arc<Catalog<RmcpBackends>>,
    Dispatcher<RmcpBackends, Arc<Catalog<RmcpBackends>>, SystemClock>,
) {
    let backends = RmcpBackends::with_secrets(TestSecrets);
    let catalog = Catalog::new(backends.clone(), Arc::new(eff.clone()), HashMap::new());
    catalog.start();
    let _ = catalog.pool_tools("web").await;
    let dispatcher = Dispatcher::new(eff, backends, Arc::clone(&catalog), SystemClock);
    (catalog, dispatcher)
}

#[tokio::test]
async fn pool_union_comes_through_the_catalog() {
    let a = Mock::new("a", &["firecrawl_scrape", "only_a"])
        .spawn()
        .await;
    let b = Mock::new("b", &["firecrawl_scrape", "only_b"])
        .spawn()
        .await;
    let (catalog, _) = routed(two_backends(&a, &b, "")).await;
    let tools = catalog.pool_tools("web").await;
    assert_eq!(names(&tools), ["firecrawl_scrape", "only_a", "only_b"]);
}

#[tokio::test]
async fn call_routes_end_to_end() {
    let a = Mock::new("a", &["firecrawl_scrape"]);
    let a_mock = a.clone();
    let a = a.spawn().await;
    let b = Mock::new("b", &["firecrawl_scrape"]).spawn().await;
    let (_, dispatcher) = routed(two_backends(&a, &b, "")).await;
    let outcome = dispatcher.call("web", &scrape(), &ignore_progress()).await;
    assert_eq!(text(&outcome), "firecrawl_scrape from a");
    assert_eq!(a_mock.calls(), ["firecrawl_scrape"]);
}

#[tokio::test]
async fn bearer_header_only_when_a_credential_is_configured() {
    let a = Mock::new("a", &["firecrawl_scrape"]);
    let b = Mock::new("b", &["firecrawl_scrape"]);
    let (a_seen, b_seen) = (a.clone(), b.clone());
    let eff = two_backends(
        &a.spawn().await,
        &b.spawn().await,
        "credential = { env = \"MOCK_KEY\" }",
    );
    let backends = RmcpBackends::with_secrets(TestSecrets);
    for name in ["a", "b"] {
        backends.list_tools(&eff.backends[name]).await.unwrap();
        let attempt = backends
            .call(
                &eff.backends[name],
                &scrape(),
                Duration::from_secs(2),
                ignore_progress(),
            )
            .await;
        assert!(matches!(attempt, Attempt::Answered(_)));
    }
    let bearer = Some(format!("Bearer {TEST_KEY}"));
    assert_ne!(a_seen.auth_seen(), []);
    assert!(a_seen.auth_seen().iter().all(|h| *h == bearer));
    assert_ne!(b_seen.auth_seen(), []);
    assert!(b_seen.auth_seen().iter().all(Option::is_none));
}

#[tokio::test]
async fn unresolvable_credential_is_not_delivered_and_hides_nothing() {
    let a = Mock::new("a", &["firecrawl_scrape"]);
    let seen = a.clone();
    let eff = two_backends(
        &a.spawn().await,
        &dead_url().await,
        "credential = { env = \"MISSING\" }",
    );
    let backends = RmcpBackends::with_secrets(TestSecrets);
    let f = failure(
        backends
            .call(
                &eff.backends["a"],
                &scrape(),
                Duration::from_secs(2),
                ignore_progress(),
            )
            .await,
    );
    assert_eq!(f.kind, FailureKind::NotDelivered);
    assert!(f.detail.contains("MISSING"), "{}", f.detail);
    assert_eq!(seen.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn quota_refusal_fails_over_to_the_next_backend() {
    let a = Mock::new("a", &["firecrawl_scrape"]).exhausted();
    let a_mock = a.clone();
    let b = Mock::new("b", &["firecrawl_scrape"]).spawn().await;
    let (_, dispatcher) = routed(two_backends(&a.spawn().await, &b, "")).await;
    let outcome = dispatcher.call("web", &scrape(), &ignore_progress()).await;
    assert_eq!(text(&outcome), "firecrawl_scrape from b");
    assert_eq!(a_mock.calls(), ["firecrawl_scrape"]);
    let next = dispatcher.call("web", &scrape(), &ignore_progress()).await;
    assert_eq!(text(&next), "firecrawl_scrape from b");
    assert_eq!(a_mock.calls().len(), 1, "an Exhausted Backend is skipped");
}

#[tokio::test]
async fn connection_refused_is_not_delivered() {
    let eff = two_backends(&dead_url().await, &dead_url().await, "");
    let backends = RmcpBackends::with_secrets(TestSecrets);
    let f = failure(
        backends
            .call(
                &eff.backends["a"],
                &scrape(),
                Duration::from_secs(2),
                ignore_progress(),
            )
            .await,
    );
    assert_eq!(f.kind, FailureKind::NotDelivered, "{}", f.detail);
    let listed = backends.list_tools(&eff.backends["b"]).await;
    assert_eq!(listed.unwrap_err().kind, FailureKind::NotDelivered);
}

#[tokio::test]
async fn idle_timeout_is_maybe_executed() {
    let a = Mock::new("a", &["slow"]).spawn().await;
    let eff = two_backends(&a, &dead_url().await, "");
    let backends = RmcpBackends::with_secrets(TestSecrets);
    let call = ToolCall::new("slow", Map::new());
    let started = tokio::time::Instant::now();
    let f = failure(
        backends
            .call(
                &eff.backends["a"],
                &call,
                Duration::from_millis(500),
                ignore_progress(),
            )
            .await,
    );
    assert_eq!(f.kind, FailureKind::MaybeExecuted);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn unknown_tool_answer_is_not_delivered_and_invalidates() {
    let a = Mock::new("a", &["firecrawl_scrape"]).spawn().await;
    let eff = two_backends(&a, &dead_url().await, "");
    let backends = RmcpBackends::with_secrets(TestSecrets);
    let changed = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&changed);
    backends.set_list_changed_hook(move |b| sink.lock().unwrap().push(b.to_owned()));
    let call = ToolCall::new("gone", Map::new());
    let f = failure(
        backends
            .call(
                &eff.backends["a"],
                &call,
                Duration::from_secs(2),
                ignore_progress(),
            )
            .await,
    );
    assert_eq!(f.kind, FailureKind::NotDelivered, "{}", f.detail);
    assert_eq!(*changed.lock().unwrap(), ["a"]);
}

#[tokio::test]
async fn progress_reaches_the_sink_and_resets_idle() {
    let a = Mock::new("a", &["progress"]).spawn().await;
    let eff = two_backends(&a, &dead_url().await, "");
    let backends = RmcpBackends::with_secrets(TestSecrets);
    let seen: Arc<Mutex<Vec<Progress>>> = Arc::default();
    let sink: ProgressSink = {
        let seen = Arc::clone(&seen);
        Arc::new(move |p| seen.lock().unwrap().push(p))
    };
    let call = ToolCall::new("progress", Map::new());
    // Four steps 300 ms apart take longer than the 700 ms idle bound.
    let attempt = backends
        .call(&eff.backends["a"], &call, Duration::from_millis(700), sink)
        .await;
    let Attempt::Answered(result) = attempt else {
        panic!("expected an answer, got {attempt:?}");
    };
    assert_eq!(result.text(), "done");
    let seen = seen.lock().unwrap();
    let steps: Vec<f64> = seen.iter().map(|p| p.progress).collect();
    assert_eq!(steps, [1.0, 2.0, 3.0, 4.0]);
    assert_eq!(seen[0].total, Some(4.0));
    assert_eq!(seen[3].message.as_deref(), Some("step 4"));
}

#[tokio::test]
async fn dropping_the_call_cancels_the_backend_request() {
    let a = Mock::new("a", &["slow"]);
    let seen = a.clone();
    let eff = two_backends(&a.spawn().await, &dead_url().await, "");
    let backends = RmcpBackends::with_secrets(TestSecrets);
    let call = ToolCall::new("slow", Map::new());
    let fut = backends.call(
        &eff.backends["a"],
        &call,
        Duration::from_secs(30),
        ignore_progress(),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), fut)
            .await
            .is_err()
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !seen.calls().iter().any(|c| c == "cancelled") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "Backend never saw the cancel"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
