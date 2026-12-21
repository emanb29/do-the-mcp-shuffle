//! [`RmcpBackends`]: the core's [`Transport`] and [`ToolSource`] over rmcp's
//! streamable HTTP client.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use rmcp::ServiceError;
use rmcp::model::{CallToolRequest, CallToolRequestParams, ClientRequest, ServerResult};
use rmcp::service::{PeerRequestOptions, RequestHandle, RoleClient};
use shuffle_core::call::{
    Attempt, FailureKind, Progress, ProgressSink, ToolCall, ToolResult, TransportFailure,
};
use shuffle_core::catalog::{ToolListing, ToolSource};
use shuffle_core::config::{BackendIdentity, SecretSource, SystemSecrets, resolve_secret};
use shuffle_core::dispatch::Transport;
use shuffle_core::effective::EffectiveBackend;
use tokio::sync::{mpsc, oneshot};

use crate::classify;
use crate::connection::{Connection, ListChangedHook, connect};

/// Reaches Backends over MCP streamable HTTP. Caches one client per Backend
/// identity and rebuilds it after a transport failure or a credential change.
///
/// Cheap to clone; clones share the client cache, so one instance can serve as
/// both the Dispatcher's transport and the Catalog's tool source.
#[derive(Clone)]
pub struct RmcpBackends {
    shared: Arc<Shared>,
}

struct Shared {
    secrets: Box<dyn SecretSource + Send + Sync>,
    clients: Mutex<HashMap<BackendIdentity, Arc<Connection>>>,
    hook: RwLock<Option<ListChangedHook>>,
}

impl std::fmt::Debug for RmcpBackends {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RmcpBackends")
            .field("clients", &self.lock().len())
            .finish_non_exhaustive()
    }
}

impl Default for RmcpBackends {
    fn default() -> Self {
        Self::new()
    }
}

impl RmcpBackends {
    /// Resolves credentials from the process environment and filesystem.
    pub fn new() -> Self {
        Self::with_secrets(SystemSecrets)
    }

    /// Resolves credentials from `secrets` (for tests and embedding).
    pub fn with_secrets(secrets: impl SecretSource + Send + Sync + 'static) -> Self {
        Self {
            shared: Arc::new(Shared {
                secrets: Box::new(secrets),
                clients: Mutex::new(HashMap::new()),
                hook: RwLock::new(None),
            }),
        }
    }

