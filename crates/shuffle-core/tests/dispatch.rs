//! Dispatcher behaviour against scripted fake Backends.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use jiff::Timestamp;
use serde_json::{Map, Value, json};
use shuffle_core::call::{
    Attempt, FailureKind, ProgressSink, ToolCall, ToolResult, TransportFailure, ignore_progress,
};
use shuffle_core::config::Config;
use shuffle_core::dispatch::{Clock, Dispatcher, Outcome, ToolOffers, Transport};
use shuffle_core::effective::{Effective, EffectiveBackend};
use shuffle_core::health::{Availability, ResetSource};

const CONFIG: &str = r#"
version = 1
[backends.keyless]
url = "https://k.example.test/mcp"
preset = "firecrawl"
[backends.keyed]
url = "https://p.example.test/mcp"
preset = "firecrawl"
[pools.web]
backends = ["keyless", "keyed"]
"#;

const DAILY_LIMIT: &str = "Firecrawl's daily limit without an account was reached. Fix: sign up.";

enum Step {
    Reply(Attempt),
    Sleep(Duration),
}

#[derive(Default)]
struct FakeTransport {
    script: Mutex<HashMap<String, VecDeque<Step>>>,
    calls: Mutex<Vec<String>>,
}

impl FakeTransport {
    fn push(&self, backend: &str, step: Step) {
        self.script
            .lock()
            .unwrap()
            .entry(backend.into())
            .or_default()
            .push_back(step);
    }
    fn ok(&self, backend: &str, text: &str) {
        self.push(backend, Step::Reply(Attempt::Answered(ok(text))));
    }
    fn answer(&self, backend: &str, v: Value) {
        self.push(backend, Step::Reply(Attempt::Answered(ToolResult::new(v))));
    }
    fn error(&self, backend: &str, text: &str) {
        self.push(backend, Step::Reply(Attempt::Answered(err(text))));
    }
    fn fail(&self, backend: &str, kind: FailureKind) {
        let f = TransportFailure::new(kind, format!("{backend} broke"));
        self.push(backend, Step::Reply(Attempt::Failed(f)));
    }
    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl Transport for FakeTransport {
    async fn call(
        &self,
        backend: &EffectiveBackend,
        _call: &ToolCall,
        _idle: Duration,
        _progress: ProgressSink,
    ) -> Attempt {
        self.calls.lock().unwrap().push(backend.name.clone());
        let step = self
            .script
            .lock()
            .unwrap()
            .get_mut(&backend.name)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| panic!("unexpected call to {}", backend.name));
        match step {
            Step::Reply(a) => a,
            Step::Sleep(d) => {
                tokio::time::sleep(d).await;
                Attempt::Answered(ok("late"))
            }
        }
    }
}

struct Offers(HashMap<&'static str, HashSet<&'static str>>);

impl Offers {
    fn all() -> Self {
        Self(HashMap::new())
    }
}

impl ToolOffers for Offers {
    fn offers(&self, backend: &str, tool: &str) -> bool {
        self.0.get(backend).is_none_or(|tools| tools.contains(tool))
    }
}

struct TestClock(Mutex<Timestamp>);

impl TestClock {
    fn at(s: &str) -> Self {
        Self(Mutex::new(s.parse().unwrap()))
    }
    fn advance(&self, secs: i64) {
        let mut t = self.0.lock().unwrap();
        *t = t
            .checked_add(jiff::SignedDuration::from_secs(secs))
            .unwrap();
    }
}

impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        *self.0.lock().unwrap()
    }
}

fn ok(text: &str) -> ToolResult {
    ToolResult::new(json!({ "content": [{ "type": "text", "text": text }] }))
}

fn err(text: &str) -> ToolResult {
    ToolResult::new(json!({ "content": [{ "type": "text", "text": text }], "isError": true }))
}

fn effective(toml: &str) -> Effective {
    Effective::from_config(&Config::from_toml_str(toml).unwrap())
}

fn call(tool: &str) -> ToolCall {
    ToolCall::new(tool, Map::new())
}

fn text_of(o: &Outcome) -> String {
    match o {
        Outcome::Result(r) => r.text(),
        Outcome::BackendFailure { failure, .. } => failure.detail.clone(),
    }
}

type D<'a> = Dispatcher<&'a FakeTransport, Offers, &'a TestClock>;

fn dispatcher<'a>(t: &'a FakeTransport, c: &'a TestClock, offers: Offers) -> D<'a> {
    Dispatcher::new(effective(CONFIG), t, offers, c)
}

