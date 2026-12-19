#!/usr/bin/env bash
# Release contract of the via-rail-gtfs-rt image: OCI labels, runtime config, architecture, a
# static binary, and the license notices under /licenses. Offline: the image is created, never
# started (it has no shell), and files are copied out of it.
#
#   scripts/verify-release-image.sh IMAGE VERSION REVISION ARCH
#
# The release gates run it on every pull request that touches the image inputs (VERSION=dev,
# REVISION=the commit) and the release runs it on each exact platform digest. Needs docker and
# file(1).

set -euo pipefail

USAGE='usage: scripts/verify-release-image.sh IMAGE VERSION REVISION ARCH'
IMAGE="${1:?$USAGE}"
VERSION="${2:?$USAGE}"
REVISION="${3:?$USAGE}"
ARCH="${4:?$USAGE}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CONTAINER="release-image-verify-$$-$(date +%s)"
WORKDIR="$(mktemp -d)"

cleanup() {
  docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
  rm -rf "$WORKDIR"
}
trap cleanup EXIT

fail() { printf 'FAIL  %s\n' "$1" >&2; exit 1; }
inspect() { docker image inspect "$IMAGE" -f "$1"; }
label() { inspect "{{index .Config.Labels \"$1\"}}"; }
expect() { [ "$2" = "$3" ] || fail "$1: expected '$3', got '$2'"; }

# OCI labels.
expect title "$(label org.opencontainers.image.title)" "via-rail-gtfs-rt"
[ -n "$(label org.opencontainers.image.description)" ] || fail "description label is empty"
expect source "$(label org.opencontainers.image.source)" "https://github.com/TracksideTransport/VIA-Rail-GTFS-RT"
expect licenses "$(label org.opencontainers.image.licenses)" "AGPL-3.0-only"
expect version "$(label org.opencontainers.image.version)" "$VERSION"
expect revision "$(label org.opencontainers.image.revision)" "$REVISION"
expect data-attribution "$(label ca.viarail.data-attribution)" \
  "Contains information licensed under the Open Government Licence - Canada v2.0 (VIA Rail Canada)"

# Runtime config.
expect os "$(inspect '{{.Os}}')" "linux"
expect architecture "$(inspect '{{.Architecture}}')" "$ARCH"
expect user "$(inspect '{{.Config.User}}')" "65532:65532"
expect entrypoint "$(inspect '{{json .Config.Entrypoint}}')" '["/via-rail-gtfs-rt"]'
expect cmd "$(inspect '{{json .Config.Cmd}}')" 'null'
expect ports "$(inspect '{{json .Config.ExposedPorts}}')" '{"8080/tcp":{}}'
# No VOLUME: some platforms reject it. Callers mount /data themselves.
expect volumes "$(inspect '{{json .Config.Volumes}}')" 'null'

# Files: the binary is static, and the notices copied from this repository are byte-identical.
docker create --name "$CONTAINER" "$IMAGE" >/dev/null
docker cp "$CONTAINER:/via-rail-gtfs-rt" "$WORKDIR/via-rail-gtfs-rt" >/dev/null \
  || fail "/via-rail-gtfs-rt is missing"
kind="$(file -b "$WORKDIR/via-rail-gtfs-rt")"
[[ "$kind" == ELF* ]] || fail "/via-rail-gtfs-rt is not an ELF binary: $kind"
[[ "$kind" =~ static(-pie)?\ linked|statically\ linked ]] \
  || fail "/via-rail-gtfs-rt is not statically linked: $kind"
for pair in "LICENSE:LICENSE" "THIRD_PARTY_LICENSES.html:THIRD_PARTY_LICENSES.html"; do
  repo_file="${pair%%:*}"
  image_file="${pair#*:}"
  docker cp "$CONTAINER:/licenses/$image_file" "$WORKDIR/$image_file" >/dev/null \
    || fail "/licenses/$image_file is missing"
  cmp -s "$ROOT/$repo_file" "$WORKDIR/$image_file" \
    || fail "/licenses/$image_file differs from $repo_file"
done

printf 'Release image contract verified: %s (%s, %s, %s)\n' "$IMAGE" "$VERSION" "$REVISION" "$ARCH"
