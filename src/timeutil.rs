//! GTFS time handling.
//!
//! GTFS stores a stop time as seconds since "noon minus 12 hours" on the service day, in the
//! agency's time zone. That reference point is not always local midnight (on a day with a clock
//! change it differs by an hour), and the value may exceed 24:00:00 for trips that run past
//! midnight.

use std::fmt;

use jiff::{SignedDuration, Timestamp, civil::Date};

/// Why a GTFS time could not be converted to an instant.
#[derive(Debug)]
pub enum TimeError {
    /// The time zone name is not in the IANA database.
    UnknownZone {
        /// The name as given.
        zone: String,
        /// The lookup failure.
        source: jiff::Error,
    },
    /// The date and offset are outside the range of representable instants.
    OutOfRange(jiff::Error),
}

impl fmt::Display for TimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownZone { zone, source } => write!(f, "unknown time zone {zone:?}: {source}"),
            Self::OutOfRange(source) => write!(f, "GTFS time out of range: {source}"),
        }
    }
}

impl std::error::Error for TimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::UnknownZone { source, .. } | Self::OutOfRange(source) => Some(source),
        }
    }
}

/// Converts a GTFS time of day on a service day to an absolute instant.
///
/// `secs` is the number of seconds since "noon minus 12 hours" on `date` in `tz` (an IANA zone
/// name) and may exceed 86 400. The result is `(noon of date in tz) - 12h + secs`.
///
/// # Errors
///
/// Returns [`TimeError::UnknownZone`] if `tz` is not a known IANA zone, and
/// [`TimeError::OutOfRange`] if the result cannot be represented.
pub fn gtfs_time_to_timestamp(date: Date, secs: u32, tz: &str) -> Result<Timestamp, TimeError> {
    let zone = jiff::tz::TimeZone::get(tz).map_err(|source| TimeError::UnknownZone {
        zone: tz.to_owned(),
        source,
    })?;
    let noon = zone
        .to_zoned_datetime(date.at(12, 0, 0, 0))
        .map_err(TimeError::OutOfRange)?;
    noon.timestamp()
        .checked_add(SignedDuration::from_secs(i64::from(secs) - 12 * 3600))
        .map_err(TimeError::OutOfRange)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    fn utc(s: &str) -> jiff::Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn plain_day() {
        let ts = gtfs_time_to_timestamp(date(2026, 11, 24), 36_000, "America/Toronto").unwrap();
        assert_eq!(ts, utc("2026-11-24T15:00:00Z"));
    }

    #[test]
    fn past_midnight() {
        // 25:00:00 on service day 2026-11-24 is 01:00 local on the 25th.
        let ts = gtfs_time_to_timestamp(date(2026, 11, 24), 90_000, "America/Toronto").unwrap();
        assert_eq!(ts, utc("2026-11-25T06:00:00Z"));
    }

    #[test]
    fn dst_spring_forward() {
        // Noon on 2026-03-08 is EDT (UTC-4), so noon minus 12h is 04:00Z. Adding 10800 s gives
        // 07:00Z, which is 03:00 EDT: after the 02:00 jump, as GTFS defines it.
        let ts = gtfs_time_to_timestamp(date(2026, 3, 8), 10_800, "America/Toronto").unwrap();
        assert_eq!(ts, utc("2026-03-08T07:00:00Z"));
    }

    #[test]
    fn dst_fall_back() {
        // Clocks go back from 02:00 EDT to 01:00 EST on 2026-11-01. Noon that day is EST
        // (UTC-5), 17:00Z, so noon minus 12h is 05:00Z: 01:00 EDT, an hour after local midnight
        // (04:00Z). GTFS 00:00:00 is that reference point, and 03:00:00 is three hours later,
        // 08:00Z, which reads 03:00 EST on the wall clock.
        let day = date(2026, 11, 1);
        let zero = gtfs_time_to_timestamp(day, 0, "America/Toronto").unwrap();
        assert_eq!(zero, utc("2026-11-01T05:00:00Z"));
        let three = gtfs_time_to_timestamp(day, 10_800, "America/Toronto").unwrap();
        assert_eq!(three, utc("2026-11-01T08:00:00Z"));
    }

    #[test]
    fn out_of_range() {
        // Noon on the last civil date is past the last representable instant.
        let err = gtfs_time_to_timestamp(jiff::civil::Date::MAX, 0, "America/Toronto");
        assert!(matches!(err, Err(TimeError::OutOfRange(_))), "{err:?}");
        // Noon itself fits, but adding u32::MAX seconds (about 136 years) does not.
        let err = gtfs_time_to_timestamp(date(9999, 12, 29), u32::MAX, "America/Toronto");
        assert!(matches!(err, Err(TimeError::OutOfRange(_))), "{err:?}");
    }

    #[test]
    fn bad_zone() {
        let err = gtfs_time_to_timestamp(date(2026, 11, 24), 0, "Not/AZone");
        assert!(err.is_err());
    }
}
