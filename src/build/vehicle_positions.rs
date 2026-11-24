//! VehiclePosition entities.
//!
//! Invariant: a vehicle is published only for a train with a position, and a speed or bearing
//! outside its physical range is left unset rather than passed on. The parser has already
//! range-checked latitude and longitude. A vehicle's id names the train run
//! (`{number}-{YYYYMMDD}`, the service date), not just the number, so two live runs of one train
//! number (train 2 runs for days) stay distinct; its label is the bare train number.

use super::Run;
use crate::gtfs_rt::{FeedEntity, Position, VehicleDescriptor, VehiclePosition};

/// The VehiclePosition entity for `run`, or `None` if the train has no position.
///
/// The vehicle id is `{number}-{YYYYMMDD}` (the service date) and the label is the train
/// number. Speed is converted from km/h to m/s and left unset if negative or not finite; bearing
/// is left unset unless it is a finite angle in `[0, 360)`.
pub(super) fn entity(run: &Run<'_>) -> Option<FeedEntity> {
    let position = run.train.position.as_ref()?;
    let speed = position
        .speed_kmh
        .filter(|kmh| kmh.is_finite() && *kmh >= 0.0)
        .map(|kmh| (kmh / 3.6) as f32);
    let bearing = position
        .bearing
        .filter(|degrees| (0.0..360.0).contains(degrees))
        .map(|degrees| degrees as f32);
    Some(FeedEntity {
        id: format!("vp-{}", run.id_suffix()),
        vehicle: Some(VehiclePosition {
            trip: Some(run.trip_descriptor()),
            vehicle: Some(VehicleDescriptor {
                id: Some(format!("{}-{}", run.train.number, run.start_date)),
                label: Some(run.train.number.clone()),
                ..VehicleDescriptor::default()
            }),
            position: Some(Position {
                latitude: position.lat as f32,
                longitude: position.lng as f32,
                bearing,
                speed,
                odometer: None,
            }),
            timestamp: u64::try_from(run.poll.as_second()).ok(),
            ..VehiclePosition::default()
        }),
        ..FeedEntity::default()
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{position, run, train, trip, ts};
    use super::*;
    use crate::gtfs_rt::{Position, VehiclePosition};
    use crate::tracker::Train;

    const POLL: &str = "2026-11-24T15:25:00Z";

    fn vehicle(train: &Train) -> Option<VehiclePosition> {
        let trip = trip();
        let run = run(train, &trip, ts(POLL));
        entity(&run).map(|e| {
            assert_eq!(e.id, "vp-T1-20261124");
            e.vehicle.unwrap()
        })
    }

    fn positioned(speed_kmh: Option<f64>, bearing: Option<f64>) -> Train {
        let mut train = train("1", Vec::new());
        train.position = Some(position(speed_kmh, bearing));
        train
    }

    #[test]
    fn vp_two_runs_of_one_number_have_distinct_ids() {
        // Train 2 (the Canadian) runs for days, so two runs can be live at once.
        let trip = trip();
        let mut older = positioned(Some(72.0), None);
        older.number = "2".to_owned();
        older.service_date = jiff::civil::date(2026, 11, 20);
        let mut newer = older.clone();
        newer.service_date = jiff::civil::date(2026, 11, 23);
        let vehicles: Vec<_> = [&older, &newer]
            .into_iter()
            .map(|train| {
                let entity = entity(&run(train, &trip, ts(POLL))).unwrap();
                let descriptor = entity.vehicle.unwrap().vehicle.unwrap();
                (entity.id, descriptor.id, descriptor.label)
            })
            .collect();
        assert_eq!(
            vehicles,
            [
                (
                    "vp-T1-20261120".to_owned(),
                    Some("2-20261120".to_owned()),
                    Some("2".to_owned())
                ),
                (
                    "vp-T1-20261123".to_owned(),
                    Some("2-20261123".to_owned()),
                    Some("2".to_owned())
                ),
            ]
        );
    }

    #[test]
    fn vp_omitted_without_position() {
        assert_eq!(vehicle(&train("1", Vec::new())), None);
    }

    #[test]
    fn vp_speed_converted_to_ms() {
        let vp = vehicle(&positioned(Some(72.0), None)).unwrap();
        let speed = vp.position.unwrap().speed.unwrap();
        assert!((speed - 20.0).abs() < 1e-6, "{speed}");
    }

    #[test]
    fn vp_fields() {
        let vp = vehicle(&positioned(Some(36.0), Some(270.5))).unwrap();
        let descriptor = vp.vehicle.unwrap();
        assert_eq!(descriptor.id.as_deref(), Some("1-20261124"));
        assert_eq!(descriptor.label.as_deref(), Some("1"));
        let trip = vp.trip.unwrap();
        assert_eq!(trip.trip_id.as_deref(), Some("T1"));
        assert_eq!(trip.route_id.as_deref(), Some("R1"));
        assert_eq!(trip.start_date.as_deref(), Some("20261124"));
        assert_eq!(vp.timestamp, Some(ts(POLL).as_second() as u64));
        assert_eq!(
            vp.position,
            Some(Position {
                latitude: 45.5,
                longitude: -73.5,
                bearing: Some(270.5),
                speed: Some(10.0),
                odometer: None,
            })
        );
        // No current stop or status in v1.
        assert_eq!(vp.current_status, None);
        assert_eq!(vp.stop_id, None);
        assert_eq!(vp.current_stop_sequence, None);
    }

    #[test]
    fn vp_negative_or_non_finite_speed_dropped() {
        for speed in [-1.0, f64::NAN, f64::INFINITY] {
            let vp = vehicle(&positioned(Some(speed), Some(10.0))).unwrap();
            let position = vp.position.unwrap();
            assert_eq!(position.speed, None, "{speed}");
            assert_eq!(position.bearing, Some(10.0));
        }
        // Standing still is a real speed.
        let vp = vehicle(&positioned(Some(0.0), None)).unwrap();
        assert_eq!(vp.position.unwrap().speed, Some(0.0));
    }

    #[test]
    fn vp_out_of_range_bearing_dropped() {
        for bearing in [-0.5, 360.0, 400.0, f64::NAN, f64::NEG_INFINITY] {
            let vp = vehicle(&positioned(Some(36.0), Some(bearing))).unwrap();
            let position = vp.position.unwrap();
            assert_eq!(position.bearing, None, "{bearing}");
            assert_eq!(position.speed, Some(10.0));
        }
        for bearing in [0.0, 359.5] {
            let vp = vehicle(&positioned(None, Some(bearing))).unwrap();
            assert_eq!(vp.position.unwrap().bearing, Some(bearing as f32));
        }
    }
}
