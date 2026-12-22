//! Tool index behaviour against a scripted fake source, on paused tokio time.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use shuffle_core::call::{FailureKind, TransportFailure};
use shuffle_core::catalog::{Catalog, ToolListing, ToolSource};
use shuffle_core::config::Config;
use shuffle_core::dispatch::ToolOffers;
use shuffle_core::effective::{Effective, EffectiveBackend};

const CONFIG: &str = r#"
version = 1
[backends.a]
url = "https://a.example.test/mcp"
[backends.b]
url = "https://b.example.test/mcp"
[pools.web]
backends = ["a", "b"]
"#;

type Reply = (Duration, Result<ToolListing, TransportFailure>);

#[derive(Default)]
struct FakeSource {
    script: Mutex<HashMap<String, VecDeque<Reply>>>,
    calls: Mutex<HashMap<String, usize>>,
}

impl FakeSource {
    fn reply(&self, backend: &str, delay_s: u64, tools: &[Value]) {
        let listing = ToolListing {
            tools: tools.to_vec(),
            ttl: None,
        };
        self.push(backend, (Duration::from_secs(delay_s), Ok(listing)));
    }
    fn fail(&self, backend: &str) {
        let f = TransportFailure::new(FailureKind::NotDelivered, "down");
        self.push(backend, (Duration::ZERO, Err(f)));
    }
    fn push(&self, backend: &str, r: Reply) {
        self.script
            .lock()
            .unwrap()
            .entry(backend.into())
            .or_default()
            .push_back(r);
    }
    fn calls(&self, backend: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .get(backend)
            .copied()
            .unwrap_or(0)
    }
}

impl ToolSource for FakeSource {
    async fn list_tools(
        &self,
        backend: &EffectiveBackend,
    ) -> Result<ToolListing, TransportFailure> {
        *self
            .calls
            .lock()
            .unwrap()
            .entry(backend.name.clone())
            .or_default() += 1;
        let next = self
            .script
            .lock()
            .unwrap()
            .get_mut(&backend.name)
            .and_then(VecDeque::pop_front);
        let Some((delay, result)) = next else {
            return Err(TransportFailure::new(
                FailureKind::NotDelivered,
                "unscripted",
            ));
        };
        tokio::time::sleep(delay).await;
        result
    }
}

fn tool(name: &str, desc: &str) -> Value {
    json!({ "name": name, "description": desc, "inputSchema": { "type": "object" } })
}

fn names(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .map(|t| {
            format!(
                "{}:{}",
                t["name"].as_str().unwrap(),
                t["description"].as_str().unwrap()
            )
        })
        .collect()
}

fn effective(toml: &str) -> Arc<Effective> {
    Arc::new(Effective::from_config(
        &Config::from_toml_str(toml).unwrap(),
    ))
}

