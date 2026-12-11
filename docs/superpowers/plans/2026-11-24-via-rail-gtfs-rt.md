# VIA Rail GTFS-RT Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A production Rust service that turns VIA Rail's tracker JSON and static GTFS into live GTFS-Realtime TripUpdates, VehiclePositions and Alerts, served over HTTP from immutable generations.

**Architecture:** Poll `allData.json`, match each train to a static trip, build three protobuf feeds, write a complete generation to disk, promote it atomically, and serve it with axum. A separate loop refreshes `viarail.zip`. The service shell (store, HTTP, config, release tooling) is ported from our own `sohampatwardhan/Amtrak-GTFS-RT`; the converter is new.

**Tech Stack:** Rust (stable), tokio, axum, reqwest (rustls), serde/serde_json, jiff, prost with a GTFS-RT bindings crate, zip + csv, tracing. Builder confirms exact crate versions with `cargo search` / Context7 and runs `dependency-security-audit` before locking.

**Spec:** `docs/superpowers/specs/2026-11-24-via-rail-gtfs-rt-design.md`

## Global Constraints

- `#![forbid(unsafe_code)]` in the crate root; static musl binary; non-root container; read-only root filesystem with `/data` volume.
- Do not read, copy, or depend on `catenarytransit/via-rail-gtfsrt` (unlicensed).
- Tracker source: `https://tsimobile.viarail.ca/data/allData.json`. Static source: `https://www.viarail.ca/sites/all/files/gtfs/viarail.zip`. Static GTFS is OGL Canada v2.0; attribution in README, image labels, and an `X-Data-Attribution` header on every feed response.
- One `allData.json` request per cycle; conditional requests (`If-None-Match`/`If-Modified-Since`) for the zip; generic `User-Agent` with no personal details; exponential backoff on failure.
- Service date is the train's `instance` field, never parsed from the map key. Tracker `code` maps to `stops.stop_code`, never `stop_id`.
- Endpoints: `/readyz` (200 only while current generation < 300 s old), `/v1/generations/{id}/{static.zip,trip-updates.pb,vehicle-positions.pb,alerts.pb}`, `/v1/current/{same files}` with `X-Generation-Id`.
- Defaults: poll 30 s, stale-train limit 600 s, readiness age 300 s. All configurable via `VIA_*` env vars.
- A fetch/parse failure keeps the previous generation current. A poll with zero trains after a prior poll with many (previous count >= 10) is a failed poll.
- Unmatched or ambiguous trains are skipped and counted, never guessed.

## Review Focus

1. Tracker records with `null` lat/lng, missing `diff`/`diffMin`, missing `arrival` (origin) or `departure` (terminus), or empty `times`: parse and publish what is valid, never panic. (Task 2)
2. GTFS times past 24:00 and a service date on a DST change day: scheduled instants must be computed as "noon minus 12 h" in the stop's zone. (Tasks 1, 4)
3. HTTP 200 with `{}`, truncated JSON, or HTML error page from the tracker: no generation published, previous stays current, `/readyz` ages out. (Tasks 2, 9)
4. A train visiting the same stop twice (loop or reversal) and tracker stops absent from the static trip (for example `CHRT`): alignment is sequential and skips with a count, never mis-assigns. (Task 4)
5. `poll` timestamps in the future (clock skew) or hours old: future is clamped to now, old trains are dropped from TU and VP. (Task 5)

---

### Task 1: Scaffold, time helper, fixtures, CI baseline