#[tokio::test]
async fn first_available_backend_serves_the_call() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.ok("keyless", "hi");
    let d = dispatcher(&t, &c, Offers::all());

    let out = d
        .call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;

    assert_eq!(text_of(&out), "hi");
    assert_eq!(t.take_calls(), ["keyless"]);
}

#[tokio::test]
async fn exhausted_backend_falls_back_and_is_skipped_until_reset() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.error("keyless", DAILY_LIMIT);
    t.ok("keyed", "from keyed");
    t.ok("keyed", "again keyed");
    let d = dispatcher(&t, &c, Offers::all());

    assert_eq!(
        text_of(
            &d.call("web", &call("firecrawl_scrape"), &ignore_progress())
                .await
        ),
        "from keyed"
    );
    assert_eq!(t.take_calls(), ["keyless", "keyed"]);

    c.advance(60);
    assert_eq!(
        text_of(
            &d.call("web", &call("firecrawl_scrape"), &ignore_progress())
                .await
        ),
        "again keyed"
    );
    assert_eq!(t.take_calls(), ["keyed"]);
    assert!(matches!(
        d.availability("keyless"),
        Some(Availability::Exhausted(r)) if r.source == ResetSource::Guessed
    ));
}

#[tokio::test]
async fn all_exhausted_fails_fast_with_a_synthesized_report() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.error("keyless", DAILY_LIMIT);
    t.answer(
        "keyed",
        json!({
            "content": [{ "type": "text", "text": "Tool 'x' execution failed: Insufficient credits" }],
            "isError": true,
            "structuredContent": { "error": { "code": "insufficient_credits" } }
        }),
    );
    let d = dispatcher(&t, &c, Offers::all());

    let first = d
        .call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;
    let second = d
        .call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;

    assert_eq!(t.take_calls(), ["keyless", "keyed"]);
    for out in [&first, &second] {
        let Outcome::Result(r) = out else {
            panic!("expected a synthesized result")
        };
        assert!(r.is_error());
        let text = r.text();
        assert!(text.contains("keyless") && text.contains("keyed"), "{text}");
        assert!(text.contains("Exhausted until"), "{text}");
    }
    assert!(text_of(&first).contains("Insufficient credits"));
}

#[tokio::test]
async fn recovery_after_reset_is_learned() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.error("keyless", DAILY_LIMIT);
    t.ok("keyed", "fallback");
    t.ok("keyless", "back");
    t.error("keyless", DAILY_LIMIT);
    t.ok("keyed", "fallback 2");
    let d = dispatcher(&t, &c, Offers::all());

    d.call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;
    c.advance(2 * 3600); // past the 1 h guess
    assert_eq!(
        text_of(
            &d.call("web", &call("firecrawl_scrape"), &ignore_progress())
                .await
        ),
        "back"
    );

    c.advance(3600);
    d.call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;
    assert!(matches!(
        d.availability("keyless"),
        Some(Availability::Exhausted(r)) if r.source == ResetSource::Learned
    ));
}

#[tokio::test]
async fn not_delivered_fails_over_and_demotes_the_backend() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.fail("keyless", FailureKind::NotDelivered);
    t.ok("keyed", "one");
    t.ok("keyed", "two");
    let d = dispatcher(&t, &c, Offers::all());

    assert_eq!(
        text_of(
            &d.call("web", &call("firecrawl_crawl"), &ignore_progress())
                .await
        ),
        "one"
    );
    assert_eq!(
        text_of(
            &d.call("web", &call("firecrawl_crawl"), &ignore_progress())
                .await
        ),
        "two"
    );
    assert_eq!(t.take_calls(), ["keyless", "keyed", "keyed"]);
    assert!(matches!(
        d.availability("keyless"),
        Some(Availability::Unhealthy { .. })
    ));
}

#[tokio::test]
async fn unhealthy_backends_are_a_last_resort() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.fail("keyless", FailureKind::NotDelivered);
    t.fail("keyed", FailureKind::NotDelivered);
    t.ok("keyless", "rescued");
    let d = dispatcher(&t, &c, Offers::all());

    d.call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;
    t.take_calls();
    // Both Unhealthy now; they are still tried, in Pool order.
    assert_eq!(
        text_of(
            &d.call("web", &call("firecrawl_scrape"), &ignore_progress())
                .await
        ),
        "rescued"
    );
    assert_eq!(t.take_calls(), ["keyless"]);
}

#[tokio::test]
async fn maybe_executed_is_passed_through_for_unsafe_tools() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.fail("keyless", FailureKind::MaybeExecuted);
    let d = dispatcher(&t, &c, Offers::all());

    let out = d
        .call("web", &call("firecrawl_agent"), &ignore_progress())
        .await;

    assert!(matches!(&out, Outcome::BackendFailure { backend, .. } if backend == "keyless"));
    assert_eq!(t.take_calls(), ["keyless"]);
}

