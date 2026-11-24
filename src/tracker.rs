//! VIA Rail tracker JSON.
//!
//! The tracker (`allData.json`) is one JSON object keyed by train, for example `"2 (11-20)"` or
//! a bare `"665"`. The key only identifies the train: its number is the text before the first
//! space, and the service date comes from the train's `instance` field, never from the key.
//!
//! # Stop times
//!
//! The UTC offsets the tracker writes on stop times are not trusted: the date and time digits
//! agree with the static schedule, which is also read as local time in the stop's zone, so
//! the digits and the stop's `tz` name are authoritative. Every `scheduled` and `estimated` time
//! on a stop and on its `arrival` and `departure` is read as the wall-clock date and time in the
//! stop's own `tz` zone and resolved to an instant from that; the offset in the string is
//! ignored. A stop whose `tz` is missing or not a known zone keeps its place but gets `None` for
//! all of its times. `poll` is UTC (`Z`) and is parsed as written.
//!
//! # Tolerance
//!
//! The feed is not under our control, so parsing is tolerant. A train that cannot be converted is
//! counted in [`TrackerSnapshot::skipped`] instead of failing the whole snapshot; a body that is
//! not a JSON object at all is an error.

use std::fmt;

use jiff::{
    Timestamp,
    civil::{Date, DateTime},
    tz::TimeZone,
};
use serde::{Deserialize, Deserializer};

/// A parsed tracker response.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackerSnapshot {
    /// Trains that could be converted, in the order they appear in the response.
    pub trains: Vec<Train>,
    /// Number of trains in the response that were dropped because they could not be converted.
    pub skipped: usize,
}

/// One train run: a train number on one service date.
#[derive(Debug, Clone, PartialEq)]
pub struct Train {
    /// Train number, such as `"2"` or `"665"`.
    pub number: String,
    /// Service date, from the `instance` field.
    pub service_date: Date,
    /// Last known position, if the train has reported one.
    pub position: Option<Position>,
    /// When the tracker last polled this train. The tracker only sends it together with a
    /// position, so it is `None` for a train that has not reported one.
    pub poll: Option<Timestamp>,
    /// Whether the train has left its origin.
    pub departed: bool,
    /// Whether the train has reached its destination.
    pub arrived: bool,
    /// Stops in route order. A stop without a station code is omitted.
    pub stops: Vec<TrackerStop>,
    /// Service alerts attached to this train.
    pub alerts: Vec<TrackerAlert>,
}

/// A train's reported position.
#[derive(Debug, Clone, PartialEq)]
pub struct Position {
    /// Latitude in degrees, within -90 to 90.
    pub lat: f64,
    /// Longitude in degrees, within -180 to 180.
    pub lng: f64,
    /// Ground speed in kilometres per hour.
    pub speed_kmh: Option<f64>,
    /// Heading in degrees clockwise from north.
    pub bearing: Option<f64>,
}

/// A station on a train's route, with the tracker's schedule and estimate for it.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackerStop {
    /// VIA station code, such as `"VCVR"`.
    pub code: String,
    /// IANA time zone of the station. Empty if the tracker did not give one.
    pub tz: String,
    /// Scheduled time at the stop (the arrival, or the departure at the origin).
    pub scheduled: Option<Timestamp>,
    /// Estimated time at the stop.
    pub estimated: Option<Timestamp>,
    /// Arrival times. Absent at the origin.
    pub arrival: Option<StopEvent>,
    /// Departure times. Absent at the terminus.
    pub departure: Option<StopEvent>,
}

/// Scheduled and estimated time of one arrival or departure.
#[derive(Debug, Clone, PartialEq)]
pub struct StopEvent {
    /// Scheduled time.
    pub scheduled: Option<Timestamp>,
    /// Estimated time.
    pub estimated: Option<Timestamp>,
}

/// A service alert in both official languages.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackerAlert {
    /// Short title.
    pub header: Localized,
    /// Full text.
    pub description: Localized,
    /// Link for more information. Empty strings if there is none.
    pub url: Localized,
}

