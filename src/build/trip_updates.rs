//! TripUpdate entities.
//!
//! Invariant: a stop time event is published only where the tracker has an estimate, and its
//! `delay` is measured against the same event's scheduled time, never another event's. Events
//! the tracker does not report (the origin's arrival, the terminus's departure) are not
//! synthesized. A `time` that is not strictly later than a time already published earlier on
//! the trip is omitted; `delay` stays, and no time is invented.

use jiff::{SignedDuration, Timestamp};

use super::Run;
use crate::gtfs_rt::trip_descriptor::ScheduleRelationship;
use crate::gtfs_rt::trip_update::{StopTimeEvent, StopTimeUpdate};
use crate::gtfs_rt::{FeedEntity, TripDescriptor, TripUpdate};
use crate::tracker::{StopEvent, TrackerStop};

/// How long a train with `arrived` set keeps publishing after its last stop's time.
pub const ARRIVED_GRACE: SignedDuration = SignedDuration::from_secs(10 * 60);

/// The TripUpdate entity for `run`, and how many of its stops lost a `time` that did not
/// increase along the trip.
///
/// The entity is `None` when `run` has no stop with an estimate, or when the train has arrived
/// and its last aligned stop's time is more than [`ARRIVED_GRACE`] before `now` (or that stop has
/// no time at all, so the train cannot be shown to be inside the window). The count is zero in
/// those cases. The first stop that has an estimate keeps its time, so a trip that reached this
/// pass still publishes.
pub(super) fn entity(run: &Run<'_>, now: Timestamp) -> (Option<FeedEntity>, usize) {
    if run.train.arrived && !within_arrived_grace(run, now) {
        return (None, 0);
    }
    let mut stop_time_update: Vec<StopTimeUpdate> = run
        .aligned
        .iter()
        .filter_map(|aligned| {
            let stop = run.train.stops.get(aligned.tracker_index)?;
            let arrival = arrival_event(stop).as_ref().and_then(stop_time_event);
            let departure = stop
                .departure
                .as_ref()
                .and_then(|event| stop_time_event_not_before(event, arrival.as_ref()));
            if arrival.is_none() && departure.is_none() {
                return None;
            }
            Some(StopTimeUpdate {
                stop_sequence: Some(aligned.stop_sequence),
                stop_id: Some(aligned.stop_id.clone()),
                arrival,
                departure,
                ..StopTimeUpdate::default()
            })
        })
        .collect();
    if stop_time_update.is_empty() {
        return (None, 0);
    }
    stop_time_update.sort_by_key(|update| update.stop_sequence);
    let non_monotonic_stops = drop_non_monotonic_times(&mut stop_time_update);
    (
        Some(FeedEntity {
            id: format!("tu-{}", run.id_suffix()),
            trip_update: Some(TripUpdate {
                trip: TripDescriptor {
                    schedule_relationship: Some(ScheduleRelationship::Scheduled.into()),
                    ..run.trip_descriptor()
                },
                stop_time_update,
                ..TripUpdate::default()
            }),
            ..FeedEntity::default()
        }),
        non_monotonic_stops,
    )
}

/// Omits `time` values that do not strictly increase in stop order.
///
/// The tracker's estimates are not always monotonic: it projects one delay forward and leaves it
/// in place after the train recovers time, and it sometimes copies the scheduled time into
/// `estimated`. Validator rule E022 compares each arrival and departure `time` with the last
/// earlier stop that still has that kind of time, and an equal time fails as well. Both events
/// at one stop are judged against the times already kept for earlier stops, so a zero dwell
/// (arrival equal to departure) is kept. A time is never filled in. An event left with neither
/// `time` nor `delay` is removed (E044), and a stop left with neither event is removed (E043).
///
/// Returns how many stops lost at least one `time`.
fn drop_non_monotonic_times(updates: &mut Vec<StopTimeUpdate>) -> usize {
    let mut latest: Option<i64> = None;
    let mut dropped_stops = 0;
    updates.retain_mut(|update| {
        let lost_arrival = clear_time_unless_after(update.arrival.as_mut(), latest);
        let lost_departure = clear_time_unless_after(update.departure.as_mut(), latest);
        if lost_arrival || lost_departure {
            dropped_stops += 1;
        }
        if update.arrival.as_ref().is_some_and(event_has_no_prediction) {
            update.arrival = None;
        }
        if update
            .departure
            .as_ref()
            .is_some_and(event_has_no_prediction)
        {
            update.departure = None;
        }
        if let Some(time) = published_time(update) {
            latest = Some(time);
        }
        update.arrival.is_some() || update.departure.is_some()
    });
    dropped_stops
}

