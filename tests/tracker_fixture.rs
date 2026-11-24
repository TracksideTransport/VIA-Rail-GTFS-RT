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

    // Origin: Vancouver at 15:00 local on 2026-11-20. The tz database in use (2026) has British
    // Columbia on permanent UTC-7, so that is 22:00Z, which is also what the tracker's own
    // `-07:00` says. Departure only.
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

/// The tracker's UTC offsets are wrong for western zones in winter (Vancouver says -07:00 for
/// UTC-8, and so on), so every instant must come from the wall-clock digits and the stop's zone.
/// Formatting each resolved instant back in the stop's zone must reproduce the source digits.
#[test]
fn fixture_wall_clock_digits_survive_resolution() {
    const WALL_CLOCK: &str = "%Y-%m-%dT%H:%M:%S";
    let source: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(FIXTURE).unwrap();
    let snap = snapshot();
    assert_eq!(source.len(), snap.trains.len());

    let mut checked = 0;
    let mut check = |zone: &jiff::tz::TimeZone, raw: &serde_json::Value, got: Option<Timestamp>| {
        let Some(raw) = raw.as_str() else {
            assert_eq!(got, None, "a null time must be None");
            return;
        };
        let Some(instant) = got else {
            assert_eq!(raw, "&mdash;", "only the placeholder may resolve to None");
            return;
        };
        let local = zone.to_datetime(instant).strftime(WALL_CLOCK).to_string();
        assert_eq!(local, raw[..19], "source {raw}");
        checked += 1;
    };

    for ((key, train_json), train) in source.iter().zip(&snap.trains) {
        let times = train_json["times"].as_array().unwrap();
        assert_eq!(times.len(), train.stops.len(), "{key}");
        for (raw, stop) in times.iter().zip(&train.stops) {
            let zone = jiff::tz::TimeZone::get(&stop.tz).unwrap();
            check(&zone, &raw["scheduled"], stop.scheduled);
            check(&zone, &raw["estimated"], stop.estimated);
            for (name, event) in [("arrival", &stop.arrival), ("departure", &stop.departure)] {
                let Some(event) = event else {
                    assert!(raw.get(name).is_none(), "{key} {name}");
                    continue;
                };
                for (field, got) in [
                    ("scheduled", event.scheduled),
                    ("estimated", event.estimated),
                ] {
                    // Some events omit `estimated`; the parser reports that as None too.
                    match raw[name].get(field) {
                        Some(value) => check(&zone, value, got),
                        None => assert_eq!(got, None, "{key} {name}.{field}"),
                    }
                }
            }
        }
    }
    // 803 scheduled + 570 estimated on the stops, 739 + 729 on arrivals, 743 + 733 on departures,
    // less 397 that are null in the source (for example an event with `"estimated": null`).
    assert_eq!(checked, 3920);
}
