//! Remote mode: rmcp's streamable HTTP service, stateless, mounted in axum.

use std::sync::Arc;

use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use shuffle_core::catalog::ToolSource;
use shuffle_core::dispatch::{Clock, Transport};

use crate::server::ShuffleServer;

/// An axum router serving `server` statelessly at `path` (e.g. `"/mcp"`).
///
/// `allowed_hosts` are the `Host` values accepted (DNS-rebinding protection);
/// pass the public host names when running behind a reverse proxy. Serve it
/// with `axum::serve(tokio::net::TcpListener::bind(addr).await?, router)`.
pub fn http_router<T, S, C>(
    server: ShuffleServer<T, S, C>,
    path: &str,
    allowed_hosts: impl IntoIterator<Item = impl Into<String>>,
) -> axum::Router
where
    T: Transport + 'static,
    S: ToolSource,
    C: Clock + 'static,
{
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_allowed_hosts(allowed_hosts);
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    axum::Router::new().route_service(path, service)
}