/// Text in English and French. A missing translation is an empty string.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Localized {
    /// English text.
    pub en: String,
    /// French text.
    pub fr: String,
}

/// Why a tracker response could not be parsed at all.
#[derive(Debug)]
pub enum TrackerError {
    /// The body is not a JSON object: it is truncated, not JSON (an error page, say), or valid
    /// JSON of another shape such as an array.
    NotAnObject(serde_json::Error),
}

impl fmt::Display for TrackerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnObject(source) => {
                write!(f, "tracker response is not a JSON object: {source}")
            }
        }
    }
}

impl std::error::Error for TrackerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotAnObject(source) => Some(source),
        }
    }
}

/// Parses a tracker response.
///
/// # Errors
///
/// Returns [`TrackerError::NotAnObject`] if `bytes` is not a JSON object. A train that cannot be
/// converted (no usable `instance` date, a field of the wrong type, an empty train
/// number) is counted in [`TrackerSnapshot::skipped`] instead. `{}` is a snapshot with no trains.
pub fn parse_tracker(bytes: &[u8]) -> Result<TrackerSnapshot, TrackerError> {
    // `serde_json` is built with `preserve_order`, so trains keep the order of the response.
    let entries: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(bytes).map_err(TrackerError::NotAnObject)?;
    let mut snapshot = TrackerSnapshot {
        trains: Vec::with_capacity(entries.len()),
        skipped: 0,
    };
    for (key, value) in entries {
        match convert_train(&key, value) {
            Some(train) => snapshot.trains.push(train),
            None => snapshot.skipped += 1,
        }
    }
    Ok(snapshot)
}

// The raw structs below accept anything the tracker is known to send, with every field optional,
// so that one odd field cannot fail the whole response. They are converted to the public types
// right away.

#[derive(Deserialize)]
struct RawTrain {
    lat: Option<f64>,
    lng: Option<f64>,
    speed: Option<f64>,
    direction: Option<f64>,
    #[serde(default, deserialize_with = "lenient_timestamp")]
    poll: Option<Timestamp>,
    departed: Option<bool>,
    arrived: Option<bool>,
    instance: Option<String>,
    alerts: Option<Vec<serde_json::Value>>,
    times: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct RawStop {
    code: Option<String>,
    tz: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    scheduled: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    estimated: Option<String>,
    arrival: Option<RawEvent>,
    departure: Option<RawEvent>,
}

#[derive(Deserialize)]
struct RawEvent {
    #[serde(default, deserialize_with = "lenient_string")]
    scheduled: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    estimated: Option<String>,
}

#[derive(Deserialize)]
struct RawAlert {
    header: Option<RawLocalized>,
    description: Option<RawLocalized>,
    url: Option<RawLocalized>,
}

#[derive(Deserialize)]
struct RawLocalized {
    en: Option<String>,
    fr: Option<String>,
}

/// Reads an RFC 3339 timestamp, yielding `None` for null, a non-string, or an unparsable string
/// instead of failing the enclosing struct.
fn lenient_timestamp<'de, D>(deserializer: D) -> Result<Option<Timestamp>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(lenient_string(deserializer)?.and_then(|text| text.parse().ok()))
}

/// Reads a string, yielding `None` for null or any other JSON type instead of failing the
/// enclosing struct.
fn lenient_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(
        match Option::<serde_json::Value>::deserialize(deserializer)? {
            Some(serde_json::Value::String(text)) => Some(text),
            _ => None,
        },
    )
}

/// Resolves a stop time to an instant from its wall-clock date and time in `zone`.
///
/// The UTC offset in `text` is ignored (see the module documentation). A local time that occurs
/// twice (clocks going back) resolves to the earlier instant, and one that does not occur (clocks
/// going forward) is shifted forward by the length of the gap: jiff's "compatible" rule. `None`
/// if `text` is not a date and time or there is no zone.
fn resolve_wall_clock(text: Option<&str>, zone: Option<&TimeZone>) -> Option<Timestamp> {
    let local: DateTime = text?.parse().ok()?;
    zone?.to_ambiguous_timestamp(local).compatible().ok()
}

