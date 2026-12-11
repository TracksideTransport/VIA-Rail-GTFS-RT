//! Matching tracker trains to static trips, and tracker stops to a trip's stop times.
//!
//! Invariant: a train is matched to a trip only when exactly one candidate is defensible; every
//! other case is reported as an outcome to skip and count, never guessed. When several trips run
//! on the service day, all of them are measured at the same tracker stop, and one that cannot be
//! measured there makes the train ambiguous rather than being left out. Stops are aligned in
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
/// runs on the train's service date. If several remain, they are all compared at one reference
/// stop: the first tracker stop that has a scheduled time and whose code resolves through
/// `stops.stop_code`. The tracker's departure there is compared with the static departure, or,
/// if the tracker gives only an arrival, its arrival with the static arrival. Static times are
/// read in the agency's time zone, as GTFS defines them, whatever the stop's own zone. A candidate
/// that calls at the reference stop more than once is measured by its closest visit.
///
/// A candidate within [`FIRST_STOP_TOLERANCE`] (inclusive) is consistent, and the one consistent
/// candidate with the strictly smallest difference wins. The result is
/// [`MatchOutcome::Ambiguous`] if there is no reference stop, if any candidate has no timed call
/// there (it cannot be ruled out), if no candidate is consistent, or if the smallest difference
/// is tied.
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

/// The one tracker stop every candidate is compared at.
struct Reference<'f> {
    /// The static `stop_id` the tracker stop's code resolves to.
    stop_id: &'f str,
    /// The tracker's scheduled time there.
    time: Timestamp,
    /// Whether `time` is a departure (otherwise an arrival).
    is_departure: bool,
}

/// The first tracker stop that has a scheduled time and whose code resolves to a static stop.
fn reference_stop<'f>(feed: &'f StaticFeed, train: &Train) -> Option<Reference<'f>> {
    train.stops.iter().find_map(|stop| {
        let (time, is_departure) = tracker_scheduled(stop)?;
        let stop_id = feed.stop_id_for_code(&stop.code)?;
        Some(Reference {
            stop_id,
            time,
            is_departure,
        })
    })
}

