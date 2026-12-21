//! Per-Backend routing state: Exhausted (a known Quota refusal, skipped until
//! Reset) and Unhealthy (a guessed failure, skipped for a short growing window).
//!
//! Pure state transitions; callers own storage and the clock.

use std::time::Duration;

use jiff::{Timestamp, Zoned};
use serde::{Deserialize, Serialize};

use crate::config::{Backoff, QuotaPin};

/// Where a predicted Reset came from, shown to the agent when every Backend is out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetSource {
    /// Learned from past recoveries.
    Learned,
    /// Pinned in config (`daily_at` or `cooldown`).
    Configured,
    /// The Backend sent a retry hint with the refusal.
    Hinted,
    /// No data yet: the matcher's cooldown guess.
    Guessed,
    /// Refused again after the predicted Reset; retrying after the probe interval.
    Probe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetPrediction {
    pub at: Timestamp,
    pub source: ResetSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Available,
    Exhausted(ResetPrediction),
    Unhealthy { until: Timestamp },
}

/// A Backend's standing Quota refusal. Persisted in the state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExhaustedMark {
    pub reset: ResetPrediction,
    pub last_refusal: Timestamp,
    /// The Backend's own refusal text, repeated in later fail-fast reports.
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UnhealthyMark {
    until: Timestamp,
    streak: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Health {
    exhausted: Option<ExhaustedMark>,
    unhealthy: Option<UnhealthyMark>,
}

/// A recovery observation `(last refusal, first success]` for Reset learning.
pub type Recovery = (Timestamp, Timestamp);

/// One Quota refusal, as input to [`Health::on_exhausted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub at: Timestamp,
    /// A Reset hint the Backend sent with this refusal; overrides everything.
    pub hint: Option<ResetPrediction>,
    pub message: String,
}

impl Health {
    pub fn availability(&self, now: Timestamp) -> Availability {
        if let Some(e) = &self.exhausted
            && now < e.reset.at
        {
            return Availability::Exhausted(e.reset);
        }
        match self.unhealthy {
            Some(u) if now < u.until => Availability::Unhealthy { until: u.until },
            _ => Availability::Available,
        }
    }

    /// Health restored from the state file: Exhausted only. Unhealthy is never
    /// persisted.
    pub fn from_exhausted(mark: Option<ExhaustedMark>) -> Self {
        Self {
            exhausted: mark,
            unhealthy: None,
        }
    }

    /// The standing Quota refusal, for the state file.
    pub fn exhausted_mark(&self) -> Option<&ExhaustedMark> {
        self.exhausted.as_ref()
    }

    /// The text of the most recent Quota refusal, while one is on record.
    pub fn last_refusal_message(&self) -> Option<&str> {
        self.exhausted.as_ref().map(|e| e.message.as_str())
    }

    /// The Backend answered (successfully, or with a tool-level error). Clears all
    /// marks. If it had been Exhausted and this call was sent after the refusal,
    /// yields the recovery bracket; an earlier-sent call says nothing about Reset.
    pub fn on_answer(&self, now: Timestamp, sent_at: Timestamp) -> (Self, Option<Recovery>) {
        let recovery = self
            .exhausted
            .as_ref()
            .filter(|e| sent_at >= e.last_refusal)
            .map(|e| (e.last_refusal, now));
        (Self::default(), recovery)
    }

    /// A transient refusal: the Backend is reachable, so Unhealthy clears.
    #[must_use]
    pub fn on_refused(&self) -> Self {
        Self {
            exhausted: self.exhausted.clone(),
            unhealthy: None,
        }
    }

    /// The Backend refused for Quota. Precedence: the refusal's own hint; then, if
    /// the refusal came after the predicted Reset (the prediction was early), a
    /// retry after `probe_interval`; then a standing prediction; then `predict`.
    #[must_use]
    pub fn on_exhausted(
        &self,
        refusal: Refusal,
        probe_interval: Duration,
        predict: impl FnOnce() -> ResetPrediction,
    ) -> Self {
        let now = refusal.at;
        let reset = match (&self.exhausted, refusal.hint) {
            (_, Some(hint)) => hint,
            (Some(e), None) if now >= e.reset.at => ResetPrediction {
                at: add(now, probe_interval),
                source: ResetSource::Probe,
            },
            (Some(e), None) => e.reset,
            (None, None) => predict(),
        };
        Self {
            exhausted: Some(ExhaustedMark {
                reset,
                last_refusal: now,
                message: refusal.message,
            }),
            unhealthy: None,
        }
    }

