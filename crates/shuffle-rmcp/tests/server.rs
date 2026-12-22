//! `ShuffleServer` served over an in-memory pipe to an rmcp client.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Mock, TestSecrets, dead_url, effective, two_backends};
use rmcp::model::{
    CacheScope, CallToolRequest, CallToolRequestParams, ClientRequest, ProgressNotificationParam,
    ProtocolVersion, ServerNotification, ServerResult, SubscriptionFilter,
};
use rmcp::service::{NotificationContext, PeerRequestOptions, RoleClient, RunningService};
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt, ServiceError};
use shuffle_core::catalog::Catalog;
use shuffle_core::dispatch::{Dispatcher, SystemClock};
use shuffle_core::effective::Effective;
use shuffle_rmcp::{RmcpBackends, ShuffleServer, serve_stream};

type Server = ShuffleServer<RmcpBackends, RmcpBackends, SystemClock>;

#[derive(Default)]
struct Recorder {
    progress: Arc<Mutex<Vec<ProgressNotificationParam>>>,
}

impl ClientHandler for Recorder {
    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress.lock().unwrap().push(params);
    }
}

fn shuffle(eff: &Effective) -> (Server, Arc<Catalog<RmcpBackends>>) {
    let backends = RmcpBackends::with_secrets(TestSecrets);
    let catalog = Catalog::new(backends.clone(), Arc::new(eff.clone()), HashMap::new());
    catalog.start();
    let dispatcher = Dispatcher::new(eff.clone(), backends, Arc::clone(&catalog), SystemClock);
    let server = ShuffleServer::new("web", Arc::new(dispatcher), Arc::clone(&catalog));
    (server, catalog)
}

async fn client(server: Server, handler: Recorder) -> RunningService<RoleClient, Recorder> {
    let (ours, theirs) = tokio::io::duplex(1 << 16);
    let (read, write) = tokio::io::split(ours);
    tokio::spawn(serve_stream(server, read, write));
    let lifecycle = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    handler
        .serve_with_lifecycle(theirs, lifecycle)
        .await
        .expect("client connects")
}

#[tokio::test]
async fn lists_the_pool_union_and_calls_a_tool() {
    let a = Mock::new("a", &["firecrawl_scrape", "only_a"])
        .spawn()
        .await;
    let b = Mock::new("b", &["firecrawl_scrape", "only_b"])
        .spawn()
        .await;
    let (server, _) = shuffle(&two_backends(&a, &b, ""));
    let client = client(server, Recorder::default()).await;

    let info = client.peer().peer_info().expect("discovered");
    let tools_cap = info.capabilities.tools.as_ref().expect("tools capability");
    assert_eq!(tools_cap.list_changed, Some(true));

    let listed = client.peer().list_tools(None).await.unwrap();
    let names: Vec<&str> = listed.tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names, ["firecrawl_scrape", "only_a", "only_b"]);
    assert_eq!(listed.ttl_ms, Some(0));
    assert_eq!(listed.cache_scope, Some(CacheScope::Private));

    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("only_b"))
        .await
        .unwrap();
    let text = serde_json::to_value(&result).unwrap()["content"][0]["text"].clone();
    assert_eq!(text, "only_b from b");
}

#[tokio::test]
async fn backend_progress_reaches_the_client_under_its_own_token() {
    let a = Mock::new("a", &["progress"]).spawn().await;
    let (server, catalog) = shuffle(&two_backends(&a, &dead_url().await, ""));
    let _ = catalog.pool_tools("web").await;
    let recorder = Recorder::default();
    let progress = Arc::clone(&recorder.progress);
    let client = client(server, recorder).await;

    let request = ClientRequest::CallToolRequest(CallToolRequest::new(CallToolRequestParams::new(
        "progress",
    )));
    let handle = client
        .peer()
        .send_cancellable_request(request, PeerRequestOptions::no_options())
        .await
        .unwrap();
    let token = handle.progress_token.clone();
    let answer = handle.await_response().await.unwrap();
    assert!(matches!(answer, ServerResult::CallToolResult(_)));
    // Notifications may trail the response slightly.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let seen = progress.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert!(seen.iter().all(|p| p.progress_token == token));
    assert_eq!(seen[3].progress, 4.0);
}