**Files:**
- Create: `Cargo.toml`, `rust-toolchain.toml`, `deny.toml`, `src/lib.rs`, `src/main.rs`, `src/timeutil.rs`, `.github/workflows/ci.yml`, `.github/dependabot.yml`, `.gitignore`, `LICENSE` (copy Amtrak's), `AGENTS.md`, `CHANGELOG.md`, `tests/fixtures/allData.json`, `tests/fixtures/viarail.zip`, `tests/fixtures/README.md`
- Test: `src/timeutil.rs` (unit tests)

**Interfaces:**
- Produces: `pub fn gtfs_time_to_timestamp(date: jiff::civil::Date, secs: u32, tz: &str) -> Result<jiff::Timestamp, TimeError>` — `secs` may exceed 86 400; result is `(noon of date in tz) - 12h + secs`.

- [ ] **Step 1: Fetch fixtures** with `curl` (`allData.json` and `viarail.zip`) into `tests/fixtures/`; record fetch date and OGL attribution in `tests/fixtures/README.md`. Fixtures are committed verbatim.
- [ ] **Step 2: Write failing tests** in `src/timeutil.rs`: `plain_day` (`2026-11-24`, 36000, `America/Toronto` → `2026-11-24T15:00:00Z`); `past_midnight` (`2026-11-24`, 90000 → 25:00 = `2026-11-25T06:00:00Z`); `dst_spring_forward` (`2026-03-08`, 10800 `America/Toronto` → `2026-03-08T07:00:00Z`, i.e. 03:00 local is after the jump, computed from noon-minus-12h); `bad_zone` returns `Err`.
- [ ] **Step 3: Run** `cargo test timeutil` — expect FAIL (function undefined).
- [ ] **Step 4: Implement** `gtfs_time_to_timestamp`; `lib.rs` carries `#![forbid(unsafe_code)]`.
- [ ] **Step 5: Run** `cargo test timeutil` — expect PASS.
- [ ] **Step 6: CI** (`ci.yml`): fmt, `clippy -D warnings`, `cargo test`, `cargo deny check`, `cargo audit`; port structure from Amtrak's `ci.yml`. Verify locally with `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
- [ ] **Step 7: Commit** `feat: scaffold crate, time helper, fixtures, CI`.

### Task 2: Tracker model and parser

**Files:**
- Create: `src/tracker.rs`
- Test: `src/tracker.rs` (unit), `tests/tracker_fixture.rs`

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub struct TrackerSnapshot { pub trains: Vec<Train>, pub skipped: usize }`
  - `pub struct Train { pub number: String, pub service_date: jiff::civil::Date, pub position: Option<Position>, pub poll: jiff::Timestamp, pub departed: bool, pub arrived: bool, pub stops: Vec<TrackerStop>, pub alerts: Vec<TrackerAlert> }`
  - `pub struct Position { pub lat: f64, pub lng: f64, pub speed_kmh: Option<f64>, pub bearing: Option<f64> }`
  - `pub struct TrackerStop { pub code: String, pub tz: String, pub scheduled: Option<Timestamp>, pub estimated: Option<Timestamp>, pub arrival: Option<StopEvent>, pub departure: Option<StopEvent> }`
  - `pub struct StopEvent { pub scheduled: Option<Timestamp>, pub estimated: Option<Timestamp> }`
  - `pub struct TrackerAlert { pub header: Localized, pub description: Localized, pub url: Localized }`; `pub struct Localized { pub en: String, pub fr: String }`
  - `pub fn parse_tracker(bytes: &[u8]) -> Result<TrackerSnapshot, TrackerError>` — error only when the body is not a JSON object; a malformed individual train increments `skipped`; `{}` is `Ok` with zero trains.

- [ ] **Step 1: Failing tests:** `fixture_parses_64_trains` (committed fixture: 64 trains, `skipped == 0`); `null_position_is_none`; `number_comes_from_key_prefix` (`"2 (11-20)"` → `"2"`, date from `instance`); `missing_diff_fields_ok`; `truncated_json_errors`; `html_body_errors`; `empty_object_ok_zero_trains`; `train_with_empty_times_kept_with_no_stops`.
- [ ] **Step 2: Run** `cargo test tracker` — expect FAIL.
- [ ] **Step 3: Implement** with serde into private tolerant structs (all optional), then convert. Parse RFC 3339 via jiff.
- [ ] **Step 4: Run** `cargo test tracker` — expect PASS.
- [ ] **Step 5: Commit** `feat: tracker parser`.

### Task 3: Static feed loader and index

**Files:**
- Create: `src/static_feed.rs`
- Test: `src/static_feed.rs`, `tests/static_fixture.rs`

**Interfaces:**
- Consumes: `gtfs_time_to_timestamp` is not needed here; stop times stay as seconds.
- Produces:
  - `pub struct StaticFeed` (opaque). `pub fn from_zip(bytes: &[u8], today: jiff::civil::Date) -> Result<StaticFeed, StaticError>`
  - `pub struct Trip { pub trip_id: String, pub route_id: String, pub service_id: String, pub short_name: String, pub stop_times: Vec<StopTime> }`; `pub struct StopTime { pub stop_id: String, pub stop_sequence: u32, pub arrival_secs: u32, pub departure_secs: u32 }`
  - `pub fn trips_by_short_name(&self, n: &str) -> &[Trip]`
  - `pub fn service_active(&self, service_id: &str, date: jiff::civil::Date) -> bool` (calendar plus calendar_dates exceptions)
  - `pub fn stop_id_for_code(&self, code: &str) -> Option<&str>`; `pub fn stop_timezone(&self, stop_id: &str) -> Option<&str>`
  - `pub fn feed_end_date(&self) -> jiff::civil::Date`

- [ ] **Step 1: Failing tests:** `fixture_loads` (85 trips non-empty); `stop_code_resolves` (`"TRTO"` → a stop; `"CHRT"` → `None`); `train_26_has_two_trips`; `calendar_exception_removes_service` (use a `calendar_dates` row with `exception_type=2` from the fixture, for example service `269` on `2026-12-24`); `expired_feed_rejected` (`today` after `feed_end_date` → `Err(Expired)`); `missing_trips_file_rejected`; `empty_trips_rejected`; `times_past_24h_parse` (accept `25:10:00`).
- [ ] **Step 2: Run** — FAIL.
- [ ] **Step 3: Implement** with `zip` and `csv`; handle BOM on first header (`utf-8-sig`). Only index files we need; ignore `shapes.txt` for speed.
- [ ] **Step 4: Run** — PASS.
- [ ] **Step 5: Commit** `feat: static GTFS loader`.

### Task 4: Matcher and stop alignment

**Files:**
- Create: `src/matcher.rs`
- Test: `src/matcher.rs`, `tests/match_fixture.rs`

**Interfaces:**
- Consumes: `Train`, `TrackerStop` (Task 2); `StaticFeed`, `Trip` (Task 3); `gtfs_time_to_timestamp` (Task 1).
- Produces:
  - `pub enum MatchOutcome<'a> { Matched(&'a Trip), NoCandidate, Inactive, Ambiguous }`
  - `pub fn match_train<'a>(feed: &'a StaticFeed, train: &Train) -> MatchOutcome<'a>` — candidates by short name; filter by `service_active(instance)`; if several, compare first tracker `scheduled` to the trip's first departure via `gtfs_time_to_timestamp` in the first stop's zone; still several → `Ambiguous`.
  - `pub struct AlignedStop { pub stop_id: String, pub stop_sequence: u32, pub tracker_index: usize }`
  - `pub fn align_stops(feed: &StaticFeed, trip: &Trip, train: &Train) -> (Vec<AlignedStop>, usize)` — second value is unresolved count. Walk tracker stops in order with a cursor into `trip.stop_times`; skip a tracker stop whose code does not resolve or is not found at/after the cursor.

