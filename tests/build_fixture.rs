//! The feed builders against the committed real tracker snapshot and static feed.
//!
//! `now` is pinned to the latest `poll` in the snapshot (2026-11-24T17:09:01Z), so the result
//! does not depend on the clock. The expected counts were taken from the fixtures; refreshing
//! either fixture means updating them.

use std::collections::HashSet;

use jiff::{SignedDuration, Timestamp, civil::date};
use prost::Message;
use via_rail_gtfs_rt::build::{BuildParams, Counters, build_bundle};
use via_rail_gtfs_rt::gtfs_rt::{FeedMessage, feed_header};
use via_rail_gtfs_rt::matcher::{MatchOutcome, match_train};
use via_rail_gtfs_rt::static_feed::StaticFeed;
use via_rail_gtfs_rt::tracker::{TrackerSnapshot, parse_tracker};

const TRACKER: &[u8] = include_bytes!("fixtures/allData.json");
const ZIP: &[u8] = include_bytes!("fixtures/viarail.zip");

const STALE_AFTER: SignedDuration = SignedDuration::from_secs(10 * 60);

fn feed() -> StaticFeed {
    StaticFeed::from_zip(ZIP, date(2026, 11, 24)).unwrap()
}

fn latest_poll(snap: &TrackerSnapshot) -> Timestamp {
    snap.trains.iter().filter_map(|t| t.poll).max().unwrap()
}

fn params(now: Timestamp) -> BuildParams {
    BuildParams {
        now,
        stale_after: STALE_AFTER,
        drift_threshold: SignedDuration::from_mins(5),
    }
}

#[test]
fn fixture_bundle_decodes_and_counts() {
    let feed = feed();
    let snap = parse_tracker(TRACKER).unwrap();
    let now = latest_poll(&snap);
    assert_eq!(now, "2026-11-24T17:09:01Z".parse::<Timestamp>().unwrap());
    let (bundle, counters) = build_bundle(&feed, &snap, &params(now));

    // 62 trains match (as in the matcher's fixture test), but two of them last reported long
    // before the latest poll: 2 (service day 11-23) 1599 s and 185 1233 s before it, past the
    // 10-minute limit. They count as stale only. 97 and 98 have no static trip. The unresolved
    // stops are CHRT on 600 and on 604 (no stop_code in the static feed), and Coteau (COTO) on
    // 26, which its trip 541 does not call at. Static stop times count in the agency's zone
    // (Toronto), and read that way the stops west of Ontario agree with the tracker. One train
    // drifts for real: 2 (11-20) at Gogama (GOGA), where the tracker schedules 22:02 on 11-23 and
    // trip 112 has 95:22:00 (23:22). The neighbours agree in both sources (Foleyet 21:42,
    // Westree 23:59), and 22:02 would cover the 92 km from Foleyet in 20 minutes, so the
    // tracker's time is the odd one.
    assert_eq!(
        counters,
        Counters {
            matched: 60,
            no_candidate: 2,
            inactive: 0,
            ambiguous: 0,
            unresolved_stops: 3,
            stale: 2,
            schedule_drift: 1,
            non_monotonic_stops: 0,
        }
    );

    let tu = FeedMessage::decode(bundle.trip_updates.as_slice()).unwrap();
    let vp = FeedMessage::decode(bundle.vehicle_positions.as_slice()).unwrap();
    let alerts = FeedMessage::decode(bundle.alerts.as_slice()).unwrap();
    for message in [&tu, &vp, &alerts] {
        assert_eq!(message.header.gtfs_realtime_version, "2.0");
        assert_eq!(
            message.header.incrementality,
            Some(feed_header::Incrementality::FullDataset as i32)
        );
        assert_eq!(
            message.header.timestamp,
            Some(u64::try_from(now.as_second()).unwrap())
        );
        let ids: HashSet<_> = message.entity.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids.len(), message.entity.len(), "entity ids are unique");
    }

    // A vehicle for every fresh, matched train that reported a position: 23 positioned trains,
    // less the two stale ones.
    let fresh_positioned_matched = snap
        .trains
        .iter()
        .filter(|t| t.position.is_some())
        .filter(|t| t.poll.is_some_and(|p| now.duration_since(p) <= STALE_AFTER))
        .filter(|t| matches!(match_train(&feed, t), MatchOutcome::Matched(_)))
        .count();
    assert_eq!(fresh_positioned_matched, 21);
    assert_eq!(vp.entity.len(), 21);
    assert!(vp.entity.iter().all(|e| {
        let vehicle = e.vehicle.as_ref().unwrap();
        vehicle.timestamp.is_some() && vehicle.position.is_some()
    }));

    // Trip updates for the 23 fresh trains in service (departed, not arrived) and two that have
    // not departed but already have estimates. The other trains that have not departed carry
    // only "&mdash;" estimates, and all 10 matched arrived trains reached their terminus more
    // than ARRIVED_GRACE before now.
    let in_service = snap
        .trains
        .iter()
        .filter(|t| t.departed && !t.arrived)
        .filter(|t| t.poll.is_none_or(|p| now.duration_since(p) <= STALE_AFTER))
        .count();
    assert_eq!(in_service, 23);
    assert_eq!(tu.entity.len(), 25);
    let not_departed: Vec<_> = snap
        .trains
        .iter()
        .filter(|t| !t.departed)
        .filter_map(|t| match match_train(&feed, t) {
            MatchOutcome::Matched(trip) => Some(format!(
                "tu-{}-{}",
                trip.trip_id,
                t.service_date.strftime("%Y%m%d")
            )),
            _ => None,
        })
        .filter(|id| tu.entity.iter().any(|e| &e.id == id))
        .collect();
    // 644 and 67 have not left yet but already carry on-time estimates.
    assert_eq!(not_departed, ["tu-519-20261124", "tu-454-20261124"]);
    assert!(tu.entity.iter().all(|e| {
        let update = e.trip_update.as_ref().unwrap();
        e.id.starts_with("tu-")
            && !update.stop_time_update.is_empty()
            && update
                .stop_time_update
                .windows(2)
                .all(|w| w[0].stop_sequence < w[1].stop_sequence)
    }));

    // The snapshot has 14 distinct alerts: the "General advisory" on six trains, the 693 detour
    // on both runs of 693, and twelve one-train "Enroute delay" notices. None has a url.
    let summary: Vec<(&str, &str, Vec<String>)> = alerts
        .entity
        .iter()
        .map(|e| {
            let alert = e.alert.as_ref().unwrap();
            assert_eq!(alert.url, None);
            for text in [&alert.header_text, &alert.description_text] {
                let languages: Vec<_> = text
                    .as_ref()
                    .unwrap()
                    .translation
                    .iter()
                    .map(|t| t.language.as_deref())
                    .collect();
                assert_eq!(languages, [Some("en"), Some("fr")]);
            }
            let informed = alert
                .informed_entity
                .iter()
                .map(|selector| {
                    let trip = selector.trip.as_ref().unwrap();
                    format!(
                        "{}-{}",
                        trip.trip_id.as_deref().unwrap(),
                        trip.start_date.as_deref().unwrap()
                    )
                })
                .collect();
            let header = &alert.header_text.as_ref().unwrap().translation[0].text;
            (e.id.as_str(), header.as_str(), informed)
        })
        .collect();
    assert_eq!(summary.len(), 14);
    // The stale 2 (11-23) carries the advisory too but informs nothing.
    assert_eq!(
        summary[0],
        (
            "alert-1",
            "General advisory",
            vec![
                "112-20261120".to_owned(),
                "111-20261122".to_owned(),
                "525-20261122".to_owned(),
                "525-20261124".to_owned(),
                "278-20261124".to_owned(),
            ]
        )
    );
    assert_eq!(
        summary[1],
        (
            "alert-2",
            "Train 693 - Detour between Winnipeg and Canora",
            vec!["525-20261122".to_owned(), "525-20261124".to_owned()]
        )
    );
    assert!(
        summary[2..]
            .iter()
            .enumerate()
            .all(|(i, (id, header, informed))| {
                *id == format!("alert-{}", i + 3)
                    && header.ends_with("Enroute delay")
                    && informed.len() == 1
            })
    );

    // Encoding is deterministic.
    let (again, _) = build_bundle(&feed, &snap, &params(now));
    assert_eq!(again, bundle);
}