#[tokio::test]
async fn maybe_executed_fails_over_for_retry_safe_tools() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.fail("keyless", FailureKind::MaybeExecuted);
    t.ok("keyed", "safe retry");
    let d = dispatcher(&t, &c, Offers::all());

    assert_eq!(
        text_of(
            &d.call("web", &call("firecrawl_scrape"), &ignore_progress())
                .await
        ),
        "safe retry"
    );
}

#[tokio::test]
async fn tool_answered_errors_pass_through_without_failover() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.error("keyless", "Invalid URL");
    let d = dispatcher(&t, &c, Offers::all());

    let out = d
        .call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;

    assert_eq!(text_of(&out), "Invalid URL");
    assert_eq!(t.take_calls(), ["keyless"]);
}

#[tokio::test]
async fn single_eligible_backend_failure_is_passed_through() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.fail("keyed", FailureKind::NotDelivered);
    let offers = Offers(HashMap::from([("keyless", HashSet::new())]));
    let d = dispatcher(&t, &c, offers);

    let out = d
        .call("web", &call("firecrawl_crawl"), &ignore_progress())
        .await;

    assert!(matches!(&out, Outcome::BackendFailure { backend, .. } if backend == "keyed"));
    assert_eq!(t.take_calls(), ["keyed"]);
}

#[tokio::test]
async fn unknown_tool_gets_a_synthesized_error() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    let offers = Offers(HashMap::from([
        ("keyless", HashSet::new()),
        ("keyed", HashSet::new()),
    ]));
    let d = dispatcher(&t, &c, offers);

    let out = d.call("web", &call("nope"), &ignore_progress()).await;

    assert!(text_of(&out).contains("nope"));
    assert_eq!(t.take_calls().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn whole_request_deadline_is_shuffles_own() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.push("keyless", Step::Sleep(Duration::from_secs(301)));
    let d = dispatcher(&t, &c, Offers::all());

    let out = d
        .call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;

    let Outcome::Result(r) = &out else {
        panic!("expected a synthesized result")
    };
    assert!(r.is_error());
    assert!(r.text().contains("deadline"), "{}", r.text());
    assert_eq!(t.take_calls(), ["keyless"]);
}

#[tokio::test]
async fn affinity_routes_follow_ups_to_the_issuing_backend() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.error("keyless", DAILY_LIMIT);
    t.answer(
        "keyed",
        json!({ "content": [], "structuredContent": { "uploadRef": "up_1" } }),
    );
    t.ok("keyed", "parsed");
    let d = dispatcher(&t, &c, Offers::all());

    d.call("web", &call("firecrawl_parse"), &ignore_progress())
        .await;
    t.take_calls();
    let args = json!({ "uploadRef": "up_1" }).as_object().unwrap().clone();
    let out = d
        .call(
            "web",
            &ToolCall::new("firecrawl_parse", args),
            &ignore_progress(),
        )
        .await;

    assert_eq!(text_of(&out), "parsed");
    assert_eq!(t.take_calls(), ["keyed"]);
}

#[tokio::test]
async fn affine_backend_unavailable_asks_the_agent_to_restart() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.answer(
        "keyless",
        json!({ "content": [], "structuredContent": { "uploadRef": "up_2" } }),
    );
    t.error("keyless", DAILY_LIMIT);
    let d = dispatcher(&t, &c, Offers::all());

    d.call("web", &call("firecrawl_parse"), &ignore_progress())
        .await;
    let args = json!({ "uploadRef": "up_2" }).as_object().unwrap().clone();
    let follow_up = ToolCall::new("firecrawl_parse", args);
    let refused = d.call("web", &follow_up, &ignore_progress()).await;
    let skipped = d.call("web", &follow_up, &ignore_progress()).await;

    assert_eq!(t.take_calls(), ["keyless", "keyless"]);
    for out in [refused, skipped] {
        let text = text_of(&out);
        assert!(text.contains("restart"), "{text}");
        assert!(text.contains("keyless"), "{text}");
    }
}

#[tokio::test]
async fn hot_reload_keeps_state_for_unchanged_backends() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.error("keyless", DAILY_LIMIT);
    t.ok("keyed", "x");
    let d = dispatcher(&t, &c, Offers::all());
    d.call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;

    d.replace_effective(effective(
        &CONFIG.replace("[pools.web]", "idle = \"2m\"\n[pools.web]"),
    ));
    assert!(matches!(
        d.availability("keyless"),
        Some(Availability::Exhausted(_))
    ));

    d.replace_effective(effective(
        &CONFIG.replace("k.example.test", "k2.example.test"),
    ));
    assert_eq!(d.availability("keyless"), Some(Availability::Available));
}