    /// Called with a Backend's name when it announces a tool list change or
    /// answers "unknown tool". The daemon wires this to `Catalog::invalidate`.
    /// Applies to connections made after the call.
    pub fn set_list_changed_hook(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        *self
            .shared
            .hook
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(hook));
    }

    fn hook(&self) -> Option<ListChangedHook> {
        self.shared
            .hook
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Resolved at call time so a rotated key file applies on the next call.
    fn credential(&self, backend: &EffectiveBackend) -> Result<Option<String>, TransportFailure> {
        let Some(cred) = &backend.credential else {
            return Ok(None);
        };
        resolve_secret(cred, self.shared.secrets.as_ref())
            .map(Some)
            .map_err(|e| {
                let detail = format!("Backend {}: cannot resolve credential: {e}", backend.name);
                TransportFailure::new(FailureKind::NotDelivered, detail)
            })
    }

    async fn connection(
        &self,
        backend: &EffectiveBackend,
        startup: Duration,
    ) -> Result<Arc<Connection>, TransportFailure> {
        let credential = self.credential(backend)?;
        if let Some(c) = self.cached(&backend.identity, credential.as_deref()) {
            return Ok(c);
        }
        let conn = Arc::new(connect(backend, credential, startup, self.hook()).await?);
        self.lock()
            .insert(backend.identity.clone(), Arc::clone(&conn));
        Ok(conn)
    }

    fn cached(&self, id: &BackendIdentity, credential: Option<&str>) -> Option<Arc<Connection>> {
        let mut clients = self.lock();
        let usable = clients
            .get(id)
            .filter(|c| c.usable_with(credential))
            .cloned();
        if usable.is_none() {
            clients.remove(id);
        }
        usable
    }

    fn evict(&self, id: &BackendIdentity, conn: &Arc<Connection>) {
        let mut clients = self.lock();
        if clients.get(id).is_some_and(|c| Arc::ptr_eq(c, conn)) {
            clients.remove(id);
        }
    }

    fn notify_list_changed(&self, backend: &str) {
        if let Some(hook) = self.hook() {
            hook(backend);
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<BackendIdentity, Arc<Connection>>> {
        self.shared
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn call_inner(
        &self,
        backend: &EffectiveBackend,
        call: &ToolCall,
        idle: Duration,
        progress: &ProgressSink,
    ) -> Attempt {
        let conn = match self.connection(backend, idle).await {
            Ok(c) => c,
            Err(f) => return Attempt::Failed(f),
        };
        let params =
            CallToolRequestParams::new(call.name.clone()).with_arguments(call.arguments.clone());
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
        let handle = match conn
            .peer()
            .send_cancellable_request(request, PeerRequestOptions::no_options())
            .await
        {
            Ok(h) => h,
            Err(e) => {
                self.evict(&backend.identity, &conn);
                return Attempt::Failed(classify::before_send(&backend.name, "sending", &e));
            }
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _route = conn.routes().register(handle.progress_token.clone(), tx);
        let mut in_flight = InFlight(Some(handle));
        let waited = in_flight.wait(&mut rx, idle, progress).await;
        match waited {
            Waited::Idle => {
                // `in_flight` still holds the request: dropping it cancels it.
                let detail = format!(
                    "Backend {}: no answer or progress for {:.1}s",
                    backend.name,
                    idle.as_secs_f64()
                );
                Attempt::Failed(TransportFailure::new(FailureKind::MaybeExecuted, detail))
            }
            Waited::Answer(answer) => {
                in_flight.disarm();
                self.attempt_of(backend, &conn, *answer)
            }
        }
    }

    fn attempt_of(
        &self,
        backend: &EffectiveBackend,
        conn: &Arc<Connection>,
        answer: Result<ServerResult, ServiceError>,
    ) -> Attempt {
        let name = backend.name.as_str();
        match answer {
            Ok(ServerResult::CallToolResult(r)) => match serde_json::to_value(r) {
                Ok(json) => Attempt::Answered(ToolResult::new(json)),
                Err(e) => Attempt::Failed(malformed(name, &e.to_string())),
            },
            Ok(other) => {
                let kind = serde_json::to_value(&other)
                    .ok()
                    .and_then(|v| v.get("resultType").cloned())
                    .map_or_else(|| "unknown".to_owned(), |v| v.to_string());
                Attempt::Failed(malformed(
                    name,
                    &format!("unsupported tools/call result (resultType {kind})"),
                ))
            }
            Err(ServiceError::McpError(e)) => {
                if classify::is_unknown_tool(&e) {
                    self.notify_list_changed(name);
                }
                Attempt::Failed(classify::error_answer(name, &e))
            }
            Err(e) => {
                self.evict(&backend.identity, conn);
                Attempt::Failed(classify::in_flight(name, &e))
            }
        }
    }
}

fn malformed(backend: &str, why: &str) -> TransportFailure {
    let detail = format!("Backend {backend}: malformed response: {why}");
    TransportFailure::new(FailureKind::MaybeExecuted, detail)
}

enum Waited {
    Answer(Box<Result<ServerResult, ServiceError>>),
    Idle,
}

/// A request in flight. Dropping it before [`InFlight::disarm`] cancels the
/// Backend request (for streamable HTTP, rmcp closes the response stream).
struct InFlight(Option<RequestHandle<RoleClient>>);

impl InFlight {
    /// Waits for the answer; each progress notification is forwarded to `sink`
    /// and restarts the idle timer.
    async fn wait(
        &mut self,
        progress: &mut mpsc::UnboundedReceiver<Progress>,
        idle: Duration,
        sink: &ProgressSink,
    ) -> Waited {
        let Some(handle) = self.0.as_mut() else {
            return Waited::Answer(Box::new(Err(ServiceError::TransportClosed)));
        };
        let sleep = tokio::time::sleep(idle);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                answer = &mut handle.rx => {
                    while let Ok(p) = progress.try_recv() {
                        sink(p);
                    }
                    return Waited::Answer(Box::new(flatten(answer)));
                }
                Some(p) = progress.recv() => {
                    sink(p);
                    sleep.as_mut().reset(tokio::time::Instant::now() + idle);
                }
                () = &mut sleep => return Waited::Idle,
            }
        }
    }

    fn disarm(&mut self) {
        self.0.take();
    }
}

fn flatten(
    answer: Result<Result<ServerResult, ServiceError>, oneshot::error::RecvError>,
) -> Result<ServerResult, ServiceError> {
    answer.unwrap_or(Err(ServiceError::TransportClosed))
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let Some(handle) = self.0.take() else {
            return;
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = handle.cancel(Some("cancelled by Shuffle".to_owned())).await;
            });
        }
    }
}

impl Transport for RmcpBackends {
    async fn call(
        &self,
        backend: &EffectiveBackend,
        call: &ToolCall,
        idle: Duration,
        progress: ProgressSink,
    ) -> Attempt {
        self.call_inner(backend, call, idle, &progress).await
    }
}

impl ToolSource for RmcpBackends {
    async fn list_tools(
        &self,
        backend: &EffectiveBackend,
    ) -> Result<ToolListing, TransportFailure> {
        let conn = self.connection(backend, backend.idle).await?;
        let listed =
            tokio::time::timeout(backend.idle, conn.peer().list_all_tools_with_cache_hint()).await;
        let list = match listed {
            Ok(Ok(list)) => list,
            Ok(Err(e)) => {
                self.evict(&backend.identity, &conn);
                return Err(classify::in_flight(&backend.name, &e));
            }
            Err(_) => {
                self.evict(&backend.identity, &conn);
                let detail = format!("Backend {}: tools/list timed out", backend.name);
                return Err(TransportFailure::new(FailureKind::MaybeExecuted, detail));
            }
        };
        let tools = list
            .items
            .iter()
            .filter_map(|t| serde_json::to_value(t).ok())
            .collect();
        Ok(ToolListing {
            tools,
            ttl: list.ttl_ms.map(Duration::from_millis),
        })
    }
}
