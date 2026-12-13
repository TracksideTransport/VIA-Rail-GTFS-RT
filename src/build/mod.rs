//! Building the three GTFS-Realtime feeds from one tracker snapshot.
//!
//! Invariant: every published entity belongs to a tracker train that is fresh and matched to
//! exactly one static trip instance. A train's effective poll is `min(poll, now)`, and a train
//! without a poll counts as polled at `now`; a train whose effective poll is more than
//! `stale_after` before `now` publishes nothing at all. Trains that are stale, unmatched, or
//! ambiguous are counted in [`Counters`], never guessed. Entities follow the tracker's train
//! order and their ids are derived from the trip instance, so the same inputs always encode to
//! the same bytes.

mod alerts;
mod trip_updates;
mod vehicle_positions;

use std::collections::HashSet;

use jiff::{SignedDuration, Timestamp, civil::Date};
use prost::Message;

use crate::gtfs_rt::{FeedEntity, FeedHeader, FeedMessage, TripDescriptor, feed_header};
use crate::matcher::{AlignedStop, MatchOutcome, align_stops, match_train};
use crate::static_feed::{StaticFeed, Trip};
use crate::timeutil::gtfs_time_to_timestamp;
use crate::tracker::{TrackerSnapshot, Train};

pub use trip_updates::ARRIVED_GRACE;

/// Settings for one build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildParams {
    /// The fetch time: every feed header's timestamp, and the clock staleness is measured by.
    pub now: Timestamp,
    /// A train whose effective poll is older than this is dropped and counted as stale.
    pub stale_after: SignedDuration,
    /// A tracker scheduled time further than this from the static schedule counts as drift.
    pub drift_threshold: SignedDuration,
}

/// What happened to the snapshot's trains in one build.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// Fresh trains matched to one trip instance; only these publish entities.
    pub matched: usize,
    /// Fresh trains whose number is no static trip's short name.
    pub no_candidate: usize,
    /// Fresh trains whose trips do not run on the train's service date.
    pub inactive: usize,
    /// Fresh trains the schedule could not single out a trip for, or that claim a trip instance
    /// an earlier train in the snapshot already took.
    pub ambiguous: usize,
    /// Tracker stops of matched trains that could not be placed on the trip.
    pub unresolved_stops: usize,
    /// Trains dropped because their poll is older than [`BuildParams::stale_after`].
    pub stale: usize,
    /// Matched trains with at least one tracker scheduled time further than
    /// [`BuildParams::drift_threshold`] from the static schedule (still published).
    pub schedule_drift: usize,
    /// Stops whose arrival or departure `time` was not strictly later than a time already
    /// published earlier on the same trip. The `time` is omitted and `delay` is kept.
    pub non_monotonic_stops: usize,
}

/// The three encoded `FeedMessage`s of one build. Each header has `gtfs_realtime_version`
/// `"2.0"`, incrementality `FULL_DATASET`, and `timestamp` [`BuildParams::now`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedBundle {
    /// The TripUpdates feed.
    pub trip_updates: Vec<u8>,
    /// The VehiclePositions feed.
    pub vehicle_positions: Vec<u8>,
    /// The Alerts feed.
    pub alerts: Vec<u8>,
}