    /// Not delivered or maybe executed: start or extend the Unhealthy window.
    #[must_use]
    pub fn on_failure(&self, now: Timestamp, backoff: Backoff) -> Self {
        let streak = self.unhealthy.map_or(1, |u| u.streak.saturating_add(1));
        let factor = 2u32.saturating_pow(streak - 1);
        let window = backoff.base.saturating_mul(factor).min(backoff.cap);
        Self {
            exhausted: self.exhausted.clone(),
            unhealthy: Some(UnhealthyMark {
                until: add(now, window),
                streak,
            }),
        }
    }
}

/// The next Reset a config pin implies, if the pin is usable.
pub fn pinned_reset(pin: &QuotaPin, now: Timestamp) -> Option<Timestamp> {
    if let Some(cooldown) = pin.cooldown {
        return Some(add(now, cooldown));
    }
    let at = pin.daily_at?;
    let tz = jiff::tz::TimeZone::get(pin.tz.as_deref().unwrap_or("UTC")).ok()?;
    let local: Zoned = now.to_zoned(tz.clone());
    let today = local.date().to_datetime(at).to_zoned(tz).ok()?;
    let next = if today.timestamp() > now {
        today
    } else {
        today.tomorrow().ok()?
    };
    Some(next.timestamp())
}

pub(crate) fn add(t: Timestamp, d: Duration) -> Timestamp {
    jiff::SignedDuration::try_from(d)
        .ok()
        .and_then(|d| t.checked_add(d).ok())
        .unwrap_or(Timestamp::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    const BACKOFF: Backoff = Backoff {
        base: Duration::from_secs(30),
        cap: Duration::from_secs(300),
    };

    fn refusal(at: &str) -> Refusal {
        Refusal {
            at: ts(at),
            hint: None,
            message: "no quota".into(),
        }
    }

    fn guess(at: &str) -> impl FnOnce() -> ResetPrediction {
        let at = ts(at);
        move || ResetPrediction {
            at,
            source: ResetSource::Guessed,
        }
    }

    #[test]
    fn fresh_backend_is_available() {
        assert_eq!(
            Health::default().availability(ts("2026-01-01T00:00:00Z")),
            Availability::Available
        );
    }

    #[test]
    fn exhausted_until_predicted_reset_then_available() {
        let h = Health::default().on_exhausted(
            refusal("2026-01-01T10:00:00Z"),
            Duration::from_secs(900),
            guess("2026-01-01T11:00:00Z"),
        );
        assert!(matches!(
            h.availability(ts("2026-01-01T10:59:59Z")),
            Availability::Exhausted(_)
        ));
        assert_eq!(
            h.availability(ts("2026-01-01T11:00:00Z")),
            Availability::Available
        );
    }

    #[test]
    fn refusal_after_predicted_reset_probes_later() {
        let h = Health::default()
            .on_exhausted(
                refusal("2026-01-01T10:00:00Z"),
                Duration::from_secs(900),
                guess("2026-01-01T11:00:00Z"),
            )
            .on_exhausted(
                refusal("2026-01-01T11:05:00Z"),
                Duration::from_secs(900),
                || unreachable!("prediction not consulted while probing"),
            );
        assert_eq!(
            h.availability(ts("2026-01-01T11:10:00Z")),
            Availability::Exhausted(ResetPrediction {
                at: ts("2026-01-01T11:20:00Z"),
                source: ResetSource::Probe
            })
        );
    }

    #[test]
    fn answer_after_exhaustion_yields_recovery_bracket() {
        let h = Health::default().on_exhausted(
            refusal("2026-01-01T10:00:00Z"),
            Duration::from_secs(900),
            guess("2026-01-01T11:00:00Z"),
        );
        let (h, recovery) = h.on_answer(ts("2026-01-01T11:01:00Z"), ts("2026-01-01T11:00:30Z"));
        assert_eq!(
            recovery,
            Some((ts("2026-01-01T10:00:00Z"), ts("2026-01-01T11:01:00Z")))
        );
        assert_eq!(h, Health::default());
        assert_eq!(
            Health::default()
                .on_answer(ts("2026-01-01T00:00:00Z"), ts("2026-01-01T00:00:00Z"))
                .1,
            None
        );
    }

    #[test]
    fn unhealthy_window_doubles_up_to_cap() {
        let t0 = ts("2026-01-01T00:00:00Z");
        let windows: Vec<_> = (0..6)
            .scan(Health::default(), |h, _| {
                *h = h.on_failure(t0, BACKOFF);
                match h.availability(t0) {
                    Availability::Unhealthy { until } => Some((until - t0).get_seconds()),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(windows, [30, 60, 120, 240, 300, 300]);
    }

    #[test]
    fn answer_clears_unhealthy() {
        let t0 = ts("2026-01-01T00:00:00Z");
        let h = Health::default()
            .on_failure(t0, BACKOFF)
            .on_answer(t0, t0)
            .0;
        assert_eq!(h.availability(t0), Availability::Available);
    }

    #[test]
    fn daily_pin_resolves_to_next_local_occurrence() {
        let pin = QuotaPin {
            daily_at: Some(jiff::civil::time(0, 0, 0, 0)),
            tz: Some("America/New_York".into()),
            cooldown: None,
        };
        // 03:00Z on Jan 1 is 22:00 Dec 31 in New York; next local midnight is 05:00Z.
        assert_eq!(
            pinned_reset(&pin, ts("2026-01-01T03:00:00Z")),
            Some(ts("2026-01-01T05:00:00Z"))
        );
        assert_eq!(
            pinned_reset(&pin, ts("2026-01-01T05:00:00Z")),
            Some(ts("2026-01-02T05:00:00Z"))
        );
    }

    #[test]
    fn cooldown_pin_is_relative_to_now() {
        let pin = QuotaPin {
            daily_at: None,
            tz: None,
            cooldown: Some(Duration::from_secs(3600)),
        };
        assert_eq!(
            pinned_reset(&pin, ts("2026-01-01T00:00:00Z")),
            Some(ts("2026-01-01T01:00:00Z"))
        );
    }

    #[test]
    fn answer_to_a_call_sent_before_the_refusal_is_not_a_recovery() {
        let h = Health::default().on_exhausted(
            refusal("2026-01-01T10:00:00Z"),
            Duration::from_secs(900),
            guess("2026-01-01T11:00:00Z"),
        );
        let (_, recovery) = h.on_answer(ts("2026-01-01T10:00:05Z"), ts("2026-01-01T09:59:59Z"));
        assert_eq!(recovery, None);
    }

    #[test]
    fn hint_overrides_probe_and_message_is_kept() {
        let hint = ResetPrediction {
            at: ts("2026-01-01T12:00:00Z"),
            source: ResetSource::Hinted,
        };
        let h = Health::default()
            .on_exhausted(
                refusal("2026-01-01T10:00:00Z"),
                Duration::from_secs(900),
                guess("2026-01-01T11:00:00Z"),
            )
            .on_exhausted(
                Refusal {
                    hint: Some(hint),
                    message: "again".into(),
                    ..refusal("2026-01-01T11:05:00Z")
                },
                Duration::from_secs(900),
                || unreachable!(),
            );
        assert_eq!(
            h.availability(ts("2026-01-01T11:30:00Z")),
            Availability::Exhausted(hint)
        );
        assert_eq!(h.last_refusal_message(), Some("again"));
    }

    #[test]
    fn transient_refusal_clears_unhealthy_but_keeps_exhaustion() {
        let t0 = ts("2026-01-01T00:00:00Z");
        let h = Health::default().on_failure(t0, BACKOFF).on_refused();
        assert_eq!(h.availability(t0), Availability::Available);
    }
}
