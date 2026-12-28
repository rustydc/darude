#!/usr/bin/env bash
# Apache Wave (a real third-party JVM app) against Rust platformd.
#
# What this covers that the other e2es don't:
#   - installing a third-party app by appDir (POST /api/apps),
#   - a *foreign* app that serves HTTP on a TCP port rather than binding
#     $DARUDE_HTTP_SOCKET itself: the platform runs it behind the static
#     ingress bridge (manifest `port: 9898`) and readiness comes from the
#     http.sock the bridge binds,
#   - identity reaching the app through the proxy: Wave's DarudeAuthFilter
#     reads X-Darude-Username and auto-provisions/logs in that account, so a
#     200 on the client page means the header survived the whole path,
#   - the capnp side coming up alongside the web UI (wave-bridge provides
#     wave.v1 over the same session).
#
# Needs apps/wave/img.tar (apps/wave/fetch.sh — a ~33MB upstream download plus
# a JDK). Self-skips when it isn't built, so it's safe in the main e2e chain.

set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

# DARUDE_E2E_REQUIRE_WAVE=1 (CI's e2e-apps leg, which stages the image)
# turns the self-skip into a failure: there, a skip means a broken stage.
if [ ! -f apps/wave/img.tar ]; then
  if [ "${DARUDE_E2E_REQUIRE_WAVE:-0}" = "1" ]; then
    echo "FAIL: apps/wave/img.tar not built and DARUDE_E2E_REQUIRE_WAVE=1"
    exit 1
  fi
  echo "SKIP: apps/wave/img.tar not built (run apps/wave/fetch.sh)"
  exit 0
fi

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-wave}
PORT=${DARUDE_PORT:-7802}
LOG=${LOG:-/tmp/darude-rs-wave.log}
ACOOK=$(mktemp)
BIN=${BIN:-platformd-rs/target/release/platformd}

e2e_rm_data_dir "$DATA_DIR"
e2e_reset "$ACOOK"

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -9 -f \"$BIN\" 2>/dev/null || true; rm -f $ACOOK" EXIT

for _ in $(seq 1 20); do sleep 1; curl -sf "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break; done
TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/setup?token=//')

curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin alice created"

# Install wave via admin (by app dir — the in-workspace install path).
APP_RESP=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"appDir\":\"apps/wave\"}" \
  "http://localhost:$PORT/api/apps")
WAVE_ID=$(echo "$APP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
WAVE_URL=$(echo "$APP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin).get('routeUrl',''))")
[ -n "$WAVE_ID" ] || { echo "FAIL: no instance id; $APP_RESP"; exit 1; }
[ -n "$WAVE_URL" ] || { echo "FAIL: no routeUrl; $APP_RESP"; exit 1; }
echo "PASS: wave installed and provisioned at $WAVE_URL"

# Wave's first boot starts a JVM, loads the shaded server jar and lets Jetty
# come up before the ingress bridge can bind http.sock — the manifest's
# ready_secs budgets for it, so give the poll the same room.
STATUS=unknown
for _ in $(seq 1 180); do
  STATUS=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['status'] for i in a if i['id']=='$WAVE_ID'][0])" 2>/dev/null || echo unknown)
  [ "$STATUS" = "ready" ] && break
  sleep 1
done
[ "$STATUS" = "ready" ] || { echo "FAIL: wave not ready (status=$STATUS)"; tail -40 "$LOG"; exit 1; }
echo "PASS: foreign TCP app reached ready via the ingress bridge's http.sock"

# The launcher must have taken the image path: no host /usr, its own JVM.
# grep reads to EOF (no -q): under pipefail, a -q early exit closes the pipe
# while sed still holds buffered output, sed dies on EPIPE, and a MATCHED
# pattern reports failure — a timing flake seen on hosted CI.
loggrep() { sed -r 's/\x1b\[[0-9;]*m//g' "$LOG" | grep -E "$1" >/dev/null; }
BUNDLE="$DATA_DIR/instances/$WAVE_ID/run/oci-bundle/config.json"
if [ -f "$BUNDLE" ]; then
  python3 - "$BUNDLE" <<'PYEOF' || { echo "FAIL: wave bundle is not a self-contained image"; exit 1; }
import json, sys
c = json.load(open(sys.argv[1]))
dests = {m["destination"] for m in c["mounts"]}
assert "/usr" not in dests, "host /usr bound — wave bundles its own JRE"
assert "/darude/workspace" not in dests, "workspace bound into an image grain"
PYEOF
  echo "PASS: wave runs from its own image rootfs (bundled JRE, no host /usr)"
fi

# Identity through the proxy: DarudeAuthFilter reads X-Darude-Username and
# auto-provisions/logs in that account, so the client page is served (200)
# rather than bounced to Wave's own sign-in.
warm_grain "$ACOOK" "$WAVE_URL"
CODE=$(curl -s -o /tmp/darude-wave-page.html -w '%{http_code}' -b "$ACOOK" "$WAVE_URL")
[ "$CODE" = "200" ] || { echo "FAIL: wave client page returned $CODE"; tail -40 "$LOG"; exit 1; }
grep -qi 'wave' /tmp/darude-wave-page.html \
  || { echo "FAIL: response body doesn't look like Wave's client page"; exit 1; }
rm -f /tmp/darude-wave-page.html
echo "PASS: identity headers (alice) reach the JVM app through the proxy"

# The capnp surface comes up on the same session as the web UI.
loggrep '(session opened|platform channel opened|grain v2: announced).*wave\.v1' \
  || { echo "FAIL: wave-bridge never provided wave.v1"; tail -30 "$LOG"; exit 1; }
echo "PASS: wave-bridge provides wave.v1 alongside the web UI"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo
echo "OK — Rust platformd: Apache Wave (foreign JVM image grain) works end-to-end."