/// Builds the TripUpdates, VehiclePositions, and Alerts feeds for `snap` against `feed`.
///
/// Each train is first checked for staleness, then matched with [`match_train`] and its stops
/// aligned with [`align_stops`]. Only fresh, matched trains publish entities; alerts carried only
/// by unmatched trains are dropped. The returned [`Counters`] say why the other trains were left
/// out. A matched train whose trip instance an earlier train already took is counted as
/// ambiguous, so no two entities share an id.
#[must_use]
pub fn build_bundle(
    feed: &StaticFeed,
    snap: &TrackerSnapshot,
    p: &BuildParams,
) -> (FeedBundle, Counters) {
    let mut counters = Counters::default();
    let mut runs: Vec<Run<'_>> = Vec::new();
    let mut alert_sources: Vec<alerts::Source<'_>> = Vec::new();
    let mut instances: HashSet<(&str, Date)> = HashSet::new();
    for train in &snap.trains {
        let poll = effective_poll(train, p.now);
        if p.now.duration_since(poll) > p.stale_after {
            counters.stale += 1;
            continue;
        }
        let trip = match match_train(feed, train) {
            MatchOutcome::Matched(trip) => trip,
            MatchOutcome::NoCandidate => {
                counters.no_candidate += 1;
                alert_sources.push(alerts::Source::unmatched(train));
                continue;
            }
            MatchOutcome::Inactive => {
                counters.inactive += 1;
                alert_sources.push(alerts::Source::unmatched(train));
                continue;
            }
            MatchOutcome::Ambiguous => {
                counters.ambiguous += 1;
                alert_sources.push(alerts::Source::unmatched(train));
                continue;
            }
        };
        // Two trains on one trip instance would publish duplicate entity ids; neither can be
        // preferred on evidence, so the later one is not guessed into the feed.
        if !instances.insert((trip.trip_id.as_str(), train.service_date)) {
            counters.ambiguous += 1;
            alert_sources.push(alerts::Source::unmatched(train));
            continue;
        }
        counters.matched += 1;
        let (aligned, unresolved) = align_stops(feed, trip, train);
        counters.unresolved_stops += unresolved;
        let run = Run {
            train,
            trip,
            aligned,
            poll,
            start_date: train.service_date.strftime("%Y%m%d").to_string(),
        };
        if has_schedule_drift(feed, &run, p.drift_threshold) {
            counters.schedule_drift += 1;
        }
        alert_sources.push(alerts::Source::matched(&run));
        runs.push(run);
    }

    let mut non_monotonic_stops = 0;
    let trip_updates = runs
        .iter()
        .filter_map(|run| {
            let (entity, dropped) = trip_updates::entity(run, p.now);
            non_monotonic_stops += dropped;
            entity
        })
        .collect();
    counters.non_monotonic_stops = non_monotonic_stops;
    let vehicle_positions = runs.iter().filter_map(vehicle_positions::entity).collect();
    let bundle = FeedBundle {
        trip_updates: encode(p.now, trip_updates),
        vehicle_positions: encode(p.now, vehicle_positions),
        alerts: encode(p.now, alerts::entities(&alert_sources)),
    };
    (bundle, counters)
}

/// A fresh train matched to one trip instance, with its stops placed on the trip.
#[derive(Debug)]
struct Run<'a> {
    train: &'a Train,
    trip: &'a Trip,
    aligned: Vec<AlignedStop>,
    /// The effective poll: `min(poll, now)`, or `now` without a poll.
    poll: Timestamp,
    /// The service date as GTFS `YYYYMMDD`.
    start_date: String,
}

impl Run<'_> {
    /// The trip instance: `trip_id`, `route_id`, and `start_date`.
    fn trip_descriptor(&self) -> TripDescriptor {
        TripDescriptor {
            trip_id: Some(self.trip.trip_id.clone()),
            route_id: Some(self.trip.route_id.clone()),
            start_date: Some(self.start_date.clone()),
            ..TripDescriptor::default()
        }
    }

    /// The tail of this run's entity ids: `{trip_id}-{YYYYMMDD}`.
    fn id_suffix(&self) -> String {
        format!("{}-{}", self.trip.trip_id, self.start_date)
    }
}

/// `min(poll, now)`, or `now` for a train that has not reported a poll.
fn effective_poll(train: &Train, now: Timestamp) -> Timestamp {
    train.poll.map_or(now, |poll| poll.min(now))
}

