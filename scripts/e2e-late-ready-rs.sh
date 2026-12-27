#!/usr/bin/env bash
# Readiness-watcher e2e: a healthy grain that boots SLOWER than its
# readiness gate must still become ready (late), not wedge at `starting`.
#
# The fixture (scripts/fixtures/late-ready) binds http.sock 8s after
# launch against a 2s ready_secs gate. Pre-fix, the supervisor's
# watcher returned at the deadline and nothing ever promoted the
# instance: the process kept serving while the control plane said
# `starting` forever — wake-on-demand 503'd, offer replay skipped the
# grain, and only a manual stop+restart recovered it (seen live on a
# cold-cache host where mealie bound session.sock 4s after a 120s
# gate). Post-fix, a missed gate is an alert: the watcher keeps
# polling while ITS child is alive, marks ready late, and retires if
# the incarnation is superseded.
#
# Asserts:
#   1. past the gate, pre-bind: status is still `starting` (we really
#      are exercising the late path, not a fast boot)
#   2. the grain becomes `ready` with no manual intervention
#   3. the HTTP proxy serves it (the wedge's visible symptom is gone)
#   4. a restart of the instance also reaches ready (fresh watcher per
#      incarnation; a stale watcher must not interfere)
set -euo pipefail
cd "$(dirname "$0")/.."

PORT=${PORT:-7811}
DATA_DIR=${DATA_DIR:-/tmp/darude-e2e-late-ready}
LOG=/tmp/darude-e2e-late-ready.log
COOKIES=/tmp/darude-e2e-late-ready.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}
FIX=scripts/fixtures/late-ready

# shellcheck disable=SC1091
. scripts/lib-e2e.sh

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd..."
  (cd platformd-rs && cargo build --release --bin platformd) || { echo "FAIL: cargo build"; exit 1; }
fi

e2e_rm_data_dir "$DATA_DIR"
rm -f "$COOKIES"
# Anchored: a bare -f "$BIN" also matches THIS script's own shell when
# BIN was passed on the command line (env assignment in the cmdline).
pkill -9 -f "^$BIN" 2>/dev/null || true
sleep 1

# The watcher is isolation-agnostic; the fixture is a busybox+socat image
# (packed by scripts/pack-first-party.sh) and runs on whatever tier the host
# has — gVisor by default.
# DARUDE_PATH_PROXY: this suite drives the grain via /app/<id>/ (curl
# can't do the subdomain cookie handoff), which is opt-in.
DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" DARUDE_WORKSPACE="$(pwd)" \
  DARUDE_PATH_PROXY="${DARUDE_PATH_PROXY:-1}" \
  "$BIN" > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -9 -f /darude/bin/ 2>/dev/null || true" EXIT

for _ in $(seq 1 30); do
  curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && break
  sleep 1
done
SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }
curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created"

api() { curl -sf -b "$COOKIES" "$@"; }

api -X POST -H 'content-type: application/json' \
  --data "{\"appDir\":\"$FIX\",\"provision\":false}" "http://localhost:$PORT/api/apps" >/dev/null
PKG=$(find_package "$COOKIES" "$PORT" late-ready)
[ -n "$PKG" ] || { echo "FAIL: fixture not installed"; exit 1; }
IID=$(api -X POST -H 'content-type: application/json' --data '{}' \
  "http://localhost:$PORT/api/apps/$PKG/launch" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
[ -n "$IID" ] || { echo "FAIL: launch"; tail -40 "$LOG"; exit 1; }
echo "PASS: fixture launched ($IID)"

status() {
  api "http://localhost:$PORT/api/instances" | python3 -c "
import sys, json
a = json.load(sys.stdin)
m = [i['status'] for i in a if i['id'] == '$IID']
print(m[0] if m else 'gone')"
}

# --- 1. past the 2s gate, before the 8s bind: still starting --------
sleep 4
ST=$(status)
[ "$ST" = "starting" ] || { echo "FAIL: expected starting past the gate, got '$ST' (fixture too fast?)"; exit 1; }
echo "PASS: past the gate the grain is still starting (late path exercised)"

# --- 2. becomes ready late, hands-off ---------------------------------
READY=0
for _ in $(seq 1 30); do
  [ "$(status)" = "ready" ] && { READY=1; break; }
  sleep 1
done
[ "$READY" = 1 ] || { echo "FAIL: never became ready — wedged at '$(status)'"; tail -20 "$LOG"; exit 1; }
echo "PASS: marked ready late, no intervention"

# --- 3. the proxy serves it (any subpath; the bare /app/<id>/ root
# doesn't match the *rest route) ---------------------------------------
# Brief retry: the ready flip and the proxy's view of it can be a
# beat apart right at the late transition; serving is what's under
# test, not the first millisecond after readiness.
BODY=""
for _ in 1 2 3 4 5; do
  BODY=$(api "http://localhost:$PORT/app/$IID/hello" || true)
  [ "$BODY" = "ok" ] && break
  sleep 1
done
[ "$BODY" = "ok" ] || { echo "FAIL: proxy body '$BODY'"; exit 1; }
echo "PASS: HTTP proxy serves the grain"

# --- 4. restart: fresh watcher, same late-ready behavior --------------
api -X POST "http://localhost:$PORT/api/instances/$IID/stop" >/dev/null
for _ in $(seq 1 15); do
  [ "$(status)" = "stopped" ] && break
  sleep 1
done
api -X POST "http://localhost:$PORT/api/instances/$IID/restart" >/dev/null
READY=0
for _ in $(seq 1 30); do
  [ "$(status)" = "ready" ] && { READY=1; break; }
  sleep 1
done
[ "$READY" = 1 ] || { echo "FAIL: not ready after restart — '$(status)'"; tail -20 "$LOG"; exit 1; }
echo "PASS: restart incarnation also ready (stale watcher retired)"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo
echo "OK — a slow-but-healthy boot lands ready late instead of wedging at starting."
