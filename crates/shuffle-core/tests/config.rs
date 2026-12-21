use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use shuffle_core::config::{
    Config, ConfigError, Credential, MatchOutcome, SecretSource, check_secrets, resolve_secret,
};

const MINIMAL: &str = r#"
version = 1
[backends.keyless]
url = "https://mcp.example.test/mcp"
[pools.web]
backends = ["keyless"]
"#;

fn parse(s: &str) -> Result<Config, ConfigError> {
    Config::from_toml_str(s)
}

fn issues(s: &str) -> Vec<String> {
    match parse(s) {
        Err(ConfigError::Invalid(issues)) => issues,
        other => panic!("expected validation issues, got {other:?}"),
    }
}

fn assert_issue(s: &str, needle: &str) {
    let found = issues(s);
    assert!(
        found.iter().any(|i| i.contains(needle)),
        "no issue containing {needle:?} in {found:?}"
    );
}

#[test]
fn example_config_parses() {
    let cfg = parse(include_str!("../../../examples/config.toml")).expect("example is valid");

    assert_eq!(cfg.pools["web"].backends, ["keyless", "keyed"]);
    assert_eq!(cfg.defaults.connect, Duration::from_secs(10));
    assert_eq!(
        cfg.backends["keyed"].credential,
        Some(Credential::File(PathBuf::from(
            "~/.config/shuffle/firecrawl.key"
        )))
    );
    let matcher = &cfg.backends["keyless"].matchers[0];
    assert_eq!(matcher.outcome, MatchOutcome::Exhausted);
    let crawl = &cfg.pools["web"].tools["firecrawl_crawl"];
    assert_eq!(crawl.retry_safe, Some(false));
    assert_eq!(crawl.deadline, Some(Duration::from_secs(30 * 60)));
    assert_eq!(cfg.pools["web"].affinity[0].carry[0].argument, "/uploadRef");
    assert_eq!(cfg.listeners.http.as_ref().unwrap().path, "/mcp");
    assert_eq!(
        cfg.listeners.http.as_ref().unwrap().allowed_hosts,
        ["localhost", "127.0.0.1", "::1"]
    );
}

#[test]
fn minimal_config_gets_documented_defaults() {
    let cfg = parse(MINIMAL).unwrap();

    assert_eq!(cfg.daemon.idle_exit, Duration::from_secs(30 * 60));
    assert_eq!(cfg.defaults.connect, Duration::from_secs(10));
    assert_eq!(cfg.defaults.idle, Duration::from_secs(60));
    assert_eq!(cfg.defaults.deadline, Duration::from_secs(5 * 60));
    assert_eq!(cfg.defaults.unhealthy_backoff.base, Duration::from_secs(30));
    assert_eq!(
        cfg.defaults.unhealthy_backoff.cap,
        Duration::from_secs(5 * 60)
    );
    assert_eq!(cfg.defaults.refetch_floor, Duration::from_secs(60));
    assert_eq!(cfg.defaults.first_fetch_wait, Duration::from_secs(3));
    assert_eq!(cfg.defaults.affinity.ttl, Duration::from_secs(4 * 3600));
    assert_eq!(cfg.defaults.affinity.max_entries, 10_000);
    assert!(cfg.listeners.http.is_none());
    assert_eq!(cfg.local_pool(), "web");
}

#[test]
fn wrong_version_is_rejected() {
    assert_issue(&MINIMAL.replace("version = 1", "version = 2"), "version");
}

#[test]
fn missing_version_is_a_parse_error() {
    let s = MINIMAL.replace("version = 1", "");
    assert!(matches!(parse(&s), Err(ConfigError::Parse(_))));
}

#[test]
fn unknown_key_is_a_parse_error() {
    let s = MINIMAL.replace("[pools.web]", "[pools.web]\nbakends = []");
    assert!(matches!(parse(&s), Err(ConfigError::Parse(_))));
}

