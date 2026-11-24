//! Static GTFS loader and index.
//!
//! Invariant: a [`StaticFeed`] is only ever built from a zip that has every required file, at
//! least one trip, and a feed end date that is not before the `today` it was loaded with. Within
//! a trip, [`StopTime`]s are sorted by `stop_sequence`; times are seconds since "noon minus 12
//! hours" on the service day and may exceed 86 400. Tracker stop codes resolve through
//! `stops.stop_code`, never `stop_id`. Feed content never causes a panic: every malformed value
//! is a [`StaticError`] naming the file and line.
//!
//! Stop times count from "noon minus 12 hours" in the agency's time zone (`agency.txt`), as the
//! GTFS reference defines them, not in a stop's own `stop_timezone`. The feed must name one known
//! IANA zone for its agency; if `agency.txt` lists several agencies, the first one's zone is used.
//!
//! Untimed stops (rows with neither an arrival nor a departure time, such as flag stops) stay in
//! `Trip::stop_times` with `None` times, so every stop of a trip can be matched by code; a trip
//! with no timed stop at all is still a valid trip.
//!
//! `shapes.txt` and the other files this service does not use are never extracted.

use std::collections::HashMap;
use std::fmt;
use std::io::{Cursor, Read};
use std::ops::Range;

use jiff::civil::{Date, Weekday};

/// Upper bound on the size of any one extracted file, so a zip bomb cannot exhaust memory.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Why a static feed was rejected.
#[derive(Debug)]
pub enum StaticError {
    /// The bytes are not a readable zip archive.
    Zip(zip::result::ZipError),
    /// A required file is absent from the archive.
    MissingFile(&'static str),
    /// A file could not be decompressed.
    Read {
        /// The file inside the archive.
        file: &'static str,
        /// The I/O failure.
        source: std::io::Error,
    },
    /// A file expands to more than the extraction limit.
    FileTooLarge {
        /// The file inside the archive.
        file: &'static str,
        /// The limit in bytes.
        limit: u64,
    },
    /// A required column is absent from a file's header.
    MissingColumn {
        /// The file inside the archive.
        file: &'static str,
        /// The column name.
        column: &'static str,
    },
    /// A row could not be read or holds an invalid value.
    Csv {
        /// The file inside the archive.
        file: &'static str,
        /// The 1-based line number, or 0 if unknown.
        line: u64,
        /// What is wrong with the row.
        message: String,
    },
    /// The feed contains no trips.
    NoTrips,
    /// `agency.txt` lists no agency.
    NoAgency,
    /// The agency's `agency_timezone` is not a known IANA zone.
    UnknownAgencyTimezone {
        /// The zone name as given.
        zone: String,
    },
    /// The feed states no end date, in `feed_info.txt` or `calendar.txt`.
    NoEndDate,
    /// The feed's end date is before the day it was loaded.
    Expired {
        /// The last day the feed covers.
        feed_end_date: Date,
        /// The day it was loaded.
        today: Date,
    },
}

impl fmt::Display for StaticError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Zip(source) => write!(f, "static feed is not a valid zip: {source}"),
            Self::MissingFile(file) => write!(f, "static feed is missing {file}"),
            Self::Read { file, source } => write!(f, "cannot read {file}: {source}"),
            Self::FileTooLarge { file, limit } => {
                write!(f, "{file} is larger than the {limit} byte limit")
            }
            Self::MissingColumn { file, column } => {
                write!(f, "{file} has no {column} column")
            }
            Self::Csv {
                file,
                line,
                message,
            } => write!(f, "{file} line {line}: {message}"),
            Self::NoTrips => f.write_str("static feed has no trips"),
            Self::NoAgency => f.write_str("agency.txt lists no agency"),
            Self::UnknownAgencyTimezone { zone } => {
                write!(
                    f,
                    "agency.txt agency_timezone {zone:?} is not a known time zone"
                )
            }
            Self::NoEndDate => f.write_str("static feed states no end date"),
            Self::Expired {
                feed_end_date,
                today,
            } => write!(f, "static feed ended on {feed_end_date}, today is {today}"),
        }
    }
}

