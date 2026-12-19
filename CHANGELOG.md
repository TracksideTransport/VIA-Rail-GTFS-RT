# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- The `Dockerfile` no longer has `VOLUME /data`. Railway, for one, refused to build any Dockerfile with a
  `VOLUME` instruction. `/data` is still in the image, empty and owned by the service user. Mount a volume on it
  yourself, as the README, `compose.yaml` and the smoke test already do.
- The release workflow pushed the image to `ghcr.io/sohampatwardhan/via-rail-gtfs-rt`, which the repository's
  new owner cannot write to, so the `v0.1.0` release published nothing. It now publishes to
  `ghcr.io/tracksidetransport/via-rail-gtfs-rt`, and the image source label, default `User-Agent`
  and documentation name the `TracksideTransport` repository.

## [0.1.0] - 2026-11-25

### Added

- Crate scaffold with a library and a binary, a GTFS time helper (`timeutil`) that converts a
  service day and seconds-since-"noon minus 12 hours" to an instant, offline test fixtures (VIA
  Rail's tracker JSON and static GTFS), and a CI workflow (fmt, clippy, tests, `cargo deny`,
  `cargo audit`, workflow lint).
- Feed builders (`build::build_bundle`): encoded GTFS-Realtime TripUpdates, VehiclePositions,
  and Alerts from a tracker snapshot and the static feed, with counters for matched, unmatched,
  stale, and drifting trains. The GTFS-Realtime types are generated at build time from the
  official `gtfs-realtime.proto`, vendored in `proto/`.
- The service binary: polls VIA Rail's tracker every `VIA_POLL_SECS` and refreshes the static
  GTFS zip with conditional requests, publishing TripUpdates, VehiclePositions, and Alerts as
  stored generations served over HTTP. A failed, unparseable, or suspiciously empty poll keeps
  the previous generation; a new static zip is used only if it parses, has trips, and has not
  expired. Failures back off up to 5 minutes (tracker) or 1 hour (static). Restarts reuse the
  stored static feed. SIGTERM and SIGINT shut down cleanly; logs go to stderr (`RUST_LOG`).
- Container image: a multi-stage `Dockerfile` (static musl binary on a pinned distroless
  non-root base), `compose.yaml`, `scripts/smoke.sh` (runs the image against a local fake
  upstream), and a full README.
- Feed validation: golden outputs for the fixture feeds (`tests/golden.rs`) and a
  `validate-feeds` workflow that runs MobilityData's GTFS and GTFS-Realtime validators on them,
  plus one live capture per day, failing on ERROR notices not in
  `.github/validator-allowlist.json`.
- Release pipeline: tag-triggered `release.yml` gated by `release-gates.yml` (CI, golden feed
  validation, `cargo deny`, `cargo audit`), multi-arch (amd64, arm64) image on GHCR with SPDX
  SBOM, Grype scan, and build provenance; branch and tag rulesets in `.github/rulesets/`.
