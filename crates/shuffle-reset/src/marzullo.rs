//! Marzullo's algorithm on the circular day.
//!
//! Each bracket is projected onto UTC time of day as an arc `(start, start + len]`
//! (milliseconds, modulo one day). The arc endpoints cut the circle into
//! elementary segments; every point inside a segment is covered by the same set
//! of arcs, so each segment is one candidate intersection.

use std::cmp::Reverse;

use crate::Bracket;

/// Milliseconds in the fixed 24 h period.
pub(crate) const DAY_MS: i64 = 86_400_000;

/// A bracket projected onto the circular day.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Arc {
    /// Exclusive start, in `0..DAY_MS`.
    start: i64,
    /// Length, in `1..DAY_MS`.
    len: i64,
}

impl Arc {
    /// Projects a bracket; `None` if it is empty or spans a whole day at
    /// millisecond resolution.
    pub(crate) fn from_bracket(bracket: &Bracket) -> Option<Self> {
        let start = bracket.start().as_millisecond();
        let len = bracket.end().as_millisecond() - start;
        (1..DAY_MS).contains(&len).then(|| Self {
            start: start.rem_euclid(DAY_MS),
            len,
        })
    }

    fn end(self) -> i64 {
        (self.start + self.len) % DAY_MS
    }

    /// Whether the time of day `point` lies in `(start, start + len]`.
    fn covers(self, point: i64) -> bool {
        let offset = (point - self.start).rem_euclid(DAY_MS);
        offset > 0 && offset <= self.len
    }
}

/// The winning segment `(start, end]` on the circular day; `start > end` when
/// it wraps midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Winner {
    pub(crate) start: i64,
    pub(crate) end: i64,
    pub(crate) support: usize,
}

/// Finds the segment covered by the most arcs.
///
/// Ties go first to a segment covered by `arcs[most_recent]`, then to the
/// segment whose start comes earliest in the day (`00:00` first).
pub(crate) fn best_segment(arcs: &[Arc], most_recent: usize) -> Option<Winner> {
    let recent = *arcs.get(most_recent)?;
    let mut cuts: Vec<i64> = arcs.iter().flat_map(|a| [a.start, a.end()]).collect();
    cuts.sort_unstable();
    cuts.dedup();

    // Each segment is (cuts[i], cuts[i + 1]], the last one wrapping to cuts[0].
    // No cut lies inside a segment, so coverage at its closed end is coverage
    // of the whole segment.
    let ends = cuts.iter().cycle().skip(1);
    cuts.iter()
        .zip(ends)
        .map(|(&start, &end)| {
            let support = arcs.iter().filter(|a| a.covers(end)).count();
            (
                Winner {
                    start,
                    end,
                    support,
                },
                recent.covers(end),
            )
        })
        .max_by_key(|&(w, overlaps_recent)| (w.support, overlaps_recent, Reverse(w.start)))
        .map(|(winner, _)| winner)
}
