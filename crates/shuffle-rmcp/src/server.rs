//! [`ShuffleServer`]: one Backend Pool served to Clients as an rmcp `ServerHandler`.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, ErrorData, Implementation,
    ListToolsResult, PaginatedRequestParams, ProgressToken, ProtocolVersion, ServerCapabilities,
    ServerConfig, SubscriptionFilter,
};
use rmcp::service::{Peer, RequestContext, RoleServer, ServerInitializeError, SubscriptionContext};
use rmcp::{ServerHandler, ServiceExt};
use shuffle_core::call::{Progress, ProgressSink, ToolCall, ignore_progress};
use shuffle_core::catalog::{Catalog, ToolSource};
use shuffle_core::dispatch::{Clock, Dispatcher, Outcome, Transport};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::convert;

/// Union changes closer together than this are announced once.
const DEBOUNCE: Duration = Duration::from_millis(250);

/// The Dispatcher a [`ShuffleServer`] routes through: its tool offers come
/// from the [`Catalog`].
pub type PoolDispatcher<T, S, C> = Dispatcher<T, Arc<Catalog<S>>, C>;

/// Serves one Backend Pool to Clients over MCP `2026-07-28`.
///
/// Cheap to clone; clones share the Pool's change watcher.
pub struct ShuffleServer<T, S, C> {
    inner: Arc<Inner<T, S, C>>,
}

struct Inner<T, S, C> {
    pool: String,
    dispatcher: Arc<PoolDispatcher<T, S, C>>,
    catalog: Arc<Catalog<S>>,
    changes: watch::Receiver<u64>,
    watcher: JoinHandle<()>,
}

impl<T, S, C> Drop for Inner<T, S, C> {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

impl<T, S, C> Clone for ShuffleServer<T, S, C> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T, S, C> std::fmt::Debug for ShuffleServer<T, S, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShuffleServer")
            .field("pool", &self.inner.pool)
            .finish_non_exhaustive()
    }
}

impl<T, S, C> ShuffleServer<T, S, C>
where
    T: Transport + 'static,
    S: ToolSource,
    C: Clock + 'static,
{
    /// Serves `pool`. Must be called inside a tokio runtime: it spawns the task
    /// that watches the Pool's tool union for changes.
    pub fn new(
        pool: impl Into<String>,
        dispatcher: Arc<PoolDispatcher<T, S, C>>,
        catalog: Arc<Catalog<S>>,
    ) -> Self {
        let pool = pool.into();
        let (tx, changes) = watch::channel(0);
        let watcher = tokio::spawn(watch_union(Arc::clone(&catalog), pool.clone(), tx));
        Self {
            inner: Arc::new(Inner {
                pool,
                dispatcher,
                catalog,
                changes,
                watcher,
            }),
        }
    }

    /// The Pool this server serves.
    pub fn pool(&self) -> &str {
        &self.inner.pool
    }
}

/// Bumps `tx` whenever the Pool's advertised union actually changes.
async fn watch_union<S: ToolSource>(
    catalog: Arc<Catalog<S>>,
    pool: String,
    tx: watch::Sender<u64>,
) {
    let mut rx = catalog.subscribe();
    let mut last = catalog.union(&pool);
    while rx.changed().await.is_ok() {
        tokio::time::sleep(DEBOUNCE).await;
        rx.borrow_and_update();
        let now = catalog.union(&pool);
        if now != last {
            last = now;
            tx.send_modify(|v| *v += 1);
        }
    }
}

