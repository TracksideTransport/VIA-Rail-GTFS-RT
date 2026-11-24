# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Crate scaffold with a library and a binary, a GTFS time helper (`timeutil`) that converts a
  service day and seconds-since-"noon minus 12 hours" to an instant, offline test fixtures (VIA
  Rail's tracker JSON and static GTFS), and a CI workflow (fmt, clippy, tests, `cargo deny`,
  `cargo audit`, workflow lint).
- Feed builders (`build::build_bundle`): encoded GTFS-Realtime TripUpdates, VehiclePositions,
  and Alerts from a tracker snapshot and the static feed, with counters for matched, unmatched,
  stale, and drifting trains. The GTFS-Realtime types are generated at build time from the
  official `gtfs-realtime.proto`, vendored in `proto/`.
