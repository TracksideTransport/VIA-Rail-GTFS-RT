#!/usr/bin/env bash
# Offline contract tests for the release helpers in scripts/ and the release rulesets. Every Git
# repository, registry answer and report is a local fixture, so this needs no network, registry
# or credentials. Needs bash, git and jq. CI runs it in the "Release-control tests" job.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CONTEXT="$ROOT/scripts/release-context.sh"
POLICY="$ROOT/scripts/release-vulnerability-policy.sh"
ASSEMBLE="$ROOT/scripts/assemble-release-manifest.sh"
NOTES="$ROOT/scripts/extract-release-notes.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
expect_fail() { "$@" >/dev/null 2>&1 && fail "command unexpectedly succeeded: $*"; return 0; }
assert_line() { grep -Fqx -- "$2" "$1" || fail "missing line '$2' in $1"; }

# --- release-context.sh select: only a tag push or publish=true on a tag publishes. -----------
out="$TMP/select.out"
select_ok() { : >"$out"; "$CONTEXT" select "$@" "$out"; }

select_ok push tag v1.2.3 ''
assert_line "$out" 'tag=v1.2.3'
assert_line "$out" 'version=1.2.3'
assert_line "$out" 'prerelease=false'
assert_line "$out" 'publish=true'

select_ok push tag v0.2.0-rc.1 ''
assert_line "$out" 'version=0.2.0-rc.1'
assert_line "$out" 'prerelease=true'
assert_line "$out" 'publish=true'

select_ok workflow_dispatch tag v2.0.0 true
assert_line "$out" 'tag=v2.0.0'
assert_line "$out" 'publish=true'

select_ok workflow_dispatch tag v2.0.0 false
assert_line "$out" 'tag=v2.0.0'
assert_line "$out" 'publish=false'

select_ok workflow_dispatch branch main false
assert_line "$out" 'tag='
assert_line "$out" 'version=dry-run'
assert_line "$out" 'publish=false'

expect_fail "$CONTEXT" select workflow_dispatch branch main true "$out"
# A branch that happens to be named like a release tag never publishes.
expect_fail "$CONTEXT" select workflow_dispatch branch v1.2.3 true "$out"
expect_fail "$CONTEXT" select push branch v1.2.3 '' "$out"
select_ok workflow_dispatch branch v1.2.3 false
assert_line "$out" 'version=dry-run'
expect_fail "$CONTEXT" select workflow_dispatch tag v2.0.0 '' "$out"
expect_fail "$CONTEXT" select workflow_dispatch tag v2.0.0 yes "$out"
expect_fail "$CONTEXT" select workflow_dispatch tag latest true "$out"
expect_fail "$CONTEXT" select push branch main '' "$out"
expect_fail "$CONTEXT" select push tag latest '' "$out"
expect_fail "$CONTEXT" select pull_request branch feature true "$out"
expect_fail "$CONTEXT" select schedule branch main '' "$out"
for bad in v1.2 v01.2.3 v1.2.3+build 1.2.3 v1.2.3- v1.2.3-rc..1 'v1.2.3 '; do
  expect_fail "$CONTEXT" select push tag "$bad" '' "$out"
done

# --- release-context.sh verify: the checkout must be exactly the tag's commit. ----------------
repo="$TMP/repo"
git init -q "$repo"
git -C "$repo" config user.email test@example.invalid
git -C "$repo" config user.name 'Release Controls Test'
git -C "$repo" config commit.gpgsign false
git -C "$repo" config tag.gpgsign false
mkdir -p "$repo/scripts"
printf 'ok\n' >"$repo/payload"
# The fixture metadata check passes unless a marker file exists next to the repository root.
# shellcheck disable=SC2016
printf '#!/usr/bin/env bash\nset -euo pipefail\ntest ! -e "$(dirname "$0")/../metadata-fails"\n' \
  >"$repo/scripts/check-release-metadata.sh"
chmod +x "$repo/scripts/check-release-metadata.sh"
git -C "$repo" add .
git -C "$repo" commit -qm initial
git -C "$repo" tag -a v1.2.3 -m v1.2.3
tag_sha="$(git -C "$repo" rev-parse 'v1.2.3^{commit}')"

verify_out="$TMP/verify.out"
"$CONTEXT" verify v1.2.3 "$repo" "$verify_out"
assert_line "$verify_out" "revision=$tag_sha"
test "${#tag_sha}" -eq 40 || fail 'fixture SHA is not full length'

