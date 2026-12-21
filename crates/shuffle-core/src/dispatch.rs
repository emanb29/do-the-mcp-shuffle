//! Serves one Client `tools/call` from a Backend Pool: Affinity, the Routing Rule,
//! failover, Quota and Unhealthy bookkeeping, and Shuffle's own deadline.
//!
//! The MCP wire is behind [`Transport`] (ADR-0003); time is behind [`Clock`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use jiff::Timestamp;
use shuffle_reset::{Bracket, ResetEstimator};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::affinity::{AffinityTable, carried_id, minted_ids};
use crate::call::{Attempt, ProgressSink, ToolCall, ToolResult, TransportFailure};
use crate::classify::{Verdict, classify};
use crate::config::BackendIdentity;
use crate::effective::{Effective, EffectiveBackend, EffectivePool, EffectiveTool};
use crate::health::{
    Availability, ExhaustedMark, Health, Refusal, ResetPrediction, ResetSource, add, pinned_reset,
};
use crate::report::{self, NoBackend, Report};
use crate::route;

/// After a refusal past the predicted Reset, wait this long before the next probe.
pub const PROBE_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Reset guess when a matcher gives none and nothing has been learned.
pub const DEFAULT_COOLDOWN_GUESS: Duration = Duration::from_secs(60 * 60);
/// Stand-in for "no deadline" when a configured deadline overflows the clock.
const FAR_FUTURE: Duration = Duration::from_secs(100 * 365 * 24 * 3600);

/// Sends one tool call to one Backend. Implementations own connect and idle
/// timeouts and classify transport failures as Not delivered or Maybe executed.
pub trait Transport: Send + Sync {
    /// `progress` receives the Backend's progress notifications for this call.
    fn call(
        &self,
        backend: &EffectiveBackend,
        call: &ToolCall,
        idle: Duration,
        progress: ProgressSink,
    ) -> impl Future<Output = Attempt> + Send;
}

/// Which tools each Backend currently offers.
pub trait ToolOffers: Send + Sync {
    fn offers(&self, backend: &str, tool: &str) -> bool;
}

pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

impl<T: Transport> Transport for &T {
    fn call(
        &self,
        backend: &EffectiveBackend,
        call: &ToolCall,
        idle: Duration,
        progress: ProgressSink,
    ) -> impl Future<Output = Attempt> + Send {
        (**self).call(backend, call, idle, progress)
    }
}

impl<T: ToolOffers> ToolOffers for &T {
    fn offers(&self, backend: &str, tool: &str) -> bool {
        (**self).offers(backend, tool)
    }
}

impl<T: Clock> Clock for &T {
    fn now(&self) -> Timestamp {
        (**self).now()
    }
}

/// What the Client receives.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// A Backend's result passed through, or an `isError` result Shuffle wrote.
    Result(ToolResult),
    /// A Backend's transport failure, passed through transparently.
    BackendFailure {
        backend: String,
        failure: TransportFailure,
    },
}

/// One Backend's persisted Quota state: its standing refusal and learned brackets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaRecord {
    pub identity: BackendIdentity,
    pub exhausted: Option<ExhaustedMark>,
    pub brackets: Vec<Bracket>,
}

#[derive(Debug, Default)]
struct State {
    health: HashMap<BackendIdentity, Health>,
    estimators: HashMap<BackendIdentity, ResetEstimator>,
    affinity: HashMap<String, AffinityTable>,
}

/// Everything about the call in flight.
struct Ctx<'a> {
    eff: &'a Effective,
    pool: &'a EffectivePool,
    call: &'a ToolCall,
    tool: EffectiveTool,
    deadline: Instant,
    progress: &'a ProgressSink,
}

/// Result of one attempt, from the call loop's point of view.
enum Step {
    Done(Outcome),
    Next(Report, Attempt),
    /// Shuffle's deadline passed; the attempt in flight (if any) may have run.
    Deadline,
}

