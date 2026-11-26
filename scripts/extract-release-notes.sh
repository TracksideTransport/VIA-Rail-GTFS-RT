#!/usr/bin/env bash
# Write the CHANGELOG.md section of VERSION (without its heading) to OUTPUT, for the GitHub
# Release notes. Fails unless exactly one "## [VERSION] - YYYY-MM-DD" heading exists and its
# section is not empty.
#
#   scripts/extract-release-notes.sh VERSION OUTPUT

set -euo pipefail

VERSION="${1:?usage: scripts/extract-release-notes.sh VERSION OUTPUT}"
OUTPUT="${2:?usage: scripts/extract-release-notes.sh VERSION OUTPUT}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
escaped="$(printf '%s' "$VERSION" | sed 's/[.]/\\./g')"
HEADING_RE="^## \[${escaped}\] - [0-9]{4}-[0-9]{2}-[0-9]{2}$"
TEMP="$(mktemp)"
trap 'rm -f "$TEMP"' EXIT

heading_count="$(grep -Ec "$HEADING_RE" "$ROOT/CHANGELOG.md" || true)"
if [ "$heading_count" -ne 1 ]; then
  printf 'Expected exactly one changelog heading for %s; found %s\n' "$VERSION" "$heading_count" >&2
  exit 1
fi
HEADING="$(grep -E "$HEADING_RE" "$ROOT/CHANGELOG.md")"

awk -v heading="$HEADING" '
  $0 == heading { in_release = 1; next }
  in_release && /^## \[/ { exit }
  in_release && /^\[[^]]+\]: / { exit }
  in_release { print }
' "$ROOT/CHANGELOG.md" >"$TEMP"

if ! grep -q '[^[:space:]]' "$TEMP"; then
  printf 'Release notes for %s are empty\n' "$VERSION" >&2
  exit 1
fi

mv "$TEMP" "$OUTPUT"
trap - EXIT