printf 'new\n' >>"$repo/payload"
git -C "$repo" commit -qam second
expect_fail "$CONTEXT" verify v1.2.3 "$repo" "$verify_out"
expect_fail "$CONTEXT" verify v9.9.9 "$repo" "$verify_out"
git -C "$repo" checkout -q --detach v1.2.3
touch "$repo/metadata-fails"
expect_fail "$CONTEXT" verify v1.2.3 "$repo" "$verify_out"
rm "$repo/metadata-fails"
expect_fail "$CONTEXT" verify v1.2.3 "$TMP/not-a-repo" "$verify_out"

# --- extract-release-notes.sh ---------------------------------------------------------------
notes_root="$TMP/notes"
mkdir -p "$notes_root/scripts"
cp "$NOTES" "$notes_root/scripts/"
cat >"$notes_root/CHANGELOG.md" <<'EOF'
# Changelog

## [Unreleased]

- Pending.

## [1.1.0] - 2026-12-01

### Added

- Thing one.

## [1.0.0] - 2026-11-30

- First.

## [0.9.0] - 2026-11-01

[1.1.0]: https://example.invalid/compare/v1.0.0...v1.1.0
EOF
"$notes_root/scripts/extract-release-notes.sh" 1.1.0 "$TMP/notes-1.1.0.md"
assert_line "$TMP/notes-1.1.0.md" '- Thing one.'
grep -Fq 'First.' "$TMP/notes-1.1.0.md" && fail 'release notes leaked the next section'
grep -Fq 'Pending.' "$TMP/notes-1.1.0.md" && fail 'release notes leaked the Unreleased section'
"$notes_root/scripts/extract-release-notes.sh" 1.0.0 "$TMP/notes-1.0.0.md"
assert_line "$TMP/notes-1.0.0.md" '- First.'
expect_fail "$notes_root/scripts/extract-release-notes.sh" 0.9.0 "$TMP/notes-0.9.0.md"
expect_fail "$notes_root/scripts/extract-release-notes.sh" 2.0.0 "$TMP/notes-2.0.0.md"
# A dot in the version is literal, not "any character".
expect_fail "$notes_root/scripts/extract-release-notes.sh" 1x1.0 "$TMP/notes-x.md"

# --- release-vulnerability-policy.sh --------------------------------------------------------
clean="$TMP/clean.json"
unfixed="$TMP/unfixed.json"
fixed_low="$TMP/fixed-low.json"
malformed="$TMP/malformed.json"
printf '{"matches":[]}\n' >"$clean"
printf '%s\n' '{"matches":[{"vulnerability":{"id":"CVE-2026-0001","severity":"High","fix":{"versions":[]}},"artifact":{"name":"libdemo","version":"1.0.0"}}]}' >"$unfixed"
printf '%s\n' '{"matches":[{"vulnerability":{"id":"CVE-2026-0002","severity":"Low","fix":{"versions":["2.0.0"]}},"artifact":{"name":"libdemo","version":"1.0.0"}}]}' >"$fixed_low"
printf '%s\n' '{"matches":[{"vulnerability":{"id":"CVE-2026-0001","severity":3,"fix":{"versions":[""]}},"artifact":{"name":"","version":null}}]}' >"$malformed"

summary="$TMP/summary.txt"
"$POLICY" summarize "$clean" "$summary"
test "$(cat "$summary")" = $'ID\tSEVERITY\tARTIFACT\tINSTALLED\tFIXED' || fail 'clean summary changed'
"$POLICY" enforce "$clean" >/dev/null
"$POLICY" summarize "$unfixed" "$summary"
assert_line "$summary" $'CVE-2026-0001\tHigh\tlibdemo\t1.0.0\tnone available'
"$POLICY" summarize "$fixed_low" "$summary"
assert_line "$summary" $'CVE-2026-0002\tLow\tlibdemo\t1.0.0\t2.0.0'
# Zero matches: unfixed and low-severity matches fail too.
expect_fail "$POLICY" enforce "$unfixed"
expect_fail "$POLICY" enforce "$fixed_low"
expect_fail "$POLICY" summarize "$malformed" "$summary"
expect_fail "$POLICY" enforce "$malformed"
expect_fail "$POLICY" enforce "$TMP/missing.json"

valid_sbom="$TMP/valid.spdx.json"
empty_sbom="$TMP/empty.spdx.json"
not_spdx="$TMP/not-spdx.json"
bad_sbom="$TMP/bad.spdx.json"
printf '%s\n' '{"spdxVersion":"SPDX-2.3","packages":[{"name":"demo"}]}' >"$valid_sbom"
printf '%s\n' '{"spdxVersion":"SPDX-2.3","packages":[]}' >"$empty_sbom"
printf '%s\n' '{"bomFormat":"CycloneDX","packages":[{"name":"demo"}]}' >"$not_spdx"
printf '%s\n' '[]' >"$bad_sbom"
"$POLICY" validate-sbom "$valid_sbom"
expect_fail "$POLICY" validate-sbom "$empty_sbom"
expect_fail "$POLICY" validate-sbom "$not_spdx"
expect_fail "$POLICY" validate-sbom "$bad_sbom"