- [ ] **Step 1: Failing tests:** `all_live_fixture_trains_match_or_are_counted` (62 `Matched`, trains 97 and 98 `NoCandidate`); `train_26_disambiguated_by_first_departure`; `inactive_service_is_inactive`; `identical_candidates_are_ambiguous` (synthetic feed); `repeated_stop_aligns_sequentially` (synthetic trip A-B-A); `unresolved_code_is_counted_not_misassigned` (`CHRT`).
- [ ] **Step 2: Run** — FAIL.
- [ ] **Step 3: Implement** both functions as specified.
- [ ] **Step 4: Run** — PASS.
- [ ] **Step 5: Commit** `feat: trip matcher and stop alignment`.

### Task 5: Feed builders and bundle

**Files:**
- Create: `src/build/mod.rs`, `src/build/trip_updates.rs`, `src/build/vehicle_positions.rs`, `src/build/alerts.rs`
- Test: each file (unit), `tests/build_fixture.rs`

**Interfaces:**
- Consumes: Tasks 2–4.
- Produces:
  - `pub struct BuildParams { pub now: jiff::Timestamp, pub stale_after: jiff::SignedDuration, pub drift_threshold: jiff::SignedDuration }`
  - `pub struct Counters { pub matched: usize, pub no_candidate: usize, pub inactive: usize, pub ambiguous: usize, pub unresolved_stops: usize, pub stale: usize, pub schedule_drift: usize }`
  - `pub struct FeedBundle { pub trip_updates: Vec<u8>, pub vehicle_positions: Vec<u8>, pub alerts: Vec<u8> }` (encoded `FeedMessage`s, header `timestamp = now`, `gtfs_realtime_version = "2.0"`, incrementality FULL_DATASET)
  - `pub fn build_bundle(feed: &StaticFeed, snap: &TrackerSnapshot, p: &BuildParams) -> (FeedBundle, Counters)`
