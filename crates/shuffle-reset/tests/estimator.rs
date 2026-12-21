//! Behaviour of the Reset estimator through its public API.

use std::num::NonZeroUsize;

use jiff::Timestamp;
use jiff::civil::{Time, time};
use shuffle_reset::{Bracket, BracketError, DEFAULT_CAPACITY, Estimate, ResetEstimator};

/// A UTC timestamp on day `day` of January 2026.
fn at(day: i8, hour: i8, minute: i8) -> Timestamp {
    jiff::civil::date(2026, 1, day)
        .at(hour, minute, 0, 0)
        .in_tz("UTC")
        .unwrap()
        .timestamp()
}

fn hm(hour: i8, minute: i8) -> Time {
    time(hour, minute, 0, 0)
}

fn estimator(brackets: &[(Timestamp, Timestamp)]) -> ResetEstimator {
    brackets
        .iter()
        .fold(ResetEstimator::default(), |est, &(start, end)| {
            est.with_bracket(start, end).unwrap()
        })
}

#[test]
fn no_data_gives_no_estimate_or_prediction() {
    let est = ResetEstimator::default();

    assert_eq!(est.estimate(), None);
    assert_eq!(est.predict_next(at(1, 12, 0)), None);
}

#[test]
fn single_bracket_predicts_its_late_edge() {
    let est = estimator(&[(at(1, 6, 0), at(1, 7, 30))]);

    assert_eq!(
        est.estimate(),
        Some(Estimate {
            earliest_tod: hm(6, 0),
            latest_tod: hm(7, 30),
            support: 1,
            sample_size: 1,
        })
    );
    assert_eq!(est.predict_next(at(5, 1, 0)), Some(at(5, 7, 30)));
}

#[test]
fn consistent_brackets_narrow_the_interval() {
    let est = estimator(&[
        (at(1, 6, 0), at(1, 8, 0)),
        (at(2, 6, 30), at(2, 7, 15)),
        (at(3, 6, 45), at(3, 9, 0)),
    ]);

    let estimate = est.estimate().unwrap();
    assert_eq!(estimate.earliest_tod, hm(6, 45));
    assert_eq!(estimate.latest_tod, hm(7, 15));
    assert_eq!(estimate.support, 3);
    assert_eq!(estimate.sample_size, 3);
}

#[test]
fn outlier_bracket_is_outvoted() {
    let est = estimator(&[
        (at(1, 6, 50), at(1, 7, 10)),
        (at(2, 6, 55), at(2, 7, 20)),
        (at(3, 14, 0), at(3, 15, 0)),
        (at(4, 6, 40), at(4, 7, 5)),
    ]);

    let estimate = est.estimate().unwrap();
    assert_eq!(estimate.earliest_tod, hm(6, 55));
    assert_eq!(estimate.latest_tod, hm(7, 5));
    assert_eq!(estimate.support, 3);
    assert_eq!(estimate.sample_size, 4);
}

#[test]
fn brackets_spanning_midnight_locate_a_reset_just_after_it() {
    // True Reset at 00:05 UTC.
    let est = estimator(&[
        (at(1, 23, 50), at(2, 0, 10)),
        (at(2, 23, 55), at(3, 0, 6)),
        (at(4, 0, 2), at(4, 0, 30)),
    ]);

    let estimate = est.estimate().unwrap();
    assert_eq!(estimate.earliest_tod, hm(0, 2));
    assert_eq!(estimate.latest_tod, hm(0, 6));
    assert_eq!(estimate.support, 3);
    assert_eq!(est.predict_next(at(10, 23, 0)), Some(at(11, 0, 6)));
}

#[test]
fn winning_interval_may_itself_wrap_midnight() {
    let est = estimator(&[(at(1, 23, 50), at(2, 0, 10)), (at(2, 23, 55), at(3, 0, 20))]);

    let estimate = est.estimate().unwrap();
    assert_eq!(estimate.earliest_tod, hm(23, 55));
    assert_eq!(estimate.latest_tod, hm(0, 10));
    assert_eq!(estimate.support, 2);
    assert_eq!(est.predict_next(at(10, 23, 58)), Some(at(11, 0, 10)));
}

#[test]
fn bracket_of_a_day_or_more_is_rejected_and_ignored() {
    let est = ResetEstimator::default();

    assert_eq!(
        est.clone().with_bracket(at(1, 6, 0), at(2, 6, 0)),
        Err(BracketError::Uninformative)
    );
    assert_eq!(
        est.with_bracket(at(1, 6, 0), at(3, 0, 0)),
        Err(BracketError::Uninformative)
    );

    let mut est = estimator(&[(at(1, 6, 0), at(1, 7, 0))]);
    assert!(est.record_bracket(at(2, 1, 0), at(3, 2, 0)).is_err());
    assert_eq!(est.estimate().unwrap().sample_size, 1);
}

#[test]
fn empty_or_reversed_bracket_is_rejected() {
    let est = ResetEstimator::default();

    assert_eq!(
        est.clone().with_bracket(at(1, 6, 0), at(1, 6, 0)),
        Err(BracketError::Empty)
    );
    assert_eq!(
        est.with_bracket(at(1, 7, 0), at(1, 6, 0)),
        Err(BracketError::Empty)
    );
}