/// Clears `event.time` when it is not strictly later than `latest`. Returns whether it did.
fn clear_time_unless_after(event: Option<&mut StopTimeEvent>, latest: Option<i64>) -> bool {
    let (Some(event), Some(latest)) = (event, latest) else {
        return false;
    };
    let Some(time) = event.time else {
        return false;
    };
    if time > latest {
        return false;
    }
    event.time = None;
    true
}

/// Whether the event carries neither a `time` nor a `delay`.
fn event_has_no_prediction(event: &StopTimeEvent) -> bool {
    event.time.is_none() && event.delay.is_none()
}

/// The later of the times this stop still publishes.
fn published_time(update: &StopTimeUpdate) -> Option<i64> {
    [
        update.arrival.as_ref().and_then(|event| event.time),
        update.departure.as_ref().and_then(|event| event.time),
    ]
    .into_iter()
    .flatten()
    .max()
}

/// The tracker's arrival at `stop`: its `arrival` object, or, for a stop that has neither an
/// `arrival` nor a `departure` object, its top-level times.
pub(super) fn arrival_event(stop: &TrackerStop) -> Option<StopEvent> {
    match (&stop.arrival, &stop.departure) {
        (Some(arrival), _) => Some(arrival.clone()),
        (None, Some(_)) => None,
        (None, None) => Some(StopEvent {
            scheduled: stop.scheduled,
            estimated: stop.estimated,
        }),
    }
}

/// The GTFS-RT event for a tracker event with an estimate. `delay` is set only when the event
/// also has a scheduled time and the difference fits.
fn stop_time_event(event: &StopEvent) -> Option<StopTimeEvent> {
    let estimated = event.estimated?;
    let delay = event
        .scheduled
        .and_then(|scheduled| i32::try_from(estimated.duration_since(scheduled).as_secs()).ok());
    Some(StopTimeEvent {
        delay,
        time: Some(estimated.as_second()),
        ..StopTimeEvent::default()
    })
}

/// Like [`stop_time_event`], but a departure estimate earlier than the same stop's arrival
/// estimate is raised to the arrival time, because a train cannot leave before it arrives
/// (GTFS-Realtime rule E025). The tracker's two estimates are computed independently and can
/// disagree. The delay is still measured against the departure's own scheduled time.
fn stop_time_event_not_before(
    event: &StopEvent,
    arrival: Option<&StopTimeEvent>,
) -> Option<StopTimeEvent> {
    let mut departure = stop_time_event(event)?;
    if let (Some(time), Some(arrival_time)) = (departure.time, arrival.and_then(|a| a.time))
        && time < arrival_time
    {
        departure.time = Some(arrival_time);
        departure.delay = event
            .scheduled
            .and_then(|scheduled| i32::try_from(arrival_time - scheduled.as_second()).ok());
    }
    Some(departure)
}

/// Whether the last aligned stop's best known time (an estimate, else a scheduled time; the
/// departure before the arrival) is no more than [`ARRIVED_GRACE`] before `now`.
fn within_arrived_grace(run: &Run<'_>, now: Timestamp) -> bool {
    let Some(last) = run
        .aligned
        .last()
        .and_then(|aligned| run.train.stops.get(aligned.tracker_index))
    else {
        return false;
    };
    let events = [last.departure.clone(), arrival_event(last)];
    let best = events
        .iter()
        .flatten()
        .find_map(|event| event.estimated)
        .or_else(|| events.iter().flatten().find_map(|event| event.scheduled));
    best.is_some_and(|time| now.duration_since(time) <= ARRIVED_GRACE)
}

#[cfg(test)]
mod tests {
    use jiff::SignedDuration;

    use super::super::test_support::{event, run, stop, train, trip, ts};
    use super::*;
    use crate::gtfs_rt::trip_descriptor::ScheduleRelationship;
    use crate::gtfs_rt::trip_update::{StopTimeEvent, StopTimeUpdate};
    use crate::static_feed::{StopTime, Trip};
    use crate::tracker::Train;