- Rules (from spec): effective poll = `min(train.poll, now)`; trains older than `stale_after` are dropped from TU and VP and counted `stale`. TU: `trip_id`, `start_date = instance`, `route_id`; per aligned stop `arrival.time`/`departure.time` from `estimated`, `delay = estimated - scheduled` seconds; origin has no arrival, terminus no departure; arrived trains dropped after 10 min. VP: only when position present; `vehicle.id` and label = train number; `speed = km/h / 3.6`; `bearing = direction`; `timestamp` = effective poll. Alerts: dedupe by `(header, description, url)`; one `Alert` each with an `informed_entity { trip { trip_id, start_date } }` per affected matched trip; `en` and `fr` translations; only matched trips are informed entities. Drift: tracker `scheduled` vs static differs by more than `drift_threshold` → counter only.

- [ ] **Step 1: Failing tests:** `tu_delay_is_estimated_minus_scheduled`; `tu_origin_has_no_arrival_terminus_no_departure`; `tu_skips_stops_without_estimate`; `vp_omitted_without_position`; `vp_speed_converted_to_ms` (72 km/h → 20 m/s); `future_poll_clamped_to_now`; `stale_train_dropped_and_counted` (`poll` 11 min old, limit 10 min); `alerts_deduplicated_across_trains` (two trains, same alert → one `Alert`, two entities); `alert_has_en_and_fr`; `fixture_bundle_decodes_and_counts` (decode with prost, `matched == 62`, `no_candidate == 2`).
- [ ] **Step 2: Run** `cargo test build` — FAIL.
- [ ] **Step 3: Implement** per the rules above; add the GTFS-RT bindings crate.
- [ ] **Step 4: Run** — PASS.
- [ ] **Step 5: Commit** `feat: trip updates, vehicle positions, alerts builders`.

### Task 6: Generation store

**Files:**
- Create: `src/store.rs`
- Test: `src/store.rs` (tempdir)

**Interfaces:**
- Consumes: `FeedBundle` (Task 5).
- Produces:
  - `pub struct GenerationId(pub String)` (`"{unix_nanos}-{counter}"`); `pub enum FileKind { StaticZip, TripUpdates, VehiclePositions, Alerts }` with `fn file_name(self) -> &'static str`
  - `pub struct Store`; `pub fn open(dir: &Path, keep: usize) -> Result<Store, StoreError>`
  - `pub fn promote(&self, static_zip: &[u8], bundle: &FeedBundle, now: Timestamp) -> Result<GenerationId, StoreError>` — write to a temp dir, fsync, rename into place, then update the current pointer atomically; prune beyond `keep`.
  - `pub fn current(&self) -> Option<CurrentInfo>` where `CurrentInfo { id: GenerationId, created_at: Timestamp }`
  - `pub fn read(&self, id: &GenerationId, kind: FileKind) -> Result<Vec<u8>, StoreError>` — rejects ids that are not path-safe.

