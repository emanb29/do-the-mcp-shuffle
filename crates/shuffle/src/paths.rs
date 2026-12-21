//! Where a daemon's socket, spawn lock and log live (ADR-0002).
//!
//! One daemon per (binary version, canonical config path): a shim of a new
//! version gets a new daemon while the old one idles out, and a different config
//! file gets its own daemon. All files sit in a per-user directory (mode 0700).

use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use shuffle_core::config::SecretSource;

/// Unix socket paths are limited to about 104 bytes on macOS.
const MAX_SOCKET_PATH: usize = 100;
const KEY_HEX_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// Canonical config path; the daemon's identity.
    pub config: PathBuf,
    pub socket: PathBuf,
    pub lock: PathBuf,
    pub log: PathBuf,
}

impl Paths {
    /// Resolves paths for `config` and creates their directories.
    ///
    /// # Errors
    /// The config doesn't exist, no home directory is known, a directory can't
    /// be created, or the socket path would be too long.
    pub fn for_config(config: &Path, version: &str, env: &dyn SecretSource) -> Result<Self> {
        let config = std::fs::canonicalize(config)
            .with_context(|| format!("config file {} not found", config.display()))?;
        let key = key(version, &config);
        let state = state_dir(env).context("neither XDG_STATE_HOME nor HOME is set")?;
        let run = env
            .env("XDG_RUNTIME_DIR")
            .filter(|s| !s.is_empty())
            .map_or_else(|| state.join("run"), |r| PathBuf::from(r).join("shuffle"));
        let logs = state.join("logs");
        for dir in [&run, &logs] {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let socket = run.join(format!("{key}.sock"));
        if socket.as_os_str().len() > MAX_SOCKET_PATH {
            bail!(
                "socket path {} is too long for a Unix socket; set XDG_RUNTIME_DIR to a shorter directory",
                socket.display()
            );
        }
        Ok(Self {
            config,
            lock: run.join(format!("{key}.lock")),
            log: logs.join(format!("{key}.log")),
            socket,
        })
    }
}

/// `$XDG_STATE_HOME/shuffle`, else `~/.local/state/shuffle`.
pub fn state_dir(env: &dyn SecretSource) -> Option<PathBuf> {
    env.env("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env.env("HOME")
                .map(|h| PathBuf::from(h).join(".local").join("state"))
        })
        .map(|base| base.join("shuffle"))
}

fn key(version: &str, config: &Path) -> String {
    let digest = Sha256::new()
        .chain_update(version.as_bytes())
        .chain_update([0])
        .chain_update(config.as_os_str().as_encoded_bytes())
        .finalize();
    digest
        .iter()
        .flat_map(|b| [b >> 4, b & 0xf])
        .take(KEY_HEX_LEN)
        .map(|n| char::from_digit(u32::from(n), 16).unwrap_or('0'))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io;

    use super::*;

    struct Env(HashMap<&'static str, String>);

    impl SecretSource for Env {
        fn env(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }
        fn read_file(&self, path: &Path) -> io::Result<String> {
            std::fs::read_to_string(path)
        }
    }

    #[test]
    fn key_depends_on_version_and_config() {
        let a = key("0.1.0", Path::new("/c/a.toml"));
        assert_eq!(a.len(), KEY_HEX_LEN);
        assert_eq!(a, key("0.1.0", Path::new("/c/a.toml")));
        assert_ne!(a, key("0.2.0", Path::new("/c/a.toml")));
        assert_ne!(a, key("0.1.0", Path::new("/c/b.toml")));
    }

    #[test]
    fn paths_live_under_the_state_dir_unless_a_runtime_dir_is_set() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("config.toml");
        std::fs::write(&cfg, "").unwrap();
        let state = tmp.path().join("st");
        let env = Env(HashMap::from([(
            "XDG_STATE_HOME",
            state.display().to_string(),
        )]));

        let p = Paths::for_config(&cfg, "0.1.0", &env).unwrap();

        let state = std::fs::canonicalize(&state).unwrap_or(state);
        assert!(
            p.socket.starts_with(state.join("shuffle").join("run"))
                || p.socket.starts_with(tmp.path())
        );
        assert!(
            p.log
                .ends_with(format!("logs/{}.log", key("0.1.0", &p.config)))
        );
        assert_eq!(p.socket.with_extension("lock"), p.lock);

        let runtime = tmp.path().join("rt");
        let env = Env(HashMap::from([
            (
                "XDG_STATE_HOME",
                tmp.path().join("st").display().to_string(),
            ),
            ("XDG_RUNTIME_DIR", runtime.display().to_string()),
        ]));
        let p = Paths::for_config(&cfg, "0.1.0", &env).unwrap();
        assert!(p.socket.starts_with(runtime.join("shuffle")));
    }

    #[test]
    fn missing_config_is_an_error() {
        let env = Env(HashMap::from([("HOME", "/nonexistent".to_owned())]));
        let err = Paths::for_config(Path::new("/nonexistent/c.toml"), "0", &env).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }
}