/// Whether any aligned stop's tracker scheduled time is further than `threshold` from the static
/// one. Departures are compared with static departures and arrivals with static arrivals; a pair
/// with either side missing is skipped. Static times are read in the agency's time zone, as GTFS
/// defines them and as the matcher reads them.
fn has_schedule_drift(feed: &StaticFeed, run: &Run<'_>, threshold: SignedDuration) -> bool {
    let zone = feed.agency_timezone();
    run.aligned.iter().any(|aligned| {
        let (Some(stop), Some(stop_time)) = (
            run.train.stops.get(aligned.tracker_index),
            run.trip
                .stop_times
                .iter()
                .find(|st| st.stop_sequence == aligned.stop_sequence),
        ) else {
            return false;
        };
        let arrival = trip_updates::arrival_event(stop).and_then(|event| event.scheduled);
        let departure = stop.departure.as_ref().and_then(|event| event.scheduled);
        [
            (arrival, stop_time.arrival_secs),
            (departure, stop_time.departure_secs),
        ]
        .into_iter()
        .any(|pair| match pair {
            (Some(tracker), Some(secs)) => {
                gtfs_time_to_timestamp(run.train.service_date, secs, zone)
                    .is_ok_and(|static_time| tracker.duration_since(static_time).abs() > threshold)
            }
            _ => false,
        })
    })
}

/// Encodes a full-dataset `FeedMessage` stamped `now`.
fn encode(now: Timestamp, entity: Vec<FeedEntity>) -> Vec<u8> {
    FeedMessage {
        header: FeedHeader {
            gtfs_realtime_version: "2.0".to_owned(),
            incrementality: Some(feed_header::Incrementality::FullDataset.into()),
            timestamp: u64::try_from(now.as_second()).ok(),
            feed_version: None,
        },
        entity,
    }
    .encode_to_vec()
}

#[cfg(test)]
mod test_support {
    //! Builders shared by the unit tests of this module and its builders.

    use std::io::{Cursor, Write};

    use jiff::{Timestamp, civil::date};

    use super::Run;
    use crate::matcher::AlignedStop;
    use crate::static_feed::{StaticFeed, StopTime, Trip};
    use crate::tracker::{Localized, Position, StopEvent, TrackerAlert, TrackerStop, Train};

    pub(super) fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    /// A tracker event from `(scheduled, estimated)` RFC 3339 strings.
    pub(super) fn event(scheduled: Option<&str>, estimated: Option<&str>) -> StopEvent {
        StopEvent {
            scheduled: scheduled.map(ts),
            estimated: estimated.map(ts),
        }
    }

    /// A tracker stop with the given events. The top-level times follow the tracker: the
    /// arrival's, or the departure's at the origin.
    pub(super) fn stop(
        code: &str,
        arrival: Option<StopEvent>,
        departure: Option<StopEvent>,
    ) -> TrackerStop {
        let top = arrival.as_ref().or(departure.as_ref());
        TrackerStop {
            code: code.to_owned(),
            tz: "America/Toronto".to_owned(),
            scheduled: top.and_then(|e| e.scheduled),
            estimated: top.and_then(|e| e.estimated),
            arrival,
            departure,
        }
    }

    /// A train on Tuesday 2026-11-24 with no poll, position, or alerts.
    pub(super) fn train(number: &str, stops: Vec<TrackerStop>) -> Train {
        Train {
            number: number.to_owned(),
            service_date: date(2026, 11, 24),
            position: None,
            poll: None,
            departed: true,
            arrived: false,
            stops,
            alerts: Vec::new(),
        }
    }

    pub(super) fn position(speed_kmh: Option<f64>, bearing: Option<f64>) -> Position {
        Position {
            lat: 45.5,
            lng: -73.5,
            speed_kmh,
            bearing,
        }
    }

    pub(super) fn localized(en: &str, fr: &str) -> Localized {
        Localized {
            en: en.to_owned(),
            fr: fr.to_owned(),
        }
    }

