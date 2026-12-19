# VIA Rail GTFS-RT

VIA Rail GTFS-RT turns VIA Rail's public train tracker and static GTFS schedule into live
GTFS-Realtime feeds (TripUpdates, VehiclePositions, Alerts), served over HTTP together with the
static GTFS they refer to. VIA Rail publishes no official GTFS-RT; this service is for transit
apps and trip planners that want one. It is a sibling of
[Amtrak GTFS-RT](https://github.com/TracksideTransport/Amtrak-GTFS-RT) and follows the same
production approach (small Rust service, one container image, immutable feed generations), but
the converter is this repository's own work, written from VIA Rail's public data and the GTFS and
GTFS-Realtime specifications.

```mermaid
flowchart LR
    tracker["VIA tracker JSON<br/>allData.json"] --> matcher
    static["VIA static GTFS<br/>viarail.zip"] --> matcher
    matcher["matcher<br/>train to trip"] --> builders["builders<br/>TripUpdates, VehiclePositions, Alerts"]
    builders --> generations["immutable generations<br/>on /data"]
    static --> generations
    generations --> http["HTTP API"]
    http --> apps["transit apps"]
```

Each poll builds a complete generation (the three feeds plus the static zip in use), writes it
whole, and only then makes it current. A failed or implausible poll (fetch error, unparseable
JSON, zero trains right after a poll with many) leaves the previous generation current.

## Endpoints

All routes accept `GET` and `HEAD`; other methods get `405` with `Allow: GET, HEAD`, and any other
path gets `404`. No CORS headers are sent: the feeds are meant to be fetched server-side.

| Route | Content type | Notes |
| --- | --- | --- |
| `/readyz` | `application/json` | `200` with `{"status":"ready","generation":...,"age_seconds":...}` while the current generation is younger than `VIA_READY_SECS`; `503` with status `starting` (no generation yet) or `stale`. `Cache-Control: no-store`. Use it as the readiness and liveness probe. |
| `/v1/current/static.zip` | `application/zip` | The static GTFS the realtime feeds were matched against. |
| `/v1/current/trip-updates.pb` | `application/x-protobuf` | GTFS-Realtime `FeedMessage`, TripUpdates. |
| `/v1/current/vehicle-positions.pb` | `application/x-protobuf` | `FeedMessage`, VehiclePositions. |
| `/v1/current/alerts.pb` | `application/x-protobuf` | `FeedMessage`, Alerts (English and French). |
| `/v1/generations/{id}/static.zip` | `application/zip` | The same four files for one generation, by id. `Cache-Control: public, max-age=31536000, immutable`. |
| `/v1/generations/{id}/trip-updates.pb` | `application/x-protobuf` | As above. |
| `/v1/generations/{id}/vehicle-positions.pb` | `application/x-protobuf` | As above. |
| `/v1/generations/{id}/alerts.pb` | `application/x-protobuf` | As above. |

File responses carry:

- `ETag` (`"{generation-id}-{file}"`); `If-None-Match` is honoured and answered with `304`.
- `X-Generation-Id` on `/v1/current/*`, naming the generation the body came from. A consumer that
  needs several files that belong together should read the id once and fetch
  `/v1/generations/{id}/...`.
- `X-Data-Attribution` with the licence notice (see [Data sources](#data-sources-and-attribution)).
- `X-Content-Type-Options: nosniff`.
- `Cache-Control: no-cache` on `/v1/current/*`.

`/v1/current/*` answers `503` with `Retry-After: 5` until the first generation exists.

## Quick start with Docker

The image is built locally (no image is published yet). The commands below were run on
linux/arm64; the Dockerfile is not architecture specific.

```bash
docker build -t via-rail-gtfs-rt:dev .
docker run -d --name via-rail-gtfs-rt \
  --read-only --cap-drop ALL --security-opt no-new-privileges:true \
  -v via-data:/data -p 127.0.0.1:8080:8080 \
  via-rail-gtfs-rt:dev
```

This polls VIA Rail's real endpoints (see [Data sources](#data-sources-and-attribution)). Once
the first generation exists (a few seconds), for example:

```bash
curl -fsS http://127.0.0.1:8080/readyz
curl -fsS -o trip-updates.pb http://127.0.0.1:8080/v1/current/trip-updates.pb
curl -fsS -o vehicle-positions.pb http://127.0.0.1:8080/v1/current/vehicle-positions.pb
curl -fsS -o alerts.pb http://127.0.0.1:8080/v1/current/alerts.pb
curl -fsS -o static.zip http://127.0.0.1:8080/v1/current/static.zip
```

Decode a feed with any `protoc` and the schema in `proto/`:

```bash
protoc --proto_path=proto --decode=transit_realtime.FeedMessage proto/gtfs-realtime.proto < trip-updates.pb
```

The image does not declare a `VOLUME`, so always mount one on `/data` (`-v via-data:/data` above). A
new named volume starts with the image's empty `/data`, owned by the service user. With
`--read-only` and no mount, the service cannot write a generation.

`compose.yaml` is an example with the same hardening, a named volume, a memory limit, and every
variable listed. Build options: `--build-arg OCI_VERSION=...` and `--build-arg OCI_REVISION=...`
set the image's version and revision labels.

`scripts/smoke.sh <image>` (needs docker, curl and python3) runs the image against a local fake
upstream (the committed fixtures, never VIA Rail) and checks readiness, the four files, headers,
the non-root user, and a clean exit on `SIGTERM`.

```bash
scripts/smoke.sh via-rail-gtfs-rt:dev
```

## Configuration

Configuration is by environment variables only. An unset variable takes its default; a variable
that is set but empty is an error, as is any value outside the rule below. Invalid configuration
exits with code `2` and a message that names the variable but never echoes URLs or other free-form
values. `RUST_LOG` sets the log filter (default `info`; logs go to stderr).

| Variable | Default | Rule |
| --- | --- | --- |
| `VIA_BIND_ADDR` | `0.0.0.0:8080` | A socket address such as `0.0.0.0:8080`. |
| `VIA_DATA_DIR` | `/data` | Directory for generations. Must be writable by the service user. |
| `VIA_TRACKER_URL` | `https://tsimobile.viarail.ca/data/allData.json` | `http` or `https`, with a host; no user info, query or fragment. |
| `VIA_STATIC_URL` | `https://www.viarail.ca/sites/all/files/gtfs/viarail.zip` | Same rule as the tracker URL. |
| `VIA_POLL_SECS` | `30` | Tracker poll period, 5 to 31536000 seconds. The floor of 5 s is a politeness limit. |
| `VIA_STATIC_SECS` | `21600` | Static GTFS refresh period, 1 to 31536000 seconds. |
| `VIA_STALE_SECS` | `600` | A train whose last poll is older than this is dropped, 1 to 31536000 seconds. |
| `VIA_READY_SECS` | `300` | `/readyz` returns `503` once the current generation is older than this, 1 to 31536000 seconds. |
| `VIA_DRIFT_SECS` | `600` | A matched train whose scheduled times differ from the static schedule by more than this is counted as schedule drift (still published). 0 to 31536000 seconds. |
| `VIA_KEEP_GENERATIONS` | `20` | Generations kept on disk; at least 2. |
| `VIA_USER_AGENT` | `via-rail-gtfs-rt/<version> (+https://github.com/TracksideTransport/VIA-Rail-GTFS-RT)` | Printable ASCII, at most 200 characters. Contains no personal details by default. |

The maximum for every duration is 365 days (31536000 seconds).

## Running from source

Requirements: Rust 1.100 (pinned in `rust-toolchain.toml`; the container image and CI use the
same version; edition 2024) and a C compiler for the build target, because `ring` (the TLS crypto
provider) compiles C and assembly.
No system `protoc` is needed: `build.rs` uses a vendored one.

```bash
cargo test --locked --all-targets     # offline; uses the fixtures in tests/fixtures
VIA_DATA_DIR=./data cargo run --release   # example; this polls VIA Rail's real endpoints
```

The tests never call VIA Rail. Any test that would is marked `#[ignore]` with a reason. See
`AGENTS.md` for the full list of checks that CI runs.

The `validate-feeds` workflow checks the committed fixture and golden feeds with MobilityData's
GTFS and GTFS-Realtime validators on every pull request and daily. Its `validate-live` job is the
only scheduled live call to VIA Rail: one capture per day (the service is started once and
stopped right after its first generation), never on pull requests.

## How a train is matched to a trip

The tracker reports trains by number and service date; the static feed has trips. For each fresh
train:

1. Candidates are the static trips whose `trip_short_name` equals the train number.
2. Only candidates whose service runs on the train's service date (from `calendar.txt` and
   `calendar_dates.txt`) are kept.
3. If several remain, the tracker's scheduled time at a reference stop is compared with the static
   schedule; the single best candidate within five minutes wins. Otherwise the train is
   ambiguous.
4. Tracker stops are aligned to the trip's `stop_times` in order, so a trip that visits a stop
   twice gets each visit in turn. A stop that cannot be placed is skipped and counted.

A train is never guessed onto a trip. Each poll logs counters: `matched`, `no_candidate` (the
number is not in the static feed), `inactive` (the trip does not run that day), `ambiguous`,
`stale` (poll older than `VIA_STALE_SECS`), `unresolved_stops`, and `schedule_drift`.

What is published for a matched train:

- TripUpdates: `arrival` and `departure` times from the tracker's estimates, and `delay` in
  seconds measured against the tracker's scheduled time for the same event. The origin has no
  arrival and the terminus no departure, as in the tracker. A train that has arrived is dropped
  ten minutes after its last stop.
- VehiclePositions: only for trains with a position. A train that has not yet departed has none
  and gets trip updates only. `vehicle.id` is `{number}-{YYYYMMDD}` (the service date) and
  `vehicle.label` is the train number, so two live runs of one number stay distinct. Speed is
  converted from km/h to m/s.
- Alerts: the trains' alerts, de-duplicated across trains, in English and French, each informing
  the matched trips that carry it.

## Data sources and attribution

The service reads two public VIA Rail resources, by default:

- Tracker JSON: <https://tsimobile.viarail.ca/data/allData.json>
- Static GTFS: <https://www.viarail.ca/sites/all/files/gtfs/viarail.zip>

It makes one tracker request per poll cycle (30 s by default, never faster than every 5 s) and
conditional requests for the static zip, and identifies itself with a generic `User-Agent`.

The tracker JSON is VIA Rail's own website data, not an official GTFS-Realtime feed. It can be
wrong, late, or missing; so can the feeds built from it.

The static GTFS is VIA Rail Canada Inc. data under the
[Open Government Licence - Canada v2.0](https://open.canada.ca/en/open-government-licence-canada):

> Contains information licensed under the Open Government Licence - Canada v2.0 (VIA Rail Canada)

The same notice is sent in the `X-Data-Attribution` response header and carried in the image label
`ca.viarail.data-attribution`. The served `static.zip` is VIA's file, unmodified. Anyone
republishing these feeds should keep the attribution.

## System requirements

Measured on Docker Desktop, linux/arm64, with the image run as in the quick start against the
committed fixtures (a local fake upstream), polling every 30 s and later every 5 s:

| What | Measured |
| --- | --- |
| Memory (`docker stats`) | 4.7 to 5.8 MiB at a 30 s poll; peak sample 6.4 MiB at a 5 s poll |
| CPU (`docker stats`) | 0.00% between polls |
| Processes | 19 to 20 |
| Image size (`docker images`) | 15.5 MB (a 6.0 MB static binary on `distroless/static:nonroot`) |

Treat these as indicative: one machine, the committed real fixtures (a static zip of about 1 MB
and a tracker body of about 0.3 MB, which are also the real sizes), and sampled values, not a
peak guarantee. In the worst case the service buffers a tracker body of up to 8 MiB and a static
zip of up to 32 MiB (the fetch caps) at once, plus the parsed tracker JSON and the build step, so
the theoretical bound is well above the measured figures; `compose.yaml` sets `mem_limit: 128m`,
which is expected to hold for real data. The memory peak when a fetch reaches the caps has not
been measured. An oversized or hostile upstream could exceed the limit: the container would be
OOM-killed and
`restart: unless-stopped` would restart it, while the store keeps the last good generation.
Re-measure against live data before tightening the limit.

Network: outbound HTTPS to `tsimobile.viarail.ca` and `www.viarail.ca`, and inbound on the HTTP
port. No system CA bundle or time zone database is needed in the image: Mozilla's root
certificates and the tz database are compiled in. Disk: a generation is about 1 MB with the
current fixtures (mostly the static zip), and `VIA_KEEP_GENERATIONS` of them are kept.

## Security notes

- The container runs as uid and gid 65532, not root, and runs with a read-only root file system
  and no Linux capabilities (`compose.yaml` and the smoke test do both). Only `/data`, a mounted
  volume, is writable.
- The image holds only a static binary. It has no shell, package manager or CA bundle.
- There are no secrets: no credentials, tokens or keys are read or needed.
- Generations are written whole and never modified. The HTTP API is read-only and accepts only
  generation ids of the form `digits-digits`, so a request cannot select another path.
- Logs and error messages do not contain URLs with credentials, request headers, or tokens;
  configuration errors name the variable but not its value; the startup log prints URLs as
  `scheme://host:port/path` only.
- The server speaks plain HTTP. Put a reverse proxy in front for TLS, rate limiting or public
  exposure.
- To report a vulnerability, use GitHub private vulnerability reporting on this repository if it
  is enabled. Otherwise open an issue that says a security problem exists, without details, and
  wait for a private channel.

## License

AGPL-3.0-only; see [LICENSE](LICENSE). If you run a modified version as a network service, the
AGPL requires you to offer the corresponding source to its users.

VIA Rail's data is under its own terms (see
[Data sources and attribution](#data-sources-and-attribution)).

## Not yet

- Platform and track assignments (the tracker reports a platform; mapping it to GTFS platform
  stops is future work).
- A `--healthcheck` flag, so a container `HEALTHCHECK` can run without a shell or curl.
- `ADDED` trips for tracker trains that are absent from the static feed (for example trains 97
  and 98); today these are skipped and counted as `no_candidate`.
- Current stop and status on vehicle positions.
