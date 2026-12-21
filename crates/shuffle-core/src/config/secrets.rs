//! Resolving a [`Credential`] pointer to its secret value.
//!
//! The config stores only where a secret lives. Values are resolved when needed,
//! so a rotated key file applies on the next call. Errors name the pointer,
//! never the value.

use std::io;
use std::path::{Path, PathBuf};

use super::schema::{Config, Credential};

/// Where secrets are read from. Abstracted so tests need no real env or files.
pub trait SecretSource {
    fn env(&self, name: &str) -> Option<String>;
    /// # Errors
    /// Any I/O error reading the file.
    fn read_file(&self, path: &Path) -> io::Result<String>;
}

/// Reads the process environment and the filesystem.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemSecrets;

impl SecretSource for SystemSecrets {
    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn read_file(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("environment variable {0} is not set")]
    EnvMissing(String),
    #[error("cannot read secret file {path}: {source}")]
    File { path: PathBuf, source: io::Error },
    #[error("cannot expand ~ in {0}: HOME is not set")]
    NoHome(PathBuf),
    #[error("secret from {0} is empty")]
    Empty(String),
}

/// Resolves a credential pointer to its value, trimmed of surrounding whitespace.
///
/// # Errors
/// The pointer cannot be resolved, or resolves to an empty value.
pub fn resolve_secret(cred: &Credential, src: &dyn SecretSource) -> Result<String, SecretError> {
    let (raw, origin) = match cred {
        Credential::Env(name) => (
            src.env(name)
                .ok_or_else(|| SecretError::EnvMissing(name.clone()))?,
            format!("env {name}"),
        ),
        Credential::File(path) => {
            let path = expand_home(path, src)?;
            let raw = src.read_file(&path).map_err(|source| SecretError::File {
                path: path.clone(),
                source,
            })?;
            (raw, format!("file {}", path.display()))
        }
    };
    let value = raw.trim();
    if value.is_empty() {
        return Err(SecretError::Empty(origin));
    }
    Ok(value.to_owned())
}

/// Checks that every Backend's credential resolves. One issue per failing Backend.
pub fn check_secrets(cfg: &Config, src: &dyn SecretSource) -> Vec<String> {
    cfg.backends
        .iter()
        .filter_map(|(name, b)| Some((name, b.credential.as_ref()?)))
        .filter_map(|(name, cred)| {
            resolve_secret(cred, src)
                .err()
                .map(|e| format!("backends.{name}.credential: {e}"))
        })
        .collect()
}

fn expand_home(path: &Path, src: &dyn SecretSource) -> Result<PathBuf, SecretError> {
    let Ok(rest) = path.strip_prefix("~") else {
        return Ok(path.to_path_buf());
    };
    let home = src
        .env("HOME")
        .ok_or_else(|| SecretError::NoHome(path.to_path_buf()))?;
    Ok(PathBuf::from(home).join(rest))
}