    pub(super) fn alert(header: &str) -> TrackerAlert {
        TrackerAlert {
            header: localized(header, &format!("{header} (fr)")),
            description: localized("Details", "Détails"),
            url: localized("https://example.com/en", "https://example.com/fr"),
        }
    }

    /// A trip `T1` on route `R1` calling at stops A, B, C with sequences 1, 2, 3.
    pub(super) fn trip() -> Trip {
        let call = |stop_id: &str, stop_sequence| StopTime {
            stop_id: stop_id.to_owned(),
            stop_sequence,
            arrival_secs: None,
            departure_secs: None,
        };
        Trip {
            trip_id: "T1".to_owned(),
            route_id: "R1".to_owned(),
            service_id: "S1".to_owned(),
            short_name: "1".to_owned(),
            stop_times: vec![call("A", 1), call("B", 2), call("C", 3)],
        }
    }

    /// A run of `train` on `trip` with tracker stop `i` aligned to the trip's call `i`.
    pub(super) fn run<'a>(train: &'a Train, trip: &'a Trip, poll: Timestamp) -> Run<'a> {
        let aligned = trip
            .stop_times
            .iter()
            .take(train.stops.len())
            .enumerate()
            .map(|(tracker_index, st)| AlignedStop {
                stop_id: st.stop_id.clone(),
                stop_sequence: st.stop_sequence,
                tracker_index,
            })
            .collect();
        Run {
            train,
            trip,
            aligned,
            poll,
            start_date: train.service_date.strftime("%Y%m%d").to_string(),
        }
    }

    // Train 10 runs T10 (A 10:00, B 11:00, C 12:00 Toronto time; route R10), train 20 runs T20,
    // train 40's only trip never runs, and train 30 has two identical trips.
    const TRIPS: &str = "route_id,service_id,trip_id,trip_short_name\n\
        R10,S1,T10,10\nR20,S1,T20,20\nR1,S2,T40,40\nR1,S1,T30A,30\nR1,S1,T30B,30\n";
    const STOP_TIMES: &str = "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
        T10,10:00:00,10:00:00,A,1\nT10,11:00:00,11:02:00,B,2\nT10,12:00:00,12:00:00,C,3\n\
        T20,13:00:00,13:00:00,A,1\nT20,14:00:00,14:00:00,C,2\n\
        T40,10:00:00,10:00:00,A,1\n\
        T30A,10:00:00,10:00:00,A,1\nT30B,10:00:00,10:00:00,A,1\n";
    const STOPS: &str = "stop_id,stop_code,stop_name,stop_timezone\n\
        A,AAA,Alpha,America/Toronto\nB,BBB,Beta,America/Toronto\nC,CCC,Gamma,America/Toronto\n";
    const CALENDAR: &str = "service_id,start_date,end_date,monday,tuesday,wednesday,thursday,friday,saturday,sunday\n\
        S1,20260101,20261231,1,1,1,1,1,1,1\nS2,20260101,20261231,0,0,0,0,0,0,0\n";
    const AGENCY: &str =
        "agency_name,agency_url,agency_timezone\nRail,https://example.com,America/Toronto\n";

    pub(super) fn feed() -> StaticFeed {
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
        StaticFeed::from_zip(&bytes, date(2026, 11, 24)).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, Timestamp};
    use prost::Message;

    use super::test_support::{alert, event, feed, position, stop, train, ts};
    use super::*;
    use crate::gtfs_rt::FeedMessage;
    use crate::tracker::Train;

    /// 2026-11-24 10:30 in Toronto.
    const NOW: &str = "2026-11-24T15:30:00Z";

    fn params() -> BuildParams {
        BuildParams {
            now: ts(NOW),
            stale_after: SignedDuration::from_mins(10),
            drift_threshold: SignedDuration::from_mins(5),
        }
    }

