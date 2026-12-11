//! Integration tests against the committed real VIA Rail static feed.

use jiff::civil::date;
use via_rail_gtfs_rt::static_feed::{StaticError, StaticFeed};

const ZIP: &[u8] = include_bytes!("fixtures/viarail.zip");

fn load() -> StaticFeed {
    StaticFeed::from_zip(ZIP, date(2026, 11, 24)).unwrap()
}

#[test]
fn fixture_loads() {
    let feed = load();
    assert_eq!(feed.trip_count(), 84);
    assert_eq!(feed.feed_end_date(), date(2027, 3, 3));
    let trip = &feed.trips_by_short_name("87")[0];
    assert_eq!(trip.trip_id, "499");
    assert_eq!(
        trip.stop_times.first().unwrap().departure_secs,
        Some(17 * 3600 + 40 * 60)
    );
    assert!(
        trip.stop_times
            .windows(2)
            .all(|w| w[0].stop_sequence < w[1].stop_sequence)
    );
}

#[test]
fn stop_code_resolves() {
    let feed = load();
    let stop = feed.stop_id_for_code("TRTO").unwrap();
    assert_eq!(feed.stop_timezone(stop), Some("America/Toronto"));
    assert_eq!(feed.stop_id_for_code("CHRT"), None);
}

#[test]
fn agency_timezone_is_toronto() {
    let feed = load();
    assert_eq!(feed.agency_timezone(), "America/Toronto");
    // Stops keep their own zones; stop times are not read in them.
    let vancouver = feed.stop_id_for_code("VCVR").unwrap();
    assert_eq!(feed.stop_timezone(vancouver), Some("America/Vancouver"));
}

#[test]
fn train_26_has_two_trips() {
    let trips = load().trips_by_short_name("26").to_vec();
    assert_eq!(trips.len(), 2);
    assert!(trips.iter().all(|t| t.short_name == "26"));
    assert_ne!(trips[0].trip_id, trips[1].trip_id);
}

#[test]
fn unknown_short_name_is_empty() {
    assert!(load().trips_by_short_name("99999").is_empty());
}

#[test]
fn calendar_exception_removes_service() {
    let feed = load();
    // Service 269 runs Tue/Thu/Sat; 2026-12-22 is a Tuesday and 2026-12-24 a Thursday that
    // calendar_dates.txt removes (exception_type 2).
    assert!(feed.service_active("269", date(2026, 12, 22)));
    assert!(!feed.service_active("269", date(2026, 12, 24)));
    assert!(
        !feed.service_active("269", date(2026, 12, 23)),
        "Wednesday is off"
    );
}

#[test]
fn expired_feed_rejected() {
    let err = StaticFeed::from_zip(ZIP, date(2027, 3, 4)).unwrap_err();
    assert!(matches!(err, StaticError::Expired { .. }), "{err}");
    assert!(StaticFeed::from_zip(ZIP, date(2027, 3, 3)).is_ok());
}

#[test]
fn times_past_24h_parse() {
    let feed = load();
    let trip = &feed.trips_by_short_name("1")[0];
    assert_eq!(trip.trip_id, "111");
    let secs = trip
        .stop_times
        .iter()
        .find(|s| s.stop_sequence == 14)
        .unwrap()
        .arrival_secs;
    assert_eq!(secs, Some(25 * 3600 + 38 * 60));
}

#[test]
fn untimed_flag_stops_are_kept() {
    let feed = load();
    for (name, trip_id, rows) in [
        ("690", "278", 50),
        ("691", "279", 50),
        ("693", "525", 71),
        ("692", "526", 71),
    ] {
        let trips = feed.trips_by_short_name(name);
        let trip = trips.iter().find(|t| t.trip_id == trip_id).unwrap();
        assert_eq!(trip.stop_times.len(), rows, "trip {trip_id}");
        assert_eq!(
            trip.stop_times
                .iter()
                .filter(|s| s.arrival_secs.is_none())
                .count(),
            16,
            "trip {trip_id}"
        );
    }
    let trip = &feed.trips_by_short_name("690")[0];
    for (seq, stop_id) in [
        (12, "383"),
        (14, "237"),
        (16, "235"),
        (18, "318"),
        (19, "356"),
        (20, "461"),
    ] {
        let st = trip
            .stop_times
            .iter()
            .find(|s| s.stop_sequence == seq)
            .unwrap();
        assert_eq!(st.stop_id, stop_id, "sequence {seq}");
        assert_eq!(
            (st.arrival_secs, st.departure_secs),
            (None, None),
            "sequence {seq}"
        );
    }
}
