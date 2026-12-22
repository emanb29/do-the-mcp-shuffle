//! The tool index: which tools each Backend offers, and the union a Pool shows.
//!
//! From the tool-list fetching decision:
//! - Every Backend's list is fetched eagerly, at start and on reload. An
//!   unreachable Backend is retried with the Unhealthy backoff; its tools join
//!   when it answers.
//! - Last-known lists (persisted by the caller) are served at once and refreshed
//!   in the background. With no list yet, a Client's `tools/list` waits a short,
//!   bounded time for the first fetch.
//! - Freshness: the Backend's `ttlMs` (absent = 0), bounded below by a per-Backend
//!   refetch floor. No timer polling; staleness is checked when a Client lists.
//!   A failed refetch keeps the last good list.
//! - The union is by offering, not availability. On a name clash the lead
//!   Backend (first in Pool order) supplies the definition.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::call::TransportFailure;
use crate::config::BackendIdentity;
use crate::dispatch::ToolOffers;
use crate::effective::{Effective, EffectiveBackend};

/// One Backend's answer to `tools/list`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolListing {
    /// MCP `Tool` objects, as JSON.
    pub tools: Vec<Value>,
    /// The Backend's `ttlMs`; `None` means 0.
    pub ttl: Option<Duration>,
}

/// Fetches a Backend's tool list over the MCP wire.
pub trait ToolSource: Send + Sync + 'static {
    fn list_tools(
        &self,
        backend: &EffectiveBackend,
    ) -> impl Future<Output = Result<ToolListing, TransportFailure>> + Send;
}

impl<T: ToolSource> ToolSource for Arc<T> {
    fn list_tools(
        &self,
        backend: &EffectiveBackend,
    ) -> impl Future<Output = Result<ToolListing, TransportFailure>> + Send {
        self.as_ref().list_tools(backend)
    }
}

#[derive(Debug, Default)]
struct Entry {
    /// Last good list; `None` until one arrives.
    tools: Option<Vec<Value>>,
    /// A first fetch has finished (successfully or not): stop waiting on it.
    settled: bool,
    fetched_at: Option<Instant>,
    ttl: Duration,
    fetching: bool,
}

#[derive(Debug)]
pub struct Catalog<S> {
    source: S,
    effective: RwLock<Arc<Effective>>,
    entries: Mutex<HashMap<BackendIdentity, Entry>>,
    /// Bumped whenever any Backend's list actually changes.
    version: watch::Sender<u64>,
}

impl<S: ToolSource> Catalog<S> {
    /// `persisted` holds last-known lists from the state file; they are served
    /// until fresh ones arrive.
    pub fn new(
        source: S,
        effective: Arc<Effective>,
        persisted: HashMap<BackendIdentity, Vec<Value>>,
    ) -> Arc<Self> {
        let entries = persisted
            .into_iter()
            .map(|(id, tools)| {
                let entry = Entry {
                    tools: Some(tools),
                    settled: true,
                    ..Entry::default()
                };
                (id, entry)
            })
            .collect();
        Arc::new(Self {
            source,
            effective: RwLock::new(effective),
            entries: Mutex::new(entries),
            version: watch::channel(0).0,
        })
    }

    /// Starts the eager fetch of every configured Backend.
    pub fn start(self: &Arc<Self>) {
        let eff = self.effective();
        for backend in eff.backends.values() {
            self.spawn_fetch(backend.identity.clone(), true);
        }
    }

    /// Hot reload: fetch new Backends, forget removed ones.
    pub fn replace_effective(self: &Arc<Self>, effective: Arc<Effective>) {
        let ids: HashSet<BackendIdentity> = effective
            .backends
            .values()
            .map(|b| b.identity.clone())
            .collect();
        *self
            .effective
            .write()
            .unwrap_or_else(PoisonError::into_inner) = effective;
        let fresh: Vec<BackendIdentity> = {
            let mut entries = self.lock();
            entries.retain(|id, _| ids.contains(id));
            ids.iter()
                .filter(|id| entries.get(*id).is_none_or(|e| e.fetched_at.is_none()))
                .cloned()
                .collect()
        };
        for id in fresh {
            self.spawn_fetch(id, true);
        }
        self.bump();
    }

    /// The tools a Pool shows. Waits up to each un-fetched Backend's
    /// `first_fetch_wait`, and schedules background refetches for stale lists.
    pub async fn pool_tools(self: &Arc<Self>, pool: &str) -> Vec<Value> {
        self.wait_ready(pool).await;
        let eff = self.effective();
        if let Some(p) = eff.pools.get(pool) {
            for b in &p.backends {
                self.refresh(b);
            }
        }
        self.union(pool)
    }

    /// Waits until every Backend in the Pool has finished its first fetch,
    /// bounded by the longest `first_fetch_wait` among those still pending.
    /// Returns at once when all have settled. Callers use it before routing a
    /// call, so a Client that calls before listing doesn't race the fetch.
    pub async fn wait_ready(&self, pool: &str) {
        let eff = self.effective();
        let Some(p) = eff.pools.get(pool) else {
            return;
        };
        let members: Vec<&EffectiveBackend> = p
            .backends
            .iter()
            .filter_map(|b| eff.backends.get(b))
            .collect();
        let wait = members
            .iter()
            .filter(|b| !self.is_settled(&b.identity))
            .map(|b| b.first_fetch_wait)
            .max();
        if let Some(wait) = wait {
            self.wait_settled(&members, wait).await;
        }
    }

