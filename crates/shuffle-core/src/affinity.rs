//! Affinity: binds a Backend Session ID to the Backend that issued it, so a
//! follow-up call carrying the ID goes back to that Backend.
//!
//! In memory only, bounded by an LRU cap and a TTL. Losing it is safe: an unknown
//! ID just gets normal routing.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use jiff::Timestamp;
use serde_json::Value;

use crate::call::{ToolCall, ToolResult};
use crate::config::{AffinityRule, BackendIdentity};
use crate::health::add;

#[derive(Debug, Clone)]
struct Entry {
    backend: BackendIdentity,
    expires: Timestamp,
    seq: u64,
}

/// One Pool's table of Backend Session ID → issuing Backend.
#[derive(Debug, Clone)]
pub struct AffinityTable {
    entries: HashMap<String, Entry>,
    by_age: BTreeMap<u64, String>,
    next_seq: u64,
    cap: usize,
}

impl AffinityTable {
    pub fn new(cap: usize) -> Self {
        Self {
            entries: HashMap::new(),
            by_age: BTreeMap::new(),
            next_seq: 0,
            cap: cap.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn bind(&mut self, id: String, backend: BackendIdentity, expires: Timestamp) {
        self.remove(&id);
        let seq = self.bump();
        self.by_age.insert(seq, id.clone());
        self.entries.insert(
            id,
            Entry {
                backend,
                expires,
                seq,
            },
        );
        while self.entries.len() > self.cap {
            let Some((_, oldest)) = self.by_age.pop_first() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    /// The issuing Backend, if the ID is known and unexpired. Refreshes recency.
    ///
    /// Keyed by identity, not name: if a reload points the name at a different
    /// endpoint or credential, the caller sees the mismatch and never forwards
    /// the ID to a Backend that did not mint it.
    pub fn lookup(&mut self, id: &str, now: Timestamp) -> Option<BackendIdentity> {
        let entry = self.entries.get(id)?;
        if entry.expires <= now {
            self.remove(id);
            return None;
        }
        let (old_seq, backend) = (entry.seq, entry.backend.clone());
        let seq = self.bump();
        self.by_age.remove(&old_seq);
        self.by_age.insert(seq, id.to_owned());
        if let Some(e) = self.entries.get_mut(id) {
            e.seq = seq;
        }
        Some(backend)
    }

    fn remove(&mut self, id: &str) {
        if let Some(e) = self.entries.remove(id) {
            self.by_age.remove(&e.seq);
        }
    }

    fn bump(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }
}

/// IDs minted by a successful result of `tool`, with their expiry.
pub fn minted_ids(
    rules: &[AffinityRule],
    tool: &str,
    result: &ToolResult,
    now: Timestamp,
    default_ttl: Duration,
) -> Vec<(String, Timestamp)> {
    rules
        .iter()
        .filter(|r| r.mint.tool == tool)
        .filter_map(|r| {
            let id = r
                .mint
                .result
                .as_deref()
                .and_then(|p| result.json().pointer(p))
                .and_then(value_as_id)
                .or_else(|| regex_id(r.mint.result_regex.as_deref()?, &result.text()))?;
            let expires = r
                .mint
                .expires_at
                .as_deref()
                .and_then(|p| result.json().pointer(p)?.as_str()?.parse().ok())
                .unwrap_or_else(|| add(now, default_ttl));
            Some((id, expires))
        })
        .collect()
}

/// The first Backend Session ID this call carries back, if any rule applies.
pub fn carried_id(rules: &[AffinityRule], call: &ToolCall) -> Option<String> {
    if !rules
        .iter()
        .flat_map(|r| &r.carry)
        .any(|c| c.tool == call.name)
    {
        return None;
    }
    let args = call.arguments_value();
    rules
        .iter()
        .flat_map(|r| &r.carry)
        .filter(|c| c.tool == call.name)
        .find_map(|c| args.pointer(&c.argument).and_then(value_as_id))
}

fn value_as_id(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn regex_id(pattern: &str, text: &str) -> Option<String> {
    let re = regex::Regex::new(pattern).ok()?;
    let caps = re.captures(text)?;
    Some(caps.get(1)?.as_str().to_owned())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::{Carry, Mint};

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

    fn rule() -> AffinityRule {
        AffinityRule {
            name: "r".into(),
            mint: Mint {
                tool: "parse".into(),
                result: Some("/structuredContent/ref".into()),
                result_regex: Some(r"ref=(\w+)".into()),
                expires_at: Some("/structuredContent/expiresAt".into()),
            },
            carry: vec![Carry {
                tool: "parse".into(),
                argument: "/ref".into(),
            }],
        }
    }

    #[test]
    fn mints_from_pointer_with_expiry() {
        let r = ToolResult::new(json!({
            "content": [],
            "structuredContent": { "ref": "abc", "expiresAt": "2026-01-01T02:00:00Z" }
        }));
        let now = ts("2026-01-01T00:00:00Z");
        let got = minted_ids(&[rule()], "parse", &r, now, Duration::from_secs(60));
        assert_eq!(got, [("abc".to_owned(), ts("2026-01-01T02:00:00Z"))]);
    }

    #[test]
    fn falls_back_to_regex_and_default_ttl() {
        let r = ToolResult::new(json!({ "content": [{ "type": "text", "text": "ok ref=xyz" }] }));
        let now = ts("2026-01-01T00:00:00Z");
        let got = minted_ids(&[rule()], "parse", &r, now, Duration::from_secs(60));
        assert_eq!(got, [("xyz".to_owned(), ts("2026-01-01T00:01:00Z"))]);
        assert_eq!(
            minted_ids(&[rule()], "other", &r, now, Duration::ZERO).len(),
            0
        );
    }

    #[test]
    fn finds_carried_id_in_arguments() {
        let args = json!({ "ref": "abc" }).as_object().unwrap().clone();
        assert_eq!(
            carried_id(&[rule()], &ToolCall::new("parse", args)),
            Some("abc".into())
        );
        let other = ToolCall::new("parse", serde_json::Map::new());
        assert_eq!(carried_id(&[rule()], &other), None);
    }

    #[test]
    fn lookup_respects_ttl() {
        let mut t = AffinityTable::new(10);
        t.bind("a".into(), id("b1"), ts("2026-01-01T01:00:00Z"));
        assert_eq!(t.lookup("a", ts("2026-01-01T00:30:00Z")), Some(id("b1")));
        assert_eq!(t.lookup("a", ts("2026-01-01T01:00:00Z")), None);
        assert!(t.is_empty());
    }

    #[test]
    fn evicts_least_recently_used_over_cap() {
        let far = ts("2030-01-01T00:00:00Z");
        let now = ts("2026-01-01T00:00:00Z");
        let mut t = AffinityTable::new(2);
        t.bind("a".into(), id("x"), far);
        t.bind("b".into(), id("x"), far);
        assert!(t.lookup("a", now).is_some()); // a is now most recent
        t.bind("c".into(), id("x"), far);
        assert_eq!(t.len(), 2);
        assert!(t.lookup("b", now).is_none());
        assert!(t.lookup("a", now).is_some());
        assert!(t.lookup("c", now).is_some());
    }
}