digest="sha256:$(printf 'a%.0s' {1..64})"
digest_file="$TMP/digest.txt"
"$POLICY" write-digest "$digest" "$digest_file"
assert_line "$digest_file" "$digest"
test "$(wc -l <"$digest_file" | tr -d ' ')" = 1 || fail 'digest record must have one line'
expect_fail "$POLICY" write-digest "${digest%a}A" "$digest_file"
expect_fail "$POLICY" write-digest sha256:abc "$digest_file"

# --- assemble-release-manifest.sh, against a fake docker ------------------------------------
# Retry a silent inspect failure, create only when the version tag is absent, accept an existing
# tag whose digests match, refuse one whose digests differ, and never move X.Y or latest for a
# pre-release.
export RELEASE_MANIFEST_INSPECT_SLEEP=0
AMD64="sha256:$(printf '1%.0s' {1..64})"
ARM64="sha256:$(printf '2%.0s' {1..64})"
INDEX="sha256:$(printf '3%.0s' {1..64})"
OTHER="sha256:$(printf '4%.0s' {1..64})"
printf '%s\n' "$AMD64" >"$TMP/amd64"
printf '%s\n' "$ARM64" >"$TMP/arm64"
mkdir -p "$TMP/bin" "$TMP/docker-state"
export DOCKER_LOG="$TMP/docker.log"
export DOCKER_STATE="$TMP/docker-state"
cat >"$TMP/bin/docker" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"$DOCKER_LOG"
if [ "$1 $2 $3" = "buildx imagetools create" ]; then
  printf 'create %s\n' "$*" >>"$DOCKER_STATE/events"
  exit 0
fi
if [ "$1 $2 $3" != "buildx imagetools inspect" ]; then
  printf 'unexpected docker command: %s\n' "$*" >&2
  exit 99
fi
ref="$4"
raw=0
if [ "${5:-}" = --raw ]; then
  raw=1
fi
n=0
if [ -f "$DOCKER_STATE/inspects" ]; then
  n="$(wc -l <"$DOCKER_STATE/inspects" | tr -d ' ')"
fi
printf '%s %s\n' "$ref" "$raw" >>"$DOCKER_STATE/inspects"
mode="$(cat "$DOCKER_STATE/mode")"
case "$mode" in
  retry255)
    [ "$n" -ge 2 ] || exit 255
    ;;
  always255) exit 255 ;;
  absent-then-ok)
    if [ "$n" -lt 1 ]; then
      printf 'manifest unknown\n' >&2
      exit 1
    fi
    ;;
  denied-then-ok)
    if [ "$n" -lt 2 ]; then
      printf 'requested access to the resource is denied\n' >&2
      exit 1
    fi
    ;;
  mismatch | latest-drift) ;;
  *)
    printf 'bad mode %s\n' "$mode" >&2
    exit 99
    ;;
esac
if [ "$raw" -eq 1 ]; then
  if [ "$mode" = mismatch ]; then
    cat "$DOCKER_STATE/bad.json"
  else
    cat "$DOCKER_STATE/good.json"
  fi
  exit 0
fi
digest="$(cat "$DOCKER_STATE/index")"
if [ "$mode" = latest-drift ] && [[ "$ref" == *:latest ]]; then
  digest="$(cat "$DOCKER_STATE/other")"
fi
printf 'Digest: %s\n' "$digest"
EOF
chmod +x "$TMP/bin/docker"
printf '{"manifests":[{"digest":"%s","platform":{"os":"linux","architecture":"amd64"}},{"digest":"%s","platform":{"os":"linux","architecture":"arm64"}}]}\n' \
  "$AMD64" "$ARM64" >"$DOCKER_STATE/good.json"
printf '{"manifests":[{"digest":"%s","platform":{"os":"linux","architecture":"amd64"}},{"digest":"%s","platform":{"os":"linux","architecture":"arm64"}}]}\n' \
  "$OTHER" "$ARM64" >"$DOCKER_STATE/bad.json"
printf '%s\n' "$INDEX" >"$DOCKER_STATE/index"
printf '%s\n' "$OTHER" >"$DOCKER_STATE/other"

reset_docker() {
  : >"$DOCKER_LOG"
  : >"$DOCKER_STATE/events"
  rm -f "$DOCKER_STATE/inspects"
  printf '%s\n' "$1" >"$DOCKER_STATE/mode"
}