#[test]
fn history_is_bounded_and_drops_the_oldest() {
    let capacity = NonZeroUsize::new(3).unwrap();
    let est = (1..=4).fold(ResetEstimator::new(capacity), |est, day| {
        est.with_bracket(at(day, 6, 0), at(day, 7, 0)).unwrap()
    });

    let starts: Vec<Timestamp> = est.brackets().iter().map(Bracket::start).collect();
    assert_eq!(starts, vec![at(2, 6, 0), at(3, 6, 0), at(4, 6, 0)]);
}

#[test]
fn default_capacity_is_fourteen() {
    assert_eq!(DEFAULT_CAPACITY.get(), 14);
    let est = (1..=20).fold(ResetEstimator::default(), |est, day| {
        est.with_bracket(at(day, 6, 0), at(day, 7, 0)).unwrap()
    });

    assert_eq!(est.brackets().len(), 14);
    assert_eq!(est.brackets()[0].start(), at(7, 6, 0));
}

#[test]
fn predict_next_returns_today_when_before_and_tomorrow_when_at_or_after() {
    let est = estimator(&[(at(1, 6, 0), at(1, 7, 0))]);

    assert_eq!(est.predict_next(at(15, 6, 59)), Some(at(15, 7, 0)));
    assert_eq!(est.predict_next(at(15, 7, 0)), Some(at(16, 7, 0)));
    assert_eq!(est.predict_next(at(15, 8, 0)), Some(at(16, 7, 0)));
}

#[test]
fn tie_prefers_interval_overlapping_most_recent_bracket() {
    // Two disjoint brackets, equal support; the newer one wins even
    // though it is later in the day.
    let est = estimator(&[(at(1, 3, 0), at(1, 4, 0)), (at(2, 10, 0), at(2, 11, 0))]);

    let estimate = est.estimate().unwrap();
    assert_eq!(estimate.earliest_tod, hm(10, 0));
    assert_eq!(estimate.latest_tod, hm(11, 0));
    assert_eq!(estimate.support, 1);
}

#[test]
fn tie_prefers_most_recent_by_end_not_insertion_order() {
    // Recorded out of order: the 10:00 bracket is older in absolute time.
    let est = estimator(&[(at(2, 3, 0), at(2, 4, 0)), (at(1, 10, 0), at(1, 11, 0))]);

    assert_eq!(est.estimate().unwrap().latest_tod, hm(4, 0));
}

#[test]
fn remaining_tie_goes_to_earliest_time_of_day() {
    // The most recent bracket overlaps both supported intervals.
    let est = estimator(&[
        (at(1, 5, 0), at(1, 6, 0)),
        (at(2, 1, 0), at(2, 2, 0)),
        (at(3, 0, 30), at(3, 6, 30)),
    ]);

    let estimate = est.estimate().unwrap();
    assert_eq!(estimate.earliest_tod, hm(1, 0));
    assert_eq!(estimate.latest_tod, hm(2, 0));
    assert_eq!(estimate.support, 2);
}

#[test]
fn touching_brackets_do_not_intersect() {
    // (06:00, 07:00] and (07:00, 08:00] share no instant.
    let est = estimator(&[(at(1, 6, 0), at(1, 7, 0)), (at(2, 7, 0), at(2, 8, 0))]);

    assert_eq!(est.estimate().unwrap().support, 1);
}

#[test]
fn bracket_history_round_trips_through_json() {
    let est = estimator(&[(at(1, 6, 0), at(1, 8, 0)), (at(2, 23, 50), at(3, 0, 10))]);

    let json = serde_json::to_string(est.brackets()).unwrap();
    let brackets: Vec<Bracket> = serde_json::from_str(&json).unwrap();
    let restored = ResetEstimator::from_brackets(DEFAULT_CAPACITY, brackets);

    assert_eq!(restored, est);
    assert!(json.contains("\"start\""));
    assert!(json.contains("\"end\""));
}

#[test]
fn deserialising_an_empty_bracket_fails() {
    let json = r#"{"start":"2026-01-01T07:00:00Z","end":"2026-01-01T06:00:00Z"}"#;

    assert!(serde_json::from_str::<Bracket>(json).is_err());
}

#[test]
fn from_brackets_drops_uninformative_and_bounds_to_capacity() {
    let brackets = vec![
        Bracket::new(at(1, 6, 0), at(3, 6, 0)).unwrap(),
        Bracket::new(at(2, 6, 0), at(2, 7, 0)).unwrap(),
        Bracket::new(at(3, 6, 0), at(3, 7, 0)).unwrap(),
        Bracket::new(at(4, 6, 0), at(4, 7, 0)).unwrap(),
    ];

    let est = ResetEstimator::from_brackets(NonZeroUsize::new(2).unwrap(), brackets);

    let starts: Vec<Timestamp> = est.brackets().iter().map(Bracket::start).collect();
    assert_eq!(starts, vec![at(3, 6, 0), at(4, 6, 0)]);
}