    const NOW: &str = "2026-11-24T15:30:00Z";

    fn update(train: &Train) -> Option<TripUpdate> {
        let trip = trip();
        let run = run(train, &trip, ts(NOW));
        let (entity, _) = entity(&run, ts(NOW));
        entity.map(|e| {
            assert_eq!(e.id, "tu-T1-20261124");
            e.trip_update.unwrap()
        })
    }

    fn update_counted(train: &Train) -> (TripUpdate, usize) {
        let trip = trip();
        update_on(train, &trip)
    }

    fn secs(s: &str) -> i64 {
        ts(s).as_second()
    }

    /// Origin A (departure only), B (both), terminus C (arrival only).
    fn three_stops() -> Train {
        train(
            "1",
            vec![
                stop(
                    "AAA",
                    None,
                    Some(event(
                        Some("2026-11-24T10:00:00-05:00"),
                        Some("2026-11-24T10:02:00-05:00"),
                    )),
                ),
                stop(
                    "BBB",
                    Some(event(
                        Some("2026-11-24T11:00:00-05:00"),
                        Some("2026-11-24T11:04:30-05:00"),
                    )),
                    Some(event(
                        Some("2026-11-24T11:02:00-05:00"),
                        Some("2026-11-24T11:05:00-05:00"),
                    )),
                ),
                stop(
                    "CCC",
                    Some(event(
                        Some("2026-11-24T12:00:00-05:00"),
                        Some("2026-11-24T11:58:00-05:00"),
                    )),
                    None,
                ),
            ],
        )
    }

    #[test]
    fn tu_departure_estimate_never_precedes_arrival_estimate() {
        // The tracker estimates arrival (11:09) and departure (11:07) independently.
        let t = train(
            "1",
            vec![stop(
                "BBB",
                Some(event(
                    Some("2026-11-24T11:00:00-05:00"),
                    Some("2026-11-24T11:09:00-05:00"),
                )),
                Some(event(
                    Some("2026-11-24T11:02:00-05:00"),
                    Some("2026-11-24T11:07:00-05:00"),
                )),
            )],
        );
        let tu = update(&t).unwrap();
        let b = &tu.stop_time_update[0];
        assert_eq!(
            b.arrival.as_ref().unwrap().time,
            Some(secs("2026-11-24T11:09:00-05:00"))
        );
        let departure = b.departure.as_ref().unwrap();
        assert_eq!(departure.time, Some(secs("2026-11-24T11:09:00-05:00")));
        // Measured against the departure's own schedule (11:02).
        assert_eq!(departure.delay, Some(420));
    }

    /// `trip()` has three calls. A longer train needs one call per tracker stop.
    fn trip_with_stops(n: u32) -> Trip {
        let mut built = trip();
        built.stop_times = (0..n)
            .map(|i| StopTime {
                stop_id: char::from(b'A' + u8::try_from(i).unwrap()).to_string(),
                stop_sequence: i + 1,
                arrival_secs: None,
                departure_secs: None,
            })
            .collect();
        built
    }

    fn update_on(train: &Train, trip: &Trip) -> (TripUpdate, usize) {
        let run = run(train, trip, ts(NOW));
        let (entity, dropped) = entity(&run, ts(NOW));
        let entity = entity.expect("trip update");
        assert_eq!(entity.id, "tu-T1-20261124");
        (entity.trip_update.unwrap(), dropped)
    }

    /// Arrival and departure at one stop, both at `estimated`, scheduled so `delay` is exact.
    fn call(code: &str, scheduled: &str, estimated: &str) -> crate::tracker::TrackerStop {
        stop(
            code,
            Some(event(Some(scheduled), Some(estimated))),
            Some(event(Some(scheduled), Some(estimated))),
        )
    }