/// Converts one entry of the response, or `None` if it cannot be a train.
fn convert_train(key: &str, value: serde_json::Value) -> Option<Train> {
    let number = key.split(' ').next().filter(|n| !n.is_empty())?;
    let raw: RawTrain = serde_json::from_value(value).ok()?;
    let service_date = raw.instance.as_deref()?.parse::<Date>().ok()?;
    Some(Train {
        number: number.to_owned(),
        service_date,
        position: convert_position(&raw),
        poll: raw.poll,
        departed: raw.departed.unwrap_or(false),
        arrived: raw.arrived.unwrap_or(false),
        stops: decode_items(raw.times, convert_stop),
        alerts: decode_items(raw.alerts, |alert: RawAlert| Some(convert_alert(alert))),
    })
}

/// A position needs both coordinates, and they must be real ones.
fn convert_position(raw: &RawTrain) -> Option<Position> {
    let (lat, lng) = (raw.lat?, raw.lng?);
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lng) {
        return None;
    }
    Some(Position {
        lat,
        lng,
        speed_kmh: raw.speed,
        bearing: raw.direction,
    })
}

/// Decodes each item of an optional array on its own, leaving out the ones that do not decode or
/// that `convert` rejects.
fn decode_items<R, T>(
    items: Option<Vec<serde_json::Value>>,
    convert: impl Fn(R) -> Option<T>,
) -> Vec<T>
where
    R: serde::de::DeserializeOwned,
{
    items
        .into_iter()
        .flatten()
        .filter_map(|item| serde_json::from_value(item).ok().and_then(&convert))
        .collect()
}

fn convert_stop(raw: RawStop) -> Option<TrackerStop> {
    let code = raw.code.filter(|code| !code.is_empty())?;
    let tz = raw.tz.unwrap_or_default();
    // An unknown zone makes the stop's times unusable, not the stop itself.
    let zone = TimeZone::get(&tz).ok();
    let resolve = |text: &Option<String>| resolve_wall_clock(text.as_deref(), zone.as_ref());
    let event = |raw: RawEvent| StopEvent {
        scheduled: resolve(&raw.scheduled),
        estimated: resolve(&raw.estimated),
    };
    Some(TrackerStop {
        scheduled: resolve(&raw.scheduled),
        estimated: resolve(&raw.estimated),
        arrival: raw.arrival.map(event),
        departure: raw.departure.map(event),
        code,
        tz,
    })
}

fn convert_alert(raw: RawAlert) -> TrackerAlert {
    TrackerAlert {
        header: convert_localized(raw.header),
        description: convert_localized(raw.description),
        url: convert_localized(raw.url),
    }
}