impl<T, S, C> ServerHandler for ShuffleServer<T, S, C>
where
    T: Transport + 'static,
    S: ToolSource,
    C: Clock + 'static,
{
    fn get_info(&self) -> ServerConfig {
        let caps = ServerCapabilities::builder()
            .enable_tools()
            .enable_tool_list_changed()
            .build();
        ServerConfig::new(caps)
            .with_server_info(Implementation::new("shuffle", env!("CARGO_PKG_VERSION")))
            .with_protocol_version(ProtocolVersion::V_2026_07_28)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(&[ProtocolVersion::V_2026_07_28])
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self.inner.catalog.pool_tools(&self.inner.pool).await;
        let mut result = ListToolsResult::with_all_items(convert::tools_from_json(tools));
        // The union is cheap to serve and changes are pushed (issue #12).
        result.ttl_ms = Some(0);
        result.cache_scope = Some(CacheScope::Private);
        Ok(result)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let call = ToolCall::new(
            request.name.to_string(),
            request.arguments.unwrap_or_default(),
        );
        let token = context.meta.get_progress_token().or_else(|| {
            request
                .meta
                .as_ref()
                .and_then(rmcp::model::RequestMetaObject::get_progress_token)
        });
        // A Client may call before it lists: don't race the first tool-list fetch.
        tokio::select! {
            () = self.inner.catalog.wait_ready(&self.inner.pool) => {}
            () = context.ct.cancelled() => {
                return Err(ErrorData::internal_error("cancelled by the Client", None));
            }
        }
        let (sink, mut progress) = progress_channel(token.is_some());
        let mut last = f64::NEG_INFINITY;
        let outcome = {
            let fut = self.inner.dispatcher.call(&self.inner.pool, &call, &sink);
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    outcome = &mut fut => break outcome,
                    Some(p) = progress.recv() => {
                        if let Some(token) = &token {
                            forward_progress(&context.peer, token, p, &mut last).await;
                        }
                    }
                    () = context.ct.cancelled() => {
                        // Dropping `fut` cancels the Backend request.
                        return Err(ErrorData::internal_error("cancelled by the Client", None));
                    }
                }
            }
        };
        // Progress queued just before the answer still precedes it on the wire.
        if let Some(token) = &token {
            while let Ok(p) = progress.try_recv() {
                forward_progress(&context.peer, token, p, &mut last).await;
            }
        }
        match outcome {
            Outcome::Result(r) => convert::call_result(&r).map(CallToolResponse::Complete),
            Outcome::BackendFailure { backend, failure } => {
                Err(convert::backend_failure(&backend, &failure))
            }
        }
    }

    fn accepted_subscription_filter(
        &self,
        _requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(SubscriptionFilter::builder().tools_list_changed().build())
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let mut changes = self.inner.changes.clone();
        changes.borrow_and_update();
        loop {
            tokio::select! {
                () = context.cancelled() => return Ok(()),
                res = changes.changed() => {
                    if res.is_err() || context.sink().notify_tool_list_changed().await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// A sink feeding a channel the handler drains, or one that drops progress.
fn progress_channel(wanted: bool) -> (ProgressSink, mpsc::UnboundedReceiver<Progress>) {
    let (tx, rx) = mpsc::unbounded_channel();
    if !wanted {
        return (ignore_progress(), rx);
    }
    let sink: ProgressSink = Arc::new(move |p| {
        let _ = tx.send(p);
    });
    (sink, rx)
}

/// Re-emits progress with the Client's token. Progress must increase, so
/// values that do not (e.g. after failover to another Backend) are dropped.
async fn forward_progress(
    peer: &Peer<RoleServer>,
    token: &ProgressToken,
    p: Progress,
    last: &mut f64,
) {
    if p.progress <= *last {
        return;
    }
    *last = p.progress;
    let param = convert::progress_param(token.clone(), p);
    if let Err(e) = peer.notify_progress(param).await {
        tracing::debug!(error = %e, "could not forward progress to the Client");
    }
}

/// Why serving a stream ended with an error.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// The Client never completed the MCP lifecycle.
    #[error("MCP startup failed: {0}")]
    Startup(Box<ServerInitializeError>),
    /// The serving task panicked or was cancelled.
    #[error("MCP service task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
}

/// Serves `server` over one byte stream (a Unix socket connection, stdio, or an
/// in-memory pipe) until the Client disconnects.
///
/// # Errors
/// [`ServeError`] when startup fails or the service task dies.
pub async fn serve_stream<T, S, C, R, W>(
    server: ShuffleServer<T, S, C>,
    reader: R,
    writer: W,
) -> Result<(), ServeError>
where
    T: Transport + 'static,
    S: ToolSource,
    C: Clock + 'static,
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let running = server
        .serve((reader, writer))
        .await
        .map_err(|e| ServeError::Startup(Box::new(e)))?;
    running.waiting().await?;
    Ok(())
}