#[tokio::test]
async fn sole_backend_failure_passes_through_as_an_mcp_error() {
    let dead = dead_url().await;
    let eff = effective(&format!(
        r#"
version = 1
[backends.a]
url = "{dead}"
connect = "1s"
idle = "1s"
first_fetch_wait = "1ms"
[pools.web]
backends = ["a"]
"#
    ));
    let persisted = HashMap::from([(
        eff.backends["a"].identity.clone(),
        vec![serde_json::json!({ "name": "scrape", "inputSchema": { "type": "object" } })],
    )]);
    let backends = RmcpBackends::with_secrets(TestSecrets);
    let catalog = Catalog::new(backends.clone(), Arc::new(eff.clone()), persisted);
    let dispatcher = Dispatcher::new(eff, backends, Arc::clone(&catalog), SystemClock);
    let server = ShuffleServer::new("web", Arc::new(dispatcher), catalog);
    let client = client(server, Recorder::default()).await;

    let err = client
        .peer()
        .call_tool(CallToolRequestParams::new("scrape"))
        .await
        .unwrap_err();
    let ServiceError::McpError(e) = err else {
        panic!("expected an MCP error, got {err:?}");
    };
    assert!(e.message.contains("Backend a"), "{}", e.message);
    assert_eq!(e.data.unwrap()["backend"], "a");
}

#[tokio::test]
async fn union_changes_are_pushed_to_listening_clients() {
    let a = Mock::new("a", &["firecrawl_scrape"]).spawn().await;
    let b = Mock::new("b", &["firecrawl_scrape", "only_b"])
        .spawn()
        .await;
    let only_a = effective(&format!(
        "version = 1\n[backends.a]\nurl = \"{a}\"\n[pools.web]\nbackends = [\"a\"]\n"
    ));
    let (server, catalog) = shuffle(&only_a);
    let _ = catalog.pool_tools("web").await;
    let client = client(server, Recorder::default()).await;
    let filter = SubscriptionFilter::builder().tools_list_changed().build();
    let mut sub = client.peer().listen(filter).await.unwrap();

    catalog.replace_effective(Arc::new(two_backends(&a, &b, "")));
    let note = tokio::time::timeout(Duration::from_secs(5), sub.next())
        .await
        .expect("a list_changed within 5s")
        .unwrap()
        .expect("subscription open");
    assert!(matches!(
        note,
        ServerNotification::ToolListChangedNotification(_)
    ));
}

#[tokio::test]
async fn http_router_serves_the_pool_statelessly() {
    let a = Mock::new("a", &["firecrawl_scrape"]).spawn().await;
    let (server, catalog) = shuffle(&two_backends(&a, &dead_url().await, ""));
    let _ = catalog.pool_tools("web").await;
    let router = shuffle_rmcp::http_router(server, "/mcp", ["127.0.0.1"]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let transport = rmcp::transport::StreamableHttpClientTransport::from_uri(url);
    let lifecycle = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    let client = Recorder::default()
        .serve_with_lifecycle(transport, lifecycle)
        .await
        .expect("client connects over HTTP");
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("firecrawl_scrape"))
        .await
        .unwrap();
    let text = serde_json::to_value(&result).unwrap()["content"][0]["text"].clone();
    assert_eq!(text, "firecrawl_scrape from a");
}

#[tokio::test]
async fn a_call_before_any_listing_waits_for_the_first_fetch() {
    let a = Mock::new("a", &["only_a"]).spawn().await;
    let b = Mock::new("b", &["only_b"]).spawn().await;
    let (server, _) = shuffle(&two_backends(&a, &b, ""));
    let client = client(server, Recorder::default()).await;

    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("only_b"))
        .await
        .unwrap();

    let text = serde_json::to_value(&result).unwrap()["content"][0]["text"].clone();
    assert_eq!(text, "only_b from b");
}