    #[test]
    fn tu_backwards_estimate_drops_time_and_keeps_delay() {
        // Train 692 on 2026-12-10, the capture behind E022: Thicket Portage was projected
        // 15,196 s late, and Hockin (and Odhill, still before that projection) were not revised.
        let trip = trip_with_stops(5);
        let train = train(
            "692",
            vec![
                stop(
                    "THO",
                    None,
                    Some(event(
                        Some("2026-12-11T14:00:00-05:00"),
                        Some("2026-12-11T13:51:27-05:00"),
                    )),
                ),
                call(
                    "THP",
                    "2026-12-11T16:22:00-05:00",
                    "2026-12-11T20:35:16-05:00",
                ),
                call(
                    "HOC",
                    "2026-12-11T16:37:00-05:00",
                    "2026-12-11T19:37:14-05:00",
                ),
                call(
                    "ODH",
                    "2026-12-11T17:21:00-05:00",
                    "2026-12-11T20:15:31-05:00",
                ),
                stop(
                    "WIN",
                    Some(event(
                        Some("2026-12-11T18:00:00-05:00"),
                        Some("2026-12-11T21:00:00-05:00"),
                    )),
                    None,
                ),
            ],
        );
        let (tu, dropped) = update_on(&train, &trip);
        assert_eq!(dropped, 2);
        let thicket = &tu.stop_time_update[1];
        assert_eq!(
            thicket.arrival.as_ref().unwrap().time,
            Some(secs("2026-12-11T20:35:16-05:00"))
        );
        assert_eq!(thicket.arrival.as_ref().unwrap().delay, Some(15_196));
        // Hockin is 58 min 2 s earlier than Thicket. The stop stays; the times do not.
        let hockin = &tu.stop_time_update[2];
        assert_eq!(hockin.stop_sequence, Some(3));
        assert_eq!(hockin.stop_id.as_deref(), Some("C"));
        assert_eq!(
            hockin.arrival,
            Some(StopTimeEvent {
                delay: Some(10_814),
                ..StopTimeEvent::default()
            })
        );
        assert_eq!(
            hockin.departure,
            Some(StopTimeEvent {
                delay: Some(10_814),
                ..StopTimeEvent::default()
            })
        );
        // Odhill is later than Hockin but still earlier than the last time we published.
        let odhill = &tu.stop_time_update[3];
        assert_eq!(odhill.arrival.as_ref().unwrap().time, None);
        assert_eq!(odhill.arrival.as_ref().unwrap().delay, Some(10_471));
        assert_eq!(odhill.departure.as_ref().unwrap().time, None);
        // The next estimate that does increase is published as-is.
        let winnipeg = &tu.stop_time_update[4];
        assert_eq!(
            winnipeg.arrival.as_ref().unwrap().time,
            Some(secs("2026-12-11T21:00:00-05:00"))
        );
        assert_eq!(winnipeg.arrival.as_ref().unwrap().delay, Some(10_800));
    }

    #[test]
    fn tu_equal_stop_time_drops_time_and_keeps_delay() {
        // E022 also fires when a time is equal to the previous stop, not only when it is earlier.
        let train = train(
            "1",
            vec![
                stop(
                    "AAA",
                    None,
                    Some(event(
                        Some("2026-11-24T10:00:00-05:00"),
                        Some("2026-11-24T10:05:00-05:00"),
                    )),
                ),
                call(
                    "BBB",
                    "2026-11-24T11:00:00-05:00",
                    "2026-11-24T10:05:00-05:00",
                ),
                stop(
                    "CCC",
                    Some(event(
                        Some("2026-11-24T12:00:00-05:00"),
                        Some("2026-11-24T12:10:00-05:00"),
                    )),
                    None,
                ),
            ],
        );
        let (tu, dropped) = update_counted(&train);
        assert_eq!(dropped, 1);
        assert_eq!(
            tu.stop_time_update[0].departure.as_ref().unwrap().time,
            Some(secs("2026-11-24T10:05:00-05:00"))
        );
        let b = &tu.stop_time_update[1];
        assert_eq!(b.stop_id.as_deref(), Some("B"));
        assert_eq!(b.stop_sequence, Some(2));
        let delay_only = StopTimeEvent {
            delay: Some(-(55 * 60)),
            ..StopTimeEvent::default()
        };
        assert_eq!(b.arrival, Some(delay_only));
        assert_eq!(b.departure, Some(delay_only));
        assert_eq!(
            tu.stop_time_update[2].arrival.as_ref().unwrap().time,
            Some(secs("2026-11-24T12:10:00-05:00"))
        );
    }