#[derive(Debug)]
pub struct Dispatcher<T, O, C> {
    effective: RwLock<Arc<Effective>>,
    state: Mutex<State>,
    /// Bumped whenever persisted Quota state changes.
    quota_version: watch::Sender<u64>,
    transport: T,
    offers: O,
    clock: C,
}

impl<T: Transport, O: ToolOffers, C: Clock> Dispatcher<T, O, C> {
    pub fn new(effective: Effective, transport: T, offers: O, clock: C) -> Self {
        Self {
            effective: RwLock::new(Arc::new(effective)),
            state: Mutex::new(State::default()),
            quota_version: watch::channel(0).0,
            transport,
            offers,
            clock,
        }
    }

    /// Hot reload. State is keyed by Backend identity, so unchanged Backends keep
    /// their Quota and Unhealthy state; changed ones start fresh.
    pub fn replace_effective(&self, effective: Effective) {
        *self
            .effective
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(effective);
    }

    pub fn effective(&self) -> Arc<Effective> {
        Arc::clone(
            &self
                .effective
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Quota state worth persisting, for every Backend that has any.
    pub fn export_quota(&self) -> Vec<QuotaRecord> {
        let state = self.lock();
        let ids = state.health.keys().chain(state.estimators.keys());
        let mut seen = std::collections::HashSet::new();
        ids.filter(|id| seen.insert(*id))
            .map(|id| QuotaRecord {
                identity: id.clone(),
                exhausted: state
                    .health
                    .get(id)
                    .and_then(|h| h.exhausted_mark().cloned()),
                brackets: state
                    .estimators
                    .get(id)
                    .map(|e| e.brackets().to_vec())
                    .unwrap_or_default(),
            })
            .filter(|r| r.exhausted.is_some() || !r.brackets.is_empty())
            .collect()
    }

    /// Restores persisted Quota state. Backends that already have in-memory
    /// state keep it: memory is newer than disk.
    pub fn import_quota(&self, records: impl IntoIterator<Item = QuotaRecord>) {
        let mut state = self.lock();
        for r in records {
            if !state.health.contains_key(&r.identity) {
                state
                    .health
                    .insert(r.identity.clone(), Health::from_exhausted(r.exhausted));
            }
            if !state.estimators.contains_key(&r.identity) && !r.brackets.is_empty() {
                let est =
                    ResetEstimator::from_brackets(shuffle_reset::DEFAULT_CAPACITY, r.brackets);
                state.estimators.insert(r.identity, est);
            }
        }
    }

    /// Fires whenever [`Self::export_quota`] would return something different.
    pub fn quota_changes(&self) -> watch::Receiver<u64> {
        self.quota_version.subscribe()
    }

    /// A Backend's current routing state, for status display.
    pub fn availability(&self, backend: &str) -> Option<Availability> {
        let eff = self.effective();
        let b = eff.backends.get(backend)?;
        Some(self.health_of(&b.identity).availability(self.clock.now()))
    }

    /// Serves one call. Dropping the returned future cancels the in-flight
    /// attempt with no further failover.
    pub async fn call(&self, pool_name: &str, call: &ToolCall, progress: &ProgressSink) -> Outcome {
        let eff = self.effective();
        let Some(pool) = eff.pools.get(pool_name) else {
            return synthesized(report::unknown_pool(pool_name));
        };
        let tool = pool.tool(&call.name);
        let start = Instant::now();
        let ctx = Ctx {
            eff: &eff,
            pool,
            call,
            tool,
            deadline: start
                .checked_add(tool.deadline)
                .unwrap_or_else(|| start + FAR_FUTURE),
            progress,
        };
        if let Some(backend) = self.affine_backend(pool, call) {
            return self.affine_call(&ctx, &backend).await;
        }

        let now = self.clock.now();
        let plan = route::plan(
            &pool.backends,
            |b| self.offers.offers(b, &call.name),
            |b| self.availability_in(&eff, b, now),
        );
        if plan.no_offer() {
            return synthesized(report::unknown_tool(&call.name));
        }

        let mut tried: Vec<(String, Report)> = Vec::new();
        let mut last: Option<(String, Attempt)> = None;
        let mut deadline_hit = false;
        for backend in plan.order.iter().filter_map(|n| eff.backends.get(n)) {
            if Instant::now() >= ctx.deadline {
                deadline_hit = true;
                break;
            }
            match self.attempt(&ctx, backend).await {
                Step::Done(outcome) => return outcome,
                Step::Next(report, attempt) => {
                    tried.push((backend.name.clone(), report));
                    last = Some((backend.name.clone(), attempt));
                }
                Step::Deadline => {
                    tried.push((backend.name.clone(), Report::DeadlineInFlight));
                    deadline_hit = true;
                    break;
                }
            }
        }

        let only_one_acted = tried.len() == 1 && plan.skipped.is_empty();
        let sole_was_quota = matches!(tried.first(), Some((_, Report::Exhausted(_))));
        if !deadline_hit && only_one_acted && !sole_was_quota {
            // Only one Backend could act: be a transparent proxy for it.
            if let Some((name, attempt)) = last {
                return passthrough(name, attempt);
            }
        }
        let last_message = last
            .as_ref()
            .map(|(_, a)| message_of(a))
            .or_else(|| self.last_refusal_message(&eff, &plan.skipped));
        synthesized(report::no_backend(&NoBackend {
            tool: &call.name,
            skipped: &plan.skipped,
            tried: &tried,
            deadline: deadline_hit.then_some(tool.deadline),
            last_message: last_message.as_deref(),
        }))
    }

    fn affine_backend(&self, pool: &EffectivePool, call: &ToolCall) -> Option<BackendIdentity> {
        let id = carried_id(&pool.affinity, call)?;
        let now = self.clock.now();
        self.lock().affinity.get_mut(&pool.name)?.lookup(&id, now)
    }

    async fn affine_call(&self, ctx: &Ctx<'_>, issuer: &BackendIdentity) -> Outcome {
        let (eff, pool, call) = (ctx.eff, ctx.pool, ctx.call);
        let name = issuer.name.as_str();
        let still_there = eff
            .backends
            .get(name)
            .filter(|b| b.identity == *issuer)
            .filter(|_| pool.backends.iter().any(|b| b == name))
            .filter(|_| self.offers.offers(name, &call.name));
        let Some(backend) = still_there else {
            let why = "is no longer configured, was reconfigured, or no longer offers this tool";
            return synthesized(report::affinity_unavailable(&call.name, name, why));
        };
        if let Some(why) = self.unavailable_reason(eff, name) {
            return synthesized(report::affinity_unavailable(&call.name, name, &why));
        }
        match self.attempt(ctx, backend).await {
            Step::Done(outcome) => outcome,
            Step::Next(Report::MaybeExecutedRetried(_), attempt) => {
                passthrough(name.to_owned(), attempt)
            }
            Step::Next(_, _) => {
                let why = self
                    .unavailable_reason(eff, name)
                    .unwrap_or_else(|| "could not take the call".to_owned());
                synthesized(report::affinity_unavailable(&call.name, name, &why))
            }
            Step::Deadline => synthesized(report::no_backend(&NoBackend {
                tool: &call.name,
                skipped: &[],
                tried: &[(name.to_owned(), Report::DeadlineInFlight)],
                deadline: Some(ctx.tool.deadline),
                last_message: None,
            })),
        }
    }

    async fn attempt(&self, ctx: &Ctx<'_>, backend: &EffectiveBackend) -> Step {
        let (pool, call, tool) = (ctx.pool, ctx.call, ctx.tool);
        let idle = tool.idle.unwrap_or(backend.idle);
        let sent_at = self.clock.now();
        let fut = self
            .transport
            .call(backend, call, idle, Arc::clone(ctx.progress));
        let Ok(attempt) = tokio::time::timeout_at(ctx.deadline, fut).await else {
            // Shuffle's own deadline counts as Maybe executed for this Backend.
            self.mark_failed(ctx.eff, backend, self.clock.now());
            return Step::Deadline;
        };
        let verdict = classify(&attempt, &backend.matchers);
        let now = self.clock.now();
        self.record(ctx.eff, backend, &attempt, verdict, sent_at, now);
        let name = backend.name.clone();
        match verdict {
            Verdict::Success => {
                self.bind_minted(pool, backend, call, &attempt, now);
                Step::Done(passthrough(name, attempt))
            }
            Verdict::ToolAnswered => Step::Done(passthrough(name, attempt)),
            Verdict::MaybeExecuted if !tool.retry_safe => Step::Done(passthrough(name, attempt)),
            Verdict::MaybeExecuted => {
                Step::Next(Report::MaybeExecutedRetried(message_of(&attempt)), attempt)
            }
            Verdict::NotDelivered => {
                Step::Next(Report::NotDelivered(message_of(&attempt)), attempt)
            }
            Verdict::RefusedTransient => Step::Next(Report::Refused, attempt),
            Verdict::Exhausted { .. } => {
                let report = match self.health_of(&backend.identity).availability(now) {
                    Availability::Exhausted(reset) => Report::Exhausted(reset),
                    _ => Report::Refused,
                };
                Step::Next(report, attempt)
            }
        }
    }

    /// Applies a verdict to the Backend's health and, on recovery, to Reset learning.
    fn record(
        &self,
        eff: &Effective,
        backend: &EffectiveBackend,
        attempt: &Attempt,
        verdict: Verdict,
        sent_at: Timestamp,
        now: Timestamp,
    ) {
        let id = &backend.identity;
        let mut state = self.lock();
        let health = state.health.get(id).cloned().unwrap_or_default();
        let mut learned = false;
        let next = match verdict {
            Verdict::Success | Verdict::ToolAnswered => {
                let (next, recovery) = health.on_answer(now, sent_at);
                if let Some((start, end)) = recovery
                    && backend.quota_pin.is_none()
                {
                    let est = state.estimators.entry(id.clone()).or_default();
                    // A bracket that is empty or a day or longer carries no information.
                    learned = est.record_bracket(start, end).is_ok();
                }
                next
            }
            Verdict::Exhausted { cooldown_guess } => {
                let refusal = Refusal {
                    at: now,
                    hint: hint_of(attempt).map(|h| ResetPrediction {
                        at: add(now, h),
                        source: ResetSource::Hinted,
                    }),
                    message: message_of(attempt),
                };
                let prediction = predict(backend, cooldown_guess, now, state.estimators.get(id));
                health.on_exhausted(refusal, PROBE_INTERVAL, || prediction)
            }
            Verdict::RefusedTransient => health.on_refused(),
            Verdict::NotDelivered | Verdict::MaybeExecuted => {
                health.on_failure(now, eff.unhealthy_backoff)
            }
        };
        let quota_changed = learned || next.exhausted_mark() != health.exhausted_mark();
        state.health.insert(id.clone(), next);
        drop(state);
        if quota_changed {
            self.quota_version.send_modify(|v| *v += 1);
        }
    }

    fn mark_failed(&self, eff: &Effective, backend: &EffectiveBackend, now: Timestamp) {
        let mut state = self.lock();
        let id = &backend.identity;
        let next = state
            .health
            .get(id)
            .cloned()
            .unwrap_or_default()
            .on_failure(now, eff.unhealthy_backoff);
        state.health.insert(id.clone(), next);
    }

    fn bind_minted(
        &self,
        pool: &EffectivePool,
        backend: &EffectiveBackend,
        call: &ToolCall,
        attempt: &Attempt,
        now: Timestamp,
    ) {
        let Attempt::Answered(result) = attempt else {
            return;
        };
        let limits = pool.affinity_limits;
        let minted = minted_ids(&pool.affinity, &call.name, result, now, limits.ttl);
        if minted.is_empty() {
            return;
        }
        let mut state = self.lock();
        let table = state
            .affinity
            .entry(pool.name.clone())
            .or_insert_with(|| AffinityTable::new(limits.max_entries));
        for (id, expires) in minted {
            table.bind(id, backend.identity.clone(), expires);
        }
    }

    fn unavailable_reason(&self, eff: &Effective, backend: &str) -> Option<String> {
        match self.availability_in(eff, backend, self.clock.now()) {
            Availability::Available => None,
            Availability::Exhausted(reset) => Some(format!("is {}", report::exhausted(&reset))),
            Availability::Unhealthy { until } => Some(format!("is {}", report::unhealthy(until))),
        }
    }

    fn last_refusal_message(
        &self,
        eff: &Effective,
        skipped: &[(String, ResetPrediction)],
    ) -> Option<String> {
        let state = self.lock();
        skipped.iter().rev().find_map(|(name, _)| {
            let id = &eff.backends.get(name)?.identity;
            Some(state.health.get(id)?.last_refusal_message()?.to_owned())
        })
    }

    fn availability_in(&self, eff: &Effective, backend: &str, now: Timestamp) -> Availability {
        eff.backends
            .get(backend)
            .map_or(Availability::Available, |b| {
                self.health_of(&b.identity).availability(now)
            })
    }

    fn health_of(&self, id: &BackendIdentity) -> Health {
        self.lock().health.get(id).cloned().unwrap_or_default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reset precedence after a hint: config pin, learned estimate, cooldown guess.
fn predict(
    backend: &EffectiveBackend,
    cooldown_guess: Option<Duration>,
    now: Timestamp,
    estimator: Option<&ResetEstimator>,
) -> ResetPrediction {
    let at = |at, source| ResetPrediction { at, source };
    backend
        .quota_pin
        .as_ref()
        .and_then(|pin| Some(at(pinned_reset(pin, now)?, ResetSource::Configured)))
        .or_else(|| Some(at(estimator?.predict_next(now)?, ResetSource::Learned)))
        .unwrap_or_else(|| {
            let guess = cooldown_guess.unwrap_or(DEFAULT_COOLDOWN_GUESS);
            at(add(now, guess), ResetSource::Guessed)
        })
}

/// A Reset hint from a transport failure (`Retry-After`) or a tool result
/// (`retry_after_seconds` / `retryAfterSeconds` in `structuredContent`).
fn hint_of(attempt: &Attempt) -> Option<Duration> {
    match attempt {
        Attempt::Failed(f) => f.retry_after,
        Attempt::Answered(r) => {
            let sc = r.json().get("structuredContent")?;
            [
                "/retry_after_seconds",
                "/retryAfterSeconds",
                "/error/retry_after_seconds",
                "/error/retryAfterSeconds",
            ]
            .iter()
            .find_map(|p| sc.pointer(p)?.as_f64())
            .filter(|s| s.is_finite() && *s >= 0.0)
            .map(Duration::from_secs_f64)
        }
    }
}

fn passthrough(backend: String, attempt: Attempt) -> Outcome {
    match attempt {
        Attempt::Answered(result) => Outcome::Result(result),
        Attempt::Failed(failure) => Outcome::BackendFailure { backend, failure },
    }
}

fn message_of(attempt: &Attempt) -> String {
    match attempt {
        Attempt::Answered(r) => r.text(),
        Attempt::Failed(f) => f.detail.clone(),
    }
}

fn synthesized(text: String) -> Outcome {
    Outcome::Result(ToolResult::synthesized_error(text))
}