/// Picks the one candidate whose schedule at the reference stop is strictly closest to the
/// tracker's, within the tolerance. If any candidate cannot be compared there, none is picked.
fn closest_to_schedule<'a>(
    feed: &StaticFeed,
    train: &Train,
    candidates: &[&'a Trip],
) -> MatchOutcome<'a> {
    let Some(reference) = reference_stop(feed, train) else {
        return MatchOutcome::Ambiguous;
    };
    let mut best: Option<(&'a Trip, SignedDuration)> = None;
    let mut tied = false;
    for &trip in candidates {
        let Some(difference) = schedule_difference(feed, trip, train, &reference) else {
            // An uncomparable candidate cannot be ruled out.
            return MatchOutcome::Ambiguous;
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

/// The absolute difference between the tracker's time at the reference stop and `trip`'s, taking
/// the closest visit if the trip calls there more than once. Static times are read in the
/// agency's zone. `None` if the trip has no timed call there whose time can be represented.
fn schedule_difference(
    feed: &StaticFeed,
    trip: &Trip,
    train: &Train,
    reference: &Reference<'_>,
) -> Option<SignedDuration> {
    let zone = feed.agency_timezone();
    trip.stop_times
        .iter()
        .filter(|st| st.stop_id == reference.stop_id)
        .filter_map(|st| static_secs(st, reference.is_departure))
        .filter_map(|secs| gtfs_time_to_timestamp(train.service_date, secs, zone).ok())
        .map(|static_time| reference.time.duration_since(static_time).abs())
        .min()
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
    // runs; T6 calls at A, B, then A again; T7 has an untimed call at C. The later groups each
    // serve one matching test below and are described there.
    const TRIPS: &str = "route_id,service_id,trip_id,trip_short_name\n\
        R1,S1,T1,10\nR1,S1,T2,10\nR1,S1,T3,30\nR1,S1,T4,30\nR1,S2,T5,40\nR1,S1,T6,50\n\
        R1,S1,T7,60\nR1,S1,T21Y,21\nR1,S1,T21X,21\nR1,S1,T22Y,22\nR1,S1,T22Z,22\n\
        R1,S1,T70N,70\nR1,S1,T70F,70\nR1,S1,T71F,71\nR1,S1,T71N,71\nR1,S1,T80A,80\nR1,S1,T80B,80\n\
        R1,S1,T90A,90\nR1,S1,T90B,90\nR1,S1,T55A,55\nR1,S1,T55B,55\n\
        R1,S1,T33A,33\nR1,S1,T33B,33\n";
    const STOP_TIMES: &str = "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
        T1,08:00:00,08:00:00,A,1\nT1,09:00:00,09:00:00,B,2\n\
        T2,08:00:00,08:00:00,A,1\nT2,09:00:00,09:00:00,B,2\n\
        T3,07:00:00,07:00:00,A,1\nT3,08:00:00,08:00:00,B,2\n\
        T4,09:00:00,09:00:00,A,1\nT4,10:00:00,10:00:00,B,2\n\
        T5,08:00:00,08:00:00,A,1\n\
        T6,08:00:00,08:00:00,A,1\nT6,09:00:00,09:00:00,B,2\nT6,10:00:00,10:00:00,A,3\n\
        T7,08:00:00,08:00:00,A,1\nT7,,,C,2\nT7,10:00:00,10:00:00,B,3\n\
        T21Y,14:17:00,14:17:00,A,1\nT21Y,15:00:00,15:00:00,B,2\n\
        T21X,15:00:00,15:00:00,B,1\nT21X,15:30:00,15:30:00,C,2\n\
        T22Y,14:17:00,14:17:00,A,1\nT22Y,15:01:00,15:01:00,B,2\n\
        T22Z,14:20:00,14:20:00,A,1\nT22Z,15:00:00,15:00:00,B,2\n\
        T70N,10:01:00,10:01:00,A,1\nT70F,10:03:00,10:03:00,A,1\n\
        T71F,10:03:00,10:03:00,A,1\nT71N,10:01:00,10:01:00,A,1\n\
        T80A,08:00:00,08:00:00,A,1\nT80A,09:00:00,09:00:00,B,2\n\
        T80B,,,A,1\nT80B,09:00:00,09:00:00,B,2\n\
        T90A,08:00:00,08:20:00,A,1\nT90A,09:00:00,09:00:00,B,2\n\
        T90B,08:20:00,08:40:00,A,1\nT90B,09:20:00,09:20:00,B,2\n\
        T55A,08:00:00,08:00:00,A,1\nT55A,09:00:00,09:00:00,B,2\nT55A,10:00:00,10:00:00,A,3\n\
        T55B,10:03:00,10:03:00,A,1\nT55B,11:00:00,11:00:00,B,2\n\
        T33A,15:00:00,15:00:00,V,1\nT33B,12:00:00,12:00:00,V,1\n";
    const STOPS: &str = "stop_id,stop_code,stop_name,stop_timezone\n\
        A,AAA,Alpha,America/Toronto\nB,BBB,Beta,America/Toronto\nC,CCC,Gamma,America/Toronto\n\
        V,VVV,Vancouver,America/Vancouver\n";
    const CALENDAR: &str = "service_id,start_date,end_date,monday,tuesday,wednesday,thursday,friday,saturday,sunday\n\
        S1,20260101,20261231,1,1,1,1,1,1,1\nS2,20260101,20261231,0,0,0,0,0,0,0\n";
    const AGENCY: &str =
        "agency_name,agency_url,agency_timezone\nRail,https://example.com,America/Toronto\n";

    fn feed() -> StaticFeed {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for (name, body) in [
            ("trips.txt", TRIPS),
            ("stop_times.txt", STOP_TIMES),
            ("stops.txt", STOPS),
            ("calendar.txt", CALENDAR),
            ("agency.txt", AGENCY),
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
    fn reference_is_the_first_resolvable_scheduled_stop() {
        let feed = feed();
        // The origin has no scheduled time and an unknown code comes next, so B is the reference
        // stop: T3 is due there at 08:00, T4 at 10:00.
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

    /// The tracker's origin O (AAA) at 14:17:02, then P (BBB) at 15:00:00.
    fn origin_then_p(number: &str) -> Train {
        train(
            number,
            vec![
                stop("AAA", Some("2026-06-01T14:17:02-04:00")),
                stop("BBB", Some("2026-06-01T15:00:00-04:00")),
            ],
        )
    }

    #[test]
    fn short_variant_not_calling_at_the_reference_stop_is_ambiguous() {
        let feed = feed();
        // T21Y serves O at 14:17:00 (2 s off). T21X is a short variant that starts at P at
        // 15:00:00: measured at P it would be 0 s off and win, but it has no call at O, the one
        // reference stop, so it cannot be ruled out and the train is not guessed.
        assert_eq!(
            match_train(&feed, &origin_then_p("21")),
            MatchOutcome::Ambiguous
        );
    }

    #[test]
    fn candidates_are_all_compared_at_the_reference_stop() {
        let feed = feed();
        // Both serve O: T22Y at 14:17:00 (2 s off), T22Z at 14:20:00 (2 min 58 s off). At P,
        // T22Z would be exact and T22Y a minute off; O decides.
        assert_eq!(trip_id(match_train(&feed, &origin_then_p("22"))), "T22Y");
    }

    #[test]
    fn closest_of_several_within_tolerance_wins_in_either_order() {
        let feed = feed();
        // 1 min and 3 min off a tracker 10:00: both are within tolerance, the 1-minute one wins
        // whether it is listed first (70) or last (71).
        for (number, order, expected) in [
            ("70", ["T70N", "T70F"], "T70N"),
            ("71", ["T71F", "T71N"], "T71N"),
        ] {
            let listed: Vec<&str> = feed
                .trips_by_short_name(number)
                .iter()
                .map(|t| t.trip_id.as_str())
                .collect();
            assert_eq!(listed, order, "candidate order");
            let t = train(number, vec![stop("AAA", Some("2026-06-01T10:00:00-04:00"))]);
            assert_eq!(trip_id(match_train(&feed, &t)), expected);
        }
    }

    #[test]
    fn untimed_call_at_the_reference_stop_is_ambiguous() {
        let feed = feed();
        // T80A is exactly on time at A; T80B calls at A untimed, so it cannot be compared there.
        let t = train("80", vec![stop("AAA", Some("2026-06-01T08:00:00-04:00"))]);
        assert_eq!(match_train(&feed, &t), MatchOutcome::Ambiguous);
    }

    #[test]
    fn arrival_only_stop_compares_with_the_static_arrival() {
        let feed = feed();
        // At A, T90A arrives 08:00 and leaves 08:20; T90B arrives 08:20 and leaves 08:40.
        let arrival = TrackerStop {
            departure: None,
            ..stop("AAA", Some("2026-06-01T08:00:00-04:00"))
        };
        assert_eq!(arrival.departure, None);
        let t = train("90", vec![arrival]);
        assert_eq!(trip_id(match_train(&feed, &t)), "T90A");
        // A tracker departure at 08:40 is compared with the static departures instead.
        let t = train("90", vec![stop("AAA", Some("2026-06-01T08:40:00-04:00"))]);
        assert_eq!(trip_id(match_train(&feed, &t)), "T90B");
    }

    #[test]
    fn repeated_reference_stop_uses_the_closest_visit() {
        let feed = feed();
        // T55A calls at A at 08:00 and again at 10:00; T55B at 10:03. A tracker reference of
        // 10:00:30 at A is 30 s from T55A's second visit and 2 min 30 s from T55B.
        let t = train("55", vec![stop("AAA", Some("2026-06-01T10:00:30-04:00"))]);
        assert_eq!(trip_id(match_train(&feed, &t)), "T55A");
    }

    #[test]
    fn static_times_are_read_in_the_agency_zone() {
        let feed = feed();
        // Stop V is in Vancouver, but stop times count from noon minus 12h in the agency's zone
        // (Toronto). The tracker leaves V at 12:00 PDT, 19:00Z. T33A's 15:00:00 is 15:00 EDT,
        // 19:00Z: exact. T33B's 12:00:00 is 16:00Z, three hours off; read in the stop's own zone
        // it would instead be the exact one.
        let t = train("33", vec![stop("VVV", Some("2026-06-01T12:00:00-07:00"))]);
        assert_eq!(trip_id(match_train(&feed, &t)), "T33A");
    }

    #[test]
    fn tolerance_boundary_is_inclusive() {
        let feed = feed();
        // T4 leaves A at 09:00, T3 at 07:00.
        let t = train("30", vec![stop("AAA", Some("2026-06-01T09:05:00-04:00"))]);
        assert_eq!(trip_id(match_train(&feed, &t)), "T4");
        let t = train("30", vec![stop("AAA", Some("2026-06-01T06:55:00-04:00"))]);
        assert_eq!(trip_id(match_train(&feed, &t)), "T3");
        let t = train("30", vec![stop("AAA", Some("2026-06-01T09:05:01-04:00"))]);
        assert_eq!(match_train(&feed, &t), MatchOutcome::Ambiguous);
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
