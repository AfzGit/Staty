#!/bin/sh
# Staty container smoke test.
#
# Builds the Docker image, starts a throwaway container on a local port, checks
# the HTTP surface (health, snapshot JSON, dashboard HTML, 404), prints a
# pass/fail summary and removes only the container it created.
#
# Usage:
#   scripts/smoke-test.sh
#
# Environment overrides:
#   IMAGE=staty:smoke       image tag to build and run
#   PORT=18090              host port mapped to container port 8080
#   HOST_IP=127.0.0.1       host address the published port binds to
#   HOST_MOUNT=/:/host:ro   read-only host root bind mount (set empty to omit)
#   CONTAINER=...           container name (default: staty-smoke-$$)
#   WAIT_SECONDS=30         seconds to wait for /api/healthz
#   SKIP_BUILD=1            skip `docker build` and use an existing image
#
# Requires: docker, curl. python3 is used for JSON validation when available
# (falls back to grep checks).

set -eu

IMAGE="${IMAGE:-staty:smoke}"
PORT="${PORT:-18090}"
HOST_IP="${HOST_IP:-127.0.0.1}"
# `${VAR-default}` (no colon) so HOST_MOUNT="" disables the bind mount.
HOST_MOUNT="${HOST_MOUNT-/:/host:ro}"
CONTAINER="${CONTAINER:-staty-smoke-$$}"
WAIT_SECONDS="${WAIT_SECONDS:-30}"
SKIP_BUILD="${SKIP_BUILD:-0}"

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REPO_DIR=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
BASE_URL="http://${HOST_IP}:${PORT}"

PASS=0
FAIL=0
CONTAINER_STARTED=0

