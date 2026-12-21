//! `shuffle`: an MCP server multiplexer. See `examples/config.toml`.

mod daemon;
mod idle;
mod paths;
mod persist;
mod reload;
mod shim;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use shuffle_core::config::{self, Config, SystemSecrets, check_secrets};

#[derive(Debug, Parser)]
#[command(name = "shuffle", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Connect a local Client over stdio, starting the shared daemon if needed.
    Stdio(ConfigArg),
    /// Run the daemon in the foreground (remote mode), or as spawned by `stdio`.
    Serve {
        #[command(flatten)]
        config: ConfigArg,
        /// Started by a shim: idle out when no Client is connected.
        #[arg(long, hide = true)]
        spawned: bool,
    },
    /// Validate the config, including that every secret resolves.
    Check(ConfigArg),
}

#[derive(Debug, clap::Args)]
struct ConfigArg {
    #[arg(
        long,
        short,
        help = "Config file [default: $XDG_CONFIG_HOME/shuffle/config.toml]"
    )]
    config: Option<PathBuf>,
}

impl ConfigArg {
    fn path(&self) -> Result<PathBuf> {
        self.config
            .clone()
            .or_else(|| config::default_path(&SystemSecrets))
            .context("no --config given and neither XDG_CONFIG_HOME nor HOME is set")
    }
}

/// Reads and fully validates a config, including that every secret resolves.
fn load_config(path: &std::path::Path) -> Result<(String, Config)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config {}", path.display()))?;
    let cfg = Config::from_toml_str(&text)?;
    let missing = check_secrets(&cfg, &SystemSecrets);
    anyhow::ensure!(
        missing.is_empty(),
        "config is invalid:\n  - {}",
        missing.join("\n  - ")
    );
    Ok((text, cfg))
}

/// Logs go to stderr, never stdout (stdout is the MCP stream in stdio mode).
/// Filter with `SHUFFLE_LOG` (e.g. `debug`, `shuffle_rmcp=trace`).
fn init_logging(default: &str, ansi: bool) {
    let filter = tracing_subscriber::EnvFilter::try_from_env("SHUFFLE_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_ansi(ansi)
        .init();
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Check(c) => {
            let path = c.path()?;
            load_config(&path)?;
            eprintln!("{}: ok", path.display());
            Ok(())
        }
        Command::Stdio(c) => {
            init_logging("warn", false);
            let path = c.path()?;
            // Fail here, visibly, rather than in a detached daemon's log.
            load_config(&path)?;
            let paths = paths::Paths::for_config(&path, env!("CARGO_PKG_VERSION"), &SystemSecrets)?;
            let exe = std::env::current_exe().context("cannot locate the shuffle binary")?;
            shim::run(&paths, &exe).await
        }
        Command::Serve { config, spawned } => {
            init_logging("info", !spawned);
            let path = config.path()?;
            let (text, cfg) = load_config(&path)?;
            daemon::serve(&path, text, cfg, spawned).await
        }
    }
}
