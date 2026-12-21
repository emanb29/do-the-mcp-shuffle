//! The declarative TOML config file: schema, validation, secret pointers.
//!
//! See `examples/config.toml` for an annotated example. Everything is
//! hot-reloadable except `version` and `[listeners.*]`.

mod schema;
mod secrets;
mod validate;

use std::path::PathBuf;

pub use schema::{
    AffinityLimits, AffinityRule, Backend, Backoff, Carry, Config, Credential, Daemon, Defaults,
    HttpListener, Listeners, LocalListener, MatchCondition, MatchOutcome, Matcher, Mint, Pool,
    Preset, QuotaPin, Routing, ToolSettings,
};
pub use secrets::{SecretError, SecretSource, SystemSecrets, check_secrets, resolve_secret};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config is not valid TOML for this schema: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("config is invalid:\n  - {}", .0.join("\n  - "))]
    Invalid(Vec<String>),
}

/// What makes a Backend "the same Backend" across reloads. Quota state is keyed
/// on it (ADR-0002): changing any part starts the Backend's state fresh.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct BackendIdentity {
    pub name: String,
    pub url: String,
    pub credential: Option<Credential>,
}

impl Config {
    /// Parses and validates a config. Validation is all-or-nothing.
    ///
    /// # Errors
    /// [`ConfigError::Parse`] for malformed TOML, wrong types or unknown keys;
    /// [`ConfigError::Invalid`] with every rule violation found.
    pub fn from_toml_str(s: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(s)?;
        let issues = validate::validate(&cfg);
        if issues.is_empty() {
            Ok(cfg)
        } else {
            Err(ConfigError::Invalid(issues))
        }
    }

    /// Whether moving from `self` to `new` needs a restart rather than a hot reload.
    pub fn restart_required(&self, new: &Self) -> bool {
        self.version != new.version || self.listeners != new.listeners
    }

    /// The Pool served by the local listener.
    ///
    /// # Panics
    /// Only on a config that bypassed validation.
    pub fn local_pool(&self) -> &str {
        self.listener_pool(self.listeners.local.pool.as_deref())
    }

    /// The Pool served by the HTTP listener, if one is configured.
    ///
    /// # Panics
    /// Only on a config that bypassed validation.
    pub fn http_pool(&self) -> Option<&str> {
        let http = self.listeners.http.as_ref()?;
        Some(self.listener_pool(http.pool.as_deref()))
    }

    fn listener_pool<'a>(&'a self, named: Option<&'a str>) -> &'a str {
        named.unwrap_or_else(|| {
            self.pools
                .keys()
                .next()
                .expect("validated config has at least one Pool")
        })
    }

    pub fn backend_identity(&self, name: &str) -> Option<BackendIdentity> {
        let b = self.backends.get(name)?;
        Some(BackendIdentity {
            name: name.to_owned(),
            url: b.url.clone(),
            credential: b.credential.clone(),
        })
    }
}

/// `$XDG_CONFIG_HOME/shuffle/config.toml`, falling back to `~/.config`.
/// `None` when neither variable is set.
pub fn default_path(src: &dyn SecretSource) -> Option<PathBuf> {
    let base = src
        .env("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| src.env("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("shuffle").join("config.toml"))
}
