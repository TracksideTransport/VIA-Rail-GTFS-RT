//! Matching tracker trains to static trips, and tracker stops to a trip's stop times.
//!
//! Invariant: a train is matched to a trip only when exactly one candidate is defensible; every
//! other case is reported as an outcome to skip and count, never guessed. Stops are aligned in
//! route order with a cursor that only moves forward, so a trip that calls at the same stop twice
//! gets each visit in turn, and a tracker stop that cannot be placed is counted, never assigned to
//! some other call.

use jiff::{SignedDuration, Timestamp};

use crate::static_feed::{StaticFeed, StopTime, Trip};
use crate::timeutil::gtfs_time_to_timestamp;
use crate::tracker::{TrackerStop, Train};

/// How far the tracker's scheduled time may be from the static schedule for a candidate trip to
/// count as consistent. The two disagree by seconds in practice (16:35:02 against 16:35:00).
pub const FIRST_STOP_TOLERANCE: SignedDuration = SignedDuration::from_secs(5 * 60);

/// The result of matching one tracker train to the static feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOutcome<'a> {
    /// Exactly one trip fits.
    Matched(&'a Trip),
    /// No static trip has the train's number as its short name.
    NoCandidate,
    /// Trips with the train's number exist, but none runs on the train's service date.
    Inactive,
    /// Several trips run on the service date and the tracker's schedule does not single one out.
    Ambiguous,
}

/// Matches `train` to a static trip.
///
/// Candidates are the trips whose `trip_short_name` is the train number, kept if their service
/// runs on the train's service date. If several remain, each is compared with the tracker at the
/// first tracker stop that has a scheduled time and that the candidate calls at with a timed
/// stop time. A candidate within [`FIRST_STOP_TOLERANCE`] is consistent; the single consistent
/// candidate with the smallest difference wins. A tie, or no consistent candidate, is
/// [`MatchOutcome::Ambiguous`].
#[must_use]
pub fn match_train<'a>(feed: &'a StaticFeed, train: &Train) -> MatchOutcome<'a> {
    let candidates = feed.trips_by_short_name(&train.number);
    if candidates.is_empty() {
        return MatchOutcome::NoCandidate;
    }
    let active: Vec<&'a Trip> = candidates
        .iter()
        .filter(|trip| feed.service_active(&trip.service_id, train.service_date))
        .collect();
    match active.as_slice() {
        [] => MatchOutcome::Inactive,
        [only] => MatchOutcome::Matched(only),
        several => closest_to_schedule(feed, train, several),
    }
}

/// Picks the one candidate whose schedule is strictly closest to the tracker's, within the
/// tolerance.
fn closest_to_schedule<'a>(
    feed: &StaticFeed,
    train: &Train,
    candidates: &[&'a Trip],
) -> MatchOutcome<'a> {
    let mut best: Option<(&'a Trip, SignedDuration)> = None;
    let mut tied = false;
    for &trip in candidates {
        let Some(difference) = schedule_difference(feed, trip, train) else {
            continue;
        };
        if difference > FIRST_STOP_TOLERANCE {
            continue;
        }
        match best {
            Some((_, smallest)) if difference > smallest => {}
            Some((_, smallest)) if difference == smallest => tied = true,
            _ => {
                best = Some((trip, difference));
                tied = false;
            }
        }
    }
    match best {
        Some((trip, _)) if !tied => MatchOutcome::Matched(trip),
        _ => MatchOutcome::Ambiguous,
    }
}

/// The absolute difference between the tracker's and `trip`'s schedule at the first tracker stop
/// where both have a time, or `None` if there is no such stop.
fn schedule_difference(feed: &StaticFeed, trip: &Trip, train: &Train) -> Option<SignedDuration> {
    train.stops.iter().find_map(|stop| {
        let (tracker_time, is_departure) = tracker_scheduled(stop)?;
        let stop_id = feed.stop_id_for_code(&stop.code)?;
        let secs = trip
            .stop_times
            .iter()
            .filter(|st| st.stop_id == stop_id)
            .find_map(|st| static_secs(st, is_departure))?;
        let zone = feed.stop_timezone(stop_id)?;
        let static_time = gtfs_time_to_timestamp(train.service_date, secs, zone).ok()?;
        Some(tracker_time.duration_since(static_time).abs())
    })
}