#[test]
fn pool_with_unknown_backend_is_rejected() {
    assert_issue(
        &MINIMAL.replace(r#"["keyless"]"#, r#"["keyless", "nope"]"#),
        "unknown Backend \"nope\"",
    );
}

#[test]
fn pool_with_duplicate_backend_is_rejected() {
    assert_issue(
        &MINIMAL.replace(r#"["keyless"]"#, r#"["keyless", "keyless"]"#),
        "more than once",
    );
}

#[test]
fn empty_pool_is_rejected() {
    assert_issue(&MINIMAL.replace(r#"["keyless"]"#, "[]"), "no Backends");
}

#[test]
fn config_without_pools_is_rejected() {
    let s = r#"
version = 1
[backends.keyless]
url = "https://mcp.example.test/mcp"
"#;
    assert_issue(s, "at least one Pool");
}

#[test]
fn non_http_url_is_rejected() {
    assert_issue(
        &MINIMAL.replace("https://mcp.example.test/mcp", "ftp://x"),
        "url",
    );
}

#[test]
fn listener_pool_required_when_several_pools() {
    let s = format!("{MINIMAL}\n[pools.other]\nbackends = [\"keyless\"]\n");
    assert_issue(&s, "listeners.local");
}

#[test]
fn listener_with_unknown_pool_is_rejected() {
    let s = format!("{MINIMAL}\n[listeners.local]\npool = \"nope\"\n");
    assert_issue(&s, "unknown Pool \"nope\"");
}

#[test]
fn http_path_must_be_absolute() {
    let s = format!("{MINIMAL}\n[listeners.http]\nbind = \"127.0.0.1:1\"\npath = \"mcp\"\n");
    assert_issue(&s, "path");
}

#[test]
fn quota_pin_needs_exactly_one_of_daily_at_or_cooldown() {
    let both = MINIMAL.replace(
        "[pools.web]",
        "quota = { daily_at = \"00:00\", tz = \"UTC\", cooldown = \"1h\" }\n[pools.web]",
    );
    assert_issue(&both, "exactly one");
    let neither = MINIMAL.replace("[pools.web]", "quota = {}\n[pools.web]");
    assert_issue(&neither, "exactly one");
}

#[test]
fn quota_tz_must_be_known_and_needs_daily_at() {
    let bad_tz = MINIMAL.replace(
        "[pools.web]",
        "quota = { daily_at = \"00:00\", tz = \"Mars/Olympus\" }\n[pools.web]",
    );
    assert_issue(&bad_tz, "Mars/Olympus");
    let tz_only = MINIMAL.replace(
        "[pools.web]",
        "quota = { cooldown = \"1h\", tz = \"UTC\" }\n[pools.web]",
    );
    assert_issue(&tz_only, "tz");
}

#[test]
fn valid_quota_pins_parse() {
    let daily = MINIMAL.replace(
        "[pools.web]",
        "quota = { daily_at = \"07:30\", tz = \"America/New_York\" }\n[pools.web]",
    );
    let cfg = parse(&daily).unwrap();
    let pin = cfg.backends["keyless"].quota.as_ref().unwrap();
    assert_eq!(pin.daily_at, Some(jiff::civil::time(7, 30, 0, 0)));
}

#[test]
fn duplicate_matcher_names_are_rejected() {
    let m = "[[backends.keyless.matchers]]\nname = \"a\"\nwhen = { http_status = 402 }\noutcome = \"exhausted\"\n";
    let s = format!("{MINIMAL}\n{m}{m}");
    assert_issue(&s, "matcher \"a\"");
}

#[test]
fn affinity_rule_needs_a_result_location() {
    let s = format!(
        "{MINIMAL}\n[[pools.web.affinity]]\nname = \"r\"\nmint = {{ tool = \"t\" }}\ncarry = [{{ tool = \"t\", argument = \"/id\" }}]\n"
    );
    assert_issue(&s, "result");
}

#[test]
fn affinity_rule_rejects_bad_pointer_and_regex() {
    let s = format!(
        "{MINIMAL}\n[[pools.web.affinity]]\nname = \"r\"\nmint = {{ tool = \"t\", result = \"id\", result_regex = \"(\" }}\ncarry = [{{ tool = \"t\", argument = \"id\" }}]\n"
    );
    let found = issues(&s);
    assert!(
        found.iter().any(|i| i.contains("JSON Pointer")),
        "{found:?}"
    );
    assert!(found.iter().any(|i| i.contains("regex")), "{found:?}");
}

#[test]
fn backoff_base_must_not_exceed_cap() {
    let s =
        format!("{MINIMAL}\n[defaults]\nunhealthy_backoff = {{ base = \"10m\", cap = \"1m\" }}\n");
    assert_issue(&s, "unhealthy_backoff");
}

#[test]
fn validation_reports_every_issue_at_once() {
    let s = MINIMAL
        .replace("version = 1", "version = 9")
        .replace(r#"["keyless"]"#, r#"["nope"]"#);
    assert!(issues(&s).len() >= 2);
}

#[test]
fn only_listener_changes_require_restart() {
    let old = parse(MINIMAL).unwrap();
    let backend_edit = parse(&MINIMAL.replace("example.test", "example2.test")).unwrap();
    assert!(!old.restart_required(&backend_edit));

    let listener_edit = parse(&format!(
        "{MINIMAL}\n[listeners.http]\nbind = \"127.0.0.1:1\"\n"
    ))
    .unwrap();
    assert!(old.restart_required(&listener_edit));
}

#[test]
fn backend_identity_tracks_url_and_credential_only() {
    let base = parse(MINIMAL).unwrap();
    let id = base.backend_identity("keyless").unwrap();

    let preset_edit =
        parse(&MINIMAL.replace("[pools.web]", "preset = \"firecrawl\"\n[pools.web]")).unwrap();
    assert_eq!(preset_edit.backend_identity("keyless").unwrap(), id);

    let cred_edit =
        parse(&MINIMAL.replace("[pools.web]", "credential = { env = \"K\" }\n[pools.web]"))
            .unwrap();
    assert_ne!(cred_edit.backend_identity("keyless").unwrap(), id);
    assert!(base.backend_identity("nope").is_none());
}

#[derive(Default)]
struct FakeSecrets {
    env: HashMap<String, String>,
    files: HashMap<PathBuf, String>,
}

impl SecretSource for FakeSecrets {
    fn env(&self, name: &str) -> Option<String> {
        self.env.get(name).cloned()
    }
    fn read_file(&self, path: &Path) -> io::Result<String> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }
}

#[test]
fn secrets_resolve_from_env_and_file_with_home_expansion() {
    let src = FakeSecrets {
        env: HashMap::from([
            ("K".into(), "env-key".into()),
            ("HOME".into(), "/home/u".into()),
        ]),
        files: HashMap::from([(PathBuf::from("/home/u/k"), "file-key\n".into())]),
    };
    assert_eq!(
        resolve_secret(&Credential::Env("K".into()), &src).unwrap(),
        "env-key"
    );
    assert_eq!(
        resolve_secret(&Credential::File("~/k".into()), &src).unwrap(),
        "file-key"
    );
}

#[test]
fn unresolvable_or_empty_secrets_are_errors() {
    let src = FakeSecrets {
        files: HashMap::from([(PathBuf::from("/empty"), "  \n".into())]),
        ..FakeSecrets::default()
    };
    assert!(resolve_secret(&Credential::Env("MISSING".into()), &src).is_err());
    assert!(resolve_secret(&Credential::File("/absent".into()), &src).is_err());
    assert!(resolve_secret(&Credential::File("/empty".into()), &src).is_err());
}

#[test]
fn check_secrets_names_the_backend() {
    let cfg = parse(&MINIMAL.replace(
        "[pools.web]",
        "credential = { env = \"MISSING\" }\n[pools.web]",
    ))
    .unwrap();
    let found = check_secrets(&cfg, &FakeSecrets::default());
    assert_eq!(found.len(), 1);
    assert!(
        found[0].contains("keyless") && found[0].contains("MISSING"),
        "{found:?}"
    );
}

#[test]
fn default_path_prefers_xdg_then_home() {
    use shuffle_core::config::default_path;
    let xdg = FakeSecrets {
        env: HashMap::from([
            ("XDG_CONFIG_HOME".into(), "/x".into()),
            ("HOME".into(), "/h".into()),
        ]),
        ..FakeSecrets::default()
    };
    assert_eq!(
        default_path(&xdg),
        Some(PathBuf::from("/x/shuffle/config.toml"))
    );
    let home = FakeSecrets {
        env: HashMap::from([("HOME".into(), "/h".into())]),
        ..FakeSecrets::default()
    };
    assert_eq!(
        default_path(&home),
        Some(PathBuf::from("/h/.config/shuffle/config.toml"))
    );
    assert_eq!(default_path(&FakeSecrets::default()), None);
}
