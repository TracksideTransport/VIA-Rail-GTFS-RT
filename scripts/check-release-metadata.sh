#!/usr/bin/env bash
# Check that the checkout is a consistent release of VERSION:
#   - Cargo.toml's package version is VERSION and TAG is vVERSION,
#   - CHANGELOG.md has exactly one "## [VERSION] - YYYY-MM-DD" heading,
#   - the crate is AGPL-3.0-only and THIRD_PARTY_LICENSES.html is present,
#   - when cargo-about is installed, THIRD_PARTY_LICENSES.html matches a fresh regeneration.
#
#   scripts/check-release-metadata.sh VERSION [TAG]
#
# Needs cargo and jq. Runs offline (cargo metadata --offline --no-deps).

set -euo pipefail

VERSION="${1:?usage: scripts/check-release-metadata.sh VERSION [TAG]}"
TAG="${2:-v${VERSION}}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

fail() { printf 'release metadata: %s\n' "$1" >&2; exit 1; }

actual="$(
  cargo metadata --manifest-path "$ROOT/Cargo.toml" --locked --offline --no-deps \
    --format-version 1 \
    | jq -r '.packages[] | select(.name == "via-rail-gtfs-rt") | .version'
)"

[ "$actual" = "$VERSION" ] || fail "Cargo.toml version is '$actual', expected '$VERSION'"
[ "$TAG" = "v${VERSION}" ] || fail "tag '$TAG' does not name version '$VERSION'"
escaped="$(printf '%s' "$VERSION" | sed 's/[.]/\\./g')"
headings="$(grep -Ecx "## \[${escaped}\] - [0-9]{4}-[0-9]{2}-[0-9]{2}" "$ROOT/CHANGELOG.md" || true)"
[ "$headings" = 1 ] || fail "CHANGELOG.md needs exactly one '## [$VERSION] - YYYY-MM-DD' heading, found $headings"
grep -Fqx 'license = "AGPL-3.0-only"' "$ROOT/Cargo.toml" || fail 'Cargo.toml license is not AGPL-3.0-only'
test -s "$ROOT/THIRD_PARTY_LICENSES.html" || fail 'THIRD_PARTY_LICENSES.html is missing or empty'

if command -v cargo-about >/dev/null 2>&1; then
  generated="$(mktemp)"
  trap 'rm -f "$generated"' EXIT
  "$ROOT/scripts/generate-third-party-licenses.sh" "$generated"
  cmp -s "$ROOT/THIRD_PARTY_LICENSES.html" "$generated" \
    || fail 'THIRD_PARTY_LICENSES.html is stale; run scripts/generate-third-party-licenses.sh THIRD_PARTY_LICENSES.html'
fi
