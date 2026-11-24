#!/usr/bin/env bash
# Container smoke test. Builds nothing: it runs an already built image against a LOCAL fake VIA
# upstream (tests/fixtures served over plain HTTP) and checks the HTTP surface.
#
#   scripts/smoke.sh via-rail-gtfs-rt:dev
#
# It never contacts VIA Rail's real hosts. Needs docker, curl and python3. Decoding the tracker
# feed needs a `protoc` (PATH, or PROTOC); without one that check is skipped with a message.
#
# On Docker Desktop the container reaches the host's loopback through host.docker.internal. On
# Linux, host-gateway is the docker bridge address, so set SMOKE_UPSTREAM_BIND to an address the
# container can reach (for example 0.0.0.0 on a machine you trust, or the bridge IP).
set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo "usage: $0 <image>" >&2
    exit 2
fi
image=$1

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
fixtures="$repo_root/tests/fixtures"
upstream_bind=${SMOKE_UPSTREAM_BIND:-127.0.0.1}
ready_timeout=120

suffix="$$-$RANDOM"
container="via-smoke-$suffix"
volume="via-smoke-data-$suffix"
workdir=$(mktemp -d)
server_pid=""
started=0

cleanup() {
    local rc=$?
    set +e
    if [[ $rc -ne 0 && $started -eq 1 ]]; then
        echo "--- container logs (stderr) ---" >&2
        docker logs "$container" 2>&1 >/dev/null | tail -n 60 >&2
        echo "-------------------------------" >&2
        echo "SMOKE FAILED" >&2
    fi
    docker rm -f "$container" >/dev/null 2>&1
    docker volume rm -f "$volume" >/dev/null 2>&1
    if [[ -n "$server_pid" ]]; then
        kill "$server_pid" >/dev/null 2>&1
        wait "$server_pid" >/dev/null 2>&1
    fi
    rm -rf "$workdir"
    exit "$rc"
}
trap cleanup EXIT

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

free_port() {
    python3 -I -c 'import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()'
}

[[ -f "$fixtures/allData.json" && -f "$fixtures/viarail.zip" ]] || fail "fixtures missing in $fixtures"
docker image inspect "$image" >/dev/null 2>&1 || fail "image $image not found locally (build it first)"

# 1. Fake upstream: the committed fixtures, served from a temp directory.
upstream_port=$(free_port)
(cd "$workdir" && exec python3 -I -m http.server --bind "$upstream_bind" "$upstream_port" \
    --directory "$fixtures") >"$workdir/upstream.log" 2>&1 &
server_pid=$!
for _ in $(seq 1 50); do
    curl -fsS -o /dev/null "http://127.0.0.1:$upstream_port/allData.json" 2>/dev/null && break
    sleep 0.1
done
curl -fsS -o /dev/null "http://127.0.0.1:$upstream_port/allData.json" || fail "fake upstream did not start"
echo "fake upstream on $upstream_bind:$upstream_port (tests/fixtures)"

# 2. The service, hardened the way compose.yaml runs it.
host_port=$(free_port)
docker volume create "$volume" >/dev/null
docker run -d --name "$container" \
    --read-only \
    --cap-drop ALL \
    --security-opt no-new-privileges:true \
    --mount "type=volume,source=$volume,destination=/data" \
    --add-host=host.docker.internal:host-gateway \
    -e "VIA_TRACKER_URL=http://host.docker.internal:$upstream_port/allData.json" \
    -e "VIA_STATIC_URL=http://host.docker.internal:$upstream_port/viarail.zip" \
    -e VIA_STALE_SECS=31536000 \
    -e VIA_POLL_SECS=5 \
    -p "127.0.0.1:$host_port:8080" \
    "$image" >/dev/null
started=1
base="http://127.0.0.1:$host_port"

# 3. Wait for /readyz.
ready=0
for _ in $(seq 1 "$ready_timeout"); do
    if [[ "$(docker inspect -f '{{.State.Running}}' "$container")" != "true" ]]; then
        fail "container exited before becoming ready"
    fi
    if curl -fsS -o /dev/null --max-time 2 "$base/readyz" 2>/dev/null; then
        ready=1
        break
    fi
    sleep 1
done
[[ $ready -eq 1 ]] || fail "/readyz not 200 within ${ready_timeout}s"
echo "/readyz is 200: $(curl -fsS "$base/readyz")"