impl std::error::Error for StaticError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Zip(source) => Some(source),
            Self::Read { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// One scheduled call of a trip at a stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopTime {
    /// GTFS `stop_id` of the stop.
    pub stop_id: String,
    /// Position of the call within the trip.
    pub stop_sequence: u32,
    /// Arrival, in seconds since "noon minus 12 hours" on the service day; `None` for an untimed
    /// stop (for example a flag stop).
    pub arrival_secs: Option<u32>,
    /// Departure, in seconds since "noon minus 12 hours" on the service day; `None` for an
    /// untimed stop.
    pub departure_secs: Option<u32>,
}

/// A scheduled trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trip {
    /// GTFS `trip_id`.
    pub trip_id: String,
    /// GTFS `route_id`.
    pub route_id: String,
    /// GTFS `service_id`.
    pub service_id: String,
    /// GTFS `trip_short_name`: the train number the tracker reports.
    pub short_name: String,
    /// Every stop of the trip, sorted by `stop_sequence`. Untimed stops (no arrival and no
    /// departure in the feed) are kept with `None` times so a tracker stop can still be matched
    /// to them; a row with only one time uses it for both.
    pub stop_times: Vec<StopTime>,
}

#[derive(Debug)]
struct CalendarRow {
    start: Date,
    end: Date,
    /// Indexed Monday = 0 through Sunday = 6.
    days: [bool; 7],
}

/// A loaded, validated static GTFS feed.
#[derive(Debug)]
pub struct StaticFeed {
    /// Sorted by `short_name` so each name owns a contiguous range.
    trips: Vec<Trip>,
    by_short_name: HashMap<String, Range<usize>>,
    calendar: HashMap<String, CalendarRow>,
    /// `true` adds the service on that date, `false` removes it.
    exceptions: HashMap<String, HashMap<Date, bool>>,
    stop_by_code: HashMap<String, String>,
    stop_zone: HashMap<String, String>,
    agency_zone: String,
    end_date: Date,
}

impl StaticFeed {
    /// Loads and validates a static GTFS zip.
    ///
    /// `trips.txt`, `stop_times.txt`, `stops.txt`, `calendar.txt` and `agency.txt` are required;
    /// `calendar_dates.txt` and `feed_info.txt` are optional. The feed's end date is
    /// `feed_end_date` from `feed_info.txt`, or the latest `end_date` in `calendar.txt` if that is
    /// absent. Every `stop_times.txt` row of a known trip is kept, untimed rows with `None`
    /// times.
    ///
    /// # Errors
    ///
    /// Returns a [`StaticError`] if the bytes are not a zip, a required file or column is
    /// missing, a file exceeds the extraction limit, a row is malformed, the feed has no trips,
    /// no agency, an agency time zone that is not a known IANA zone, or no end date, or the end
    /// date is before `today`.
    pub fn from_zip(bytes: &[u8], today: Date) -> Result<Self, StaticError> {
        Self::from_zip_with_limit(bytes, today, MAX_FILE_BYTES)
    }

    fn from_zip_with_limit(bytes: &[u8], today: Date, limit: u64) -> Result<Self, StaticError> {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(StaticError::Zip)?;
        let mut extract = |name: &'static str| read_entry(&mut archive, name, limit);

        let trips_csv = extract("trips.txt")?.ok_or(StaticError::MissingFile("trips.txt"))?;
        let stop_times_csv =
            extract("stop_times.txt")?.ok_or(StaticError::MissingFile("stop_times.txt"))?;
        let stops_csv = extract("stops.txt")?.ok_or(StaticError::MissingFile("stops.txt"))?;
        let calendar_csv =
            extract("calendar.txt")?.ok_or(StaticError::MissingFile("calendar.txt"))?;
        let agency_csv = extract("agency.txt")?.ok_or(StaticError::MissingFile("agency.txt"))?;
        let dates_csv = extract("calendar_dates.txt")?;
        let info_csv = extract("feed_info.txt")?;

        let mut trips = parse_trips(&trips_csv)?;
        if trips.is_empty() {
            return Err(StaticError::NoTrips);
        }
        attach_stop_times(&mut trips, &stop_times_csv)?;
        let (stop_by_code, stop_zone) = parse_stops(&stops_csv)?;
        let calendar = parse_calendar(&calendar_csv)?;
        let agency_zone = parse_agency_zone(&agency_csv)?;
        let exceptions = match dates_csv {
            Some(csv) => parse_calendar_dates(&csv)?,
            None => HashMap::new(),
        };
        let info_end = match info_csv {
            Some(csv) => parse_feed_end(&csv)?,
            None => None,
        };
        let end_date = info_end
            .or_else(|| calendar.values().map(|row| row.end).max())
            .ok_or(StaticError::NoEndDate)?;
        if today > end_date {
            return Err(StaticError::Expired {
                feed_end_date: end_date,
                today,
            });
        }

        trips.sort_by(|a, b| a.short_name.cmp(&b.short_name));
        let mut by_short_name: HashMap<String, Range<usize>> = HashMap::new();
        for (i, trip) in trips.iter().enumerate() {
            by_short_name
                .entry(trip.short_name.clone())
                .and_modify(|range| range.end = i + 1)
                .or_insert(i..i + 1);
        }
        Ok(Self {
            trips,
            by_short_name,
            calendar,
            exceptions,
            stop_by_code,
            stop_zone,
            agency_zone,
            end_date,
        })
    }