    /// The Pool's union right now, without waiting or refreshing.
    pub fn union(&self, pool: &str) -> Vec<Value> {
        let eff = self.effective();
        let Some(p) = eff.pools.get(pool) else {
            return Vec::new();
        };
        let entries = self.lock();
        let mut seen = HashSet::new();
        p.backends
            .iter()
            .filter_map(|b| entries.get(&eff.backends.get(b)?.identity)?.tools.as_ref())
            .flatten()
            .filter(|t| tool_name(t).is_some_and(|n| seen.insert(n.to_owned())))
            .cloned()
            .collect()
    }

    /// Refetches a Backend's list in the background if it is stale (TTL passed)
    /// and its refetch floor allows.
    pub fn refresh(self: &Arc<Self>, backend: &str) {
        self.refresh_if(backend, false);
    }

    /// Refetches a Backend's list in the background now, subject only to its
    /// refetch floor. For change notifications and "unknown tool" answers.
    pub fn invalidate(self: &Arc<Self>, backend: &str) {
        self.refresh_if(backend, true);
    }

    /// Notified whenever any Backend's list changes.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    /// Last good list per Backend, for the state file.
    pub fn snapshot(&self) -> HashMap<BackendIdentity, Vec<Value>> {
        self.lock()
            .iter()
            .filter_map(|(id, e)| Some((id.clone(), e.tools.clone()?)))
            .collect()
    }

    fn refresh_if(self: &Arc<Self>, backend: &str, ignore_ttl: bool) {
        let eff = self.effective();
        let Some(b) = eff.backends.get(backend) else {
            return;
        };
        let due = {
            let entries = self.lock();
            entries.get(&b.identity).is_none_or(|e| {
                let age = e.fetched_at.map(|t| t.elapsed());
                let floor_ok = age.is_none_or(|a| a >= b.refetch_floor);
                let ttl_ok = ignore_ttl || age.is_none_or(|a| a >= e.ttl);
                !e.fetching && floor_ok && ttl_ok
            })
        };
        if due {
            self.spawn_fetch(b.identity.clone(), false);
        }
    }

    /// Fetches once (`retry: false`) or until success with Unhealthy backoff.
    fn spawn_fetch(self: &Arc<Self>, id: BackendIdentity, retry: bool) {
        {
            let mut entries = self.lock();
            let entry = entries.entry(id.clone()).or_default();
            if entry.fetching {
                return;
            }
            entry.fetching = true;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move { this.fetch_loop(id, retry).await });
    }

    async fn fetch_loop(self: Arc<Self>, id: BackendIdentity, retry: bool) {
        let mut window = None;
        loop {
            let eff = self.effective();
            let Some(backend) = eff.backends.values().find(|b| b.identity == id) else {
                self.finish(&id, None);
                return;
            };
            match self.source.list_tools(backend).await {
                Ok(listing) => {
                    self.finish(&id, Some(listing));
                    return;
                }
                Err(_) if retry => {
                    self.settle(&id);
                    let backoff = eff.unhealthy_backoff;
                    let next = window.map_or(backoff.base, |w: Duration| (w * 2).min(backoff.cap));
                    window = Some(next);
                    tokio::time::sleep(next).await;
                }
                Err(_) => {
                    self.finish(&id, None);
                    return;
                }
            }
        }
    }

    fn settle(&self, id: &BackendIdentity) {
        if let Some(e) = self.lock().get_mut(id) {
            e.settled = true;
        }
        self.version.send_modify(|_| {});
    }

    fn finish(&self, id: &BackendIdentity, listing: Option<ToolListing>) {
        let changed = {
            let mut entries = self.lock();
            let Some(e) = entries.get_mut(id) else {
                return;
            };
            e.fetching = false;
            e.settled = true;
            match listing {
                Some(l) => {
                    e.fetched_at = Some(Instant::now());
                    e.ttl = l.ttl.unwrap_or(Duration::ZERO);
                    let changed = e.tools.as_ref() != Some(&l.tools);
                    e.tools = Some(l.tools);
                    changed
                }
                None => false,
            }
        };
        if changed {
            self.bump();
        } else {
            // Wake waiters on `settled` without announcing a change.
            self.version.send_modify(|_| {});
        }
    }

    async fn wait_settled(&self, members: &[&EffectiveBackend], wait: Duration) {
        let mut rx = self.version.subscribe();
        let all_settled = || members.iter().all(|b| self.is_settled(&b.identity));
        let _ = tokio::time::timeout(wait, async {
            while !all_settled() {
                if rx.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
    }

    fn is_settled(&self, id: &BackendIdentity) -> bool {
        self.lock().get(id).is_some_and(|e| e.settled)
    }

    fn bump(&self) {
        self.version.send_modify(|v| *v += 1);
    }

    fn effective(&self) -> Arc<Effective> {
        Arc::clone(
            &self
                .effective
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<BackendIdentity, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<S: ToolSource> ToolOffers for Catalog<S> {
    fn offers(&self, backend: &str, tool: &str) -> bool {
        let eff = self.effective();
        let Some(b) = eff.backends.get(backend) else {
            return false;
        };
        self.lock()
            .get(&b.identity)
            .and_then(|e| e.tools.as_ref())
            .is_some_and(|tools| tools.iter().any(|t| tool_name(t) == Some(tool)))
    }
}

impl<S: ToolSource> ToolOffers for Arc<Catalog<S>> {
    fn offers(&self, backend: &str, tool: &str) -> bool {
        self.as_ref().offers(backend, tool)
    }
}

fn tool_name(tool: &Value) -> Option<&str> {
    tool.get("name")?.as_str()
}
