#!/usr/bin/env bash
# Select and verify the release identity for .github/workflows/release.yml.
#
#   release-context.sh select EVENT_NAME REF_TYPE REF_NAME PUBLISH_INPUT OUTPUT_FILE
#   release-context.sh verify TAG SOURCE_DIR OUTPUT_FILE
#
# select decides whether a run publishes. Only two runs publish:
#   - a push of a tag vMAJOR.MINOR.PATCH[-PRERELEASE], and
#   - a manual run dispatched ON such a tag (`--ref vX.Y.Z`) with the input publish=true, which
#     re-runs the release of that exact tag (for example after a registry outage).
# Every other manual run is a dry run (publish=false): it builds, tests, and scans but pushes
# nothing. A dry run on a tag verifies that tag's metadata; a dry run on a branch builds the
# branch head with the version label "dry-run". Any other event is refused, so a pull request can
# never reach the publishing jobs.
#
# It writes tag=, version=, prerelease= and publish= lines to OUTPUT_FILE ($GITHUB_OUTPUT).
#
# verify checks that SOURCE_DIR's HEAD is exactly TAG's commit and that the release metadata
# (Cargo version, changelog, notices) matches, then writes revision=<full sha>.

set -euo pipefail

usage() {
  printf '%s\n' \
    'usage: release-context.sh select EVENT_NAME REF_TYPE REF_NAME PUBLISH_INPUT OUTPUT_FILE' \
    '       release-context.sh verify TAG SOURCE_DIR OUTPUT_FILE' >&2
  exit 2
}

# Semantic version tag with an optional pre-release (no build metadata).
TAG_RE='^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'

is_release_tag() { [[ "$1" =~ $TAG_RE ]]; }

require_tag() {
  is_release_tag "$1" || {
    printf 'invalid release tag: %s\n' "$1" >&2
    return 1
  }
}

emit_tag() { # emit_tag TAG PUBLISH OUTPUT_FILE
  local tag="$1" publish="$2" output_file="$3" prerelease=false
  require_tag "$tag"
  [[ "$tag" == *-* ]] && prerelease=true
  printf 'tag=%s\nversion=%s\nprerelease=%s\npublish=%s\n' \
    "$tag" "${tag#v}" "$prerelease" "$publish" >>"$output_file"
}

command="${1:-}"
case "$command" in
  select)
    [ "$#" -eq 6 ] || usage
    event_name="$2"
    ref_type="$3"
    ref_name="$4"
    publish_input="$5"
    output_file="$6"

    case "$event_name" in
      push)
        [ "$ref_type" = tag ] || {
          printf 'a release push must be a tag push, got a %s push\n' "$ref_type" >&2
          exit 1
        }
        emit_tag "$ref_name" true "$output_file"
        ;;
      workflow_dispatch)
        case "$publish_input" in
          true)
            [ "$ref_type" = tag ] || {
              printf 'publish=true needs a run dispatched on a release tag (--ref vX.Y.Z), got %s %s\n' \
                "$ref_type" "$ref_name" >&2
              exit 1
            }
            emit_tag "$ref_name" true "$output_file"
            ;;
          false)
            if [ "$ref_type" = tag ]; then
              emit_tag "$ref_name" false "$output_file"
            else
              printf 'tag=\nversion=dry-run\nprerelease=false\npublish=false\n' >>"$output_file"
            fi
            ;;
          *)
            printf 'publish input must be true or false, got: %s\n' "$publish_input" >&2
            exit 1
            ;;
        esac
        ;;
      *)
        printf 'unsupported release event: %s\n' "$event_name" >&2
        exit 1
        ;;
    esac
    ;;
  verify)
    [ "$#" -eq 4 ] || usage
    tag="$2"
    source_dir="$3"
    output_file="$4"
    require_tag "$tag"
    [ -e "$source_dir/.git" ] || {
      printf 'release source is not a Git checkout: %s\n' "$source_dir" >&2
      exit 1
    }
    tag_revision="$(git -C "$source_dir" rev-parse --verify "refs/tags/$tag^{commit}")"
    source_revision="$(git -C "$source_dir" rev-parse --verify HEAD)"
    [ "$source_revision" = "$tag_revision" ] || {
      printf 'release source HEAD %s does not equal %s at %s\n' "$source_revision" "$tag" "$tag_revision" >&2
      exit 1
    }
    "$source_dir/scripts/check-release-metadata.sh" "${tag#v}" "$tag"
    printf 'revision=%s\n' "$source_revision" >>"$output_file"
    ;;
  *)
    usage
    ;;
esac