    /// All trips whose `trip_short_name` is `n`; empty if there are none.
    #[must_use]
    pub fn trips_by_short_name(&self, n: &str) -> &[Trip] {
        self.by_short_name
            .get(n)
            .and_then(|range| self.trips.get(range.clone()))
            .unwrap_or(&[])
    }

    /// The number of trips in the feed.
    #[must_use]
    pub fn trip_count(&self) -> usize {
        self.trips.len()
    }

    /// Whether `service_id` runs on `date`.
    ///
    /// The weekly pattern in `calendar.txt` applies within its date range; `calendar_dates.txt`
    /// then overrides it (type 1 adds the service, type 2 removes it). A service that appears
    /// only in `calendar_dates.txt` runs exactly on its added dates.
    #[must_use]
    pub fn service_active(&self, service_id: &str, date: Date) -> bool {
        if let Some(&added) = self.exceptions.get(service_id).and_then(|m| m.get(&date)) {
            return added;
        }
        self.calendar.get(service_id).is_some_and(|row| {
            row.start <= date
                && date <= row.end
                && row
                    .days
                    .get(weekday_index(date.weekday()))
                    .copied()
                    .unwrap_or(false)
        })
    }

    /// The `stop_id` of the stop whose `stop_code` is `code`.
    #[must_use]
    pub fn stop_id_for_code(&self, code: &str) -> Option<&str> {
        self.stop_by_code.get(code).map(String::as_str)
    }

    /// The IANA time zone of `stop_id`. Stop times are not read in it: see
    /// [`StaticFeed::agency_timezone`].
    #[must_use]
    pub fn stop_timezone(&self, stop_id: &str) -> Option<&str> {
        self.stop_zone.get(stop_id).map(String::as_str)
    }

    /// The agency's IANA time zone, the one every stop time counts in. Always a known zone.
    #[must_use]
    pub fn agency_timezone(&self) -> &str {
        &self.agency_zone
    }

    /// The last day the feed covers.
    #[must_use]
    pub fn feed_end_date(&self) -> Date {
        self.end_date
    }
}

fn weekday_index(day: Weekday) -> usize {
    match day {
        Weekday::Monday => 0,
        Weekday::Tuesday => 1,
        Weekday::Wednesday => 2,
        Weekday::Thursday => 3,
        Weekday::Friday => 4,
        Weekday::Saturday => 5,
        Weekday::Sunday => 6,
    }
}

/// Extracts one file, or `None` if the archive does not contain it.
fn read_entry(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    name: &'static str,
    limit: u64,
) -> Result<Option<Vec<u8>>, StaticError> {
    let entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(source) => return Err(StaticError::Zip(source)),
    };
    let mut out = Vec::new();
    // Read one byte past the limit so an oversize file is detected without trusting the header.
    entry
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|source| StaticError::Read { file: name, source })?;
    if u64::try_from(out.len()).map_or(true, |len| len > limit) {
        return Err(StaticError::FileTooLarge { file: name, limit });
    }
    Ok(Some(out))
}

/// One CSV row with columns addressed by position in the `required` and `optional` lists.
struct Row<'a> {
    record: &'a csv::StringRecord,
    required: &'a [usize],
    optional: &'a [Option<usize>],
}

