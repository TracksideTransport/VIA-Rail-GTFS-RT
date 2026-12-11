# AGENTS.md

Instructions for coding agents working in this repository.

## Project

VIA Rail GTFS-RT (AGPL-3.0-only) converts VIA Rail's tracker JSON and static GTFS into live GTFS-Realtime feeds: TripUpdates, VehiclePositions, and Alerts. It is a sibling of the author's [Amtrak GTFS-RT](https://github.com/TracksideTransport/Amtrak-GTFS-RT) service and shares its production standards, but the converter is this repository's own code.

The design is `docs/superpowers/specs/2026-11-24-via-rail-gtfs-rt-design.md` and the implementation plan is `docs/superpowers/plans/2026-11-24-via-rail-gtfs-rt.md`. Read them before changing behavior.

The crate is `via-rail-gtfs-rt`: a library (`src/lib.rs`) and a binary (`src/main.rs`).

## Licensing and provenance

- Do not read, copy, or depend on `github.com/catenarytransit/via-rail-gtfsrt`. It has no license. Do not copy code from Piero Maddaleni's repositories that have no `LICENSE` file.
- VIA Rail's static GTFS is published under the Open Government Licence - Canada v2.0. Keep the attribution in `tests/fixtures/README.md` and in any README or served feed metadata that republishes it.
- Test fixtures in `tests/fixtures/` are real upstream data, committed verbatim. Do not edit or reformat them. If one must be refreshed, fetch it once with a generic `User-Agent` and update the fetch date and SHA-256 in `tests/fixtures/README.md`.

## Setup

- **Rust** 1.100, pinned in `rust-toolchain.toml` and kept equal to the `Dockerfile` base image and `ci.yml`; edition 2024.
- `cargo-deny` and `cargo-audit` for the dependency checks (`cargo install --locked cargo-deny cargo-audit`).
- `actionlint` to check workflow files.

## Build, test, and lint

CI (`.github/workflows/ci.yml`) runs fmt, clippy with `-D warnings`, build, tests, rustdoc with `-D warnings`, `cargo deny`, `cargo audit`, and actionlint. Run the Rust commands before pushing:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
cargo deny --locked check
cargo audit
actionlint
```

To check the container image, build it and run the offline smoke test (it never contacts VIA Rail):
`docker build -t via-rail-gtfs-rt:dev . && scripts/smoke.sh via-rail-gtfs-rt:dev`.

Tests are offline. A test that calls VIA Rail's endpoints stays `#[ignore]` with a reason; do not un-ignore it to make CI call VIA Rail.

## Coding conventions

- The crate root has `#![forbid(unsafe_code)]`. Do not remove it.
- Rustfmt defaults; no `rustfmt.toml` or `clippy.toml`.
- Errors are small `Display` types that name the field or stage. Do not introduce `anyhow` or `thiserror` for library errors.
- Time handling goes through `timeutil` and `jiff`. GTFS times may exceed 24:00:00 and are measured from "noon minus 12 hours" on the service day in the agency's zone.
- Document public items, including `# Errors` on fallible public functions. Non-trivial modules open with a `//!` comment that states the invariant.
- Silence a lint with `#[expect(clippy::..., reason = "...")]`, not a blanket `allow`.
- Log lines and error strings must not contain URLs with credentials, headers, tokens, or passwords.

## What agents must not do

- Do not commit secrets or `.env` files.
- Do not weaken `deny.toml`, the clippy bar, or a validator gate to make a build pass.
- Do not push tags, publish images, or run release workflows unless the user explicitly asks.
- Do not poll VIA Rail's endpoints from tests or from more than one process in the service. The one sanctioned scheduled live call is the `validate-live` job in `.github/workflows/validate-feeds.yml`: one capture (the service started once, stopped right after the first generation), at most once per day, never on pull requests. Do not add another scheduled or per-PR live call.

## Pull requests and commits

- Branch from `main`; `main` is not committed to directly. Do not rewrite published history.
- Commit subjects are short and imperative, in Conventional Commits form (`feat: ...`, `fix: ...`, `docs: ...`).
- Update `CHANGELOG.md` under `## [Unreleased]` for user-visible changes (Keep a Changelog, semver). Leave the `Cargo.toml` version and git tags to an intentional release.
- Say which ignored live tests you did not run.

## GitHub issues

When you create or triage an issue, fill in every field GitHub offers where it fits. Leave a field empty rather than invent a value.

- Assignee: `sohampatwardhan`, unless told otherwise.
- Labels: use the repo's existing ones. Do not create new labels. Dependabot's pull requests carry its own labels (`dependencies` and the ecosystem); those are allowed.
- Type: always set exactly one. **Task** is a specific piece of work (chores, renewals, refactors, CI, docs). **Bug** is an unexpected problem or behavior. **Feature** is a request, idea, or new functionality.
- Projects and milestone: add one only if it clearly belongs to this repo's work. The owner's user-level projects belong to other work.
- Relationships: read the other open issues first. Use a parent or sub-issue for real containment, blocked by or blocking for real ordering, and relates to for issues that share an area. Set them through the GraphQL mutations `addSubIssue`, `addBlockedBy`, and `addRelatesTo`.
- Development: link the pull request with a closing keyword (`Closes #N`) in its body.
- Security alert: when an issue is about a vulnerability, link the matching Dependabot alert if the repo has alerts enabled.