    /// Train 10 on schedule at A (10:00), 4 minutes late at B, with an estimate for C.
    fn train_10() -> Train {
        train(
            "10",
            vec![
                stop(
                    "AAA",
                    None,
                    Some(event(
                        Some("2026-11-24T10:00:00-05:00"),
                        Some("2026-11-24T10:00:00-05:00"),
                    )),
                ),
                stop(
                    "BBB",
                    Some(event(
                        Some("2026-11-24T11:00:00-05:00"),
                        Some("2026-11-24T11:04:00-05:00"),
                    )),
                    Some(event(
                        Some("2026-11-24T11:02:00-05:00"),
                        Some("2026-11-24T11:06:00-05:00"),
                    )),
                ),
                stop(
                    "CCC",
                    Some(event(
                        Some("2026-11-24T12:00:00-05:00"),
                        Some("2026-11-24T12:03:00-05:00"),
                    )),
                    None,
                ),
            ],
        )
    }

    fn train_20() -> Train {
        train(
            "20",
            vec![stop(
                "AAA",
                None,
                Some(event(
                    Some("2026-11-24T13:00:00-05:00"),
                    Some("2026-11-24T13:01:00-05:00"),
                )),
            )],
        )
    }

    fn snapshot(trains: Vec<Train>) -> TrackerSnapshot {
        TrackerSnapshot { trains, skipped: 0 }
    }

    fn decode(bytes: &[u8]) -> FeedMessage {
        FeedMessage::decode(bytes).unwrap()
    }

    fn ids(bytes: &[u8]) -> Vec<String> {
        decode(bytes).entity.into_iter().map(|e| e.id).collect()
    }

    fn with_poll(mut train: Train, poll: Timestamp) -> Train {
        train.poll = Some(poll);
        train.position = Some(position(Some(72.0), Some(90.0)));
        train
    }

    #[test]
    fn future_poll_clamped_to_now() {
        let p = params();
        let future = p.now.checked_add(SignedDuration::from_hours(1)).unwrap();
        let snap = snapshot(vec![with_poll(train_10(), future)]);
        let (bundle, counters) = build_bundle(&feed(), &snap, &p);
        assert_eq!(counters.stale, 0);
        assert_eq!(counters.matched, 1);
        let vp = decode(&bundle.vehicle_positions);
        assert_eq!(vp.entity.len(), 1);
        let vehicle = vp.entity[0].vehicle.as_ref().unwrap();
        assert_eq!(vehicle.timestamp, Some(ts(NOW).as_second() as u64));
    }

    #[test]
    fn stale_train_dropped_and_counted() {
        let p = params();
        let old = p.now.checked_sub(SignedDuration::from_mins(11)).unwrap();
        let mut stale = with_poll(train_10(), old);
        stale.alerts = vec![alert("Delay")];
        let snap = snapshot(vec![stale]);
        let (bundle, counters) = build_bundle(&feed(), &snap, &p);
        assert_eq!(
            counters,
            Counters {
                stale: 1,
                ..Counters::default()
            }
        );
        assert!(decode(&bundle.trip_updates).entity.is_empty());
        assert!(decode(&bundle.vehicle_positions).entity.is_empty());
        // A stale train contributes no alert either.
        assert!(decode(&bundle.alerts).entity.is_empty());
    }

    #[test]
    fn poll_exactly_at_the_limit_is_fresh() {
        let p = params();
        let edge = p.now.checked_sub(p.stale_after).unwrap();
        let snap = snapshot(vec![with_poll(train_10(), edge)]);
        let (bundle, counters) = build_bundle(&feed(), &snap, &p);
        assert_eq!((counters.stale, counters.matched), (0, 1));
        assert_eq!(ids(&bundle.vehicle_positions), ["vp-T10-20261124"]);
    }

    #[test]
    fn missing_poll_is_fresh() {
        let p = params();
        let train = train_10();
        assert_eq!(train.poll, None);
        let (bundle, counters) = build_bundle(&feed(), &snapshot(vec![train]), &p);
        assert_eq!((counters.stale, counters.matched), (0, 1));
        assert_eq!(ids(&bundle.trip_updates), ["tu-T10-20261124"]);
        // No position, so no vehicle.
        assert!(ids(&bundle.vehicle_positions).is_empty());
    }