impl Row<'_> {
    /// The `i`-th required column, trimmed.
    fn req(&self, i: usize) -> &str {
        self.required
            .get(i)
            .and_then(|&col| self.record.get(col))
            .unwrap_or("")
            .trim()
    }

    /// The `i`-th optional column, trimmed; `None` if the column is absent or the cell empty.
    fn opt(&self, i: usize) -> Option<&str> {
        self.optional
            .get(i)
            .copied()
            .flatten()
            .and_then(|col| self.record.get(col))
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

/// Reads every row of a CSV file, handing each to `row`; an `Err(message)` from `row` is reported
/// with the file and line.
fn read_table(
    file: &'static str,
    bytes: &[u8],
    required: &[&'static str],
    optional: &[&str],
    mut row: impl FnMut(&Row<'_>) -> Result<(), String>,
) -> Result<(), StaticError> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(false)
        .from_reader(bytes);
    let csv_error = |e: &csv::Error| StaticError::Csv {
        file,
        line: e.position().map_or(0, csv::Position::line),
        message: e.to_string(),
    };
    let headers = reader.headers().map_err(|e| csv_error(&e))?.clone();
    let find = |name: &str| headers.iter().position(|h| h.trim() == name);
    let mut required_idx = Vec::with_capacity(required.len());
    for &column in required {
        required_idx.push(find(column).ok_or(StaticError::MissingColumn { file, column })?);
    }
    let optional_idx: Vec<Option<usize>> = optional.iter().map(|&name| find(name)).collect();

    let mut record = csv::StringRecord::new();
    loop {
        match reader.read_record(&mut record) {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(e) => return Err(csv_error(&e)),
        }
        let view = Row {
            record: &record,
            required: &required_idx,
            optional: &optional_idx,
        };
        row(&view).map_err(|message| StaticError::Csv {
            file,
            line: record.position().map_or(0, csv::Position::line),
            message,
        })?;
    }
}

fn parse_date(value: &str) -> Result<Date, String> {
    let bad = || format!("invalid date {value:?}, expected YYYYMMDD");
    if value.len() != 8 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let year: i16 = value
        .get(0..4)
        .and_then(|s| s.parse().ok())
        .ok_or_else(bad)?;
    let month: i8 = value
        .get(4..6)
        .and_then(|s| s.parse().ok())
        .ok_or_else(bad)?;
    let day: i8 = value
        .get(6..8)
        .and_then(|s| s.parse().ok())
        .ok_or_else(bad)?;
    Date::new(year, month, day).map_err(|_| bad())
}

/// Parses `H:MM:SS` (hours may exceed 23) into seconds.
fn parse_time(value: &str) -> Result<u32, String> {
    let bad = || format!("invalid time {value:?}, expected HH:MM:SS");
    let mut parts = value.split(':');
    let (Some(h), Some(m), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad());
    };
    let number = |s: &str| -> Result<u32, String> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        s.parse().map_err(|_| bad())
    };
    let (h, m, s) = (number(h)?, number(m)?, number(s)?);
    if m >= 60 || s >= 60 {
        return Err(bad());
    }
    h.checked_mul(3600)
        .and_then(|v| v.checked_add(m * 60 + s))
        .ok_or_else(bad)
}

fn parse_trips(csv: &[u8]) -> Result<Vec<Trip>, StaticError> {
    let mut trips = Vec::new();
    read_table(
        "trips.txt",
        csv,
        &["trip_id", "route_id", "service_id"],
        &["trip_short_name"],
        |row| {
            if row.req(0).is_empty() {
                return Err("empty trip_id".to_owned());
            }
            trips.push(Trip {
                trip_id: row.req(0).to_owned(),
                route_id: row.req(1).to_owned(),
                service_id: row.req(2).to_owned(),
                short_name: row.opt(0).unwrap_or_default().to_owned(),
                stop_times: Vec::new(),
            });
            Ok(())
        },
    )?;
    Ok(trips)
}