    #[test]
    fn tu_scheduled_time_in_estimated_drops_the_following_stop_time() {
        // The tracker sometimes copies the scheduled time into `estimated` (delay 0). That
        // placeholder can sit later than the next stop's real estimate. The following stop
        // loses its time; the placeholder is not rewritten.
        let train = train(
            "185",
            vec![
                stop(
                    "POG",
                    None,
                    Some(event(
                        Some("2026-12-12T10:25:02-05:00"),
                        Some("2026-12-12T10:25:02-05:00"),
                    )),
                ),
                stop(
                    "SHE",
                    Some(event(
                        Some("2026-12-12T10:15:00-05:00"),
                        Some("2026-12-12T10:20:20-05:00"),
                    )),
                    None,
                ),
            ],
        );
        let (tu, dropped) = update_counted(&train);
        assert_eq!(dropped, 1);
        let pogamasing = &tu.stop_time_update[0];
        assert_eq!(
            pogamasing.departure.as_ref().unwrap().time,
            Some(secs("2026-12-12T10:25:02-05:00"))
        );
        assert_eq!(pogamasing.departure.as_ref().unwrap().delay, Some(0));
        assert_eq!(
            tu.stop_time_update[1].arrival,
            Some(StopTimeEvent {
                delay: Some(320),
                ..StopTimeEvent::default()
            })
        );
        assert_eq!(tu.stop_time_update[1].stop_id.as_deref(), Some("B"));
    }

    #[test]
    fn tu_equal_arrival_and_departure_at_one_stop_are_kept() {
        // A zero dwell is not E022. E022 compares a stop with the previous stop, and E025
        // allows arrival and departure at the same stop to be equal.
        let train = train(
            "1",
            vec![
                stop(
                    "AAA",
                    None,
                    Some(event(
                        Some("2026-11-24T10:00:00-05:00"),
                        Some("2026-11-24T10:00:00-05:00"),
                    )),
                ),
                call(
                    "BBB",
                    "2026-11-24T11:00:00-05:00",
                    "2026-11-24T11:05:00-05:00",
                ),
            ],
        );
        let (tu, dropped) = update_counted(&train);
        assert_eq!(dropped, 0);
        let b = &tu.stop_time_update[1];
        let at = Some(secs("2026-11-24T11:05:00-05:00"));
        assert_eq!(b.arrival.as_ref().unwrap().time, at);
        assert_eq!(b.departure.as_ref().unwrap().time, at);
        assert_eq!(b.arrival.as_ref().unwrap().delay, Some(300));
        assert_eq!(b.departure.as_ref().unwrap().delay, Some(300));
    }

    #[test]
    fn tu_only_the_non_increasing_event_loses_its_time() {
        // Arrival is before the previous stop; departure is after it. E025 does not apply
        // (the departure is already later than the arrival). Only the arrival time is dropped.
        let train = train(
            "1",
            vec![
                stop(
                    "AAA",
                    None,
                    Some(event(
                        Some("2026-11-24T10:00:00-05:00"),
                        Some("2026-11-24T12:00:00-05:00"),
                    )),
                ),
                stop(
                    "BBB",
                    Some(event(
                        Some("2026-11-24T11:00:00-05:00"),
                        Some("2026-11-24T11:30:00-05:00"),
                    )),
                    Some(event(
                        Some("2026-11-24T11:02:00-05:00"),
                        Some("2026-11-24T12:30:00-05:00"),
                    )),
                ),
            ],
        );
        let (tu, dropped) = update_counted(&train);
        assert_eq!(dropped, 1);
        let b = &tu.stop_time_update[1];
        assert_eq!(b.arrival.as_ref().unwrap().time, None);
        assert_eq!(b.arrival.as_ref().unwrap().delay, Some(1_800));
        assert_eq!(
            b.departure.as_ref().unwrap().time,
            Some(secs("2026-11-24T12:30:00-05:00"))
        );
        assert_eq!(b.departure.as_ref().unwrap().delay, Some(5_280));
    }

