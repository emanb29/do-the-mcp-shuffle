//! End to end: the real `shuffle` binary. Two `shuffle stdio` shims share one
//! auto-spawned daemon, which falls back from a keyless-style Backend that
//! refuses for Quota to a keyed one, persists state, and idles out.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
    Tool,
};
use rmcp::service::{MaybeSendFuture, RequestContext, RoleClient, RoleServer, RunningService};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ClientLifecycleMode, ClientServiceExt, ServerHandler};
use serde_json::json;
use tokio::process::{Child, Command};

const DAILY_LIMIT: &str = "Firecrawl's daily limit without an account was reached. Fix: sign up.";

#[derive(Clone)]
struct Mock {
    name: &'static str,
    exhausted: bool,
    calls: Arc<Mutex<usize>>,
}

impl ServerHandler for Mock {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(&[ProtocolVersion::V_2026_07_28])
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + MaybeSendFuture + '_ {
        let tool: Tool = serde_json::from_value(json!({
            "name": "firecrawl_scrape",
            "description": "scrape",
            "inputSchema": { "type": "object" }
        }))
        .unwrap();
        std::future::ready(Ok(ListToolsResult::with_all_items(vec![tool])))
    }

    fn call_tool(
        &self,
        _request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + MaybeSendFuture + '_ {
        *self.calls.lock().unwrap() += 1;
        let result = if self.exhausted {
            CallToolResult::error(vec![ContentBlock::text(DAILY_LIMIT)])
        } else {
            CallToolResult::success(vec![ContentBlock::text(format!("from {}", self.name))])
        };
        std::future::ready(Ok(result.into()))
    }
}

impl Mock {
    fn new(name: &'static str, exhausted: bool) -> Self {
        Self {
            name,
            exhausted,
            calls: Arc::default(),
        }
    }

    fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }

    async fn spawn(&self) -> String {
        let me = self.clone();
        let service = StreamableHttpService::new(
            move || Ok(me.clone()),
            Arc::new(NeverSessionManager::default()),
            StreamableHttpServerConfig::default().with_legacy_session_mode(false),
        );
        let router = axum::Router::new().route_service("/mcp", service);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}/mcp")
    }
}

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    config: PathBuf,
}

impl Env {
    fn new(keyless: &str, keyed: &str) -> Self {
        let dir = tempfile::Builder::new().prefix("sh").tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let config = root.join("config.toml");
        std::fs::write(
            &config,
            format!(
                r#"
version = 1
[daemon]
idle_exit = "2s"
[backends.keyless]
url = "{keyless}"
preset = "firecrawl"
[backends.keyed]
url = "{keyed}"
preset = "firecrawl"
[pools.web]
backends = ["keyless", "keyed"]
"#
            ),
        )
        .unwrap();
        Self {
            _dir: dir,
            root,
            config,
        }
    }

    fn shim(&self) -> Child {
        Command::new(env!("CARGO_BIN_EXE_shuffle"))
            .arg("stdio")
            .arg("--config")
            .arg(&self.config)
            .env("XDG_STATE_HOME", self.root.join("st"))
            .env("XDG_RUNTIME_DIR", self.root.join("rt"))
            .env("SHUFFLE_LOG", "debug")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    fn sockets(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.root.join("rt").join("shuffle"))
            .map(|d| {
                d.filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e == "sock"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn state_file(&self) -> PathBuf {
        self.root.join("st").join("shuffle").join("state.json")
    }
}

async fn connect(child: &mut Child) -> RunningService<RoleClient, ()> {
    let stdout = child.stdout.take().unwrap();
    let stdin = child.stdin.take().unwrap();
    let lifecycle = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    tokio::time::timeout(
        Duration::from_secs(20),
        ().serve_with_lifecycle((stdout, stdin), lifecycle),
    )
    .await
    .expect("client connects in time")
    .expect("client connects")
}

async fn scrape(client: &RunningService<RoleClient, ()>) -> serde_json::Value {
    let result = client
        .peer()
        .call_tool(CallToolRequestParams::new("firecrawl_scrape"))
        .await
        .unwrap();
    serde_json::to_value(&result).unwrap()
}

async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

fn read_state(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn shims_share_a_daemon_that_falls_back_on_quota_and_idles_out() {
    let keyless = Mock::new("keyless", true);
    let keyed = Mock::new("keyed", false);
    let env = Env::new(&keyless.spawn().await, &keyed.spawn().await);

    let mut shim1 = env.shim();
    let client1 = connect(&mut shim1).await;
    let tools = client1.peer().list_tools(None).await.unwrap();
    assert_eq!(tools.tools.len(), 1);

    let first = scrape(&client1).await;
    assert_eq!(first["content"][0]["text"], "from keyed", "{first}");
    assert_eq!((keyless.calls(), keyed.calls()), (1, 1));

    let mut shim2 = env.shim();
    let client2 = connect(&mut shim2).await;
    let second = scrape(&client2).await;
    assert_eq!(second["content"][0]["text"], "from keyed", "{second}");
    assert_eq!(
        (keyless.calls(), keyed.calls()),
        (1, 2),
        "the second Client shares the daemon's Exhausted state"
    );
    assert_eq!(env.sockets().len(), 1, "one daemon for one config");

    drop(client1);
    drop(client2);
    for mut shim in [shim1, shim2] {
        let _ = tokio::time::timeout(Duration::from_secs(10), shim.wait()).await;
    }

    wait_until("the daemon to idle out", || env.sockets().is_empty()).await;
    let state = read_state(&env.state_file());
    let keyless_record = state["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["identity"]["name"] == "keyless")
        .expect("keyless persisted");
    assert!(keyless_record["exhausted"].is_object(), "{state}");
}