fn attach_stop_times(trips: &mut [Trip], csv: &[u8]) -> Result<(), StaticError> {
    let index: HashMap<String, usize> = trips
        .iter()
        .enumerate()
        .rev()
        .map(|(i, trip)| (trip.trip_id.clone(), i))
        .collect();
    read_table(
        "stop_times.txt",
        csv,
        &["trip_id", "stop_id", "stop_sequence"],
        &["arrival_time", "departure_time"],
        |row| {
            let sequence: u32 = row
                .req(2)
                .parse()
                .map_err(|_| format!("invalid stop_sequence {:?}", row.req(2)))?;
            let arrival = row.opt(0).map(parse_time).transpose()?;
            let departure = row.opt(1).map(parse_time).transpose()?;
            // GTFS allows one of the two to be omitted; with neither the stop is untimed.
            let (arrival_secs, departure_secs) = match (arrival, departure) {
                (None, t) | (t, None) => (t, t),
                (a, d) => (a, d),
            };
            if let Some(trip) = index.get(row.req(0)).and_then(|&i| trips.get_mut(i)) {
                trip.stop_times.push(StopTime {
                    stop_id: row.req(1).to_owned(),
                    stop_sequence: sequence,
                    arrival_secs,
                    departure_secs,
                });
            }
            Ok(())
        },
    )?;
    for trip in trips.iter_mut() {
        trip.stop_times.sort_by_key(|st| st.stop_sequence);
    }
    Ok(())
}

type StopMaps = (HashMap<String, String>, HashMap<String, String>);

fn parse_stops(csv: &[u8]) -> Result<StopMaps, StaticError> {
    let mut by_code = HashMap::new();
    let mut zones = HashMap::new();
    read_table(
        "stops.txt",
        csv,
        &["stop_id"],
        &["stop_code", "stop_timezone"],
        |row| {
            let id = row.req(0);
            if id.is_empty() {
                return Err("empty stop_id".to_owned());
            }
            if let Some(code) = row.opt(0) {
                by_code.insert(code.to_owned(), id.to_owned());
            }
            if let Some(zone) = row.opt(1) {
                zones.insert(id.to_owned(), zone.to_owned());
            }
            Ok(())
        },
    )?;
    Ok((by_code, zones))
}

fn parse_calendar(csv: &[u8]) -> Result<HashMap<String, CalendarRow>, StaticError> {
    const DAYS: [&str; 7] = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    let mut calendar = HashMap::new();
    let mut required = vec!["service_id", "start_date", "end_date"];
    required.extend(DAYS);
    read_table("calendar.txt", csv, &required, &[], |row| {
        let mut days = [false; 7];
        for (i, flag) in days.iter_mut().enumerate() {
            *flag = match row.req(3 + i) {
                "1" => true,
                "0" => false,
                other => return Err(format!("invalid {} flag {other:?}", DAYS[i])),
            };
        }
        calendar.insert(
            row.req(0).to_owned(),
            CalendarRow {
                start: parse_date(row.req(1))?,
                end: parse_date(row.req(2))?,
                days,
            },
        );
        Ok(())
    })?;
    Ok(calendar)
}

fn parse_calendar_dates(csv: &[u8]) -> Result<HashMap<String, HashMap<Date, bool>>, StaticError> {
    let mut exceptions: HashMap<String, HashMap<Date, bool>> = HashMap::new();
    read_table(
        "calendar_dates.txt",
        csv,
        &["service_id", "date", "exception_type"],
        &[],
        |row| {
            let added = match row.req(2) {
                "1" => true,
                "2" => false,
                other => return Err(format!("invalid exception_type {other:?}")),
            };
            let date = parse_date(row.req(1))?;
            exceptions
                .entry(row.req(0).to_owned())
                .or_default()
                .insert(date, added);
            Ok(())
        },
    )?;
    Ok(exceptions)
}

/// The first agency's `agency_timezone`, checked against the IANA database.
fn parse_agency_zone(csv: &[u8]) -> Result<String, StaticError> {
    let mut zone: Option<String> = None;
    read_table("agency.txt", csv, &["agency_timezone"], &[], |row| {
        if zone.is_none() {
            let value = row.req(0);
            if value.is_empty() {
                return Err("empty agency_timezone".to_owned());
            }
            zone = Some(value.to_owned());
        }
        Ok(())
    })?;
    let zone = zone.ok_or(StaticError::NoAgency)?;
    if jiff::tz::TimeZone::get(&zone).is_err() {
        return Err(StaticError::UnknownAgencyTimezone { zone });
    }
    Ok(zone)
}

