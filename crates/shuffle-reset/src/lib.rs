//! Learns when a Backend's daily Quota Resets, from real traffic only.
//!
//! Every recovery from Exhausted yields a [`Bracket`] `(last refusal, first
//! success]` that contains the Reset. Assuming a fixed 24 h period, the
//! brackets are projected onto UTC time of day and intersected with Marzullo's
//! algorithm (as in NTP) over the most recent brackets. The predicted Reset is
//! the late edge of the interval that the most brackets agree on.
//!
//! # Tie-break
//!
//! When several intervals are covered by the same, largest number of brackets:
//!
//! 1. prefer an interval overlapping the most recent bracket (latest `end`);
//! 2. otherwise, the interval whose early edge comes first in the UTC day,
//!    counting from `00:00`.
//!
//! # Persistence
//!
//! Store [`ResetEstimator::brackets`] (a list of `{start, end}`, serde-ready)
//! and rebuild with [`ResetEstimator::from_brackets`].

mod bracket;
mod marzullo;

use std::num::NonZeroUsize;

use jiff::civil::Time;
use jiff::{SignedDuration, Timestamp};

pub use bracket::{Bracket, BracketError};
use marzullo::{Arc, DAY_MS, Winner, best_segment};

/// How many recent brackets are kept by default.
pub const DEFAULT_CAPACITY: NonZeroUsize = NonZeroUsize::new(14).unwrap();

/// The current best guess at the daily Reset, for status display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Estimate {
    /// Exclusive early edge of the winning interval (UTC time of day).
    pub earliest_tod: Time,
    /// Inclusive late edge of the winning interval (UTC time of day); the
    /// predicted Reset. Earlier than `earliest_tod` when the interval wraps
    /// midnight.
    pub latest_tod: Time,
    /// How many brackets contain the winning interval.
    pub support: usize,
    /// How many brackets were considered.
    pub sample_size: usize,
}

/// Bounded history of brackets for one Backend, ordered oldest first by `end`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetEstimator {
    capacity: NonZeroUsize,
    brackets: Vec<Bracket>,
}

impl Default for ResetEstimator {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

impl ResetEstimator {
    /// An empty estimator keeping at most `capacity` brackets.
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            brackets: Vec::with_capacity(capacity.get()),
        }
    }

    /// Rebuilds an estimator from stored brackets, dropping uninformative ones
    /// and keeping the `capacity` most recent.
    pub fn from_brackets(
        capacity: NonZeroUsize,
        brackets: impl IntoIterator<Item = Bracket>,
    ) -> Self {
        brackets.into_iter().filter(Bracket::is_informative).fold(
            Self::new(capacity),
            |mut est, bracket| {
                est.insert(bracket);
                est
            },
        )
    }

    /// Returns this estimator with the bracket `(start, end]` added, dropping
    /// the oldest bracket if over capacity.
    ///
    /// # Errors
    ///
    /// [`BracketError::Empty`] if `end <= start`; [`BracketError::Uninformative`]
    /// if the bracket spans 24 h or more.
    pub fn with_bracket(mut self, start: Timestamp, end: Timestamp) -> Result<Self, BracketError> {
        self.record_bracket(start, end)?;
        Ok(self)
    }

    /// Adds the bracket `(start, end]` in place; see [`Self::with_bracket`].
    ///
    /// # Errors
    ///
    /// As [`Self::with_bracket`]; on error the estimator is unchanged.
    pub fn record_bracket(&mut self, start: Timestamp, end: Timestamp) -> Result<(), BracketError> {
        let bracket = Bracket::new(start, end)?;
        if !bracket.is_informative() {
            return Err(BracketError::Uninformative);
        }
        self.insert(bracket);
        Ok(())
    }

    /// The retained brackets, oldest first. Serialise this to persist the history.
    pub fn brackets(&self) -> &[Bracket] {
        &self.brackets
    }

    /// The winning interval and its support; `None` without usable brackets.
    pub fn estimate(&self) -> Option<Estimate> {
        let (winner, sample_size) = self.winner()?;
        Some(Estimate {
            earliest_tod: time_of_day(winner.start),
            latest_tod: time_of_day(winner.end),
            support: winner.support,
            sample_size,
        })
    }

    /// The next predicted Reset strictly after `now`: today's (UTC) if `now` is
    /// before it, otherwise tomorrow's. `None` without usable brackets.
    pub fn predict_next(&self, now: Timestamp) -> Option<Timestamp> {
        let (winner, _) = self.winner()?;
        let now_ms = now.as_millisecond();
        let midnight_ms = now_ms - now_ms.rem_euclid(DAY_MS);
        let today = Timestamp::from_millisecond(midnight_ms + winner.end).ok()?;
        if today > now {
            Some(today)
        } else {
            Timestamp::from_millisecond(midnight_ms + DAY_MS + winner.end).ok()
        }
    }

    /// The Marzullo winner and the number of brackets it was chosen from.
    fn winner(&self) -> Option<(Winner, usize)> {
        let arcs: Vec<Arc> = self.brackets.iter().filter_map(Arc::from_bracket).collect();
        let winner = best_segment(&arcs, arcs.len().checked_sub(1)?)?;
        Some((winner, arcs.len()))
    }

    fn insert(&mut self, bracket: Bracket) {
        let at = self.brackets.partition_point(|b| b.end() <= bracket.end());
        self.brackets.insert(at, bracket);
        if self.brackets.len() > self.capacity.get() {
            self.brackets.remove(0);
        }
    }
}

fn time_of_day(ms: i64) -> Time {
    Time::midnight().wrapping_add(SignedDuration::from_millis(ms))
}
