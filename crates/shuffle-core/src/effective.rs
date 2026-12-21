//! The settings routing actually uses: presets merged with config and defaults.
//!
//! Merge rules (from the config schema decision):
//! - Entries are named. A config entry with a preset entry's name replaces it, a
//!   new name adds one, and `disable = [...]` removes preset entries.
//! - User matchers are evaluated before preset ones; first match wins.
//! - Pool-level preset entries come from the presets of the Pool's Backends; on
//!   conflict the lead Backend (first in Pool order) wins.

use std::collections::{BTreeMap, HashSet};
use std::hash::Hash;
use std::time::Duration;

use crate::config::{
    AffinityLimits, AffinityRule, BackendIdentity, Backoff, Config, Credential, Matcher, Pool,
    QuotaPin, Routing, ToolSettings,
};
use crate::preset;

/// Everything routing needs from one loaded config.
#[derive(Debug, Clone, PartialEq)]
pub struct Effective {
    pub backends: BTreeMap<String, EffectiveBackend>,
    pub pools: BTreeMap<String, EffectivePool>,
    pub unhealthy_backoff: Backoff,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveBackend {
    pub name: String,
    pub identity: BackendIdentity,
    pub url: String,
    pub credential: Option<Credential>,
    pub matchers: Vec<Matcher>,
    pub quota_pin: Option<QuotaPin>,
    pub connect: Duration,
    pub idle: Duration,
    pub refetch_floor: Duration,
    pub first_fetch_wait: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EffectivePool {
    pub name: String,
    /// Routing Rule order.
    pub backends: Vec<String>,
    pub routing: Routing,
    pub affinity: Vec<AffinityRule>,
    pub affinity_limits: AffinityLimits,
    tools: BTreeMap<String, ToolSettings>,
    default_deadline: Duration,
}

/// Per-call settings for one tool in one Pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveTool {
    /// Unknown tools are not retry-safe.
    pub retry_safe: bool,
    /// Overrides the attempted Backend's idle timeout when set.
    pub idle: Option<Duration>,
    pub deadline: Duration,
}

impl EffectivePool {
    pub fn tool(&self, name: &str) -> EffectiveTool {
        let t = self.tools.get(name);
        EffectiveTool {
            retry_safe: t.and_then(|t| t.retry_safe).unwrap_or(false),
            idle: t.and_then(|t| t.idle),
            deadline: t.and_then(|t| t.deadline).unwrap_or(self.default_deadline),
        }
    }
}

impl Effective {
    /// Resolves a validated config.
    pub fn from_config(cfg: &Config) -> Self {
        let backends = cfg
            .backends
            .keys()
            .map(|name| (name.clone(), backend(cfg, name)))
            .collect();
        let pools = cfg
            .pools
            .iter()
            .map(|(name, p)| (name.clone(), pool(cfg, name, p)))
            .collect();
        Self {
            backends,
            pools,
            unhealthy_backoff: cfg.defaults.unhealthy_backoff,
        }
    }
}

fn backend(cfg: &Config, name: &str) -> EffectiveBackend {
    let b = &cfg.backends[name];
    let d = &cfg.defaults;
    let preset_matchers = b.preset.map(preset::matchers).unwrap_or_default();
    EffectiveBackend {
        name: name.to_owned(),
        identity: cfg
            .backend_identity(name)
            .expect("name comes from cfg.backends"),
        url: b.url.clone(),
        credential: b.credential.clone(),
        matchers: merge_named(&b.matchers, preset_matchers, &b.disable, |m| &m.name),
        quota_pin: b.quota.clone(),
        connect: b.connect.unwrap_or(d.connect),
        idle: b.idle.unwrap_or(d.idle),
        refetch_floor: b.refetch_floor.unwrap_or(d.refetch_floor),
        first_fetch_wait: b.first_fetch_wait.unwrap_or(d.first_fetch_wait),
    }
}

fn pool(cfg: &Config, name: &str, pool: &Pool) -> EffectivePool {
    let presets: Vec<_> = pool
        .backends
        .iter()
        .filter_map(|b| cfg.backends.get(b)?.preset)
        .collect();
    // Lead Backend wins: keep the first occurrence of each entry name.
    let preset_tools = first_by_name(presets.iter().flat_map(|p| preset::tools(*p)), |(n, _)| n);
    let preset_affinity = first_by_name(presets.iter().flat_map(|p| preset::affinity(*p)), |r| {
        &r.name
    });

    let disabled: HashSet<&str> = pool.disable.iter().map(String::as_str).collect();
    let base: BTreeMap<String, ToolSettings> = preset_tools
        .into_iter()
        .filter(|(n, _)| !disabled.contains(n.as_str()))
        .collect();
    let overrides = pool.tools.iter().map(|(n, top)| {
        let merged = base.get(n).map_or_else(|| top.clone(), |b| overlay(b, top));
        (n.clone(), merged)
    });
    let tools = base.clone().into_iter().chain(overrides).collect();

    EffectivePool {
        name: name.to_owned(),
        backends: pool.backends.clone(),
        routing: pool.routing,
        affinity: merge_named(&pool.affinity, preset_affinity, &pool.disable, |r| &r.name),
        affinity_limits: cfg.defaults.affinity,
        tools,
        default_deadline: cfg.defaults.deadline,
    }
}

/// Field-wise: values set in `top` win over `base`.
fn overlay(base: &ToolSettings, top: &ToolSettings) -> ToolSettings {
    ToolSettings {
        retry_safe: top.retry_safe.or(base.retry_safe),
        idle: top.idle.or(base.idle),
        deadline: top.deadline.or(base.deadline),
    }
}

/// User entries first (in order), then preset entries not replaced or disabled.
fn merge_named<T: Clone>(
    user: &[T],
    preset: Vec<T>,
    disable: &[String],
    name: impl Fn(&T) -> &String,
) -> Vec<T> {
    let taken: HashSet<&String> = user.iter().map(&name).chain(disable).collect();
    let kept: Vec<T> = preset
        .into_iter()
        .filter(|p| !taken.contains(name(p)))
        .collect();
    user.iter().cloned().chain(kept).collect()
}

fn first_by_name<T, K: Eq + Hash + Clone>(
    items: impl Iterator<Item = T>,
    key: impl Fn(&T) -> &K,
) -> Vec<T> {
    let mut seen = HashSet::new();
    items.filter(|i| seen.insert(key(i).clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MatchOutcome;

    fn load(extra: &str) -> Effective {
        let s = format!(
            r#"
version = 1
[backends.keyless]
url = "https://k.example.test/mcp"
preset = "firecrawl"
idle = "90s"
[backends.plain]
url = "https://p.example.test/mcp"
[pools.web]
backends = ["keyless", "plain"]
{extra}
"#
        );
        Effective::from_config(&Config::from_toml_str(&s).unwrap())
    }

    #[test]
    fn backend_settings_fall_back_to_defaults() {
        let e = load("");
        assert_eq!(e.backends["keyless"].idle, Duration::from_secs(90));
        assert_eq!(e.backends["plain"].idle, Duration::from_secs(60));
        assert_eq!(e.backends["plain"].connect, Duration::from_secs(10));
        assert_eq!(e.backends["plain"].matchers.len(), 0);
    }

    #[test]
    fn user_matchers_come_first_and_replace_same_named_preset_entries() {
        let e = load(
            r#"
[[backends.keyless.matchers]]
name = "mine"
when = { http_status = 503 }
outcome = "refused_transient"
[[backends.keyless.matchers]]
name = "firecrawl-keyless-limited"
when = { is_error_prefix = "x" }
outcome = "exhausted"
"#,
        );
        let ms = &e.backends["keyless"].matchers;
        assert_eq!(ms[0].name, "mine");
        assert_eq!(ms[1].name, "firecrawl-keyless-limited");
        assert_eq!(ms[1].outcome, MatchOutcome::Exhausted);
        let count = ms
            .iter()
            .filter(|m| m.name == "firecrawl-keyless-limited")
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn disable_removes_preset_entries() {
        let s = r#"
version = 1
[backends.k]
url = "https://k.example.test/mcp"
preset = "firecrawl"
disable = ["firecrawl-http-402"]
[pools.web]
backends = ["k"]
disable = ["firecrawl-upload", "firecrawl_crawl"]
"#;
        let e = Effective::from_config(&Config::from_toml_str(s).unwrap());
        assert_ne!(e.backends["k"].matchers.len(), 0);
        assert!(
            e.backends["k"]
                .matchers
                .iter()
                .all(|m| m.name != "firecrawl-http-402")
        );
        assert_eq!(e.pools["web"].affinity.len(), 0);
        assert_eq!(
            e.pools["web"].tool("firecrawl_crawl").deadline,
            Duration::from_secs(300)
        );
    }

    #[test]
    fn pool_tools_overlay_preset_tools_field_by_field() {
        let e = load("[pools.web.tools.firecrawl_crawl]\nidle = \"5m\"\n");
        let crawl = e.pools["web"].tool("firecrawl_crawl");
        assert!(!crawl.retry_safe);
        assert_eq!(crawl.idle, Some(Duration::from_secs(300)));
        assert_eq!(crawl.deadline, Duration::from_secs(30 * 60));
        let scrape = e.pools["web"].tool("firecrawl_scrape");
        assert!(scrape.retry_safe);
        assert_eq!(scrape.deadline, Duration::from_secs(300));
    }

    #[test]
    fn unknown_tools_are_not_retry_safe_and_use_default_deadline() {
        let t = load("").pools["web"].tool("mystery");
        assert!(!t.retry_safe);
        assert_eq!(t.idle, None);
        assert_eq!(t.deadline, Duration::from_secs(300));
    }

    #[test]
    fn preset_affinity_rules_reach_the_pool() {
        let e = load("");
        assert_eq!(e.pools["web"].affinity.len(), 1);
        assert_eq!(e.pools["web"].affinity[0].name, "firecrawl-upload");
    }
}