#[test]
fn fixture_two_live_runs_of_train_2_have_distinct_vehicle_ids() {
    let feed = feed();
    let snap = parse_tracker(TRACKER).unwrap();
    let now = latest_poll(&snap);
    // Train 2 has two positioned runs: service days 11-20 (polled 17:08:55Z) and 11-23 (polled
    // 16:42:22Z, 1599 s before `now`). A 30-minute limit keeps both fresh.
    let runs: Vec<_> = snap
        .trains
        .iter()
        .filter(|t| t.number == "2")
        .map(|t| (t.service_date, t.poll, t.position.is_some()))
        .collect();
    assert_eq!(
        runs,
        [
            (
                date(2026, 11, 20),
                Some("2026-11-24T17:08:55Z".parse().unwrap()),
                true
            ),
            (
                date(2026, 11, 23),
                Some("2026-11-24T16:42:22Z".parse().unwrap()),
                true
            ),
        ]
    );
    let p = BuildParams {
        stale_after: SignedDuration::from_mins(30),
        ..params(now)
    };
    let (bundle, counters) = build_bundle(&feed, &snap, &p);
    assert_eq!((counters.stale, counters.matched), (0, 62));

    let vp = FeedMessage::decode(bundle.vehicle_positions.as_slice()).unwrap();
    // Every positioned train is fresh and matched now.
    assert_eq!(vp.entity.len(), 23);
    let descriptors: Vec<_> = vp
        .entity
        .iter()
        .map(|e| e.vehicle.as_ref().unwrap().vehicle.as_ref().unwrap())
        .collect();
    let ids: HashSet<_> = descriptors.iter().map(|d| d.id.as_deref()).collect();
    assert_eq!(ids.len(), descriptors.len(), "vehicle ids are unique");
    let train_2: Vec<_> = descriptors
        .iter()
        .filter(|d| d.label.as_deref() == Some("2"))
        .map(|d| d.id.as_deref())
        .collect();
    assert_eq!(train_2, [Some("2-20261120"), Some("2-20261123")]);
}

#[test]
fn fixture_eleven_minutes_later_every_polled_train_is_stale() {
    let feed = feed();
    let snap = parse_tracker(TRACKER).unwrap();
    let later = latest_poll(&snap)
        .checked_add(SignedDuration::from_mins(11))
        .unwrap();
    let (bundle, counters) = build_bundle(&feed, &snap, &params(later));
    let polled = snap.trains.iter().filter(|t| t.poll.is_some()).count();
    assert_eq!(polled, 23);
    assert_eq!(counters.stale, 23);
    let vp = FeedMessage::decode(bundle.vehicle_positions.as_slice()).unwrap();
    assert!(vp.entity.is_empty());
}