#[tokio::test]
async fn sole_backend_exhausted_still_gets_shuffles_report() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.error("keyless", DAILY_LIMIT);
    let offers = Offers(HashMap::from([("keyed", HashSet::new())]));
    let d = dispatcher(&t, &c, offers);

    let text = text_of(
        &d.call("web", &call("firecrawl_scrape"), &ignore_progress())
            .await,
    );

    assert!(text.contains("Exhausted until"), "{text}");
    assert!(text.contains(DAILY_LIMIT), "{text}");
}

#[tokio::test]
async fn fail_fast_report_repeats_the_last_refusal() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.error("keyless", DAILY_LIMIT);
    let offers = Offers(HashMap::from([("keyed", HashSet::new())]));
    let d = dispatcher(&t, &c, offers);
    d.call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;

    let text = text_of(
        &d.call("web", &call("firecrawl_scrape"), &ignore_progress())
            .await,
    );

    assert_eq!(t.take_calls(), ["keyless"]);
    assert!(
        text.contains("skipped") && text.contains(DAILY_LIMIT),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn deadline_marks_the_in_flight_backend_unhealthy() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.push("keyless", Step::Sleep(Duration::from_secs(301)));
    let d = dispatcher(&t, &c, Offers::all());

    let text = text_of(
        &d.call("web", &call("firecrawl_scrape"), &ignore_progress())
            .await,
    );

    assert!(
        text.contains("keyless: no answer before Shuffle's deadline"),
        "{text}"
    );
    assert!(matches!(
        d.availability("keyless"),
        Some(Availability::Unhealthy { .. })
    ));
}

#[tokio::test]
async fn unhealthy_backends_wait_while_another_is_available() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.fail("keyless", FailureKind::NotDelivered);
    t.ok("keyed", "one");
    t.fail("keyed", FailureKind::NotDelivered);
    let d = dispatcher(&t, &c, Offers::all());
    d.call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;
    t.take_calls();

    d.call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;

    assert_eq!(t.take_calls(), ["keyed"]);
}

#[tokio::test]
async fn reset_hint_in_a_result_wins() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.answer(
        "keyless",
        json!({
            "content": [{ "type": "text", "text": DAILY_LIMIT }],
            "isError": true,
            "structuredContent": { "retry_after_seconds": 120 }
        }),
    );
    t.ok("keyed", "x");
    let d = dispatcher(&t, &c, Offers::all());

    d.call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;

    assert!(matches!(
        d.availability("keyless"),
        Some(Availability::Exhausted(r)) if r.source == ResetSource::Hinted
    ));
}

#[tokio::test]
async fn affinity_never_follows_a_reconfigured_backend() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.answer(
        "keyless",
        json!({ "content": [], "structuredContent": { "uploadRef": "up_3" } }),
    );
    let d = dispatcher(&t, &c, Offers::all());
    d.call("web", &call("firecrawl_parse"), &ignore_progress())
        .await;
    t.take_calls();
    d.replace_effective(effective(
        &CONFIG.replace("k.example.test", "k2.example.test"),
    ));

    let args = json!({ "uploadRef": "up_3" }).as_object().unwrap().clone();
    let follow_up = ToolCall::new("firecrawl_parse", args);
    let text = text_of(&d.call("web", &follow_up, &ignore_progress()).await);

    assert!(text.contains("restart"), "{text}");
    assert_eq!(t.take_calls().len(), 0);
}

#[tokio::test]
async fn quota_state_survives_export_and_import() {
    let (t, c) = (
        FakeTransport::default(),
        TestClock::at("2026-01-01T10:00:00Z"),
    );
    t.error("keyless", DAILY_LIMIT);
    t.ok("keyed", "x");
    let d = dispatcher(&t, &c, Offers::all());
    let changes = d.quota_changes();
    d.call("web", &call("firecrawl_scrape"), &ignore_progress())
        .await;
    assert_eq!(*changes.borrow(), 1);

    let records = d.export_quota();
    let restarted = dispatcher(&t, &c, Offers::all());
    restarted.import_quota(records);

    assert!(matches!(
        restarted.availability("keyless"),
        Some(Availability::Exhausted(_))
    ));
    assert_eq!(
        restarted.availability("keyed"),
        Some(Availability::Available)
    );
}