# 4. The four current files.
find_protoc() {
    if [[ -n "${PROTOC:-}" ]]; then
        echo "$PROTOC"
    elif command -v protoc >/dev/null 2>&1; then
        command -v protoc
    fi
}
protoc_bin=$(find_protoc || true)

fetch() { # fetch <path> <name>: body in $workdir/<name>, headers in $workdir/<name>.h
    local code
    code=$(curl -sS -o "$workdir/$2" -D "$workdir/$2.h" -w '%{http_code}' "$base$1")
    [[ "$code" == "200" ]] || fail "GET $1 returned $code"
    [[ -s "$workdir/$2" ]] || fail "GET $1 returned an empty body"
}

header() { # header <name> <header-name>: value of a response header, CR stripped
    awk -F': ' -v want="$(echo "$2" | tr '[:upper:]' '[:lower:]')" \
        'tolower($1) == want { sub(/\r$/, "", $2); print $2; exit }' "$workdir/$1.h"
}

expect_header() { # expect_header <name> <header-name> <expected-value>
    local got
    got=$(header "$1" "$2")
    [[ "$got" == "$3" ]] || fail "$1: header $2 is '$got', expected '$3'"
}

attribution="Contains information licensed under the Open Government Licence - Canada v2.0 (VIA Rail Canada)"
for spec in static.zip:application/zip trip-updates.pb:application/x-protobuf \
    vehicle-positions.pb:application/x-protobuf alerts.pb:application/x-protobuf; do
    file=${spec%%:*}
    ctype=${spec##*:}
    fetch "/v1/current/$file" "$file"
    expect_header "$file" content-type "$ctype"
    expect_header "$file" x-data-attribution "$attribution"
    [[ -n "$(header "$file" x-generation-id)" ]] || fail "$file: no X-Generation-Id"
    echo "ok /v1/current/$file ($(wc -c <"$workdir/$file" | tr -d ' ') bytes, generation $(header "$file" x-generation-id))"
done

# 5. An immutable generation file equals the current one it was taken from.
gen=$(header static.zip x-generation-id)
fetch "/v1/generations/$gen/static.zip" generation-static.zip
cmp -s "$workdir/static.zip" "$workdir/generation-static.zip" \
    || fail "/v1/generations/$gen/static.zip differs from /v1/current/static.zip"
echo "ok /v1/generations/$gen/static.zip equals the current static.zip"

# 6. The tracker feed decodes, and holds at least one entity (the fixture trains are matched).
first_byte=$(head -c 1 "$workdir/trip-updates.pb" | od -An -tx1 | tr -d ' \n')
[[ "$first_byte" == "0a" ]] || fail "trip-updates.pb does not start with a FeedMessage header tag (first byte $first_byte)"
if [[ -n "$protoc_bin" ]]; then
    decoded=$("$protoc_bin" --proto_path="$repo_root/proto" \
        --decode=transit_realtime.FeedMessage "$repo_root/proto/gtfs-realtime.proto" \
        <"$workdir/trip-updates.pb") || fail "trip-updates.pb does not decode as a FeedMessage"
    grep -q 'gtfs_realtime_version: "2.0"' <<<"$decoded" || fail "decoded header lacks gtfs_realtime_version 2.0"
    entities=$(grep -c '^entity {' <<<"$decoded" || true)
    [[ "$entities" -ge 1 ]] || fail "trip-updates.pb decodes but has no entities"
    echo "ok trip-updates.pb decodes with $protoc_bin ($entities entities)"
else
    echo "SKIP protobuf decode: no protoc found (set PROTOC or install protobuf); checked size and first byte only"
fi

# 7. Runs as the non-root uid.
user=$(docker inspect -f '{{.Config.User}}' "$container")
[[ "$user" == "65532:65532" ]] || fail "container user is '$user', expected 65532:65532"
echo "ok container user $user"

# 8. SIGTERM shuts it down cleanly.
docker stop -t 15 "$container" >/dev/null
exit_code=$(docker inspect -f '{{.State.ExitCode}}' "$container")
[[ "$exit_code" == "0" ]] || fail "exit code after SIGTERM is $exit_code, expected 0"
echo "ok SIGTERM exit code 0"

echo "SMOKE OK"