/// The tracker's scheduled time at `stop`, and whether it is a departure.
///
/// The departure is preferred: the tracker's top-level `scheduled` is the arrival at an
/// intermediate stop, and comparing it with a static departure would be off by the dwell time.
fn tracker_scheduled(stop: &TrackerStop) -> Option<(Timestamp, bool)> {
    match stop.departure.as_ref().and_then(|event| event.scheduled) {
        Some(departure) => Some((departure, true)),
        None => stop.scheduled.map(|scheduled| (scheduled, false)),
    }
}

/// The static time to compare with a tracker departure or arrival, falling back to the other one.
fn static_secs(stop_time: &StopTime, departure: bool) -> Option<u32> {
    if departure {
        stop_time.departure_secs.or(stop_time.arrival_secs)
    } else {
        stop_time.arrival_secs.or(stop_time.departure_secs)
    }
}

/// A tracker stop placed on one call of the matched trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlignedStop {
    /// GTFS `stop_id` of the call.
    pub stop_id: String,
    /// `stop_sequence` of the call within the trip.
    pub stop_sequence: u32,
    /// Index of the stop in [`Train::stops`].
    pub tracker_index: usize,
}

/// Aligns the train's stops to the trip's stop times, in order.
///
/// Each tracker stop's code is resolved through `stops.stop_code`, then looked for in
/// `trip.stop_times` at or after a cursor that moves past every call it places. A stop whose code
/// does not resolve, or whose stop is not found at or after the cursor, is left out. Alignment is
/// by stop, never by time, so untimed stops align like any other.
///
/// Returns the aligned stops in tracker order and the number of tracker stops left out.
#[must_use]
pub fn align_stops(feed: &StaticFeed, trip: &Trip, train: &Train) -> (Vec<AlignedStop>, usize) {
    let mut aligned = Vec::with_capacity(train.stops.len());
    let mut unresolved = 0;
    let mut cursor = 0;
    for (tracker_index, stop) in train.stops.iter().enumerate() {
        let hit = feed.stop_id_for_code(&stop.code).and_then(|stop_id| {
            trip.stop_times
                .iter()
                .enumerate()
                .skip(cursor)
                .find(|(_, stop_time)| stop_time.stop_id == stop_id)
        });
        match hit {
            Some((index, stop_time)) => {
                aligned.push(AlignedStop {
                    stop_id: stop_time.stop_id.clone(),
                    stop_sequence: stop_time.stop_sequence,
                    tracker_index,
                });
                cursor = index + 1;
            }
            None => unresolved += 1,
        }
    }
    (aligned, unresolved)
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use jiff::civil::date;

    use super::*;
    use crate::tracker::StopEvent;

    // T1 and T2 are identical; T3 and T4 differ only in their first departure; T5's service never
    // runs; T6 calls at A, B, then A again.
    const TRIPS: &str = "route_id,service_id,trip_id,trip_short_name\n\
        R1,S1,T1,10\nR1,S1,T2,10\nR1,S1,T3,30\nR1,S1,T4,30\nR1,S2,T5,40\nR1,S1,T6,50\n\
        R1,S1,T7,60\n";
    const STOP_TIMES: &str = "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
        T1,08:00:00,08:00:00,A,1\nT1,09:00:00,09:00:00,B,2\n\
        T2,08:00:00,08:00:00,A,1\nT2,09:00:00,09:00:00,B,2\n\
        T3,07:00:00,07:00:00,A,1\nT3,08:00:00,08:00:00,B,2\n\
        T4,09:00:00,09:00:00,A,1\nT4,10:00:00,10:00:00,B,2\n\
        T5,08:00:00,08:00:00,A,1\n\
        T6,08:00:00,08:00:00,A,1\nT6,09:00:00,09:00:00,B,2\nT6,10:00:00,10:00:00,A,3\n\
        T7,08:00:00,08:00:00,A,1\nT7,,,C,2\nT7,10:00:00,10:00:00,B,3\n";
    const STOPS: &str = "stop_id,stop_code,stop_name,stop_timezone\n\
        A,AAA,Alpha,America/Toronto\nB,BBB,Beta,America/Toronto\nC,CCC,Gamma,America/Toronto\n";
    const CALENDAR: &str = "service_id,start_date,end_date,monday,tuesday,wednesday,thursday,friday,saturday,sunday\n\
        S1,20260101,20261231,1,1,1,1,1,1,1\nS2,20260101,20261231,0,0,0,0,0,0,0\n";

    fn feed() -> StaticFeed {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for (name, body) in [
            ("trips.txt", TRIPS),
            ("stop_times.txt", STOP_TIMES),
            ("stops.txt", STOPS),
            ("calendar.txt", CALENDAR),
        ] {
            writer.start_file(name, options).unwrap();
            writer.write_all(body.as_bytes()).unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();
        StaticFeed::from_zip(&bytes, date(2026, 6, 1)).unwrap()
    }

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    /// A tracker stop with `scheduled` as both its scheduled time and its departure.
    fn stop(code: &str, scheduled: Option<&str>) -> TrackerStop {
        let scheduled = scheduled.map(ts);
        TrackerStop {
            code: code.to_owned(),
            tz: "America/Toronto".to_owned(),
            scheduled,
            estimated: None,
            arrival: None,
            departure: Some(StopEvent {
                scheduled,
                estimated: None,
            }),
        }
    }

    /// A train on 2026-06-01, a Monday.
    fn train(number: &str, stops: Vec<TrackerStop>) -> Train {
        Train {
            number: number.to_owned(),
            service_date: date(2026, 6, 1),
            position: None,
            poll: None,
            departed: false,
            arrived: false,
            stops,
            alerts: Vec::new(),
        }
    }

    fn trip_id(outcome: MatchOutcome<'_>) -> &str {
        match outcome {
            MatchOutcome::Matched(trip) => &trip.trip_id,
            other => panic!("expected a match, got {other:?}"),
        }
    }

    fn sequences(aligned: &[AlignedStop]) -> Vec<(usize, &str, u32)> {
        aligned
            .iter()
            .map(|a| (a.tracker_index, a.stop_id.as_str(), a.stop_sequence))
            .collect()
    }

    #[test]
    fn unknown_number_has_no_candidate() {
        let feed = feed();
        let t = train("99", vec![stop("AAA", Some("2026-06-01T08:00:00-04:00"))]);
        assert_eq!(match_train(&feed, &t), MatchOutcome::NoCandidate);
    }

    #[test]
    fn inactive_service_is_inactive() {
        let feed = feed();
        let t = train("40", vec![stop("AAA", Some("2026-06-01T08:00:00-04:00"))]);
        assert_eq!(match_train(&feed, &t), MatchOutcome::Inactive);
    }

    #[test]
    fn single_active_candidate_matches_without_times() {
        let feed = feed();
        let t = train("50", Vec::new());
        assert_eq!(trip_id(match_train(&feed, &t)), "T6");
    }

    #[test]
    fn identical_candidates_are_ambiguous() {
        let feed = feed();
        let t = train("10", vec![stop("AAA", Some("2026-06-01T08:00:00-04:00"))]);
        assert_eq!(match_train(&feed, &t), MatchOutcome::Ambiguous);
    }

    #[test]
    fn first_departure_picks_the_candidate_within_tolerance() {
        let feed = feed();
        // A couple of seconds off the static 09:00:00, as the real tracker can be.
        let t = train("30", vec![stop("AAA", Some("2026-06-01T09:00:02-04:00"))]);
        assert_eq!(trip_id(match_train(&feed, &t)), "T4");
        let t = train("30", vec![stop("AAA", Some("2026-06-01T06:56:00-04:00"))]);
        assert_eq!(trip_id(match_train(&feed, &t)), "T3");
    }

    #[test]
    fn no_candidate_within_tolerance_is_ambiguous() {
        let feed = feed();
        // 08:00 is an hour from both 07:00 and 09:00.
        let t = train("30", vec![stop("AAA", Some("2026-06-01T08:00:00-04:00"))]);
        assert_eq!(match_train(&feed, &t), MatchOutcome::Ambiguous);
        // Just past the tolerance of T4.
        let t = train("30", vec![stop("AAA", Some("2026-06-01T09:05:01-04:00"))]);
        assert_eq!(match_train(&feed, &t), MatchOutcome::Ambiguous);
    }

    #[test]
    fn several_candidates_without_comparable_times_are_ambiguous() {
        let feed = feed();
        let no_times = train("30", vec![stop("AAA", None)]);
        assert_eq!(match_train(&feed, &no_times), MatchOutcome::Ambiguous);
        let unknown_stop = train("30", vec![stop("ZZZ", Some("2026-06-01T09:00:00-04:00"))]);
        assert_eq!(match_train(&feed, &unknown_stop), MatchOutcome::Ambiguous);
    }

    #[test]
    fn comparison_uses_the_first_comparable_stop() {
        let feed = feed();
        // The origin has no scheduled time and an unknown code comes next, so B decides: T3 is
        // due there at 08:00, T4 at 10:00.
        let t = train(
            "30",
            vec![
                stop("AAA", None),
                stop("ZZZ", Some("2026-06-01T09:58:00-04:00")),
                stop("BBB", Some("2026-06-01T10:01:00-04:00")),
            ],
        );
        assert_eq!(trip_id(match_train(&feed, &t)), "T4");
    }

    #[test]
    fn repeated_stop_aligns_sequentially() {
        let feed = feed();
        let t = train(
            "50",
            vec![stop("AAA", None), stop("BBB", None), stop("AAA", None)],
        );
        let trip = &feed.trips_by_short_name("50")[0];
        let (aligned, unresolved) = align_stops(&feed, trip, &t);
        assert_eq!(unresolved, 0);
        assert_eq!(sequences(&aligned), [(0, "A", 1), (1, "B", 2), (2, "A", 3)]);
    }

    #[test]
    fn stop_behind_the_cursor_is_counted() {
        let feed = feed();
        let trip = &feed.trips_by_short_name("50")[0];
        // After B (sequence 2) only the second A is ahead; a second B has nowhere to go.
        let t = train(
            "50",
            vec![stop("BBB", None), stop("BBB", None), stop("AAA", None)],
        );
        let (aligned, unresolved) = align_stops(&feed, trip, &t);
        assert_eq!(unresolved, 1);
        assert_eq!(sequences(&aligned), [(0, "B", 2), (2, "A", 3)]);
    }

    #[test]
    fn unresolved_code_is_counted_not_misassigned() {
        let feed = feed();
        let trip = &feed.trips_by_short_name("50")[0];
        let t = train(
            "50",
            vec![stop("AAA", None), stop("CHRT", None), stop("BBB", None)],
        );
        let (aligned, unresolved) = align_stops(&feed, trip, &t);
        assert_eq!(unresolved, 1);
        assert_eq!(sequences(&aligned), [(0, "A", 1), (2, "B", 2)]);
    }

    #[test]
    fn codes_resolve_through_stop_code_not_stop_id() {
        let feed = feed();
        let trip = &feed.trips_by_short_name("50")[0];
        // "A" is a stop_id, not a stop_code.
        let t = train("50", vec![stop("A", None)]);
        let (aligned, unresolved) = align_stops(&feed, trip, &t);
        assert!(aligned.is_empty());
        assert_eq!(unresolved, 1);
    }

    #[test]
    fn untimed_stop_aligns() {
        let feed = feed();
        let trip = &feed.trips_by_short_name("60")[0];
        let t = train(
            "60",
            vec![stop("AAA", None), stop("CCC", None), stop("BBB", None)],
        );
        let (aligned, unresolved) = align_stops(&feed, trip, &t);
        assert_eq!(unresolved, 0);
        assert_eq!(sequences(&aligned), [(0, "A", 1), (1, "C", 2), (2, "B", 3)]);
    }
}
