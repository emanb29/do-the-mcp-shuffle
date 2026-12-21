//! One rmcp client connection to one Backend over streamable HTTP, speaking MCP
//! `2026-07-28` statelessly (ADR-0003).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rmcp::model::{
    ClientCapabilities, ClientConfig, Implementation, ProgressNotificationParam, ProgressToken,
    ProtocolVersion, ServerNotification, SubscriptionFilter,
};
use rmcp::service::{NotificationContext, Peer, RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::common::client_side_sse::NeverRetry;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt};
use shuffle_core::call::{FailureKind, Progress, TransportFailure};
use shuffle_core::effective::EffectiveBackend;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::classify;

/// Called with a Backend's name when its tool list may have changed.
pub type ListChangedHook = Arc<dyn Fn(&str) + Send + Sync>;

type Routes = Arc<Mutex<HashMap<ProgressToken, mpsc::UnboundedSender<Progress>>>>;

/// Routes each progress notification to the call that owns its token.
#[derive(Clone, Default)]
pub(crate) struct ProgressRoutes(Routes);

impl ProgressRoutes {
    /// Routes `token`'s notifications to `tx` until the guard drops.
    pub(crate) fn register(
        &self,
        token: ProgressToken,
        tx: mpsc::UnboundedSender<Progress>,
    ) -> RouteGuard {
        self.lock().insert(token.clone(), tx);
        RouteGuard {
            routes: self.clone(),
            token,
        }
    }

    fn dispatch(&self, p: ProgressNotificationParam) {
        let tx = self.lock().get(&p.progress_token).cloned();
        if let Some(tx) = tx {
            let _ = tx.send(Progress {
                progress: p.progress,
                total: p.total,
                message: p.message,
            });
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<ProgressToken, mpsc::UnboundedSender<Progress>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Unregisters a progress route on drop.
pub(crate) struct RouteGuard {
    routes: ProgressRoutes,
    token: ProgressToken,
}

impl Drop for RouteGuard {
    fn drop(&mut self) {
        self.routes.lock().remove(&self.token);
    }
}

/// Shuffle's client-side handler: forwards progress to the owning call.
pub(crate) struct BackendHandler {
    routes: ProgressRoutes,
}

impl ClientHandler for BackendHandler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("shuffle", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::V_2026_07_28)
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.routes.dispatch(params);
    }
}

/// A live client to one Backend.
pub(crate) struct Connection {
    service: RunningService<RoleClient, BackendHandler>,
    /// The credential this connection sends, to notice rotation.
    credential: Option<String>,
    routes: ProgressRoutes,
    listener: Option<JoinHandle<()>>,
}

impl Connection {
    pub(crate) fn peer(&self) -> &Peer<RoleClient> {
        self.service.peer()
    }

    pub(crate) fn routes(&self) -> &ProgressRoutes {
        &self.routes
    }

    /// Usable for a call made with `credential`.
    pub(crate) fn usable_with(&self, credential: Option<&str>) -> bool {
        self.credential.as_deref() == credential && !self.service.is_closed()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(l) = self.listener.take() {
            l.abort();
        }
    }
}

/// Connects and runs `server/discover`, within `startup` after the TCP/TLS
/// connect (bounded by `backend.connect`). Every failure is Not delivered.
pub(crate) async fn connect(
    backend: &EffectiveBackend,
    credential: Option<String>,
    startup: Duration,
    hook: Option<ListChangedHook>,
) -> Result<Connection, TransportFailure> {
    let name = backend.name.as_str();
    let http = reqwest::Client::builder()
        .connect_timeout(backend.connect)
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| classify::before_send(name, "building HTTP client", &e))?;
    let mut config = StreamableHttpClientTransportConfig::with_uri(backend.url.as_str())
        .reinit_on_expired_session(false);
    // Shuffle owns time bounds: never let rmcp reconnect on its own (rmcp #1683).
    config.retry_config = Arc::new(NeverRetry::default());
    if let Some(secret) = &credential {
        config = config.auth_header(secret.clone());
    }
    let transport = StreamableHttpClientTransport::with_client(http, config);
    let routes = ProgressRoutes::default();
    let handler = BackendHandler {
        routes: routes.clone(),
    };
    let lifecycle = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    let bound = backend.connect.saturating_add(startup);
    let service =
        match tokio::time::timeout(bound, handler.serve_with_lifecycle(transport, lifecycle)).await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(classify::before_send(name, "connecting", &e)),
            Err(_) => {
                let detail = format!(
                    "Backend {name}: no answer to server/discover within {}",
                    humanize(bound)
                );
                return Err(TransportFailure::new(FailureKind::NotDelivered, detail));
            }
        };
    let listener = hook.and_then(|h| spawn_listener(&service, name, h));
    Ok(Connection {
        service,
        credential,
        routes,
        listener,
    })
}

/// Subscribes to `tools/list_changed` when the Backend advertises it.
fn spawn_listener(
    service: &RunningService<RoleClient, BackendHandler>,
    name: &str,
    hook: ListChangedHook,
) -> Option<JoinHandle<()>> {
    let advertises = service
        .peer()
        .peer_info()
        .and_then(|i| i.capabilities.tools.as_ref().and_then(|t| t.list_changed))
        == Some(true);
    if !advertises {
        return None;
    }
    let peer = service.peer().clone();
    let name = name.to_owned();
    Some(tokio::spawn(async move {
        let filter = SubscriptionFilter::builder().tools_list_changed().build();
        let mut sub = match peer.listen(filter).await {
            Ok(sub) => sub,
            Err(e) => {
                tracing::warn!(backend = %name, error = %e, "subscriptions/listen failed");
                return;
            }
        };
        while let Ok(Some(n)) = sub.next().await {
            if matches!(n, ServerNotification::ToolListChangedNotification(_)) {
                hook(&name);
            }
        }
    }))
}

fn humanize(d: Duration) -> String {
    format!("{:.1}s", d.as_secs_f64())
}