    #[test]
    fn tu_backwards_time_without_a_delay_is_omitted() {
        // Nothing remains to publish: an event needs a delay or a time (E044), and a stop
        // needs an arrival or a departure (E043). The stop is left out rather than given a time.
        let train = train(
            "1",
            vec![
                stop(
                    "AAA",
                    None,
                    Some(event(
                        Some("2026-11-24T10:00:00-05:00"),
                        Some("2026-11-24T10:05:00-05:00"),
                    )),
                ),
                stop(
                    "BBB",
                    Some(event(None, Some("2026-11-24T10:04:00-05:00"))),
                    None,
                ),
            ],
        );
        let (tu, dropped) = update_counted(&train);
        assert_eq!(dropped, 1);
        assert_eq!(tu.stop_time_update.len(), 1);
        assert_eq!(tu.stop_time_update[0].stop_id.as_deref(), Some("A"));
        assert_eq!(
            tu.stop_time_update[0].departure.as_ref().unwrap().time,
            Some(secs("2026-11-24T10:05:00-05:00"))
        );
    }

    #[test]
    fn tu_delay_is_estimated_minus_scheduled() {
        let tu = update(&three_stops()).unwrap();
        let b = &tu.stop_time_update[1];
        assert_eq!(
            b.arrival,
            Some(StopTimeEvent {
                delay: Some(270),
                time: Some(secs("2026-11-24T11:04:30-05:00")),
                ..StopTimeEvent::default()
            })
        );
        // The departure's delay comes from the departure's own schedule (11:02), not the
        // arrival's.
        assert_eq!(
            b.departure,
            Some(StopTimeEvent {
                delay: Some(180),
                time: Some(secs("2026-11-24T11:05:00-05:00")),
                ..StopTimeEvent::default()
            })
        );
        // Early is negative.
        let c = &tu.stop_time_update[2];
        assert_eq!(c.arrival.as_ref().unwrap().delay, Some(-120));
    }

    #[test]
    fn tu_origin_has_no_arrival_terminus_no_departure() {
        let tu = update(&three_stops()).unwrap();
        let [a, _, c] = tu.stop_time_update.as_slice() else {
            panic!("expected three updates, got {:?}", tu.stop_time_update);
        };
        assert_eq!(a.arrival, None);
        assert_eq!(
            a.departure.as_ref().unwrap().time,
            Some(secs("2026-11-24T10:02:00-05:00"))
        );
        assert_eq!(a.departure.as_ref().unwrap().delay, Some(120));
        assert_eq!(c.departure, None);
        assert_eq!(
            c.arrival.as_ref().unwrap().time,
            Some(secs("2026-11-24T11:58:00-05:00"))
        );
    }

    #[test]
    fn tu_skips_stops_without_estimate() {
        let mut train = three_stops();
        // B's estimates were "&mdash;", which the parser reads as no estimate.
        let b = &mut train.stops[1];
        b.estimated = None;
        for event in [b.arrival.as_mut(), b.departure.as_mut()]
            .into_iter()
            .flatten()
        {
            event.estimated = None;
        }
        let tu = update(&train).unwrap();
        let stops: Vec<_> = tu
            .stop_time_update
            .iter()
            .map(|u| (u.stop_id.as_deref(), u.stop_sequence))
            .collect();
        assert_eq!(stops, [(Some("A"), Some(1)), (Some("C"), Some(3))]);
    }

    #[test]
    fn tu_only_one_event_estimated_keeps_that_event() {
        let mut train = three_stops();
        train.stops[1].departure.as_mut().unwrap().estimated = None;
        let tu = update(&train).unwrap();
        let b = &tu.stop_time_update[1];
        assert_eq!(b.arrival.as_ref().unwrap().delay, Some(270));
        assert_eq!(b.departure, None);
    }

    #[test]
    fn tu_top_level_estimate_is_the_arrival_without_events() {
        let mut b = stop("BBB", None, None);
        b.scheduled = Some(ts("2026-11-24T11:00:00-05:00"));
        b.estimated = Some(ts("2026-11-24T11:10:00-05:00"));
        let train = train("1", vec![stop("AAA", None, None), b]);
        let tu = update(&train).unwrap();
        assert_eq!(
            tu.stop_time_update,
            [StopTimeUpdate {
                stop_sequence: Some(2),
                stop_id: Some("B".to_owned()),
                arrival: Some(StopTimeEvent {
                    delay: Some(600),
                    time: Some(secs("2026-11-24T11:10:00-05:00")),
                    ..StopTimeEvent::default()
                }),
                ..StopTimeUpdate::default()
            }]
        );
    }