create_count() {
  grep -c '^create ' "$DOCKER_STATE/events" || true
}

run_assemble() { # run_assemble VERSION
  : >"$TMP/github-output"
  PATH="$TMP/bin:$PATH" GITHUB_OUTPUT="$TMP/github-output" \
    "$ASSEMBLE" ghcr.io/example/app "$1" "$TMP/amd64" "$TMP/arm64" digest \
    >"$TMP/assemble.out" 2>"$TMP/assemble.err"
}

reset_docker retry255
run_assemble 1.2.3
assert_line "$TMP/github-output" "digest=$INDEX"
test "$(create_count)" = 0 || fail 'retry of a matching tag must not create'
grep -q 'with no message' "$TMP/assemble.err" || fail 'silent inspect failure was not reported'

reset_docker absent-then-ok
run_assemble 1.2.3
assert_line "$TMP/github-output" "digest=$INDEX"
test "$(create_count)" = 1 || fail 'absent tag was not created once'
grep -Fq -- '--tag ghcr.io/example/app:1.2.3 --tag ghcr.io/example/app:1.2 --tag ghcr.io/example/app:latest' \
  "$DOCKER_STATE/events" || fail 'a release must tag X.Y.Z, X.Y and latest'
grep -Fq 'ghcr.io/example/app:latest 0' "$DOCKER_STATE/inspects" || fail 'latest was not verified'

reset_docker absent-then-ok
run_assemble 1.3.0-rc.1
assert_line "$TMP/github-output" "digest=$INDEX"
test "$(create_count)" = 1 || fail 'absent pre-release tag was not created once'
grep -Fq -- '--tag ghcr.io/example/app:1.3.0-rc.1 ghcr.io' "$DOCKER_STATE/events" \
  || fail 'a pre-release must get only its own tag'
grep -Eq ':(1\.3|latest) ' "$DOCKER_STATE/inspects" && fail 'a pre-release must not touch X.Y or latest'

reset_docker denied-then-ok
run_assemble 1.2.3
assert_line "$TMP/github-output" "digest=$INDEX"
test "$(create_count)" = 0 || fail 'denied must be retried, not treated as absent'

reset_docker mismatch
set +e
run_assemble 1.2.3
mismatch_status=$?
set -e
test "$mismatch_status" -ne 0 || fail 'mismatch must fail'
grep -q 'refusing to overwrite it' "$TMP/assemble.err" || fail 'mismatch must refuse'
test "$(create_count)" = 0 || fail 'mismatch must not create'

reset_docker latest-drift
set +e
run_assemble 1.2.3
drift_status=$?
set -e
test "$drift_status" -ne 0 || fail 'latest drift must fail'
grep -q ':latest resolved to' "$TMP/assemble.err" || fail 'drifting latest tag must fail'

reset_docker always255
set +e
run_assemble 1.2.3
always_status=$?
set -e
test "$always_status" -eq 255 || fail "persistent silent inspect should exit 255, got $always_status"
test "$(create_count)" = 0 || fail 'unreadable tag must not be created'

expect_fail run_assemble 1.2
expect_fail run_assemble v1.2.3

# --- rulesets and workflows agree -----------------------------------------------------------
# Every check the main ruleset requires must be a ci.yml job name. A renamed job would leave a
# required check that never reports, which blocks every pull request.
CI="$ROOT/.github/workflows/ci.yml"
while IFS= read -r check; do
  grep -Fqx "    name: $check" "$CI" \
    || fail "required check '$check' in .github/rulesets/main.json is not a ci.yml job name"
done < <(jq -r '.rules[] | select(.type == "required_status_checks")
  | .parameters.required_status_checks[].context' "$ROOT/.github/rulesets/main.json")

# The immutable-tag ruleset must cover exactly the tags that start a release.
grep -Fqx "      - 'v*.*.*'" "$ROOT/.github/workflows/release.yml" \
  || fail 'release.yml no longer triggers on v*.*.* tags'
jq -e '.conditions.ref_name.include == ["refs/tags/v*.*.*"]
  and ([.rules[].type] | sort) == ["deletion", "update"]
  and .bypass_actors == []' "$ROOT/.github/rulesets/release-tags.json" >/dev/null \
  || fail 'release-tags ruleset must block deletion and update of refs/tags/v*.*.* for everyone'

# release.yml must not run on pull requests.
grep -Eq '^  pull_request' "$ROOT/.github/workflows/release.yml" \
  && fail 'release.yml must not trigger on pull requests'

printf 'release-control tests passed\n'
