//! Config hot reload by polling the file. Polling is boring and works the same
//! on every filesystem, including editors that replace files on save.
//!
//! Validation is all-or-nothing: an invalid edit leaves the running config in
//! place. Listener changes are applied only at restart (ADR-0002); everything
//! else applies at once.

use std::path::Path;
use std::time::Duration;

use shuffle_core::config::{Config, SecretSource, check_secrets};

pub const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum Reload {
    /// A valid new config. `restart_pending` means its listener settings differ
    /// from the running ones and wait for a restart.
    Applied {
        config: Box<Config>,
        restart_pending: bool,
    },
    /// The edit was rejected; the running config stays.
    Rejected(String),
}

/// Judges an edited config against the running one.
pub fn evaluate(running: &Config, text: &str, secrets: &dyn SecretSource) -> Reload {
    let config = match Config::from_toml_str(text) {
        Ok(c) => c,
        Err(e) => return Reload::Rejected(e.to_string()),
    };
    let missing = check_secrets(&config, secrets);
    if !missing.is_empty() {
        return Reload::Rejected(format!(
            "config is invalid:\n  - {}",
            missing.join("\n  - ")
        ));
    }
    Reload::Applied {
        restart_pending: running.restart_required(&config),
        config: Box::new(config),
    }
}

/// Polls `path` and calls `on_change` with each new file content that differs
/// from the last one seen. Runs until the task is dropped.
pub async fn watch_text(path: &Path, mut last: String, mut on_change: impl FnMut(&str)) {
    let mut tick = tokio::time::interval(POLL_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        match tokio::fs::read_to_string(path).await {
            Ok(text) if text != last => {
                on_change(&text);
                last = text;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(path = %path.display(), error = %e, "cannot read config"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    struct NoSecrets;

    impl SecretSource for NoSecrets {
        fn env(&self, _: &str) -> Option<String> {
            None
        }
        fn read_file(&self, _: &Path) -> io::Result<String> {
            Err(io::ErrorKind::NotFound.into())
        }
    }

    const BASE: &str = r#"
version = 1
[backends.a]
url = "https://a.example.test/mcp"
[pools.web]
backends = ["a"]
"#;

    fn running() -> Config {
        Config::from_toml_str(BASE).unwrap()
    }

    #[test]
    fn backend_edits_apply_without_restart() {
        let edited = BASE.replace("a.example.test", "a2.example.test");
        assert!(matches!(
            evaluate(&running(), &edited, &NoSecrets),
            Reload::Applied {
                restart_pending: false,
                ..
            }
        ));
    }

    #[test]
    fn listener_edits_wait_for_restart() {
        let edited = format!("{BASE}\n[listeners.http]\nbind = \"127.0.0.1:9\"\n");
        assert!(matches!(
            evaluate(&running(), &edited, &NoSecrets),
            Reload::Applied {
                restart_pending: true,
                ..
            }
        ));
    }

    #[test]
    fn invalid_edits_and_missing_secrets_are_rejected() {
        assert!(matches!(
            evaluate(&running(), "version = 1\n[pools.x]\n", &NoSecrets),
            Reload::Rejected(_)
        ));
        let edited = BASE.replace(
            "[pools.web]",
            "credential = { env = \"NOPE\" }\n[pools.web]",
        );
        let Reload::Rejected(why) = evaluate(&running(), &edited, &NoSecrets) else {
            panic!("expected rejection")
        };
        assert!(why.contains("NOPE"));
    }

    #[tokio::test(start_paused = true)]
    async fn watcher_reports_only_real_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "one").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn({
            let path = path.clone();
            async move { watch_text(&path, "one".into(), |t| tx.send(t.to_owned()).unwrap()).await }
        });

        tokio::time::sleep(POLL_INTERVAL * 2).await;
        assert!(rx.try_recv().is_err());
        std::fs::write(&path, "two").unwrap();
        tokio::time::sleep(POLL_INTERVAL * 2).await;
        assert_eq!(rx.try_recv().unwrap(), "two");
        task.abort();
    }
}