    #[test]
    fn header_fields() {
        let p = params();
        let (bundle, _) = build_bundle(&feed(), &snapshot(vec![train_10()]), &p);
        for bytes in [
            &bundle.trip_updates,
            &bundle.vehicle_positions,
            &bundle.alerts,
        ] {
            let header = decode(bytes).header;
            assert_eq!(header.gtfs_realtime_version, "2.0");
            assert_eq!(
                header.incrementality,
                Some(feed_header::Incrementality::FullDataset as i32)
            );
            assert_eq!(header.timestamp, Some(1_795_534_200));
            assert_eq!(header.timestamp, Some(ts(NOW).as_second() as u64));
        }
    }

    #[test]
    fn ids_and_order_follow_the_tracker() {
        let p = params();
        let mut second = with_poll(train_10(), p.now);
        second.alerts = vec![alert("Second"), alert("First")];
        let mut first = with_poll(train_20(), p.now);
        first.alerts = vec![alert("First")];
        let (bundle, _) = build_bundle(&feed(), &snapshot(vec![first, second]), &p);
        assert_eq!(
            ids(&bundle.trip_updates),
            ["tu-T20-20261124", "tu-T10-20261124"]
        );
        assert_eq!(
            ids(&bundle.vehicle_positions),
            ["vp-T20-20261124", "vp-T10-20261124"]
        );
        let alerts = decode(&bundle.alerts);
        let headers: Vec<_> = alerts
            .entity
            .iter()
            .map(|e| {
                let alert = e.alert.as_ref().unwrap();
                (
                    e.id.as_str(),
                    alert.header_text.as_ref().unwrap().translation[0]
                        .text
                        .as_str(),
                )
            })
            .collect();
        assert_eq!(headers, [("alert-1", "First"), ("alert-2", "Second")]);
    }

    #[test]
    fn same_inputs_give_identical_bytes() {
        let p = params();
        let mut a = with_poll(train_10(), p.now);
        a.alerts = vec![alert("Delay")];
        let mut b = with_poll(train_20(), p.now);
        b.alerts = vec![alert("Delay"), alert("Other")];
        let snap = snapshot(vec![a, b]);
        let feed = feed();
        let (first, first_counters) = build_bundle(&feed, &snap, &p);
        let (second, second_counters) = build_bundle(&feed, &snap, &p);
        assert_eq!(first, second);
        assert_eq!(first_counters, second_counters);
        assert!(!first.trip_updates.is_empty());
        assert!(!first.alerts.is_empty());
    }

    #[test]
    fn each_outcome_is_counted() {
        let p = params();
        let no_candidate = train("99", Vec::new());
        let inactive = train("40", Vec::new());
        let ambiguous = train(
            "30",
            vec![stop(
                "AAA",
                None,
                Some(event(Some("2026-11-24T10:00:00-05:00"), None)),
            )],
        );
        let snap = snapshot(vec![no_candidate, inactive, ambiguous, train_10()]);
        let (bundle, counters) = build_bundle(&feed(), &snap, &p);
        assert_eq!(
            counters,
            Counters {
                matched: 1,
                no_candidate: 1,
                inactive: 1,
                ambiguous: 1,
                ..Counters::default()
            }
        );
        assert_eq!(ids(&bundle.trip_updates), ["tu-T10-20261124"]);
    }

    #[test]
    fn second_train_on_the_same_trip_instance_is_ambiguous() {
        let p = params();
        let snap = snapshot(vec![train_10(), train_10()]);
        let (bundle, counters) = build_bundle(&feed(), &snap, &p);
        assert_eq!((counters.matched, counters.ambiguous), (1, 1));
        assert_eq!(ids(&bundle.trip_updates), ["tu-T10-20261124"]);
    }

