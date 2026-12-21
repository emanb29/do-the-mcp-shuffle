//! The per-user state file: Exhausted marks, learned Reset brackets and
//! last-known tool lists, keyed by Backend identity.
//!
//! - Location: `$XDG_STATE_HOME/shuffle/state.json`, else `~/.local/state/shuffle/`.
//! - Writes are atomic (temp file, then rename). Several daemons may share the
//!   file: each save merges with what is on disk, and per Backend the newer
//!   record wins. A write that races another loses to the last writer.
//! - A corrupt file is reported to the caller, which logs it and starts empty.
//!   That is safe: Quota detection is reactive (ADR-0002).
//! - Unhealthy and Affinity state are never persisted.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shuffle_reset::Bracket;

use crate::config::{BackendIdentity, SecretSource};
use crate::dispatch::QuotaRecord;
use crate::health::ExhaustedMark;

const FORMAT_VERSION: u32 = 1;
/// Records untouched for this long belong to Backends no longer configured.
const PRUNE_AFTER: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateDoc {
    pub version: u32,
    #[serde(default)]
    pub backends: Vec<BackendRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackendRecord {
    pub identity: BackendIdentity,
    pub updated_at: Timestamp,
    #[serde(default)]
    pub exhausted: Option<ExhaustedMark>,
    #[serde(default)]
    pub brackets: Vec<Bracket>,
    #[serde(default)]
    pub tools: Option<Vec<Value>>,
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("cannot read or write state file {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("state file {path} is corrupt: {source}")]
    Corrupt {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("state file {path} has unsupported version {version}")]
    Version { path: PathBuf, version: u32 },
}

impl Default for StateDoc {
    fn default() -> Self {
        Self {
            version: FORMAT_VERSION,
            backends: Vec::new(),
        }
    }
}

impl StateDoc {
    pub fn record(&self, id: &BackendIdentity) -> Option<&BackendRecord> {
        self.backends.iter().find(|r| &r.identity == id)
    }

    /// Quota records for the dispatcher.
    pub fn quota_records(&self) -> Vec<QuotaRecord> {
        self.backends
            .iter()
            .map(|r| QuotaRecord {
                identity: r.identity.clone(),
                exhausted: r.exhausted.clone(),
                brackets: r.brackets.clone(),
            })
            .collect()
    }

    /// Last-known tool lists for the catalog.
    pub fn tool_lists(&self) -> HashMap<BackendIdentity, Vec<Value>> {
        self.backends
            .iter()
            .filter_map(|r| Some((r.identity.clone(), r.tools.clone()?)))
            .collect()
    }

    /// This daemon's view: one record per Backend it knows about. A record's
    /// `updated_at` moves to `now` only if its content differs from `previous`.
    pub fn from_live(
        quota: Vec<QuotaRecord>,
        tools: HashMap<BackendIdentity, Vec<Value>>,
        previous: &StateDoc,
        now: Timestamp,
    ) -> Self {
        let mut quota: HashMap<_, _> = quota.into_iter().map(|q| (q.identity.clone(), q)).collect();
        let mut tools = tools;
        let ids: Vec<BackendIdentity> = quota
            .keys()
            .chain(tools.keys())
            .cloned()
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let backends = ids
            .into_iter()
            .map(|id| {
                let q = quota.remove(&id);
                let candidate = BackendRecord {
                    identity: id.clone(),
                    updated_at: now,
                    exhausted: q.as_ref().and_then(|q| q.exhausted.clone()),
                    brackets: q.map(|q| q.brackets).unwrap_or_default(),
                    tools: tools.remove(&id),
                };
                match previous.record(&id) {
                    Some(old) if same_content(old, &candidate) => old.clone(),
                    _ => candidate,
                }
            })
            .collect();
        Self {
            version: FORMAT_VERSION,
            backends,
        }
    }

    /// Per Backend, the newer record wins; records only one side has are kept.
    /// Records older than the prune horizon are dropped.
    #[must_use]
    pub fn merge(self, other: StateDoc, now: Timestamp) -> Self {
        let mut by_id: HashMap<BackendIdentity, BackendRecord> = HashMap::new();
        for r in self.backends.into_iter().chain(other.backends) {
            match by_id.get(&r.identity) {
                Some(existing) if existing.updated_at >= r.updated_at => {}
                _ => {
                    by_id.insert(r.identity.clone(), r);
                }
            }
        }
        let horizon = jiff::SignedDuration::try_from(PRUNE_AFTER)
            .ok()
            .and_then(|d| now.checked_sub(d).ok())
            .unwrap_or(Timestamp::MIN);
        let mut backends: Vec<_> = by_id
            .into_values()
            .filter(|r| r.updated_at >= horizon)
            .collect();
        backends.sort_by(|a, b| a.identity.name.cmp(&b.identity.name));
        Self {
            version: FORMAT_VERSION,
            backends,
        }
    }
}

fn same_content(a: &BackendRecord, b: &BackendRecord) -> bool {
    a.exhausted == b.exhausted && a.brackets == b.brackets && a.tools == b.tools
}

/// `$XDG_STATE_HOME/shuffle/state.json`, falling back to `~/.local/state`.
pub fn default_path(src: &dyn SecretSource) -> Option<PathBuf> {
    let base = src
        .env("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            src.env("HOME")
                .map(|h| PathBuf::from(h).join(".local").join("state"))
        })?;
    Some(base.join("shuffle").join("state.json"))
}

/// Reads the state file. A missing file is an empty document.
///
/// # Errors
/// I/O failure other than "not found", corrupt JSON, or an unknown version.
pub fn load(path: &Path) -> Result<StateDoc, StateError> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(StateDoc::default()),
        Err(source) => {
            return Err(StateError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    let doc: StateDoc = serde_json::from_str(&text).map_err(|source| StateError::Corrupt {
        path: path.to_owned(),
        source,
    })?;
    if doc.version != FORMAT_VERSION {
        return Err(StateError::Version {
            path: path.to_owned(),
            version: doc.version,
        });
    }
    Ok(doc)
}

/// Merges `mine` with what is on disk and writes the result atomically.
/// An unreadable or corrupt file on disk is overwritten.
///
/// # Errors
/// The directory or file cannot be written.
pub fn save_merged(path: &Path, mine: StateDoc, now: Timestamp) -> Result<StateDoc, StateError> {
    let on_disk = load(path).unwrap_or_default();
    let merged = mine.merge(on_disk, now);
    write_atomic(path, &merged)?;
    Ok(merged)
}

fn write_atomic(path: &Path, doc: &StateDoc) -> Result<(), StateError> {
    let io_err = |source| StateError::Io {
        path: path.to_owned(),
        source,
    };
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(io_err)?;
    let json = serde_json::to_vec_pretty(doc).map_err(|e| io_err(io::Error::other(e)))?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .map_or_else(|| "state".into(), |n| n.to_string_lossy()),
        std::process::id()
    ));
    let mut f = fs::File::create(&tmp).map_err(io_err)?;
    f.write_all(&json).map_err(io_err)?;
    f.sync_all().map_err(io_err)?;
    fs::rename(&tmp, path).map_err(io_err)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::health::{ResetPrediction, ResetSource};

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn id(name: &str) -> BackendIdentity {
        BackendIdentity {
            name: name.into(),
            url: format!("https://{name}.example.test/mcp"),
            credential: None,
        }
    }

    fn mark(at: &str) -> ExhaustedMark {
        ExhaustedMark {
            reset: ResetPrediction {
                at: ts(at),
                source: ResetSource::Guessed,
            },
            last_refusal: ts("2026-01-01T00:00:00Z"),
            message: "limit".into(),
        }
    }

    fn record(name: &str, updated: &str, reset: &str) -> BackendRecord {
        BackendRecord {
            identity: id(name),
            updated_at: ts(updated),
            exhausted: Some(mark(reset)),
            brackets: vec![],
            tools: None,
        }
    }

    #[test]
    fn merge_keeps_the_newer_record_per_backend_and_both_sides_extras() {
        let now = ts("2026-01-02T00:00:00Z");
        let mine = StateDoc {
            version: 1,
            backends: vec![
                record("a", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z"),
                record("b", "2026-01-01T08:00:00Z", "2026-01-01T09:00:00Z"),
            ],
        };
        let disk = StateDoc {
            version: 1,
            backends: vec![
                record("b", "2026-01-01T09:00:00Z", "2026-01-01T12:00:00Z"),
                record("c", "2026-01-01T07:00:00Z", "2026-01-01T08:00:00Z"),
            ],
        };
        let merged = mine.merge(disk, now);
        let resets: Vec<_> = merged
            .backends
            .iter()
            .map(|r| {
                (
                    r.identity.name.as_str(),
                    r.exhausted.as_ref().unwrap().reset.at,
                )
            })
            .collect();
        assert_eq!(
            resets,
            [
                ("a", ts("2026-01-01T11:00:00Z")),
                ("b", ts("2026-01-01T12:00:00Z")),
                ("c", ts("2026-01-01T08:00:00Z")),
            ]
        );
    }

    #[test]
    fn merge_prunes_records_untouched_for_a_month() {
        let stale = StateDoc {
            version: 1,
            backends: vec![record(
                "old",
                "2025-01-01T00:00:00Z",
                "2025-01-01T01:00:00Z",
            )],
        };
        let merged = StateDoc::default().merge(stale, ts("2026-01-01T00:00:00Z"));
        assert_eq!(merged.backends.len(), 0);
    }

    #[test]
    fn from_live_keeps_timestamps_of_unchanged_records() {
        let previous = StateDoc {
            version: 1,
            backends: vec![record("a", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z")],
        };
        let quota = vec![
            QuotaRecord {
                identity: id("a"),
                exhausted: Some(mark("2026-01-01T11:00:00Z")),
                brackets: vec![],
            },
            QuotaRecord {
                identity: id("b"),
                exhausted: Some(mark("2026-01-01T12:00:00Z")),
                brackets: vec![],
            },
        ];
        let now = ts("2026-01-01T10:30:00Z");
        let doc = StateDoc::from_live(quota, HashMap::new(), &previous, now);
        assert_eq!(
            doc.record(&id("a")).unwrap().updated_at,
            ts("2026-01-01T10:00:00Z")
        );
        assert_eq!(doc.record(&id("b")).unwrap().updated_at, now);
    }

    #[test]
    fn save_and_load_round_trip_and_merge_with_disk() {
        let dir = std::env::temp_dir().join(format!("shuffle-state-test-{}", std::process::id()));
        let path = dir.join("nested").join("state.json");
        let now = ts("2026-01-01T12:00:00Z");
        let first = StateDoc {
            version: 1,
            backends: vec![BackendRecord {
                tools: Some(vec![json!({ "name": "x" })]),
                ..record("a", "2026-01-01T10:00:00Z", "2026-01-01T11:00:00Z")
            }],
        };
        save_merged(&path, first.clone(), now).unwrap();
        let second = StateDoc {
            version: 1,
            backends: vec![record("b", "2026-01-01T11:00:00Z", "2026-01-01T13:00:00Z")],
        };
        let merged = save_merged(&path, second, now).unwrap();

        let loaded = load(&path).unwrap();
        assert_eq!(loaded, merged);
        assert_eq!(loaded.backends.len(), 2);
        assert_eq!(loaded.tool_lists().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_file_is_empty_and_corrupt_file_is_an_error() {
        let dir = std::env::temp_dir().join(format!("shuffle-state-bad-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(load(&dir.join("absent.json")).unwrap(), StateDoc::default());
        let bad = dir.join("bad.json");
        fs::write(&bad, "{not json").unwrap();
        assert!(matches!(load(&bad), Err(StateError::Corrupt { .. })));
        fs::remove_dir_all(&dir).unwrap();
    }
}
