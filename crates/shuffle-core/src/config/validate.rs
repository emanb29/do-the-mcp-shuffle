//! Rules a parsed config must satisfy beyond its shape. Every issue is collected,
//! so one load reports everything wrong at once.

use std::collections::HashSet;

use super::schema::{AffinityRule, Backend, Config, QuotaPin};

const SUPPORTED_VERSION: u32 = 1;

pub(super) fn validate(cfg: &Config) -> Vec<String> {
    let mut issues = Vec::new();
    if cfg.version != SUPPORTED_VERSION {
        issues.push(format!(
            "version {} is not supported; expected {SUPPORTED_VERSION}",
            cfg.version
        ));
    }
    let backoff = cfg.defaults.unhealthy_backoff;
    if backoff.base > backoff.cap {
        issues.push("defaults.unhealthy_backoff: base must not exceed cap".to_owned());
    }
    for (name, backend) in &cfg.backends {
        check_backend(name, backend, &mut issues);
    }
    check_pools(cfg, &mut issues);
    check_listeners(cfg, &mut issues);
    issues
}

fn check_backend(name: &str, backend: &Backend, issues: &mut Vec<String>) {
    if !(backend.url.starts_with("https://") || backend.url.starts_with("http://")) {
        issues.push(format!(
            "backends.{name}.url must be an http:// or https:// URL"
        ));
    }
    if let Some(pin) = &backend.quota {
        check_quota_pin(name, pin, issues);
    }
    for dup in duplicates(backend.matchers.iter().map(|m| m.name.as_str())) {
        issues.push(format!(
            "backends.{name}: matcher \"{dup}\" is defined more than once"
        ));
    }
}

fn check_quota_pin(name: &str, pin: &QuotaPin, issues: &mut Vec<String>) {
    if pin.daily_at.is_some() == pin.cooldown.is_some() {
        issues.push(format!(
            "backends.{name}.quota: set exactly one of daily_at or cooldown"
        ));
    }
    let Some(tz) = &pin.tz else { return };
    if pin.daily_at.is_none() {
        issues.push(format!(
            "backends.{name}.quota: tz only applies to daily_at"
        ));
    }
    if jiff::tz::TimeZone::get(tz).is_err() {
        issues.push(format!("backends.{name}.quota: unknown time zone \"{tz}\""));
    }
}

fn check_pools(cfg: &Config, issues: &mut Vec<String>) {
    if cfg.pools.is_empty() {
        issues.push("config must define at least one Pool".to_owned());
    }
    for (name, pool) in &cfg.pools {
        if pool.backends.is_empty() {
            issues.push(format!("pools.{name} has no Backends"));
        }
        for backend in &pool.backends {
            if !cfg.backends.contains_key(backend) {
                issues.push(format!(
                    "pools.{name} references unknown Backend \"{backend}\""
                ));
            }
        }
        for dup in duplicates(pool.backends.iter().map(String::as_str)) {
            issues.push(format!(
                "pools.{name} lists Backend \"{dup}\" more than once"
            ));
        }
        for dup in duplicates(pool.affinity.iter().map(|r| r.name.as_str())) {
            issues.push(format!(
                "pools.{name}: affinity rule \"{dup}\" is defined more than once"
            ));
        }
        for rule in &pool.affinity {
            check_affinity_rule(name, rule, issues);
        }
    }
}

fn check_affinity_rule(pool: &str, rule: &AffinityRule, issues: &mut Vec<String>) {
    let at = format!("pools.{pool}.affinity \"{}\"", rule.name);
    let mint = &rule.mint;
    if mint.result.is_none() && mint.result_regex.is_none() {
        issues.push(format!("{at}: mint needs result or result_regex"));
    }
    let pointers = [mint.result.as_deref(), mint.expires_at.as_deref()]
        .into_iter()
        .flatten()
        .chain(rule.carry.iter().map(|c| c.argument.as_str()));
    for pointer in pointers {
        if !is_json_pointer(pointer) {
            issues.push(format!(
                "{at}: \"{pointer}\" is not a JSON Pointer (must be empty or start with '/')"
            ));
        }
    }
    if let Some(re) = &mint.result_regex
        && let Err(e) = regex::Regex::new(re)
    {
        issues.push(format!("{at}: invalid result_regex: {e}"));
    }
    if rule.carry.is_empty() {
        issues.push(format!("{at}: carry must name at least one argument"));
    }
}

fn check_listeners(cfg: &Config, issues: &mut Vec<String>) {
    check_listener_pool(
        cfg,
        "listeners.local",
        cfg.listeners.local.pool.as_deref(),
        issues,
    );
    if let Some(http) = &cfg.listeners.http {
        check_listener_pool(cfg, "listeners.http", http.pool.as_deref(), issues);
        if !http.path.starts_with('/') {
            issues.push("listeners.http.path must start with '/'".to_owned());
        }
    }
}

fn check_listener_pool(cfg: &Config, at: &str, pool: Option<&str>, issues: &mut Vec<String>) {
    match pool {
        Some(p) if !cfg.pools.contains_key(p) => {
            issues.push(format!("{at} references unknown Pool \"{p}\""));
        }
        None if cfg.pools.len() > 1 => {
            issues.push(format!(
                "{at}.pool must be set when more than one Pool is defined"
            ));
        }
        _ => {}
    }
}

/// RFC 6901: the empty string, or a sequence of `/`-prefixed reference tokens.
fn is_json_pointer(s: &str) -> bool {
    s.is_empty() || s.starts_with('/')
}

fn duplicates<'a>(names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    let mut reported = HashSet::new();
    names
        .filter(|n| !seen.insert(*n) && reported.insert(*n))
        .collect()
}
