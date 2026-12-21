//! Serves one Client `tools/call` from a Backend Pool: Affinity, the Routing Rule,
//! failover, Quota and Unhealthy bookkeeping, and Shuffle's own deadline.
//!
//! The MCP wire is behind [`Transport`] (ADR-0003); time is behind [`Clock`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use jiff::Timestamp;
use shuffle_reset::ResetEstimator;
use tokio::time::Instant;

use crate::affinity::{AffinityTable, carried_id, minted_ids};
use crate::call::{Attempt, ToolCall, ToolResult, TransportFailure};
use crate::classify::{Verdict, classify};
use crate::config::BackendIdentity;
use crate::effective::{Effective, EffectiveBackend, EffectivePool, EffectiveTool};
use crate::health::{Availability, Health, ResetPrediction, ResetSource, add, pinned_reset};
use crate::report::{self, NoBackend, Report};
use crate::route;

/// After a refusal past the predicted Reset, wait this long before the next probe.
pub const PROBE_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Reset guess when a matcher gives none and nothing has been learned.
pub const DEFAULT_COOLDOWN_GUESS: Duration = Duration::from_secs(60 * 60);

/// Sends one tool call to one Backend. Implementations own connect and idle
/// timeouts and classify transport failures as Not delivered or Maybe executed.
pub trait Transport: Send + Sync {
    fn call(
        &self,
        backend: &EffectiveBackend,
        call: &ToolCall,
        idle: Duration,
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
    ) -> impl Future<Output = Attempt> + Send {
        (**self).call(backend, call, idle)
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

#[derive(Debug, Default)]
struct State {
    health: HashMap<BackendIdentity, Health>,
    estimators: HashMap<BackendIdentity, ResetEstimator>,
    affinity: HashMap<String, AffinityTable>,
}

/// Result of one attempt, from the call loop's point of view.
enum Step {
    Done(Outcome),
    Next(Report, Attempt),
    Deadline,
}

#[derive(Debug)]
pub struct Dispatcher<T, O, C> {
    effective: RwLock<Arc<Effective>>,
    state: Mutex<State>,
    transport: T,
    offers: O,
    clock: C,
}

impl<T: Transport, O: ToolOffers, C: Clock> Dispatcher<T, O, C> {
    pub fn new(effective: Effective, transport: T, offers: O, clock: C) -> Self {
        Self {
            effective: RwLock::new(Arc::new(effective)),
            state: Mutex::new(State::default()),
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

    /// A Backend's current routing state, for status display.
    pub fn availability(&self, backend: &str) -> Option<Availability> {
        let eff = self.effective();
        let b = eff.backends.get(backend)?;
        Some(self.health_of(&b.identity).availability(self.clock.now()))
    }

    pub async fn call(&self, pool_name: &str, call: &ToolCall) -> Outcome {
        let eff = self.effective();
        let Some(pool) = eff.pools.get(pool_name) else {
            return synthesized(report::unknown_pool(pool_name));
        };
        let tool = pool.tool(&call.name);
        let deadline = Instant::now() + tool.deadline;
        if let Some(backend) = self.affine_backend(pool, call) {
            return self
                .affine_call(&eff, pool, &backend, call, tool, deadline)
                .await;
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
        let mut deadline_hit = None;
        for name in &plan.order {
            let backend = &eff.backends[name];
            match self
                .attempt(&eff, pool, backend, call, tool, deadline)
                .await
            {
                Step::Done(outcome) => return outcome,
                Step::Next(report, attempt) => {
                    tried.push((name.clone(), report));
                    last = Some((name.clone(), attempt));
                }
                Step::Deadline => {
                    deadline_hit = Some(tool.deadline);
                    break;
                }
            }
        }

        if deadline_hit.is_none() && tried.len() == 1 && plan.skipped.is_empty() {
            // Only one Backend could act: be a transparent proxy for it.
            if let Some((name, attempt)) = last {
                return passthrough(name, attempt);
            }
        }
        let last_message = last.as_ref().map(|(_, a)| message_of(a));
        synthesized(report::no_backend(&NoBackend {
            tool: &call.name,
            skipped: &plan.skipped,
            tried: &tried,
            deadline: deadline_hit,
            last_message: last_message.as_deref(),
        }))
    }

    fn affine_backend(&self, pool: &EffectivePool, call: &ToolCall) -> Option<String> {
        let id = carried_id(&pool.affinity, call)?;
        let now = self.clock.now();
        self.lock().affinity.get_mut(&pool.name)?.lookup(&id, now)
    }

    async fn affine_call(
        &self,
        eff: &Effective,
        pool: &EffectivePool,
        name: &str,
        call: &ToolCall,
        tool: EffectiveTool,
        deadline: Instant,
    ) -> Outcome {
        let usable =
            pool.backends.iter().any(|b| b == name) && self.offers.offers(name, &call.name);
        let Some(backend) = eff.backends.get(name).filter(|_| usable) else {
            let why = "is no longer configured or no longer offers this tool";
            return synthesized(report::affinity_unavailable(&call.name, name, why));
        };
        let why = match self.availability_in(eff, name, self.clock.now()) {
            Availability::Available => None,
            Availability::Exhausted(reset) => Some(format!("is {}", report::exhausted(&reset))),
            Availability::Unhealthy { until } => Some(format!("is {}", report::unhealthy(until))),
        };
        if let Some(why) = why {
            return synthesized(report::affinity_unavailable(&call.name, name, &why));
        }
        match self.attempt(eff, pool, backend, call, tool, deadline).await {
            Step::Done(outcome) => outcome,
            Step::Next(Report::MaybeExecutedRetried(_), attempt) => {
                passthrough(name.to_owned(), attempt)
            }
            Step::Next(_, _) => {
                let why = match self.availability_in(eff, name, self.clock.now()) {
                    Availability::Exhausted(reset) => format!("is {}", report::exhausted(&reset)),
                    _ => "could not take the call".to_owned(),
                };
                synthesized(report::affinity_unavailable(&call.name, name, &why))
            }
            Step::Deadline => synthesized(report::no_backend(&NoBackend {
                tool: &call.name,
                skipped: &[],
                tried: &[],
                deadline: Some(tool.deadline),
                last_message: None,
            })),
        }
    }

    async fn attempt(
        &self,
        eff: &Effective,
        pool: &EffectivePool,
        backend: &EffectiveBackend,
        call: &ToolCall,
        tool: EffectiveTool,
        deadline: Instant,
    ) -> Step {
        let idle = tool.idle.unwrap_or(backend.idle);
        let fut = self.transport.call(backend, call, idle);
        let Ok(attempt) = tokio::time::timeout_at(deadline, fut).await else {
            return Step::Deadline;
        };
        let verdict = classify(&attempt, &backend.matchers);
        let now = self.clock.now();
        self.record(eff, backend, &attempt, verdict, now);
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
        now: Timestamp,
    ) {
        let id = &backend.identity;
        let mut state = self.lock();
        let health = state.health.get(id).copied().unwrap_or_default();
        let next = match verdict {
            Verdict::Success | Verdict::ToolAnswered => {
                let (next, recovery) = health.on_answer(now);
                if let Some((start, end)) = recovery
                    && backend.quota_pin.is_none()
                {
                    let est = state.estimators.entry(id.clone()).or_default();
                    // A bracket that is empty or a day or longer carries no information.
                    let _ = est.record_bracket(start, end);
                }
                next
            }
            Verdict::Exhausted { cooldown_guess } => {
                let prediction = predict(
                    backend,
                    attempt,
                    cooldown_guess,
                    now,
                    state.estimators.get(id),
                );
                health.on_exhausted(now, PROBE_INTERVAL, || prediction)
            }
            Verdict::RefusedTransient => health,
            Verdict::NotDelivered | Verdict::MaybeExecuted => {
                health.on_failure(now, eff.unhealthy_backoff)
            }
        };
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
            table.bind(id, backend.name.clone(), expires);
        }
    }

    fn availability_in(&self, eff: &Effective, backend: &str, now: Timestamp) -> Availability {
        eff.backends
            .get(backend)
            .map_or(Availability::Available, |b| {
                self.health_of(&b.identity).availability(now)
            })
    }

    fn health_of(&self, id: &BackendIdentity) -> Health {
        self.lock().health.get(id).copied().unwrap_or_default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reset precedence: Backend hint, config pin, learned estimate, cooldown guess.
fn predict(
    backend: &EffectiveBackend,
    attempt: &Attempt,
    cooldown_guess: Option<Duration>,
    now: Timestamp,
    estimator: Option<&ResetEstimator>,
) -> ResetPrediction {
    let hint = match attempt {
        Attempt::Failed(f) => f.retry_after,
        Attempt::Answered(_) => None,
    };
    let at = |at, source| ResetPrediction { at, source };
    hint.map(|h| at(add(now, h), ResetSource::Hinted))
        .or_else(|| {
            let pin = backend.quota_pin.as_ref()?;
            Some(at(pinned_reset(pin, now)?, ResetSource::Configured))
        })
        .or_else(|| Some(at(estimator?.predict_next(now)?, ResetSource::Learned)))
        .unwrap_or_else(|| {
            let guess = cooldown_guess.unwrap_or(DEFAULT_COOLDOWN_GUESS);
            at(add(now, guess), ResetSource::Guessed)
        })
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
