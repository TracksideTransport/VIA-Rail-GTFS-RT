#!/usr/bin/env bash
# Regenerate the third-party license notice from Cargo.lock with cargo-about.
#
#   scripts/generate-third-party-licenses.sh THIRD_PARTY_LICENSES.html
#
# Needs cargo-about (`cargo install --locked cargo-about`). The output is normalized (no trailing
# blanks, no trailing empty lines) so a regeneration compares byte-for-byte with the committed file.

set -euo pipefail

OUTPUT="${1:?usage: scripts/generate-third-party-licenses.sh OUTPUT}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
raw="$(mktemp)"
trap 'rm -f "$raw"' EXIT

# Fetch the locked crates first, then read only their local sources (--frozen: no clearlydefined.io
# lookups), so the output depends on Cargo.lock alone and not on a remote service.
cargo fetch --manifest-path "$ROOT/Cargo.toml" --locked --quiet
cargo about generate \
  --manifest-path "$ROOT/Cargo.toml" \
  --config "$ROOT/about.toml" \
  --frozen \
  --fail \
  "$ROOT/about.hbs" >"$raw"

LC_ALL=C sed -e 's/\r$//' -e 's/[[:blank:]]*$//' "$raw" \
  | awk '{ line[NR] = $0 } END { last = NR; while (last > 0 && line[last] == "") last--; for (i = 1; i <= last; i++) print line[i] }' \
  >"$OUTPUT"
