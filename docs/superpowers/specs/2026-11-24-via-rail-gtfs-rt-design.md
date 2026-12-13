# VIA Rail GTFS-RT service: design

Status: draft for approval. Date: 2026-11-24.

## Intent

Publish live GTFS-Realtime feeds for VIA Rail (TripUpdates, VehiclePositions, Alerts) plus the
static GTFS they bind to, so third-party transit apps (Transit, Transitland, OpenTripPlanner) can
show VIA trains. It is the sibling of `sohampatwardhan/Amtrak-GTFS-RT` and is run to the same
production standard: one small Rust service, one container image, immutable feed generations, CI,
feed validation, and gated releases.

VIA publishes no official GTFS-RT. Its public tracker (`tsimobile.viarail.ca`) and
`https://tsimobile.viarail.ca/data/allData.json` carry everything needed. We write our own
converter from those two inputs and VIA's static `viarail.zip`.

## Goals

- `trip-updates.pb`, `vehicle-positions.pb`, `alerts.pb` (English and French translations), and
  `static.zip`, refreshed on an interval.
- The same HTTP surface as the Amtrak service: `/readyz`,
  `/v1/generations/{id}/{file}`, `/v1/current/{file}` with an `X-Generation-Id` header.
- Complete generations are written whole and never mutated; a bad poll never replaces a good
  generation.
- Memory-safe and small: `#![forbid(unsafe_code)]`, static musl binary, tens of MiB of RSS.
- Production gates matching Amtrak: CI (fmt, clippy, tests, cargo-deny, cargo-audit), scheduled
  feed validation, SBOM and provenance on release, Dependabot, branch and tag rulesets,
  CHANGELOG, AGENTS.md, `.specs/` workflow.

## Non-goals

- No browser worker or Chromium. The source is plain JSON; none is needed.
- No platform/track static overlay in v1. The tracker does report a platform (`code`, and `type`
  of `track` or `gate`); mapping it to GTFS platform stops is a later spec.
- No fares, trip planning, ticketing, or ridership data.
- No use of Catenary's `via-rail-gtfsrt` source. It is unlicensed, so we do not read, copy, or
  depend on it. Everything is derived from the data itself.

## Anti-goals

- Publishing a train against the wrong trip. An unmatched or ambiguous train is skipped and
  logged; it is never guessed.
- Presenting stale data as live. Freshness is checked per train and per generation.
- A "successful" run that quietly publishes empty feeds.

## Constraints

- Static GTFS is under the Open Government Licence - Canada v2.0. Attribution must be in the
  README, in `/v1/.../static.zip` metadata we control (feed_info is VIA's, so we do not edit it;
  attribution lives in the README and an `ATTRIBUTION` response header/notice), and in the image
  labels.
- Be a polite client: one `allData.json` request per cycle, conditional requests for the static
  zip, a generic `User-Agent` with no personal details, exponential backoff on failure.
- Timezones come from each stop's `tz` / `stop_timezone` (VIA spans seven zones); times in the
  tracker are RFC 3339 with offsets and are converted to POSIX time. The offsets are trusted: in
  the 2026-11-24 fixture, 0 of 3920 timestamps differ between the stated offset and the
  wall-clock digits resolved in the stop's zone (western provinces stay on daylight time after
  July 2026), and trusting the offset does not depend on the bundled tzdb being current.
  Decided by the project owner in commit `1b4fad1`. Static `stop_times` are in the agency
  timezone (`agency.txt`, America/Toronto), per the GTFS reference, not in each stop's own zone.

## Findings from the live data (2026-11-24)

- `allData.json`: 64 trains in a map keyed `"{number} ({MM-DD})"` or bare `"{number}"`. The
  `instance` field gives the full service date and is authoritative; the key is not parsed for
  dates.
- 41 of 64 trains have null `lat`/`lng` and no `poll` (not yet departed). They get trip updates
  only, and with no `poll` they are treated as fresh at fetch time. Many stops carry the literal
  `"&mdash;"` as `estimated` (233 of 803 in the fixture); that means no estimate.
- Each train has `times[]` with `code`, `tz`, `scheduled`, `estimated`, optional `arrival` and
  `departure` objects, `diffMin`, and `platform`. Some stops lack `diff`/`diffMin`.
- Each train carries its own `alerts[]` with `en`/`fr` header and description. Every train had the
  same "General advisory" boilerplate about cellular tracking.
- Static GTFS: `trips.trip_short_name` equals the train number (62 of 64 live trains match).
  Train 26 has two trips, so a number alone is not unique. Trains 97 and 98 (Toronto-Niagara
  Falls) are in the tracker but not in the static feed.
- Tracker station `code` equals `stops.stop_code`, not `stop_id`: 279 of 280 codes match
  (`CHRT` does not).

## Approaches considered

| | Approach | Trade-off |
|---|---|---|
| A | Depend on Catenary's crate, as Amtrak does | Fastest, but unlicensed code in a public image and release pipeline; dependence on an unversioned upstream. Rejected. |
| **B** | **Write our own converter, reusing the Amtrak service skeleton (our own code)** | More up-front work; license we control; tested against real data. **Chosen.** |
| C | B, and ask Catenary to license theirs | Same build as B; optional courtesy, no effect on the design. |

