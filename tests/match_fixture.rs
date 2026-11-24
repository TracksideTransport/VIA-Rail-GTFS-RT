//! The matcher against the committed real tracker snapshot and static feed.
//!
//! The expected counts were taken from the fixtures themselves; refreshing either fixture means
//! updating them.

use jiff::{SignedDuration, civil::date};
use via_rail_gtfs_rt::matcher::{MatchOutcome, align_stops, match_train};
use via_rail_gtfs_rt::static_feed::StaticFeed;
use via_rail_gtfs_rt::timeutil::gtfs_time_to_timestamp;
use via_rail_gtfs_rt::tracker::{Train, parse_tracker};

const TRACKER: &[u8] = include_bytes!("fixtures/allData.json");
const ZIP: &[u8] = include_bytes!("fixtures/viarail.zip");

fn feed() -> StaticFeed {
    StaticFeed::from_zip(ZIP, date(2026, 11, 24)).unwrap()
}

fn trains() -> Vec<Train> {
    parse_tracker(TRACKER).unwrap().trains
}

fn matched_trip_id(outcome: MatchOutcome<'_>) -> &str {
    match outcome {
        MatchOutcome::Matched(trip) => &trip.trip_id,
        other => panic!("expected a match, got {other:?}"),
    }
}

#[test]
fn all_live_fixture_trains_match_or_are_counted() {
    let feed = feed();
    let trains = trains();
    let mut matched = 0;
    let mut no_candidate = Vec::new();
    let mut other = Vec::new();
    for train in &trains {
        match match_train(&feed, train) {
            MatchOutcome::Matched(trip) => {
                assert_eq!(trip.short_name, train.number);
                matched += 1;
            }
            MatchOutcome::NoCandidate => no_candidate.push(train.number.as_str()),
            outcome => other.push((train.number.as_str(), outcome)),
        }
    }
    assert_eq!(trains.len(), 64);
    assert_eq!(matched, 62);
    // Toronto - Niagara Falls trains are not in VIA's static feed.
    assert_eq!(no_candidate, ["97", "98"]);
    assert!(other.is_empty(), "{other:?}");
}

#[test]
fn train_26_disambiguated_by_calendar() {
    let feed = feed();
    let trains = trains();
    let runs: Vec<&Train> = trains.iter().filter(|t| t.number == "26").collect();
    assert_eq!(runs.len(), 1);
    let run = runs[0];
    assert_eq!(run.service_date, date(2026, 11, 24));
    // Trip 541 (service 541, every day but Friday) and trip 95 (service 95, Fridays only) both
    // leave Ottawa at 14:17. On Tuesday 2026-11-24 only 541 runs.
    assert_eq!(feed.trips_by_short_name("26").len(), 2);
    assert_eq!(matched_trip_id(match_train(&feed, run)), "541");
    // The same run on Friday 2026-11-27 belongs to trip 95.
    let friday = Train {
        service_date: date(2026, 11, 27),
        ..run.clone()
    };
    assert_eq!(matched_trip_id(match_train(&feed, &friday)), "95");
}

#[test]
fn inactive_service_is_inactive() {
    let feed = feed();
    let trains = trains();
    let run = trains.iter().find(|t| t.number == "26").unwrap();
    // Train 26 has trips, but services 541 (to 2027-07-05) and 95 (to 2030-12-31) have both
    // ended by 2031-01-01.
    let out_of_calendar = Train {
        service_date: date(2031, 1, 1),
        ..run.clone()
    };
    assert_eq!(match_train(&feed, &out_of_calendar), MatchOutcome::Inactive);
}

#[test]
fn unresolved_code_is_counted_not_misassigned() {
    let feed = feed();
    let trains = trains();
    let run = trains.iter().find(|t| t.number == "600").unwrap();
    let trip = match match_train(&feed, run) {
        MatchOutcome::Matched(trip) => trip,
        other => panic!("expected a match, got {other:?}"),
    };
    assert_eq!(trip.trip_id, "537");
    let (aligned, unresolved) = align_stops(&feed, trip, run);
    // 44 tracker stops: CHRT has no stop_code in the static feed, the other 43 are the trip's
    // 43 calls.
    assert_eq!(run.stops.len(), 44);
    assert_eq!(unresolved, 1);
    assert_eq!(aligned.len(), 43);
    let chrt = run.stops.iter().position(|s| s.code == "CHRT").unwrap();
    assert!(aligned.iter().all(|a| a.tracker_index != chrt));
    // The neighbours of CHRT keep their own calls: Shawinigan (37) and Saint-Paulin (38).
    let around: Vec<_> = aligned
        .iter()
        .filter(|a| a.tracker_index + 1 == chrt || a.tracker_index == chrt + 1)
        .map(|a| (a.stop_id.as_str(), a.stop_sequence))
        .collect();
    assert_eq!(around, [("459", 37), ("130", 38)]);
}

#[test]
fn every_matched_train_aligns_in_order() {
    let feed = feed();
    for train in &trains() {
        let MatchOutcome::Matched(trip) = match_train(&feed, train) else {
            continue;
        };
        let (aligned, unresolved) = align_stops(&feed, trip, train);
        assert_eq!(
            aligned.len() + unresolved,
            train.stops.len(),
            "{}",
            train.number
        );
        assert!(
            aligned
                .windows(2)
                .all(|w| w[0].stop_sequence < w[1].stop_sequence
                    && w[0].tracker_index < w[1].tracker_index),
            "{}",
            train.number
        );
    }
}

#[test]
fn vancouver_departure_is_read_in_the_agency_zone() {
    let feed = feed();
    let trains = trains();
    let runs: Vec<&Train> = trains
        .iter()
        .filter(|t| t.stops.first().is_some_and(|s| s.code == "VCVR"))
        .collect();
    // Train 2 leaves Vancouver on 2026-11-20 and 2026-11-23.
    let dates: Vec<_> = runs
        .iter()
        .map(|t| (t.number.as_str(), t.service_date))
        .collect();
    assert_eq!(
        dates,
        [("2", date(2026, 11, 20)), ("2", date(2026, 11, 23))]
    );
    for run in runs {
        let MatchOutcome::Matched(trip) = match_train(&feed, run) else {
            panic!("train 2 on {} should match", run.service_date);
        };
        let (aligned, _) = align_stops(&feed, trip, run);
        let first = aligned.first().unwrap();
        assert_eq!(first.tracker_index, 0);
        let secs = trip
            .stop_times
            .iter()
            .find(|st| st.stop_sequence == first.stop_sequence)
            .and_then(|st| st.departure_secs)
            .unwrap();
        assert_eq!(secs, 17 * 3600, "static 17:00:00");
        // The tracker says 15:00 at -07:00, which is 22:00Z: 17:00 in Toronto (EST).
        let tracker = run.stops[0].departure.as_ref().unwrap().scheduled.unwrap();
        let agency =
            gtfs_time_to_timestamp(run.service_date, secs, feed.agency_timezone()).unwrap();
        assert_eq!(tracker.duration_since(agency), SignedDuration::ZERO);
        // Read in the stop's own zone, 17:00 in Vancouver (UTC-7 there in November 2026, as the
        // tracker's offset also shows) would be two hours late.
        let zone = feed.stop_timezone(&first.stop_id).unwrap();
        assert_eq!(zone, "America/Vancouver");
        let local = gtfs_time_to_timestamp(run.service_date, secs, zone).unwrap();
        assert_eq!(local.duration_since(tracker), SignedDuration::from_hours(2));
    }
}