cleanup() {
    if [ "$CONTAINER_STARTED" = "1" ]; then
        docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM

ok() {
    PASS=$((PASS + 1))
    printf 'PASS  %s\n' "$1"
}

bad() {
    FAIL=$((FAIL + 1))
    printf 'FAIL  %s\n' "$1" >&2
}

summary() {
    printf '\nSummary: %d passed, %d failed\n' "$PASS" "$FAIL"
    if [ "$FAIL" -ne 0 ]; then
        printf 'Smoke test FAILED\n' >&2
        exit 1
    fi
    printf 'Smoke test PASSED\n'
}

# ---------------------------------------------------------------------------
# 1. Build
# ---------------------------------------------------------------------------
if [ "$SKIP_BUILD" != "1" ]; then
    printf '==> Building image %s from %s\n' "$IMAGE" "$REPO_DIR"
    if docker build -t "$IMAGE" "$REPO_DIR"; then
        ok "docker build -t $IMAGE ."
    else
        bad "docker build -t $IMAGE ."
        summary
    fi
else
    printf '==> Skipping build (SKIP_BUILD=1), using existing image %s\n' "$IMAGE"
fi

# ---------------------------------------------------------------------------
# 2. Start throwaway container (hardened like docker-compose.yml)
# ---------------------------------------------------------------------------
printf '==> Starting container %s on %s (mount: %s)\n' "$CONTAINER" "$BASE_URL" "${HOST_MOUNT:-none}"
set -- -d --name "$CONTAINER" \
    --read-only \
    --security-opt no-new-privileges:true \
    --cap-drop ALL \
    -p "${HOST_IP}:${PORT}:8080"
if [ -n "$HOST_MOUNT" ]; then
    set -- "$@" -v "$HOST_MOUNT"
fi
if docker run "$@" "$IMAGE" >/dev/null; then
    CONTAINER_STARTED=1
    ok "container started"
else
    bad "container failed to start (port $PORT in use, or container name '$CONTAINER' exists?)"
    summary
fi

# ---------------------------------------------------------------------------
# 3. Wait for /api/healthz
# ---------------------------------------------------------------------------
printf '==> Waiting up to %ss for %s/api/healthz\n' "$WAIT_SECONDS" "$BASE_URL"
elapsed=0
healthy=0
while [ "$elapsed" -lt "$WAIT_SECONDS" ]; do
    if curl -fsS --max-time 2 -o /dev/null "${BASE_URL}/api/healthz" 2>/dev/null; then
        healthy=1
        break
    fi
    # Stop early if our container exited on its own.
    if ! docker ps --format '{{.Names}}' 2>/dev/null | grep -qx "$CONTAINER"; then
        break
    fi
    sleep 1
    elapsed=$((elapsed + 1))
done

if [ "$healthy" != "1" ]; then
    bad "GET /api/healthz did not become ready within ${WAIT_SECONDS}s"
    printf '%s\n' "--- container logs ($CONTAINER) ---" >&2
    docker logs "$CONTAINER" >&2 2>&1 || true
    summary
fi
ok "GET /api/healthz reachable"

# ---------------------------------------------------------------------------
# 4. Health payload
# ---------------------------------------------------------------------------
health_body=$(curl -fsS --max-time 5 "${BASE_URL}/api/healthz" 2>/dev/null || true)
if printf '%s' "$health_body" | grep -q '"status"[[:space:]]*:[[:space:]]*"ok"' \
    && printf '%s' "$health_body" | grep -q '"service"[[:space:]]*:[[:space:]]*"staty"'; then
    ok "healthz reports status=ok, service=staty"
else
    bad "healthz payload unexpected: $health_body"
fi

# ---------------------------------------------------------------------------
# 5. Snapshot JSON
# ---------------------------------------------------------------------------
snapshot_body=$(curl -fsS --max-time 10 "${BASE_URL}/api/snapshot" 2>/dev/null || true)
if [ -n "$snapshot_body" ]; then
    ok "GET /api/snapshot returned a body"
else
    bad "GET /api/snapshot returned an empty body"
fi

if command -v python3 >/dev/null 2>&1; then
    if printf '%s' "$snapshot_body" | python3 -c '
import json, sys
required = [
    "schema_version", "timestamp", "interval_ms", "collection_ms",
    "host", "cpu", "memory", "temperatures", "fans", "voltages",
    "power", "filesystems", "disks", "network", "processes",
]
data = json.load(sys.stdin)
missing = [key for key in required if key not in data]
assert not missing, "missing keys: %s" % ", ".join(missing)
assert data["schema_version"] == 1, "schema_version=%r" % (data["schema_version"],)
for key in ("host", "cpu", "memory", "power", "network", "processes"):
    assert isinstance(data[key], dict), "%s is not an object" % key
for key in ("temperatures", "fans", "voltages", "filesystems", "disks"):
    assert isinstance(data[key], list), "%s is not an array" % key
assert isinstance(data["cpu"].get("usage_pct"), (int, float)), "cpu.usage_pct missing/non-numeric"
assert isinstance(data["memory"].get("total_bytes"), int), "memory.total_bytes missing/non-int"
' >/dev/null 2>&1; then
        ok "snapshot is valid JSON with schema_version=1 and core keys"
    else
        bad "snapshot failed JSON/schema validation"
        printf '%s\n' "$snapshot_body" | head -c 400 >&2 || true
        printf '\n' >&2
    fi
else
    # Portable fallback when python3 is unavailable.
    missing=""
    for key in schema_version timestamp host cpu memory temperatures fans voltages power filesystems disks network processes; do
        if ! printf '%s' "$snapshot_body" | grep -q "\"${key}\""; then
            missing="$missing $key"
        fi
    done
    if [ -z "$missing" ]; then
        ok "snapshot contains core keys (grep fallback, python3 unavailable)"
    else
        bad "snapshot missing keys:$missing"
    fi
fi

# ---------------------------------------------------------------------------
# 6. Dashboard HTML
# ---------------------------------------------------------------------------
index_headers=$(curl -fsS --max-time 5 -o /dev/null -w '%{http_code} %{content_type}' "${BASE_URL}/" 2>/dev/null || true)
case "$index_headers" in
    200*text/html*) ok "GET / returns 200 text/html" ;;
    *) bad "GET / unexpected status/content-type: $index_headers" ;;
esac
index_body=$(curl -fsS --max-time 5 "${BASE_URL}/" 2>/dev/null || true)
if printf '%s' "$index_body" | grep -q 'STATY'; then
    ok "GET / body contains STATY marker"
else
    bad "GET / body does not contain STATY"
fi

# ---------------------------------------------------------------------------
# 7. Unknown route -> 404
# ---------------------------------------------------------------------------
not_found_code=$(curl -sS --max-time 5 -o /dev/null -w '%{http_code}' "${BASE_URL}/__staty_smoke_missing__" 2>/dev/null || true)
if [ "$not_found_code" = "404" ]; then
    ok "GET /__staty_smoke_missing__ returns 404"
else
    bad "unknown route returned HTTP $not_found_code (expected 404)"
fi

summary