Validation placement: Amtrak runs the Java static validator inside the runtime image (about 265 MiB
while checking). VIA's static feed is about 1 MB and passthrough, so we validate in CI and on a
schedule, and the service does its own structural sanity checks before swapping in a new zip. This
is a call made by the designer, not something agreed in conversation.

## Design

### Pipeline

```
viarail.zip ──► static loader ──► index (trips, calendars, stops by stop_code, stop_times)
allData.json ─► tracker parser ─┐
                                ├─► matcher ─► encoder (prost) ─► generation store ─► axum
                    index ──────┘
```

Modules: `source` (HTTP fetch and parse of `allData.json`), `static_feed` (download, hash,
sanity-check, index), `matcher`, `encode`, `store` (immutable generations on disk, atomic
promote), `http`, `config`, `main`. The generation store, HTTP layer, config style, and release
tooling are ported from the Amtrak repo.

### Matching a train to a trip

1. Candidates: static trips whose `trip_short_name` equals the train number.
2. Keep candidates whose service is active on `instance` (`calendar.txt` plus
   `calendar_dates.txt`).
3. If more than one remains, pick the trip whose first scheduled departure matches the tracker's
   first `scheduled` time (in the agency's zone). If still ambiguous, skip the train and log.
4. No candidates (for example 97, 98): skip the train and log at info, with a counter.

### TripUpdates

- `trip`: static `trip_id`, `start_date = instance`, `route_id`, schedule relationship SCHEDULED.
- For each tracker stop, resolve `code` to `stop_id` through `stop_code`, then align to the trip's
  `stop_times` in order (a train may visit the same stop twice, so alignment is sequential, not a
  lookup). Unresolvable stops (such as `CHRT`) are skipped and counted.
- `arrival.time` and `departure.time` from `estimated` where present; `delay` is
  `estimated - scheduled` in seconds. The first stop has no arrival and the last has no
  departure, as in the tracker.
- A `time` that is not strictly later than a time already published earlier on the trip is
  omitted. `delay` stays, and no time is filled in. Those stops are counted.
- Stops already passed keep their last estimate until the train arrives; a train with
  `arrived = true` is dropped after a short grace period.
- If the tracker's `scheduled` times differ from the static schedule by more than a threshold,
  log schedule drift (a signal the static feed is outdated); still publish.

### VehiclePositions

Only when `lat`/`lng` are present. `vehicle.label` is the train number and `vehicle.id` is
`{number}-{YYYYMMDD}` (the service date), so two live runs of one train number stay distinct.
`speed` is km/h in the tracker and m/s in GTFS-RT. `direction` becomes `bearing`. `timestamp` is the train's `poll`
time. Current stop and status are left unset in v1.

### Alerts

Per-train alerts are collected, de-duplicated by (header, description, url) across trains, and
published as one alert each with an `informed_entity` per affected trip. English and French both
go out as `TranslatedString` translations. The identical "General advisory" boilerplate is the
likely noise source: the designer's default is to keep it, de-duplicated, and review after
watching real alert variety. This is a designer call, flagged for the user to revisit.

### Freshness and failure

- Header `timestamp` is the fetch time. A train whose `poll` is older than a configurable limit
  (default 10 minutes) is dropped from trip updates and vehicle positions.
- A fetch or parse failure keeps the previous generation current. `/readyz` returns 200 only while
  the current generation is under 300 seconds old, as in Amtrak.
- A generation with zero trains when the previous one had many is treated as a failed poll, not
  published.
- The static zip is re-fetched on an interval with `If-None-Match`/`If-Modified-Since`. A new zip
  must parse, contain non-empty trips, and not be past `feed_end_date` before it is promoted; a
  new static generation re-indexes and re-matches.

### Testing

- Fixtures: a committed snapshot of `allData.json` and `viarail.zip`.
- Unit and property tests for the matcher (ambiguous short names, calendar exceptions, repeated
  stops), time and timezone conversion, and alert de-duplication.
- Golden protobuf outputs; the MobilityData GTFS-RT validator runs on them in CI.
- Parser fuzzing on malformed or partial `allData.json`.
- Scheduled workflow validates the live feeds (static via MobilityData validator, realtime via
  the RT validator).

### Release and operations

One image, static musl binary, non-root, read-only root filesystem, `/data` volume. Docker
Compose example. Release tags are signed and gated like Amtrak's `release-gates.yml`, with SBOM
and dependency-audit evidence under `.security/`. Metrics and logs are structured; counters for
matched, skipped (no trip, ambiguous, unresolved stop), and stale trains.

## Left to the builder

- Crate choices (HTTP client, GTFS-RT protobuf bindings, time library), poll interval (start at
  30 s, configurable, respecting the tracker's own cadence), and drift and staleness thresholds.
- Exact file layout, CI matrix, and workflow wiring, copied from Amtrak where it fits.
- The repo license: use the same as the Amtrak repo unless the user says otherwise.
- Whether `ATTRIBUTION` is a header, a file, or both.

## Open for later specs

Platform and track assignments; current-stop/status on vehicle positions; ADDED trips for
tracker trains absent from the static feed (97, 98); station departure boards.
