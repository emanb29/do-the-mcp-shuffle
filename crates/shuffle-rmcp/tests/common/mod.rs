//! An in-process mock Backend: an rmcp server on `127.0.0.1:0` over stateless
//! streamable HTTP, with scripted tools.

#![allow(dead_code)]

use std::borrow::Cow;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    ListToolsResult, PaginatedRequestParams, ProgressNotificationParam, ProtocolVersion,
    ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{MaybeSendFuture, RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::json;
use shuffle_core::config::{Config, SecretSource};
use shuffle_core::effective::Effective;

pub const DAILY_LIMIT: &str = "Firecrawl's daily limit without an account was reached. \
     Sign up for a free account to keep going.";
pub const TEST_KEY: &str = "test-key-not-a-secret";

/// How one mock Backend behaves.
#[derive(Clone)]
pub struct Mock {
    pub name: &'static str,
    pub tools: Vec<&'static str>,
    /// Answer `firecrawl_scrape` with Firecrawl's keyless daily-limit refusal.
    pub quota: bool,
    /// `Authorization` header of every request seen.
    pub auth_seen: Arc<Mutex<Vec<Option<String>>>>,
    pub calls: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    pub fn new(name: &'static str, tools: &[&'static str]) -> Self {
        Self {
            name,
            tools: tools.to_vec(),
            quota: false,
            auth_seen: Arc::default(),
            calls: Arc::default(),
        }
    }

    pub fn exhausted(self) -> Self {
        Self {
            quota: true,
            ..self
        }
    }

    pub fn auth_seen(&self) -> Vec<Option<String>> {
        self.auth_seen.lock().unwrap().clone()
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn record_auth(&self, ctx: &RequestContext<RoleServer>) {
        let auth = ctx
            .extensions
            .get::<http::request::Parts>()
            .and_then(|p| p.headers.get(http::header::AUTHORIZATION))
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        self.auth_seen.lock().unwrap().push(auth);
    }

    /// Serves this mock; returns its MCP URL.
    pub async fn spawn(self) -> String {
        let config = StreamableHttpServerConfig::default().with_legacy_session_mode(false);
        let service = StreamableHttpService::new(
            move || Ok(self.clone()),
            Arc::new(NeverSessionManager::default()),
            config,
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

fn tool(name: &str) -> Tool {
    serde_json::from_value(json!({
        "name": name,
        "description": format!("mock {name}"),
        "inputSchema": { "type": "object" }
    }))
    .unwrap()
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
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + MaybeSendFuture + '_ {
        self.record_auth(&context);
        let tools = self.tools.iter().map(|t| tool(t)).collect();
        std::future::ready(Ok(ListToolsResult::with_all_items(tools)))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.record_auth(&context);
        self.calls.lock().unwrap().push(request.name.to_string());
        let text = match request.name.as_ref() {
            "firecrawl_scrape" if self.quota => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(DAILY_LIMIT)]).into());
            }
            "slow" => {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(30)) => "late".to_owned(),
                    () = context.ct.cancelled() => {
                        self.calls.lock().unwrap().push("cancelled".to_owned());
                        "cancelled".to_owned()
                    }
                }
            }
            "progress" => {
                let token = context
                    .meta
                    .get_progress_token()
                    .ok_or_else(|| ErrorData::invalid_params("progress token required", None))?;
                for step in 1..=4 {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let p = ProgressNotificationParam::new(token.clone(), f64::from(step))
                        .with_total(4.0)
                        .with_message(format!("step {step}"));
                    let _ = context.peer.notify_progress(p).await;
                }
                "done".to_owned()
            }
            name if self.tools.contains(&name) => format!("{name} from {}", self.name),
            other => {
                return Err(ErrorData::invalid_params(
                    format!("Unknown tool: {other}"),
                    None,
                ));
            }
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }
}

/// Secrets for tests: `MOCK_KEY` resolves to [`TEST_KEY`]; nothing else does.
#[derive(Debug, Clone, Copy)]
pub struct TestSecrets;

impl SecretSource for TestSecrets {
    fn env(&self, name: &str) -> Option<String> {
        (name == "MOCK_KEY").then(|| TEST_KEY.to_owned())
    }

    fn read_file(&self, _path: &Path) -> io::Result<String> {
        Err(io::Error::new(io::ErrorKind::NotFound, "no files in tests"))
    }
}

/// A port on which nothing listens.
pub async fn dead_url() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}/mcp")
}

pub fn effective(toml: &str) -> Effective {
    Effective::from_config(&Config::from_toml_str(toml).unwrap())
}

/// A Pool `web` of Backends `a` and `b`, Firecrawl preset, short timeouts.
pub fn two_backends(a_url: &str, b_url: &str, a_extra: &str) -> Effective {
    effective(&format!(
        r#"
version = 1
[backends.a]
url = "{a_url}"
preset = "firecrawl"
connect = "2s"
idle = "2s"
{a_extra}
[backends.b]
url = "{b_url}"
preset = "firecrawl"
connect = "2s"
idle = "2s"
[pools.web]
backends = ["a", "b"]
"#
    ))
}
