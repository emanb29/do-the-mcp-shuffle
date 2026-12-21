//! A single observation of a Reset: the gap between a refusal and the next success.

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

/// Brackets this long or longer say nothing about the time of day of a daily Reset.
pub(crate) const UNINFORMATIVE: SignedDuration = SignedDuration::from_hours(24);

/// Why a bracket was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BracketError {
    /// `end` is not after `start`.
    #[error("bracket end must be after its start")]
    Empty,
    /// The bracket spans 24 h or more, so every time of day is inside it.
    #[error("bracket spans 24 hours or more and carries no information")]
    Uninformative,
}

/// The half-open interval `(start, end]` known to contain a Reset: `start` is the
/// last refusal for spent Quota, `end` the first success after it.
///
/// Serialises as `{"start": <timestamp>, "end": <timestamp>}`; deserialising a
/// bracket whose `end` is not after its `start` fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawBracket")]
pub struct Bracket {
    start: Timestamp,
    end: Timestamp,
}

impl Bracket {
    /// Builds a bracket.
    ///
    /// # Errors
    ///
    /// [`BracketError::Empty`] if `end <= start`.
    pub fn new(start: Timestamp, end: Timestamp) -> Result<Self, BracketError> {
        if end <= start {
            return Err(BracketError::Empty);
        }
        Ok(Self { start, end })
    }

    /// The last refusal (exclusive bound).
    pub fn start(&self) -> Timestamp {
        self.start
    }

    /// The first success (inclusive bound).
    pub fn end(&self) -> Timestamp {
        self.end
    }

    /// Whether the bracket is short enough to narrow down the time of day.
    pub(crate) fn is_informative(&self) -> bool {
        self.end.duration_since(self.start) < UNINFORMATIVE
    }
}

#[derive(Deserialize)]
struct RawBracket {
    start: Timestamp,
    end: Timestamp,
}

impl TryFrom<RawBracket> for Bracket {
    type Error = BracketError;

    fn try_from(raw: RawBracket) -> Result<Self, Self::Error> {
        Self::new(raw.start, raw.end)
    }
}
