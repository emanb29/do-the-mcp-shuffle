//! `shuffle stdio`: the thin shim a local Client launches (ADR-0002).
//!
//! Connects to the per-config daemon's Unix socket, spawning a detached daemon
//! first if none is listening, then pipes the Client's stdio to the socket. It
//! never writes anything else to stdout; diagnostics go to stderr.

use std::fs::OpenOptions;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::time::{Instant, sleep};

use crate::paths::Paths;

const SPAWN_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);

/// Runs the shim until either side closes.
///
/// # Errors
/// The daemon can't be reached or started.
pub async fn run(paths: &Paths, exe: &Path) -> Result<()> {
    let stream = connect_or_spawn(paths, exe).await?;
    pipe(stream).await
}

/// Connects to the daemon, spawning it under the per-config lock if needed.
///
/// # Errors
/// The lock can't be taken, the daemon can't be spawned, or it doesn't start
/// listening within the spawn wait.
pub async fn connect_or_spawn(paths: &Paths, exe: &Path) -> Result<UnixStream> {
    if let Ok(s) = UnixStream::connect(&paths.socket).await {
        return Ok(s);
    }
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&paths.lock)
        .with_context(|| format!("cannot open lock {}", paths.lock.display()))?;
    let mut lock = fd_lock::RwLock::new(lock_file);
    let deadline = Instant::now() + SPAWN_WAIT;
    let _guard = loop {
        match lock.try_write() {
            Ok(g) => break g,
            Err(_) if Instant::now() < deadline => sleep(POLL).await,
            Err(e) => bail!("another shim holds {} too long: {e}", paths.lock.display()),
        }
    };
    // Another shim may have started the daemon while we waited for the lock.
    if let Ok(s) = UnixStream::connect(&paths.socket).await {
        return Ok(s);
    }
    spawn_daemon(paths, exe)?;
    loop {
        match UnixStream::connect(&paths.socket).await {
            Ok(s) => return Ok(s),
            Err(_) if Instant::now() < deadline => sleep(POLL).await,
            Err(e) => bail!(
                "daemon did not start listening on {} ({e}); see its log at {}",
                paths.socket.display(),
                paths.log.display()
            ),
        }
    }
}

fn spawn_daemon(paths: &Paths, exe: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt as _;

    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log)
        .with_context(|| format!("cannot open log {}", paths.log.display()))?;
    std::process::Command::new(exe)
        .arg("serve")
        .arg("--spawned")
        .arg("--config")
        .arg(&paths.config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        // Own process group: the Client's terminal signals don't reach it.
        .process_group(0)
        .spawn()
        .with_context(|| format!("cannot spawn daemon {}", exe.display()))?;
    Ok(())
}

async fn pipe(stream: UnixStream) -> Result<()> {
    let (mut from_daemon, mut to_daemon) = stream.into_split();
    let upstream = async move {
        let mut stdin = tokio::io::stdin();
        tokio::io::copy(&mut stdin, &mut to_daemon).await?;
        // Client closed stdin: tell the daemon, then keep reading its replies.
        to_daemon.shutdown().await
    };
    let downstream = async move {
        let mut stdout = tokio::io::stdout();
        tokio::io::copy(&mut from_daemon, &mut stdout).await?;
        stdout.flush().await
    };
    tokio::pin!(downstream);
    tokio::select! {
        r = &mut downstream => r.context("daemon connection")?,
        r = upstream => {
            r.context("client stdin")?;
            downstream.await.context("daemon connection")?;
        }
    }
    Ok(())
}
