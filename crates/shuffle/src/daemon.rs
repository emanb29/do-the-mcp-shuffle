//! `shuffle serve`: the daemon. One process holds the Backend Pools, their
//! Quota state and tool lists, and serves every Client (ADR-0002):
//! - local Clients over a per-config Unix socket (always opened);
//! - remote Clients over streamable HTTP, only when run in the foreground with
//!   `[listeners.http]` configured.
//!
//! A daemon spawned by a shim exits after `daemon.idle_exit` with no Clients.
//! Config edits are hot-reloaded; state is saved on change and at exit.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use shuffle_core::catalog::Catalog;
use shuffle_core::config::{Config, SystemSecrets};
use shuffle_core::dispatch::{Dispatcher, SystemClock};
use shuffle_core::effective::Effective;
use shuffle_core::state;
use shuffle_rmcp::{RmcpBackends, ShuffleServer, http_router, serve_stream};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};

use crate::idle::Connections;
use crate::paths::Paths;
use crate::persist;
use crate::reload::{self, Reload};

type Server = ShuffleServer<RmcpBackends, RmcpBackends, SystemClock>;
type Core = Dispatcher<RmcpBackends, Arc<Catalog<RmcpBackends>>, SystemClock>;

/// Runs the daemon until a signal, or (when `spawned`) until idle.
///
/// # Errors
/// The config is invalid, a listener can't be bound, or another daemon for the
/// same config is already running in the foreground.
pub async fn serve(config_path: &Path, text: String, config: Config, spawned: bool) -> Result<()> {
    let paths = Paths::for_config(config_path, env!("CARGO_PKG_VERSION"), &SystemSecrets)?;
    let Some(socket) = bind_socket(&paths.socket, spawned).await? else {
        tracing::info!("another daemon already serves this config; exiting");
        return Ok(());
    };
    let state_path = state::default_path(&SystemSecrets).context("cannot locate state dir")?;
    let doc = persist::load_or_empty(&state_path);

    let effective = Effective::from_config(&config);
    let backends = RmcpBackends::new();
    let catalog = Catalog::new(
        backends.clone(),
        Arc::new(effective.clone()),
        doc.tool_lists(),
    );
    let weak = Arc::downgrade(&catalog);
    backends.set_list_changed_hook(move |name| {
        if let Some(c) = weak.upgrade() {
            c.invalidate(name);
        }
    });
    catalog.start();
    let dispatcher: Arc<Core> = Arc::new(Dispatcher::new(
        effective,
        backends,
        Arc::clone(&catalog),
        SystemClock,
    ));
    dispatcher.import_quota(doc.quota_records());

    let persister = tokio::spawn(persist::run(
        state_path.clone(),
        Arc::clone(&dispatcher),
        Arc::clone(&catalog),
        doc.clone(),
    ));
    let reloader = tokio::spawn(watch_config(
        paths.config.clone(),
        text,
        config.clone(),
        Arc::clone(&dispatcher),
        Arc::clone(&catalog),
    ));

    let connections = Connections::default();
    let local = Server::new(
        config.local_pool(),
        Arc::clone(&dispatcher),
        Arc::clone(&catalog),
    );
    let accept = tokio::spawn(accept_local(socket, local, connections.clone()));
    let http = match (&config.listeners.http, spawned) {
        (Some(h), false) => {
            let pool = config.http_pool().unwrap_or(config.local_pool());
            let server = Server::new(pool, Arc::clone(&dispatcher), Arc::clone(&catalog));
            let router = http_router(server, &h.path, h.allowed_hosts.clone());
            let listener = TcpListener::bind(h.bind)
                .await
                .with_context(|| format!("cannot bind HTTP listener {}", h.bind))?;
            tracing::info!(bind = %h.bind, path = %h.path, "serving streamable HTTP");
            Some(tokio::spawn(
                async move { axum::serve(listener, router).await },
            ))
        }
        _ => None,
    };
    tracing::info!(socket = %paths.socket.display(), spawned, "daemon ready");

    wait_for_exit(spawned, &config, &connections).await?;

    for task in [accept, reloader] {
        task.abort();
    }
    persister.abort();
    if let Some(h) = http {
        h.abort();
    }
    persist::save_now(&state_path, &dispatcher, &catalog, &doc);
    let _ = std::fs::remove_file(&paths.socket);
    tracing::info!("daemon stopped");
    Ok(())
}

async fn wait_for_exit(spawned: bool, config: &Config, connections: &Connections) -> Result<()> {
    let mut term = signal(SignalKind::terminate()).context("cannot watch SIGTERM")?;
    let mut int = signal(SignalKind::interrupt()).context("cannot watch SIGINT")?;
    let idle = async {
        if spawned {
            connections.idle_for(config.daemon.idle_exit).await;
            tracing::info!(idle = ?config.daemon.idle_exit, "no Clients; idling out");
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        () = idle => {}
        _ = term.recv() => tracing::info!("SIGTERM"),
        _ = int.recv() => tracing::info!("SIGINT"),
    }
    Ok(())
}

/// Binds the socket. `None` if a live daemon already owns it and we were
/// spawned (a racing shim); an error if we're in the foreground.
async fn bind_socket(path: &Path, spawned: bool) -> Result<Option<UnixListener>> {
    if UnixStream::connect(path).await.is_ok() {
        if spawned {
            return Ok(None);
        }
        bail!(
            "a daemon for this config is already listening on {}",
            path.display()
        );
    }
    // Nothing answers: any file there is a stale socket from a crashed daemon.
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)
        .with_context(|| format!("cannot bind socket {}", path.display()))?;
    Ok(Some(listener))
}

async fn accept_local(listener: UnixListener, server: Server, connections: Connections) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let guard = connections.open();
                let server = server.clone();
                tokio::spawn(async move {
                    let (reader, writer) = stream.into_split();
                    if let Err(e) = serve_stream(server, reader, writer).await {
                        tracing::warn!(error = %e, "client connection ended with an error");
                    }
                    drop(guard);
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, "accept failed");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

async fn watch_config(
    path: PathBuf,
    text: String,
    running: Config,
    dispatcher: Arc<Core>,
    catalog: Arc<Catalog<RmcpBackends>>,
) {
    let running = Mutex::new(running);
    reload::watch_text(&path, text, |new_text| {
        let mut current = running.lock().unwrap_or_else(PoisonError::into_inner);
        match reload::evaluate(&current, new_text, &SystemSecrets) {
            Reload::Applied {
                config,
                restart_pending,
            } => {
                let effective = Effective::from_config(&config);
                dispatcher.replace_effective(effective.clone());
                catalog.replace_effective(Arc::new(effective));
                if restart_pending {
                    tracing::warn!("listener settings changed; they apply after a restart");
                }
                tracing::info!("config reloaded");
                *current = *config;
            }
            Reload::Rejected(why) => {
                tracing::warn!(%why, "config edit rejected; keeping the running config");
            }
        }
    })
    .await;
}