    #[test]
    fn tu_top_level_estimate_ignored_when_events_exist() {
        let mut train = three_stops();
        // A has a departure object without an estimate; the top-level estimate is not used as
        // an arrival the tracker never reported.
        let a = &mut train.stops[0];
        a.departure.as_mut().unwrap().estimated = None;
        a.estimated = Some(ts("2026-11-24T10:02:00-05:00"));
        let tu = update(&train).unwrap();
        assert_eq!(tu.stop_time_update[0].stop_id.as_deref(), Some("B"));
    }

    #[test]
    fn tu_delay_omitted_without_scheduled() {
        let train = train(
            "1",
            vec![stop(
                "AAA",
                None,
                Some(event(None, Some("2026-11-24T10:02:00-05:00"))),
            )],
        );
        let tu = update(&train).unwrap();
        assert_eq!(
            tu.stop_time_update[0].departure,
            Some(StopTimeEvent {
                time: Some(secs("2026-11-24T10:02:00-05:00")),
                ..StopTimeEvent::default()
            })
        );
    }

    #[test]
    fn tu_trip_descriptor_and_stop_ids() {
        let tu = update(&three_stops()).unwrap();
        assert_eq!(tu.trip.trip_id.as_deref(), Some("T1"));
        assert_eq!(tu.trip.route_id.as_deref(), Some("R1"));
        assert_eq!(tu.trip.start_date.as_deref(), Some("20261124"));
        assert_eq!(
            tu.trip.schedule_relationship,
            Some(ScheduleRelationship::Scheduled as i32)
        );
        let stops: Vec<_> = tu
            .stop_time_update
            .iter()
            .map(|u| (u.stop_id.as_deref(), u.stop_sequence))
            .collect();
        assert_eq!(
            stops,
            [
                (Some("A"), Some(1)),
                (Some("B"), Some(2)),
                (Some("C"), Some(3))
            ]
        );
    }

    #[test]
    fn tu_without_any_estimate_is_omitted() {
        let train = train(
            "1",
            vec![stop(
                "AAA",
                None,
                Some(event(Some("2026-11-24T10:00:00-05:00"), None)),
            )],
        );
        assert_eq!(update(&train), None);
    }

    /// `three_stops` with `arrived` set and the terminus estimate `minutes` before `NOW`.
    fn arrived(minutes: i64) -> Train {
        let mut train = three_stops();
        train.arrived = true;
        let at = ts(NOW)
            .checked_sub(SignedDuration::from_mins(minutes))
            .unwrap();
        train.stops[2].arrival.as_mut().unwrap().estimated = Some(at);
        train
    }

    #[test]
    fn arrived_train_inside_grace_is_published() {
        assert!(update(&arrived(9)).is_some());
        // The boundary itself is inside.
        assert!(update(&arrived(10)).is_some());
    }

    #[test]
    fn arrived_train_past_grace_is_dropped() {
        assert_eq!(update(&arrived(11)), None);
        // The same train without `arrived` keeps publishing.
        let mut running = arrived(11);
        running.arrived = false;
        assert!(update(&running).is_some());
    }

    #[test]
    fn arrived_grace_falls_back_to_the_scheduled_time() {
        // No estimate at the terminus: its scheduled 12:00 local (17:00Z) is 90 minutes after
        // NOW, so the train is inside the grace window.
        let mut train = arrived(0);
        train.stops[2].arrival.as_mut().unwrap().estimated = None;
        assert!(update(&train).is_some());
        // Scheduled 20 minutes before NOW: past the grace window.
        train.stops[2].arrival.as_mut().unwrap().scheduled = Some(ts("2026-11-24T15:10:00Z"));
        assert_eq!(update(&train), None);
    }

    #[test]
    fn arrival_event_prefers_the_arrival_object() {
        let b = &three_stops().stops[1];
        assert_eq!(arrival_event(b), b.arrival.clone());
        let origin = &three_stops().stops[0];
        assert_eq!(arrival_event(origin), None);
        let mut bare = stop("BBB", None, None);
        bare.scheduled = Some(ts("2026-11-24T11:00:00-05:00"));
        assert_eq!(
            arrival_event(&bare),
            Some(event(Some("2026-11-24T11:00:00-05:00"), None))
        );
    }
}