fn parse_feed_end(csv: &[u8]) -> Result<Option<Date>, StaticError> {
    let mut end = None;
    read_table("feed_info.txt", csv, &[], &["feed_end_date"], |row| {
        if let Some(value) = row.opt(0) {
            end = Some(parse_date(value)?);
        }
        Ok(())
    })?;
    Ok(end)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use jiff::civil::date;

    use super::*;

    const TRIPS: &str =
        "route_id,service_id,trip_id,trip_short_name\nR1,S1,T1,10\nR1,S1,T2,10\nR1,S2,T3,20\n";
    const STOP_TIMES: &str = "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
        T1,08:00:00,08:05:00,B,2\nT1,07:00:00,07:00:00,A,1\nT1,25:10:00,25:10:00,C,3\n\
        T3,09:00:00,09:00:00,A,1\n";
    const STOPS: &str = "stop_id,stop_code,stop_name,stop_timezone\n\
        A,AAA,Alpha,America/Toronto\nB,BBB,Beta,America/Winnipeg\n";
    const CALENDAR: &str = "service_id,start_date,end_date,monday,tuesday,wednesday,thursday,friday,saturday,sunday\n\
        S1,20260101,20261231,1,0,1,0,0,0,0\n";
    const AGENCY: &str =
        "agency_name,agency_url,agency_timezone\nVIA Rail,https://example.com,America/Toronto\n";

    fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, body) in files {
            writer.start_file(*name, options).unwrap();
            writer.write_all(body.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn base<'a>() -> Vec<(&'a str, &'a str)> {
        vec![
            ("trips.txt", TRIPS),
            ("stop_times.txt", STOP_TIMES),
            ("stops.txt", STOPS),
            ("calendar.txt", CALENDAR),
            ("agency.txt", AGENCY),
        ]
    }

    fn load(files: &[(&str, &str)]) -> Result<StaticFeed, StaticError> {
        StaticFeed::from_zip(&zip_of(files), date(2026, 6, 1))
    }

    fn with<'a>(name: &'a str, body: &'a str) -> Vec<(&'a str, &'a str)> {
        let mut files: Vec<_> = base().into_iter().filter(|(n, _)| *n != name).collect();
        files.push((name, body));
        files
    }

    #[test]
    fn synthetic_feed_indexes() {
        let feed = load(&base()).unwrap();
        assert_eq!(feed.trip_count(), 3);
        assert_eq!(feed.trips_by_short_name("10").len(), 2);
        assert_eq!(feed.trips_by_short_name("20").len(), 1);
        assert!(feed.trips_by_short_name("nope").is_empty());
        assert_eq!(feed.stop_id_for_code("AAA"), Some("A"));
        assert_eq!(feed.stop_id_for_code("A"), None, "codes are not stop ids");
        assert_eq!(feed.stop_timezone("B"), Some("America/Winnipeg"));
        // No feed_info.txt: the end date is the calendar's.
        assert_eq!(feed.feed_end_date(), date(2026, 12, 31));
    }

    #[test]
    fn stop_times_sorted_by_sequence_and_past_24h() {
        let feed = load(&base()).unwrap();
        let t1 = feed
            .trips_by_short_name("10")
            .iter()
            .find(|t| t.trip_id == "T1")
            .unwrap();
        let seqs: Vec<u32> = t1.stop_times.iter().map(|s| s.stop_sequence).collect();
        assert_eq!(seqs, [1, 2, 3]);
        let last = t1.stop_times.last().unwrap();
        assert_eq!(last.stop_id, "C");
        assert_eq!(last.arrival_secs, Some(25 * 3600 + 10 * 60));
        assert_eq!(t1.stop_times[1].departure_secs, Some(8 * 3600 + 300));
    }

    #[test]
    fn untimed_rows_kept_and_single_time_fills_both() {
        let stop_times = "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
            T1,07:00:00,,A,1\nT1,,,B,2\nT1,,09:00:00,C,3\n";
        let feed = load(&with("stop_times.txt", stop_times)).unwrap();
        let times = &feed.trips_by_short_name("10")[0].stop_times;
        assert_eq!(times.len(), 3);
        assert_eq!(times[0].arrival_secs, Some(7 * 3600));
        assert_eq!(times[0].departure_secs, Some(7 * 3600));
        assert_eq!(
            (times[1].stop_id.as_str(), times[1].arrival_secs),
            ("B", None)
        );
        assert_eq!(times[1].departure_secs, None);
        assert_eq!(times[2].arrival_secs, Some(9 * 3600));
        assert_eq!(times[2].departure_secs, Some(9 * 3600));
    }

    #[test]
    fn weekday_flags_and_range_respected() {
        let feed = load(&base()).unwrap();
        // 2026-06-01 is a Monday, 06-02 a Tuesday, 06-03 a Wednesday.
        assert!(feed.service_active("S1", date(2026, 6, 1)));
        assert!(!feed.service_active("S1", date(2026, 6, 2)));
        assert!(feed.service_active("S1", date(2026, 6, 3)));
        assert!(
            !feed.service_active("S1", date(2025, 12, 29)),
            "before start"
        );
        assert!(!feed.service_active("S1", date(2027, 1, 4)), "after end");
        assert!(!feed.service_active("UNKNOWN", date(2026, 6, 1)));
    }

    #[test]
    fn exceptions_add_and_remove() {
        let dates =
            "service_id,date,exception_type\nS1,20260601,2\nS1,20260602,1\nONLY,20260605,1\n";
        let mut files = base();
        files.push(("calendar_dates.txt", dates));
        let feed = load(&files).unwrap();
        assert!(
            !feed.service_active("S1", date(2026, 6, 1)),
            "type 2 removes"
        );
        assert!(feed.service_active("S1", date(2026, 6, 2)), "type 1 adds");
        assert!(feed.service_active("ONLY", date(2026, 6, 5)));
        assert!(!feed.service_active("ONLY", date(2026, 6, 6)));
    }

    #[test]
    fn bom_on_first_header_is_stripped() {
        let trips = format!("\u{feff}{TRIPS}");
        let feed = load(&with("trips.txt", &trips)).unwrap();
        assert_eq!(feed.trip_count(), 3);
    }

    #[test]
    fn feed_info_end_date_wins_over_calendar() {
        let info = "feed_publisher_name,feed_end_date\nX,20270303\n";
        let mut files = base();
        files.push(("feed_info.txt", info));
        assert_eq!(load(&files).unwrap().feed_end_date(), date(2027, 3, 3));
    }

    #[test]
    fn expired_by_calendar_fallback() {
        let err = StaticFeed::from_zip(&zip_of(&base()), date(2027, 1, 1)).unwrap_err();
        assert!(matches!(
            err,
            StaticError::Expired { feed_end_date, today }
                if feed_end_date == date(2026, 12, 31) && today == date(2027, 1, 1)
        ));
        // The end date itself is still valid.
        assert!(StaticFeed::from_zip(&zip_of(&base()), date(2026, 12, 31)).is_ok());
    }

    #[test]
    fn missing_required_files_rejected() {
        for name in [
            "trips.txt",
            "stop_times.txt",
            "stops.txt",
            "calendar.txt",
            "agency.txt",
        ] {
            let files: Vec<_> = base().into_iter().filter(|(n, _)| *n != name).collect();
            let err = load(&files).unwrap_err();
            assert!(
                matches!(&err, StaticError::MissingFile(f) if *f == name),
                "{name}: {err}"
            );
        }
    }

    #[test]
    fn agency_timezone_is_read() {
        let feed = load(&base()).unwrap();
        assert_eq!(feed.agency_timezone(), "America/Toronto");
        let halifax =
            "agency_name,agency_url,agency_timezone\nA,https://example.com,America/Halifax\n";
        let feed = load(&with("agency.txt", halifax)).unwrap();
        assert_eq!(feed.agency_timezone(), "America/Halifax");
    }

    #[test]
    fn first_agency_wins() {
        let two = "agency_id,agency_name,agency_url,agency_timezone\n\
            A1,One,https://example.com,America/Winnipeg\nA2,Two,https://example.com,America/Toronto\n";
        let feed = load(&with("agency.txt", two)).unwrap();
        assert_eq!(feed.agency_timezone(), "America/Winnipeg");
    }

    #[test]
    fn unusable_agency_rejected() {
        let err = load(&with(
            "agency.txt",
            "agency_name,agency_url,agency_timezone\n",
        ))
        .unwrap_err();
        assert!(matches!(err, StaticError::NoAgency), "{err}");
        assert!(err.to_string().contains("agency.txt"), "{err}");

        let err = load(&with(
            "agency.txt",
            "agency_name,agency_url\nA,https://example.com\n",
        ))
        .unwrap_err();
        assert!(
            matches!(
                err,
                StaticError::MissingColumn {
                    file: "agency.txt",
                    column: "agency_timezone"
                }
            ),
            "{err}"
        );

        let empty = "agency_name,agency_url,agency_timezone\nA,https://example.com,\n";
        let err = load(&with("agency.txt", empty)).unwrap_err();
        assert!(
            matches!(
                &err,
                StaticError::Csv {
                    file: "agency.txt",
                    line: 2,
                    ..
                }
            ),
            "{err}"
        );
        assert!(err.to_string().contains("agency_timezone"), "{err}");

        let unknown =
            "agency_name,agency_url,agency_timezone\nA,https://example.com,Mars/Olympus\n";
        let err = load(&with("agency.txt", unknown)).unwrap_err();
        assert!(
            matches!(&err, StaticError::UnknownAgencyTimezone { zone } if zone == "Mars/Olympus"),
            "{err}"
        );
        let message = err.to_string();
        assert!(
            message.contains("agency.txt") && message.contains("agency_timezone"),
            "{message}"
        );
    }

    #[test]
    fn header_only_trips_rejected() {
        let err = load(&with(
            "trips.txt",
            "route_id,service_id,trip_id,trip_short_name\n",
        ))
        .unwrap_err();
        assert!(matches!(err, StaticError::NoTrips), "{err}");
    }

    #[test]
    fn missing_column_rejected() {
        let err = load(&with("trips.txt", "route_id,trip_id\nR,T\n")).unwrap_err();
        assert!(
            matches!(
                err,
                StaticError::MissingColumn {
                    file: "trips.txt",
                    column: "service_id"
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn malformed_rows_report_file_and_line() {
        let short_row = "trip_id,arrival_time,departure_time,stop_id,stop_sequence\nT1,07:00:00\n";
        let err = load(&with("stop_times.txt", short_row)).unwrap_err();
        assert!(
            matches!(
                &err,
                StaticError::Csv {
                    file: "stop_times.txt",
                    line: 2,
                    ..
                }
            ),
            "{err}"
        );

        let bad_time = "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
            T1,07:00:00,07:00:00,A,1\nT1,7am,7am,B,2\n";
        let err = load(&with("stop_times.txt", bad_time)).unwrap_err();
        assert!(
            matches!(
                &err,
                StaticError::Csv {
                    file: "stop_times.txt",
                    line: 3,
                    ..
                }
            ),
            "{err}"
        );
        assert!(err.to_string().contains("stop_times.txt line 3"));

        let bad_date = CALENDAR.replace("20260101", "2026-01-01");
        let err = load(&with("calendar.txt", &bad_date)).unwrap_err();
        assert!(
            matches!(
                &err,
                StaticError::Csv {
                    file: "calendar.txt",
                    line: 2,
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn not_a_zip_rejected() {
        let err = StaticFeed::from_zip(b"definitely not a zip", date(2026, 6, 1)).unwrap_err();
        assert!(matches!(err, StaticError::Zip(_)), "{err}");
    }

    #[test]
    fn oversize_file_rejected() {
        let zip = zip_of(&base());
        let err = StaticFeed::from_zip_with_limit(&zip, date(2026, 6, 1), 40).unwrap_err();
        assert!(
            matches!(err, StaticError::FileTooLarge { limit: 40, .. }),
            "{err}"
        );
    }

    #[test]
    fn zip_bomb_stops_at_the_cap() {
        // 70 MiB of zeros compresses to a few tens of KiB but must not be read in full.
        let bomb = "0".repeat(70 * 1024 * 1024);
        let zip = zip_of(&[("trips.txt", &bomb)]);
        assert!(zip.len() < 1024 * 1024);
        let err = StaticFeed::from_zip(&zip, date(2026, 6, 1)).unwrap_err();
        assert!(
            matches!(
                err,
                StaticError::FileTooLarge {
                    file: "trips.txt",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn time_parser() {
        assert_eq!(parse_time("25:10:00"), Ok(90_600));
        assert_eq!(parse_time("7:05:09"), Ok(25_509));
        assert!(parse_time("07:60:00").is_err());
        assert!(parse_time("07:00").is_err());
        assert!(parse_time("07:00:00:00").is_err());
        assert!(parse_time("-1:00:00").is_err());
        assert!(parse_time("99999999999:00:00").is_err());
    }
}
