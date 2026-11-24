//! The parser against the committed real tracker snapshot (`tests/fixtures/allData.json`).
//!
//! The expected counts were taken from the file itself; refreshing the fixture means updating them.

use jiff::{Timestamp, civil::date};
use via_rail_gtfs_rt::tracker::{TrackerSnapshot, parse_tracker};

const FIXTURE: &[u8] = include_bytes!("fixtures/allData.json");

fn snapshot() -> TrackerSnapshot {
    parse_tracker(FIXTURE).unwrap()
}

#[test]
fn fixture_parses_64_trains() {
    let snap = snapshot();
    assert_eq!(snap.trains.len(), 64);
    assert_eq!(snap.skipped, 0);
}

#[test]
fn fixture_trains_keep_response_order() {
    let snap = snapshot();
    let first: Vec<_> = snap
        .trains
        .iter()
        .take(4)
        .map(|t| t.number.as_str())
        .collect();
    // Keys "2 (11-20)", "1 (11-22)", "693 (11-22)", "2 (11-23)".
    assert_eq!(first, ["2", "1", "693", "2"]);
}

#[test]
fn fixture_positions_and_flags() {
    let snap = snapshot();
    let with_position = snap.trains.iter().filter(|t| t.position.is_some()).count();
    assert_eq!(with_position, 23);
    assert_eq!(snap.trains.len() - with_position, 41);
    // `poll` is only sent together with a position.
    assert!(
        snap.trains
            .iter()
            .all(|t| t.poll.is_some() == t.position.is_some())
    );
    assert_eq!(snap.trains.iter().filter(|t| t.departed).count(), 36);
    assert_eq!(snap.trains.iter().filter(|t| t.arrived).count(), 11);
}

#[test]
fn fixture_first_train_in_detail() {
    let snap = snapshot();
    let train = &snap.trains[0];
    assert_eq!(train.number, "2");
    assert_eq!(train.service_date, date(2026, 11, 20));
    assert_eq!(
        train.poll,
        Some("2026-11-24T17:08:55Z".parse::<Timestamp>().unwrap())
    );
    assert!(train.departed);
    assert!(!train.arrived);

    let position = train.position.as_ref().unwrap();
    assert_eq!(position.lat, 44.9713);
    assert_eq!(position.lng, -79.5595);
    assert_eq!(position.speed_kmh, Some(67.0));
    assert_eq!(position.bearing, Some(147.17));

    assert_eq!(train.alerts.len(), 1);
    assert_eq!(train.alerts[0].header.en, "General advisory");
    assert_eq!(train.alerts[0].header.fr, "Avis général");
    assert_eq!(train.alerts[0].url.en, "");

    // Origin: Vancouver at 15:00 -07:00 (the offset as the tracker writes it); departure only.
    let origin = &train.stops[0];
    assert_eq!(origin.code, "VCVR");
    assert_eq!(origin.tz, "America/Vancouver");
    let expected: Timestamp = "2026-11-20T22:00:00Z".parse().unwrap();
    assert_eq!(origin.scheduled, Some(expected));
    assert_eq!(origin.arrival, None);
    assert_eq!(origin.departure.as_ref().unwrap().scheduled, Some(expected));
}

#[test]
fn fixture_stop_shapes() {
    let snap = snapshot();
    let stops: Vec<_> = snap.trains.iter().flat_map(|t| &t.stops).collect();
    assert_eq!(stops.len(), 803);
    assert!(stops.iter().all(|s| !s.code.is_empty() && !s.tz.is_empty()));
    assert!(stops.iter().all(|s| s.scheduled.is_some()));
    // 233 stops carry the literal placeholder "&mdash;" instead of an estimate (the same stops
    // that lack `diff`/`diffMin`); that becomes None without dropping the stop.
    assert_eq!(stops.iter().filter(|s| s.estimated.is_none()).count(), 233);
    // Every train has an origin (no arrival); 60 of them also have a terminus (no departure).
    assert_eq!(stops.iter().filter(|s| s.arrival.is_none()).count(), 64);
    assert_eq!(stops.iter().filter(|s| s.departure.is_none()).count(), 60);
    assert!(snap.trains.iter().all(|t| !t.stops.is_empty()));
    assert_eq!(
        snap.trains.iter().filter(|t| !t.alerts.is_empty()).count(),
        18
    );
}