fn catalog(src: &Arc<FakeSource>) -> Arc<Catalog<Arc<FakeSource>>> {
    Catalog::new(Arc::clone(src), effective(CONFIG), HashMap::new())
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

#[tokio::test(start_paused = true)]
async fn union_is_by_pool_order_and_lead_definition_wins() {
    let src = Arc::new(FakeSource::default());
    src.reply("a", 0, &[tool("x", "from a"), tool("y", "from a")]);
    src.reply("b", 0, &[tool("y", "from b"), tool("z", "from b")]);
    let c = catalog(&src);
    c.start();

    let tools = c.pool_tools("web").await;

    assert_eq!(names(&tools), ["x:from a", "y:from a", "z:from b"]);
    assert!(c.offers("b", "y") && c.offers("b", "z") && !c.offers("a", "z"));
}

#[tokio::test(start_paused = true)]
async fn first_list_waits_briefly_for_slow_backends() {
    let src = Arc::new(FakeSource::default());
    src.reply("a", 1, &[tool("x", "a")]);
    src.reply("b", 10, &[tool("z", "b")]);
    let c = catalog(&src);
    c.start();

    let start = tokio::time::Instant::now();
    let tools = c.pool_tools("web").await;

    // Default first_fetch_wait is 3 s: a (1 s) makes it, b (10 s) does not.
    assert_eq!(names(&tools), ["x:a"]);
    assert_eq!(start.elapsed(), Duration::from_secs(3));
}

#[tokio::test(start_paused = true)]
async fn persisted_lists_are_served_immediately() {
    let src = Arc::new(FakeSource::default());
    src.reply("a", 10, &[tool("x", "fresh")]);
    src.reply("b", 10, &[]);
    let eff = effective(CONFIG);
    let id = eff.backends["a"].identity.clone();
    let c = Catalog::new(
        Arc::clone(&src),
        eff,
        HashMap::from([(id, vec![tool("x", "old")])]),
    );
    c.start();
    let start = tokio::time::Instant::now();

    assert_eq!(names(&c.union("web")), ["x:old"]);
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(names(&c.union("web")), ["x:fresh"]);
    assert!(start.elapsed() >= Duration::from_secs(10));
}

#[tokio::test(start_paused = true)]
async fn unreachable_backend_is_retried_with_backoff() {
    let src = Arc::new(FakeSource::default());
    src.reply("a", 0, &[]);
    src.fail("b");
    src.reply("b", 0, &[tool("z", "b")]);
    let c = catalog(&src);
    c.start();
    settle().await;
    assert!(!c.offers("b", "z"));

    tokio::time::sleep(Duration::from_secs(31)).await;

    assert!(c.offers("b", "z"));
    assert_eq!(src.calls("b"), 2);
}

#[tokio::test(start_paused = true)]
async fn refetch_waits_for_the_floor_and_failed_refetch_keeps_the_list() {
    let src = Arc::new(FakeSource::default());
    src.reply("a", 0, &[tool("x", "v1")]);
    src.reply("b", 0, &[]);
    let c = catalog(&src);
    c.start();
    c.pool_tools("web").await;
    settle().await;

    c.pool_tools("web").await;
    settle().await;
    assert_eq!(src.calls("a"), 1, "within the 60 s floor");

    tokio::time::sleep(Duration::from_secs(61)).await;
    src.fail("a");
    src.reply("b", 0, &[]);
    c.pool_tools("web").await;
    settle().await;
    assert_eq!(src.calls("a"), 2);
    assert_eq!(names(&c.union("web")), ["x:v1"]);
}

#[tokio::test(start_paused = true)]
async fn subscribers_hear_only_real_changes() {
    let src = Arc::new(FakeSource::default());
    src.reply("a", 0, &[tool("x", "v1")]);
    src.reply("b", 0, &[]);
    let c = catalog(&src);
    let rx = c.subscribe();
    c.start();
    settle().await;
    let after_start = *rx.borrow();
    assert!(after_start >= 1);

    tokio::time::sleep(Duration::from_secs(61)).await;
    src.reply("a", 0, &[tool("x", "v1")]);
    c.invalidate("a");
    settle().await;
    assert_eq!(*rx.borrow(), after_start, "same list, no change");

    tokio::time::sleep(Duration::from_secs(61)).await;
    src.reply("a", 0, &[tool("x", "v2")]);
    c.invalidate("a");
    settle().await;
    assert_eq!(*rx.borrow(), after_start + 1);
}

#[tokio::test(start_paused = true)]
async fn reload_fetches_new_backends_and_forgets_removed_ones() {
    let src = Arc::new(FakeSource::default());
    src.reply("a", 0, &[tool("x", "a")]);
    src.reply("b", 0, &[tool("z", "b")]);
    let c = catalog(&src);
    c.start();
    settle().await;

    src.reply("b", 0, &[tool("z", "b2")]);
    let moved = CONFIG.replace("b.example.test", "b2.example.test");
    c.replace_effective(effective(&moved));
    settle().await;

    assert_eq!(names(&c.union("web")), ["x:a", "z:b2"]);
    assert_eq!(c.snapshot().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn wait_ready_waits_only_for_unsettled_backends_and_is_bounded() {
    let src = Arc::new(FakeSource::default());
    src.reply("a", 1, &[tool("x", "a")]);
    src.reply("b", 10, &[tool("z", "b")]);
    let c = catalog(&src);
    c.start();

    let start = tokio::time::Instant::now();
    c.wait_ready("web").await;
    assert_eq!(
        start.elapsed(),
        Duration::from_secs(3),
        "bounded by first_fetch_wait"
    );
    assert!(c.offers("a", "x"));

    tokio::time::sleep(Duration::from_secs(10)).await;
    let start = tokio::time::Instant::now();
    c.wait_ready("web").await;
    assert_eq!(start.elapsed(), Duration::ZERO, "no wait once settled");
}