- [ ] **Step 1: Failing tests:** `promote_then_read_roundtrip`; `generation_files_never_change_after_promote`; `current_points_at_latest`; `crash_mid_write_leaves_previous_current` (simulate by leaving a temp dir); `path_traversal_id_rejected` (`"../x"`); `prune_keeps_n`; `reopen_recovers_current`.
- [ ] **Step 2: Run** — FAIL. **Step 3: Implement** (port approach from Amtrak's store). **Step 4: Run** — PASS.
- [ ] **Step 5: Commit** `feat: immutable generation store`.

### Task 7: Config

**Files:**
- Create: `src/config.rs`
- Test: `src/config.rs`

**Interfaces:**
- Produces: `pub struct Config { pub bind_addr: SocketAddr, pub data_dir: PathBuf, pub tracker_url: Url, pub static_url: Url, pub poll_interval: Duration, pub static_interval: Duration, pub stale_after: Duration, pub ready_max_age: Duration, pub drift_threshold: Duration, pub keep_generations: usize, pub user_agent: String }` and `pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Result<Config, ConfigError>`. Env vars `VIA_BIND_ADDR` (default `0.0.0.0:8080`), `VIA_DATA_DIR`, `VIA_TRACKER_URL`, `VIA_STATIC_URL`, `VIA_POLL_SECS` (30), `VIA_STATIC_SECS` (21600), `VIA_STALE_SECS` (600), `VIA_READY_SECS` (300), `VIA_DRIFT_SECS` (600), `VIA_KEEP_GENERATIONS` (20), `VIA_USER_AGENT`.

- [ ] **Step 1: Failing tests:** `defaults_match_spec`; `overrides_parse`; `zero_poll_rejected`; `bad_url_rejected`. **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS. **Step 5:** commit `feat: config`.

### Task 8: HTTP server

**Files:**
- Create: `src/http.rs`
- Test: `tests/http.rs` (axum `oneshot`)

**Interfaces:**
- Consumes: `Store`, `FileKind`, `GenerationId` (Task 6); `Config.ready_max_age`.
- Produces: `pub fn router(store: Arc<Store>, ready_max_age: Duration, now: fn() -> Timestamp) -> axum::Router`. Routes per Global Constraints. Content types `application/zip` and `application/x-protobuf`. Every feed response carries `X-Data-Attribution: Contains information licensed under the Open Government Licence - Canada v2.0 (VIA Rail Canada)`. `/v1/current/*` adds `X-Generation-Id`.

- [ ] **Step 1: Failing tests:** `readyz_503_with_no_generation`; `readyz_200_when_fresh`; `readyz_503_when_older_than_limit`; `current_file_has_generation_header`; `generation_file_served_exact_bytes`; `unknown_generation_404`; `traversal_id_404`; `attribution_header_present`.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS. **Step 5:** commit `feat: HTTP API`.

### Task 9: Orchestrator and binary

**Files:**
- Create: `src/orchestrator.rs`; Modify: `src/main.rs`
- Test: `src/orchestrator.rs` (decision logic), `tests/orchestrator_fake_server.rs` (local axum server standing in for VIA)

**Interfaces:**
- Consumes: Tasks 2–8.
- Produces: `pub enum Decision { Publish, RejectEmpty, RejectParse }` and `pub fn decide(prev_count: Option<usize>, parsed: &Result<TrackerSnapshot, TrackerError>) -> Decision` (`RejectEmpty` when zero trains and `prev_count >= Some(10)`); `pub async fn run(cfg: Config, shutdown: impl Future<Output = ()>) -> anyhow::Result<()>`. Two loops: tracker poll (backoff on error) and static refresh (conditional GET; new zip must pass `StaticFeed::from_zip` or it is ignored and logged). `main.rs`: tracing setup, `Config::from_env`, graceful shutdown on SIGTERM/SIGINT, serves `router`.

- [ ] **Step 1: Failing tests:** `decide_publishes_normal_poll`; `decide_rejects_empty_after_many`; `decide_allows_empty_when_previously_small`; `decide_rejects_unparseable`; fake-server tests `bad_poll_keeps_previous_generation` (serve good JSON, then `{}`, then HTML; assert `current` id unchanged) and `static_refresh_not_modified_keeps_index`; `expired_static_zip_not_promoted`.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS, plus `cargo run` against live URLs and `curl -s localhost:8080/readyz` returns 200 after the first poll.
- [ ] **Step 5:** commit `feat: orchestrator and service binary`.

### Task 10: Container image and docs

**Files:**
- Create: `Dockerfile`, `compose.yaml`, `.dockerignore`, `README.md` (replace stub; endpoints, env table, attribution to OGL Canada v2.0 and VIA, Mermaid pipeline diagram, system requirements measured after Task 9)
- Test: `container smoke` script `scripts/smoke.sh`

**Interfaces:**
- Produces: image `via-rail-gtfs-rt` (static musl binary, non-root uid, read-only root fs, `/data` volume, labels `org.opencontainers.image.licenses`, source, and OGL attribution).

- [ ] **Step 1:** write `scripts/smoke.sh`: run the container against a local fake tracker or the live URL, poll `/readyz` up to 120 s, fetch each `/v1/current/*` file and assert non-empty and decodable. Expected: exits 0.
- [ ] **Step 2:** run it before the Dockerfile exists — FAIL. **Step 3:** write the Dockerfile (port Amtrak's), compose file, README. **Step 4:** rerun smoke — PASS; record RSS from `docker stats` in README.
- [ ] **Step 5:** commit `feat: container image and README`.

### Task 11: Feed validation workflows

**Files:**
- Create: `.github/workflows/validate-feeds.yml`, `tests/golden/` (golden `.pb` outputs for the fixture), `tests/golden.rs`

- [ ] **Step 1:** failing test `golden_bundle_matches` compares `build_bundle` on fixtures with fixed `now` to `tests/golden/*.pb` — FAIL (files absent). **Step 2:** generate goldens with a documented `UPDATE_GOLDEN=1` run; test PASS.
- [ ] **Step 3:** workflow: on schedule and on PR, run the MobilityData static validator on `viarail.zip` and the GTFS-RT validator on the golden feeds plus a live `/v1/current` capture; fail on errors, upload reports. Verify with `act` or by pushing a branch and reading the run.
- [ ] **Step 4:** commit `ci: scheduled feed validation and golden outputs`.

### Task 12: Release gates and supply chain

**Files:**
- Create: `.github/workflows/release.yml`, `.github/workflows/release-gates.yml`, `.github/rulesets/main.json`, `.github/rulesets/release-tags.json`, `.security/` (audit outputs), `about.toml` / `THIRD_PARTY_LICENSES.html`

- [ ] **Step 1:** port the Amtrak workflows and rulesets, removing browser-worker and Java-validator steps; keep SBOM (SPDX), provenance attestation, `cargo audit`/`deny` evidence, and tag-gated release.
- [ ] **Step 2:** run the `dependency-security-audit` skill on the lockfile and commit its output under `.security/dependency-audit/`.
- [ ] **Step 3:** dry-run the release workflow on a pre-release tag in a fork or via `workflow_dispatch`; expected: gates pass, image, SBOM and attestation produced. Rulesets are applied only after the user confirms (this changes repo settings).
- [ ] **Step 4:** commit `ci: release gates, SBOM, provenance`.

## Self-review notes

- Spec coverage: pipeline (Tasks 2–5, 9), matching rules (4), TU/VP/Alerts rules (5), freshness and failure (5, 9), static sanity checks (3, 9), endpoints (8), generations (6), OGL attribution (8, 10), CI/validation/release (1, 11, 12), non-goals respected (no browser worker, no platforms).
- Deferred per spec: platforms, current-stop on VP, ADDED trips for 97/98.
