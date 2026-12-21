//! Serde types mirroring the TOML config file. Every table rejects unknown keys.
//!
//! These types only describe shape. Cross-references and value rules are checked
//! in [`super::validate`].

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

const fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// The whole config file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Schema version. Must be 1.
    pub version: u32,
    #[serde(default)]
    pub daemon: Daemon,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub backends: BTreeMap<String, Backend>,
    #[serde(default)]
    pub pools: BTreeMap<String, Pool>,
    #[serde(default)]
    pub listeners: Listeners,
}

/// Process-level settings.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Daemon {
    /// An auto-spawned daemon exits after this long with no Clients.
    #[serde(with = "humantime_serde", default = "Daemon::default_idle_exit")]
    pub idle_exit: Duration,
}

impl Daemon {
    const fn default_idle_exit() -> Duration {
        secs(30 * 60)
    }
}

impl Default for Daemon {
    fn default() -> Self {
        Self {
            idle_exit: Self::default_idle_exit(),
        }
    }
}

/// Fallbacks for every Backend and Pool.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Defaults {
    #[serde(with = "humantime_serde")]
    pub connect: Duration,
    #[serde(with = "humantime_serde")]
    pub idle: Duration,
    #[serde(with = "humantime_serde")]
    pub deadline: Duration,
    pub unhealthy_backoff: Backoff,
    #[serde(with = "humantime_serde")]
    pub refetch_floor: Duration,
    #[serde(with = "humantime_serde")]
    pub first_fetch_wait: Duration,
    pub affinity: AffinityLimits,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            connect: secs(10),
            idle: secs(60),
            deadline: secs(5 * 60),
            unhealthy_backoff: Backoff::default(),
            refetch_floor: secs(60),
            first_fetch_wait: secs(3),
            affinity: AffinityLimits::default(),
        }
    }
}

/// Unhealthy skip window: starts at `base`, doubles per repeat, capped at `cap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Backoff {
    #[serde(with = "humantime_serde")]
    pub base: Duration,
    #[serde(with = "humantime_serde")]
    pub cap: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            base: secs(30),
            cap: secs(5 * 60),
        }
    }
}

/// Bounds on a Pool's in-memory Affinity table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AffinityLimits {
    /// Used when a rule cannot extract an expiry from the result.
    #[serde(with = "humantime_serde")]
    pub ttl: Duration,
    pub max_entries: usize,
}

impl Default for AffinityLimits {
    fn default() -> Self {
        Self {
            ttl: secs(4 * 3600),
            max_entries: 10_000,
        }
    }
}

/// One Backend: an MCP server reached over streamable HTTP.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backend {
    pub url: String,
    pub preset: Option<Preset>,
    pub credential: Option<Credential>,
    pub quota: Option<QuotaPin>,
    #[serde(default)]
    pub matchers: Vec<Matcher>,
    /// Names of preset entries to remove.
    #[serde(default)]
    pub disable: Vec<String>,
    #[serde(default, with = "humantime_serde::option")]
    pub connect: Option<Duration>,
    #[serde(default, with = "humantime_serde::option")]
    pub idle: Option<Duration>,
    #[serde(default, with = "humantime_serde::option")]
    pub refetch_floor: Option<Duration>,
    #[serde(default, with = "humantime_serde::option")]
    pub first_fetch_wait: Option<Duration>,
}

/// Built-in bundles of matchers, tool settings and Affinity rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    Firecrawl,
}

/// Where a secret lives. The config never holds the secret itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Credential {
    /// Name of an environment variable in the daemon's environment.
    Env(String),
    /// Path to a file holding the secret. A leading `~/` means the home directory.
    File(PathBuf),
}

/// Pins a Backend's Reset and turns off Reset learning for it.
/// Exactly one of `daily_at` or `cooldown` must be set.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaPin {
    pub daily_at: Option<jiff::civil::Time>,
    /// IANA time zone for `daily_at`. Defaults to UTC.
    pub tz: Option<String>,
    #[serde(default, with = "humantime_serde::option")]
    pub cooldown: Option<Duration>,
}

/// Sorts a failed call into a Quota outcome.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Matcher {
    pub name: String,
    pub when: MatchCondition,
    pub outcome: MatchOutcome,
    /// Reset guess used before any Reset has been learned.
    #[serde(default, with = "humantime_serde::option")]
    pub cooldown_guess: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchCondition {
    /// Text prefix of an `isError` tool result.
    IsErrorPrefix(String),
    /// Substring anywhere in the text of an `isError` tool result.
    IsErrorContains(String),
    /// `structuredContent.error.code` of an `isError` tool result.
    ErrorCode(String),
    /// HTTP status of the Backend's response.
    HttpStatus(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchOutcome {
    /// Mark the Backend Exhausted and retry on the next eligible Backend.
    Exhausted,
    /// Retry on the next Backend without marking this one.
    RefusedTransient,
    /// Treat as a call that never reached the tool: mark Unhealthy and fail over.
    NotDelivered,
}

/// A Backend Pool, exposed to a Client as one set of tools.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    /// Backend names. Order is the Routing Rule order.
    pub backends: Vec<String>,
    #[serde(default)]
    pub routing: Routing,
    #[serde(default)]
    pub tools: BTreeMap<String, ToolSettings>,
    #[serde(default)]
    pub affinity: Vec<AffinityRule>,
    /// Names of preset entries to remove.
    #[serde(default)]
    pub disable: Vec<String>,
}

/// The Routing Rule for a Pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Routing {
    /// Pool order, skipping Exhausted and Unhealthy Backends; Unhealthy ones are a last resort.
    #[default]
    OrderedFallback,
}

/// Per-tool overrides within a Pool.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSettings {
    pub retry_safe: Option<bool>,
    #[serde(default, with = "humantime_serde::option")]
    pub idle: Option<Duration>,
    #[serde(default, with = "humantime_serde::option")]
    pub deadline: Option<Duration>,
}

/// Declares where a Backend Session ID is minted and where it is carried back.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AffinityRule {
    pub name: String,
    pub mint: Mint,
    pub carry: Vec<Carry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mint {
    pub tool: String,
    /// JSON Pointer into the tool result.
    pub result: Option<String>,
    /// Fallback: a regex over the result's text content; capture group 1 is the ID.
    pub result_regex: Option<String>,
    /// JSON Pointer to the ID's expiry time.
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Carry {
    pub tool: String,
    /// JSON Pointer into the call's arguments.
    pub argument: String,
}

/// Listener settings. Not hot-reloadable.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listeners {
    #[serde(default)]
    pub local: LocalListener,
    pub http: Option<HttpListener>,
}

/// The per-user Unix socket. Its path is derived (ADR-0002), not configured.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalListener {
    /// Pool served. Optional when exactly one Pool exists.
    pub pool: Option<String>,
}

/// Streamable HTTP, opened only by a foreground `shuffle serve`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpListener {
    pub bind: SocketAddr,
    #[serde(default = "HttpListener::default_path")]
    pub path: String,
    /// Pool served. Optional when exactly one Pool exists.
    pub pool: Option<String>,
    /// `Host` header values accepted (DNS-rebinding protection). Behind a reverse
    /// proxy, list the public host names.
    #[serde(default = "HttpListener::default_allowed_hosts")]
    pub allowed_hosts: Vec<String>,
}

impl HttpListener {
    fn default_path() -> String {
        "/mcp".to_owned()
    }

    fn default_allowed_hosts() -> Vec<String> {
        ["localhost", "127.0.0.1", "::1"].map(String::from).to_vec()
    }
}