fn convert_localized(raw: Option<RawLocalized>) -> Localized {
    raw.map_or_else(Localized::default, |raw| Localized {
        en: raw.en.unwrap_or_default(),
        fr: raw.fr.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    /// A minimal valid train value, with `times` spliced in.
    fn train_json(times: &str) -> String {
        format!(
            r#"{{"lat":45.5,"lng":-73.5,"speed":80,"direction":90.5,
                "poll":"2026-11-24T17:08:55Z","departed":true,"arrived":false,
                "instance":"2026-11-20","alerts":[],"times":{times}}}"#
        )
    }

    fn parse_one(key: &str, value: &str) -> TrackerSnapshot {
        let body = format!("{{{key:?}:{value}}}");
        parse_tracker(body.as_bytes()).unwrap()
    }

    #[test]
    fn number_comes_from_key_prefix() {
        let snap = parse_one("2 (11-20)", &train_json("[]"));
        assert_eq!(snap.skipped, 0);
        assert_eq!(snap.trains.len(), 1);
        assert_eq!(snap.trains[0].number, "2");
        assert_eq!(snap.trains[0].service_date, date(2026, 11, 20));
    }

    #[test]
    fn bare_key_is_the_number() {
        let snap = parse_one("665", &train_json("[]"));
        assert_eq!(snap.trains[0].number, "665");
    }

    #[test]
    fn service_date_ignores_the_key_suffix() {
        // The key says 11-23; `instance` says 2026-11-20 and wins.
        let snap = parse_one("2 (11-23)", &train_json("[]"));
        assert_eq!(snap.trains[0].service_date, date(2026, 11, 20));
    }

    #[test]
    fn train_fields_are_converted() {
        let snap = parse_one("2 (11-20)", &train_json("[]"));
        let train = &snap.trains[0];
        assert_eq!(train.poll, Some(ts("2026-11-24T17:08:55Z")));
        assert!(train.departed);
        assert!(!train.arrived);
        assert_eq!(
            train.position,
            Some(Position {
                lat: 45.5,
                lng: -73.5,
                speed_kmh: Some(80.0),
                bearing: Some(90.5),
            })
        );
    }

    #[test]
    fn null_position_is_none() {
        let value = r#"{"lat":null,"lng":null,"speed":null,"direction":null,
            "poll":"2026-11-24T17:08:55Z","departed":false,"arrived":false,
            "instance":"2026-11-24","times":[]}"#;
        let snap = parse_one("1 (11-24)", value);
        assert_eq!(snap.skipped, 0);
        assert_eq!(snap.trains.len(), 1);
        assert_eq!(snap.trains[0].position, None);
    }

    #[test]
    fn absent_position_is_none() {
        let value = r#"{"poll":"2026-11-24T17:08:55Z","departed":false,"arrived":false,
            "instance":"2026-11-24","times":[]}"#;
        let snap = parse_one("1 (11-24)", value);
        assert_eq!(snap.trains[0].position, None);
    }

    #[test]
    fn half_a_position_is_none() {
        let value = r#"{"lat":45.5,"lng":null,"poll":"2026-11-24T17:08:55Z",
            "instance":"2026-11-24","times":[]}"#;
        let snap = parse_one("1", value);
        assert_eq!(snap.trains[0].position, None);
    }

    #[test]
    fn out_of_range_position_is_none() {
        let value = r#"{"lat":123.0,"lng":-73.5,"poll":"2026-11-24T17:08:55Z",
            "instance":"2026-11-24","times":[]}"#;
        let snap = parse_one("1", value);
        assert_eq!(snap.trains[0].position, None);
    }

    #[test]
    fn position_without_speed_or_bearing_is_kept() {
        let value = r#"{"lat":45.5,"lng":-73.5,"poll":"2026-11-24T17:08:55Z",
            "instance":"2026-11-24","times":[]}"#;
        let snap = parse_one("1", value);
        assert_eq!(
            snap.trains[0].position,
            Some(Position {
                lat: 45.5,
                lng: -73.5,
                speed_kmh: None,
                bearing: None,
            })
        );
    }

    #[test]
    fn missing_diff_fields_ok() {
        // `diff`, `diffMin`, `eta` and `platform` are not modelled and may be absent.
        let times = r#"[
            {"station":"Montreal","code":"MTRL","tz":"America/Toronto",
             "estimated":"2026-11-20T10:00:00-05:00","scheduled":"2026-11-20T10:00:00-05:00",
             "departure":{"estimated":"2026-11-20T10:00:00-05:00",
                          "scheduled":"2026-11-20T10:00:00-05:00"}}
        ]"#;
        let snap = parse_one("2 (11-20)", &train_json(times));
        assert_eq!(snap.skipped, 0);
        let stop = &snap.trains[0].stops[0];
        assert_eq!(stop.code, "MTRL");
        assert_eq!(stop.tz, "America/Toronto");
        assert_eq!(stop.scheduled, Some(ts("2026-11-20T15:00:00Z")));
        assert_eq!(stop.estimated, Some(ts("2026-11-20T15:00:00Z")));
    }

    #[test]
    fn origin_has_no_arrival_and_terminus_no_departure() {
        let times = r#"[
            {"code":"AAAA","tz":"America/Toronto",
             "estimated":"2026-11-20T10:00:00-05:00","scheduled":"2026-11-20T09:55:00-05:00",
             "departure":{"estimated":"2026-11-20T10:00:00-05:00",
                          "scheduled":"2026-11-20T09:55:00-05:00"}},
            {"code":"BBBB","tz":"America/Regina",
             "estimated":"2026-11-20T12:30:00-08:00","scheduled":"2026-11-20T12:00:00-08:00",
             "arrival":{"estimated":"2026-11-20T12:30:00-08:00",
                        "scheduled":"2026-11-20T12:00:00-08:00"}}
        ]"#;
        let snap = parse_one("2", &train_json(times));
        let stops = &snap.trains[0].stops;
        assert_eq!(stops.len(), 2);
        assert_eq!(stops[0].arrival, None);
        assert_eq!(
            stops[0].departure,
            Some(StopEvent {
                scheduled: Some(ts("2026-11-20T14:55:00Z")),
                estimated: Some(ts("2026-11-20T15:00:00Z")),
            })
        );
        assert_eq!(stops[1].departure, None);
        assert_eq!(
            stops[1].arrival,
            Some(StopEvent {
                scheduled: Some(ts("2026-11-20T18:00:00Z")),
                estimated: Some(ts("2026-11-20T18:30:00Z")),
            })
        );
    }

    /// One stop in `tz` whose scheduled and estimated times are the given strings.
    fn one_stop(tz: &str, scheduled: &str, estimated: &str) -> TrackerStop {
        let times = format!(
            r#"[{{"code":"AAAA","tz":{tz:?},"scheduled":{scheduled:?},"estimated":{estimated:?},
                "arrival":{{"scheduled":{scheduled:?},"estimated":{estimated:?}}},
                "departure":{{"scheduled":{scheduled:?},"estimated":{estimated:?}}}}}]"#
        );
        let mut snap = parse_one("2", &train_json(&times));
        snap.trains.remove(0).stops.remove(0)
    }

    #[test]
    fn offset_in_string_is_ignored_wall_clock_wins() {
        // The string says -05:00 but Regina is UTC-6 all year (no daylight time, so the test
        // does not depend on a tz rule change), so 10:26 local is 16:26Z. The same applies to
        // the arrival and departure sub-objects.
        let stop = one_stop(
            "America/Regina",
            "2026-11-23T10:26:00-05:00",
            "2026-11-23T10:41:00-05:00",
        );
        let (scheduled, estimated) = (ts("2026-11-23T16:26:00Z"), ts("2026-11-23T16:41:00Z"));
        assert_eq!(stop.scheduled, Some(scheduled));
        assert_eq!(stop.estimated, Some(estimated));
        for event in [stop.arrival.unwrap(), stop.departure.unwrap()] {
            assert_eq!(event.scheduled, Some(scheduled));
            assert_eq!(event.estimated, Some(estimated));
        }
    }

    #[test]
    fn offset_value_does_not_matter() {
        // 15:00 in Regina (UTC-6) is 21:00Z whatever offset the string carries.
        for offset in ["-07:00", "-06:00", "-05:00", "+00:00", "+05:30"] {
            let at = format!("2026-11-20T15:00:00{offset}");
            let stop = one_stop("America/Regina", &at, "&mdash;");
            assert_eq!(stop.scheduled, Some(ts("2026-11-20T21:00:00Z")), "{offset}");
        }
    }

    #[test]
    fn toronto_stop_is_unchanged() {
        let stop = one_stop(
            "America/Toronto",
            "2026-11-20T09:55:00-05:00",
            "2026-11-20T10:00:00-05:00",
        );
        assert_eq!(stop.scheduled, Some(ts("2026-11-20T14:55:00Z")));
        assert_eq!(stop.estimated, Some(ts("2026-11-20T15:00:00Z")));
    }

    #[test]
    fn unknown_or_missing_tz_gives_none_but_keeps_stop() {
        for tz in ["Not/AZone", ""] {
            let stop = one_stop(tz, "2026-11-20T09:55:00-05:00", "2026-11-20T10:00:00-05:00");
            assert_eq!(stop.code, "AAAA", "{tz:?}");
            assert_eq!(stop.scheduled, None, "{tz:?}");
            assert_eq!(stop.estimated, None, "{tz:?}");
            for event in [stop.arrival.unwrap(), stop.departure.unwrap()] {
                assert_eq!(event.scheduled, None, "{tz:?}");
                assert_eq!(event.estimated, None, "{tz:?}");
            }
        }
        let times = r#"[{"code":"AAAA","scheduled":"2026-11-20T09:55:00-05:00"}]"#;
        let snap = parse_one("2", &train_json(times));
        assert_eq!(snap.trains[0].stops[0].scheduled, None);
    }

    #[test]
    fn dst_fold_resolves_to_the_earlier_instant() {
        // 01:30 on 2026-11-01 happens twice in Toronto (EDT, then EST). Compatible resolution
        // takes the earlier one, EDT = 05:30Z, whatever offset the string carries.
        for offset in ["-04:00", "-05:00"] {
            let at = format!("2026-11-01T01:30:00{offset}");
            let stop = one_stop("America/Toronto", &at, &at);
            assert_eq!(stop.scheduled, Some(ts("2026-11-01T05:30:00Z")), "{offset}");
        }
    }

    #[test]
    fn dst_gap_resolves_forward() {
        // 02:30 on 2026-03-08 does not exist in Toronto; compatible resolution shifts it
        // forward by the gap to 03:30 EDT = 07:30Z.
        let stop = one_stop(
            "America/Toronto",
            "2026-03-08T02:30:00-05:00",
            "2026-03-08T02:30:00-05:00",
        );
        assert_eq!(stop.scheduled, Some(ts("2026-03-08T07:30:00Z")));
    }

    #[test]
    fn stop_with_unparsable_timestamp_keeps_stop_with_none() {
        let times = r#"[
            {"code":"AAAA","tz":"America/Toronto",
             "estimated":"not a time","scheduled":"2026-11-20T10:00:00-05:00",
             "arrival":{"estimated":"","scheduled":"2026-11-20T10:00:00-05:00"}}
        ]"#;
        let snap = parse_one("2", &train_json(times));
        assert_eq!(snap.skipped, 0);
        let stop = &snap.trains[0].stops[0];
        assert_eq!(stop.estimated, None);
        assert_eq!(stop.scheduled, Some(ts("2026-11-20T15:00:00Z")));
        let arrival = stop.arrival.as_ref().unwrap();
        assert_eq!(arrival.estimated, None);
        assert_eq!(arrival.scheduled, Some(ts("2026-11-20T15:00:00Z")));
    }

    #[test]
    fn mdash_placeholder_estimate_is_none() {
        // The tracker writes this literal where it has no estimate.
        let times = r#"[{"code":"AAAA","tz":"America/Toronto","estimated":"&mdash;",
            "scheduled":"2026-11-20T10:00:00-05:00",
            "departure":{"estimated":"&mdash;","scheduled":"2026-11-20T10:00:00-05:00"}}]"#;
        let snap = parse_one("2", &train_json(times));
        let stop = &snap.trains[0].stops[0];
        assert_eq!(stop.estimated, None);
        assert_eq!(stop.scheduled, Some(ts("2026-11-20T15:00:00Z")));
        assert_eq!(stop.departure.as_ref().unwrap().estimated, None);
    }

    #[test]
    fn stop_with_missing_or_empty_code_is_dropped() {
        let times = r#"[
            {"tz":"America/Toronto","scheduled":"2026-11-20T10:00:00-05:00"},
            {"code":"","tz":"America/Toronto","scheduled":"2026-11-20T10:00:00-05:00"},
            {"code":null,"tz":"America/Toronto"},
            {"code":"KEEP","tz":"America/Toronto","scheduled":"2026-11-20T10:00:00-05:00"}
        ]"#;
        let snap = parse_one("2", &train_json(times));
        assert_eq!(snap.skipped, 0);
        let codes: Vec<_> = snap.trains[0].stops.iter().map(|s| &*s.code).collect();
        assert_eq!(codes, ["KEEP"]);
    }

    #[test]
    fn stop_without_tz_keeps_empty_tz() {
        let times = r#"[{"code":"AAAA"}]"#;
        let snap = parse_one("2", &train_json(times));
        let stop = &snap.trains[0].stops[0];
        assert_eq!(stop.tz, "");
        assert_eq!(stop.scheduled, None);
        assert_eq!(stop.estimated, None);
    }

    #[test]
    fn train_with_empty_times_kept_with_no_stops() {
        let snap = parse_one("2 (11-20)", &train_json("[]"));
        assert_eq!(snap.skipped, 0);
        assert_eq!(snap.trains.len(), 1);
        assert!(snap.trains[0].stops.is_empty());
    }

    #[test]
    fn train_with_null_or_absent_times_kept_with_no_stops() {
        let null = r#"{"poll":"2026-11-24T17:08:55Z","instance":"2026-11-24","times":null}"#;
        let absent = r#"{"poll":"2026-11-24T17:08:55Z","instance":"2026-11-24"}"#;
        for value in [null, absent] {
            let snap = parse_one("2", value);
            assert_eq!(snap.skipped, 0);
            assert!(snap.trains[0].stops.is_empty());
        }
    }

    #[test]
    fn missing_flags_default_to_false() {
        let value = r#"{"poll":"2026-11-24T17:08:55Z","instance":"2026-11-24"}"#;
        let snap = parse_one("2", value);
        assert!(!snap.trains[0].departed);
        assert!(!snap.trains[0].arrived);
    }

    #[test]
    fn alerts_are_converted() {
        let value = r#"{"poll":"2026-11-24T17:08:55Z","instance":"2026-11-24","times":[],
            "alerts":[
              {"header":{"en":"Delay","fr":"Retard"},
               "description":{"en":"Slow order","fr":"Ordre de ralentissement"},
               "url":{"en":"https://example.com/en","fr":"https://example.com/fr"}},
              {"header":{"en":"Only English"}}
            ]}"#;
        let snap = parse_one("2", value);
        let alerts = &snap.trains[0].alerts;
        assert_eq!(alerts.len(), 2);
        assert_eq!(
            alerts[0],
            TrackerAlert {
                header: Localized {
                    en: "Delay".into(),
                    fr: "Retard".into()
                },
                description: Localized {
                    en: "Slow order".into(),
                    fr: "Ordre de ralentissement".into()
                },
                url: Localized {
                    en: "https://example.com/en".into(),
                    fr: "https://example.com/fr".into()
                },
            }
        );
        assert_eq!(alerts[1].header.en, "Only English");
        assert_eq!(alerts[1].header.fr, "");
        assert_eq!(alerts[1].description, Localized::default());
        assert_eq!(alerts[1].url, Localized::default());
    }

    #[test]
    fn absent_alerts_is_empty() {
        let value = r#"{"poll":"2026-11-24T17:08:55Z","instance":"2026-11-24","times":[]}"#;
        let snap = parse_one("2", value);
        assert!(snap.trains[0].alerts.is_empty());
    }

    #[test]
    fn truncated_json_errors() {
        let full = format!(r#"{{"2 (11-20)":{}}}"#, train_json("[]"));
        let truncated = &full.as_bytes()[..full.len() / 2];
        assert!(parse_tracker(truncated).is_err());
    }

    #[test]
    fn html_body_errors() {
        let html = b"<!DOCTYPE html><html><body>502 Bad Gateway</body></html>";
        assert!(parse_tracker(html).is_err());
    }

    #[test]
    fn empty_body_errors() {
        assert!(parse_tracker(b"").is_err());
    }

    #[test]
    fn json_array_and_scalars_error() {
        for body in ["[]", "[{}]", "null", "42", r#""trains""#, "true"] {
            assert!(parse_tracker(body.as_bytes()).is_err(), "{body}");
        }
    }

    #[test]
    fn empty_object_ok_zero_trains() {
        let snap = parse_tracker(b"{}").unwrap();
        assert!(snap.trains.is_empty());
        assert_eq!(snap.skipped, 0);
    }

    #[test]
    fn error_message_names_the_problem() {
        let err = parse_tracker(b"[]").unwrap_err();
        assert!(err.to_string().contains("not a JSON object"), "{err}");
        assert!(std::error::Error::source(&err).is_some());
    }

    #[test]
    fn unconvertible_trains_are_skipped_not_fatal() {
        let good = train_json("[]");
        let no_instance = r#"{"poll":"2026-11-24T17:08:55Z","times":[]}"#;
        let null_instance = r#"{"poll":"2026-11-24T17:08:55Z","instance":null,"times":[]}"#;
        let bad_date = r#"{"poll":"2026-11-24T17:08:55Z","instance":"2026-13-45","times":[]}"#;
        let wrong_type = r#"{"poll":"2026-11-24T17:08:55Z","instance":"2026-11-24","lat":"north"}"#;
        let not_an_object = "[1,2,3]";
        let body = format!(
            r#"{{"1 (a)":{good},"2 (b)":{no_instance},"3 (c)":{null_instance},
                "4 (d)":{bad_date},"7 (g)":{wrong_type},"8 (h)":{not_an_object},
                "9 (i)":null,"10 (j)":{good}}}"#
        );
        let snap = parse_tracker(body.as_bytes()).unwrap();
        assert_eq!(snap.skipped, 6);
        let numbers: Vec<_> = snap.trains.iter().map(|t| &*t.number).collect();
        assert_eq!(numbers, ["1", "10"]);
    }

    #[test]
    fn missing_or_unparsable_poll_is_none_not_skipped() {
        // The real tracker omits `poll` (and lat/lng) for trains that have not reported.
        let no_poll = r#"{"instance":"2026-11-24","times":[]}"#;
        let bad_poll = r#"{"poll":"yesterday","instance":"2026-11-24","times":[]}"#;
        let null_poll = r#"{"poll":null,"instance":"2026-11-24","times":[]}"#;
        for value in [no_poll, bad_poll, null_poll] {
            let snap = parse_one("5", value);
            assert_eq!(snap.skipped, 0, "{value}");
            assert_eq!(snap.trains[0].poll, None, "{value}");
        }
    }

    #[test]
    fn empty_train_number_is_skipped() {
        let body = format!(r#"{{" (11-20)":{0},"":{0}}}"#, train_json("[]"));
        let snap = parse_tracker(body.as_bytes()).unwrap();
        assert!(snap.trains.is_empty());
        assert_eq!(snap.skipped, 2);
    }

    #[test]
    fn train_order_follows_the_response() {
        // Deliberately not sorted by key, and with a repeated number on different dates.
        let body = format!(
            r#"{{"665":{0},"2 (11-23)":{0},"1 (11-22)":{0},"2 (11-20)":{0}}}"#,
            train_json("[]")
        );
        let snap = parse_tracker(body.as_bytes()).unwrap();
        let numbers: Vec<_> = snap.trains.iter().map(|t| &*t.number).collect();
        assert_eq!(numbers, ["665", "2", "1", "2"]);
    }

    #[test]
    fn malformed_stop_or_alert_is_dropped_but_train_kept() {
        let value = r#"{"poll":"2026-11-24T17:08:55Z","instance":"2026-11-24",
            "times":["junk",{"code":7},{"code":"KEEP","estimated":12345}],
            "alerts":[42,{"header":{"en":"ok"}}]}"#;
        let snap = parse_one("2", value);
        assert_eq!(snap.skipped, 0);
        let train = &snap.trains[0];
        assert_eq!(train.stops.len(), 1);
        assert_eq!(train.stops[0].code, "KEEP");
        assert_eq!(train.stops[0].estimated, None);
        assert_eq!(train.alerts.len(), 1);
        assert_eq!(train.alerts[0].header.en, "ok");
    }
}