    #[test]
    fn unmatched_only_alert_dropped() {
        let p = params();
        let mut unmatched = train("99", Vec::new());
        unmatched.alerts = vec![alert("Only on 99"), alert("Shared")];
        let mut matched = train_10();
        matched.alerts = vec![alert("Shared")];
        let (bundle, counters) = build_bundle(&feed(), &snapshot(vec![unmatched, matched]), &p);
        assert_eq!((counters.no_candidate, counters.matched), (1, 1));
        let alerts = decode(&bundle.alerts);
        assert_eq!(alerts.entity.len(), 1);
        let alert = alerts.entity[0].alert.as_ref().unwrap();
        assert_eq!(
            alert.header_text.as_ref().unwrap().translation[0].text,
            "Shared"
        );
        assert_eq!(alert.informed_entity.len(), 1);
        let trip = alert.informed_entity[0].trip.as_ref().unwrap();
        assert_eq!(trip.trip_id.as_deref(), Some("T10"));
    }

    #[test]
    fn unresolved_stops_are_counted() {
        let p = params();
        let mut t = train_10();
        t.stops.insert(1, stop("ZZZ", None, None));
        let (_, counters) = build_bundle(&feed(), &snapshot(vec![t]), &p);
        assert_eq!((counters.matched, counters.unresolved_stops), (1, 1));
    }

    #[test]
    fn schedule_drift_is_counted_once_and_still_published() {
        let p = params();
        // Train 10's tracker schedule agrees with the static one (B leaves at 11:02).
        let (_, counters) = build_bundle(&feed(), &snapshot(vec![train_10()]), &p);
        assert_eq!(counters.schedule_drift, 0);
        // Shift every scheduled time 6 minutes, past the 5-minute threshold.
        let mut drifted = train_10();
        let shift = SignedDuration::from_mins(6);
        for stop in &mut drifted.stops {
            for event in [stop.arrival.as_mut(), stop.departure.as_mut()]
                .into_iter()
                .flatten()
            {
                event.scheduled = event.scheduled.map(|t| t.checked_add(shift).unwrap());
            }
        }
        let (bundle, counters) = build_bundle(&feed(), &snapshot(vec![drifted]), &p);
        assert_eq!((counters.matched, counters.schedule_drift), (1, 1));
        assert_eq!(ids(&bundle.trip_updates), ["tu-T10-20261124"]);
    }

    #[test]
    fn drift_within_threshold_is_not_counted() {
        let p = params();
        let mut close = train_10();
        let departure = close.stops[0].departure.as_mut().unwrap();
        departure.scheduled = Some(ts("2026-11-24T10:05:00-05:00"));
        let (_, counters) = build_bundle(&feed(), &snapshot(vec![close]), &p);
        assert_eq!(counters.schedule_drift, 0);
    }

    #[test]
    fn non_monotonic_stop_times_are_counted() {
        let p = params();
        let (_, counters) = build_bundle(&feed(), &snapshot(vec![train_10()]), &p);
        assert_eq!(counters.non_monotonic_stops, 0);
        let mut backwards = train_10();
        // C arrives before B departs. The stop stays, with its delay and without a time.
        backwards.stops[2].arrival.as_mut().unwrap().estimated =
            Some(ts("2026-11-24T11:01:00-05:00"));
        let (bundle, counters) = build_bundle(&feed(), &snapshot(vec![backwards]), &p);
        assert_eq!((counters.matched, counters.non_monotonic_stops), (1, 1));
        let tu = decode(&bundle.trip_updates);
        let stops = &tu.entity[0].trip_update.as_ref().unwrap().stop_time_update;
        assert_eq!(stops.len(), 3);
        let c = &stops[2];
        assert_eq!(c.stop_id.as_deref(), Some("C"));
        assert_eq!(c.arrival.as_ref().unwrap().time, None);
        assert_eq!(c.arrival.as_ref().unwrap().delay, Some(-3_540));
    }
}
