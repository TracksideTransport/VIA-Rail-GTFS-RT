//! Golden outputs: the three encoded feeds built from the committed fixtures, byte for byte.
//!
//! `now` is the latest `poll` in the tracker snapshot (as in `build_fixture.rs`), so the bytes do
//! not depend on the clock. The parameters are the service's defaults (`VIA_STALE_SECS=600`,
//! `VIA_DRIFT_SECS=600`); `build_fixture.rs` uses a 5-minute drift threshold to pin its counters,
//! but drift only changes a counter, never the encoded feeds. The goldens in `tests/golden/` are
//! also the input of the GTFS-Realtime validator workflow (`validate-feeds.yml`).
//!
//! When a deliberate change alters the output, regenerate them and review the diff:
//!
//! ```text
//! UPDATE_GOLDEN=1 cargo test --test golden
//! ```

use std::path::PathBuf;

use jiff::{SignedDuration, Timestamp, civil::date};
use prost::Message;
use via_rail_gtfs_rt::build::{BuildParams, FeedBundle, build_bundle};
use via_rail_gtfs_rt::gtfs_rt::{FeedMessage, feed_header};
use via_rail_gtfs_rt::static_feed::StaticFeed;
use via_rail_gtfs_rt::tracker::parse_tracker;

const TRACKER: &[u8] = include_bytes!("fixtures/allData.json");
const ZIP: &[u8] = include_bytes!("fixtures/viarail.zip");

fn build() -> (FeedBundle, Timestamp) {
    let feed = StaticFeed::from_zip(ZIP, date(2026, 11, 24)).unwrap();
    let snap = parse_tracker(TRACKER).unwrap();
    let now = snap.trains.iter().filter_map(|t| t.poll).max().unwrap();
    let params = BuildParams {
        now,
        stale_after: SignedDuration::from_secs(600),
        drift_threshold: SignedDuration::from_secs(600),
    };
    (build_bundle(&feed, &snap, &params).0, now)
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

fn summary(bytes: &[u8]) -> String {
    match FeedMessage::decode(bytes) {
        Ok(m) => format!(
            "{} entities, timestamp {:?}",
            m.entity.len(),
            m.header.timestamp
        ),
        Err(e) => format!("undecodable ({e})"),
    }
}

/// A message for a golden that differs from the fresh output.
fn mismatch(name: &str, golden: &[u8], fresh: &[u8]) -> String {
    let offset = golden
        .iter()
        .zip(fresh)
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| golden.len().min(fresh.len()));
    format!(
        "tests/golden/{name} differs from the fresh build: first differing byte at offset {offset}; \
         golden {} bytes ({}), fresh {} bytes ({}). If the change is intended, run \
         `UPDATE_GOLDEN=1 cargo test --test golden` and review the diff.",
        golden.len(),
        summary(golden),
        fresh.len(),
        summary(fresh),
    )
}

#[test]
fn golden_bundle_matches() {
    let (bundle, now) = build();
    let files = [
        ("trip-updates.pb", &bundle.trip_updates),
        ("vehicle-positions.pb", &bundle.vehicle_positions),
        ("alerts.pb", &bundle.alerts),
    ];

    // Determinism: a second build yields the same bytes.
    assert_eq!(build().0, bundle, "building twice gave different bytes");

    let update = std::env::var_os("UPDATE_GOLDEN").is_some_and(|v| v == "1");
    if update {
        for (name, fresh) in files {
            std::fs::write(golden_path(name), fresh).unwrap();
        }
    }

    for (name, fresh) in files {
        let path = golden_path(name);
        let golden = std::fs::read(&path).unwrap_or_else(|e| {
            panic!(
                "tests/golden/{name} cannot be read ({e}); generate it with \
                 `UPDATE_GOLDEN=1 cargo test --test golden`"
            )
        });
        assert!(golden == *fresh, "{}", mismatch(name, &golden, fresh));

        let message = FeedMessage::decode(golden.as_slice()).unwrap();
        assert_eq!(message.header.gtfs_realtime_version, "2.0", "{name}");
        assert_eq!(
            message.header.incrementality,
            Some(feed_header::Incrementality::FullDataset as i32),
            "{name}"
        );
        assert_eq!(
            message.header.timestamp,
            Some(u64::try_from(now.as_second()).unwrap()),
            "{name}"
        );
    }
}
