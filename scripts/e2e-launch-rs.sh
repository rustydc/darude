#!/usr/bin/env bash
# Launch-as-capability e2e (path-routed; runs on hosted runners).
#
# Asserts the launch-authority model end to end:
#   1. published default — a non-admin can launch a catalog app
#   2. admin marks the package 'restricted'
#   3. the non-admin's /api/apps now shows launchable=false, and a
#      launch attempt is 403
#   4. admin grants the non-admin a launch cap → launchable=true, launch ok
#   5. admin severs the launch cap (ordinary capability sever) → 403 again
#
# Uses llm-fake as the subject: it launches standalone (no requires
# bindings), so no subdomain handoff is involved.

set -euo pipefail
cd "$(dirname "$0")/.."
source "$(dirname "$0")/lib-e2e.sh"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-launch}
PORT=${DARUDE_PORT:-7796}
LOG=${LOG:-/tmp/darude-rs-launch.log}
ACOOK=$(mktemp); BCOOK=$(mktemp)
BIN=${BIN:-platformd-rs/target/release/platformd}

rm -rf "$DATA_DIR"
pkill -9 -f "$BIN" 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; rm -f $ACOOK $BCOOK" EXIT

for i in $(seq 1 20); do
  sleep 1
  curl -sf "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break
done
TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/setup?token=//')
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }

# admin alice + non-admin bob
curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://localhost:$PORT/api/users" > /dev/null
curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' \
  "http://localhost:$PORT/login" > /dev/null
echo "PASS: admin alice + non-admin bob"

PKG=$(find_package "$ACOOK" "$PORT" llm-fake)
[ -n "$PKG" ] || { echo "FAIL: no llm-fake package"; exit 1; }

# helper: bob's launchable flag for the package
bob_launchable() {
  curl -sf -b "$BCOOK" "http://localhost:$PORT/api/apps" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print([p['launchable'] for p in a if p['id']=='$PKG'][0])"
}
# helper: bob launch attempt → prints HTTP status
bob_launch_status() {
  curl -s -b "$BCOOK" -o /dev/null -w "%{http_code}" -X POST \
    -H 'content-type: application/json' --data '{"name":"fake"}' \
    "http://localhost:$PORT/api/apps/$PKG/launch"
}

# 1. published default — bob can launch
[ "$(bob_launchable)" = "True" ] || { echo "FAIL: published app should be launchable"; exit 1; }
[ "$(bob_launch_status)" = "200" ] || { echo "FAIL: published launch should be 200"; exit 1; }
echo "PASS: published — bob launches freely"

# 2-3. admin restricts → bob blocked
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"policy":"restricted"}' \
  "http://localhost:$PORT/api/admin/apps/$PKG/policy" > /dev/null
[ "$(bob_launchable)" = "False" ] || { echo "FAIL: restricted app should not be launchable for bob"; exit 1; }
S=$(bob_launch_status)
[ "$S" = "403" ] || { echo "FAIL: restricted launch should be 403, got $S"; exit 1; }
echo "PASS: restricted — bob blocked (launchable=false, launch 403)"

# 4. admin grants bob launch → allowed
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob"}' \
  "http://localhost:$PORT/api/admin/apps/$PKG/launch-grant" > /dev/null
[ "$(bob_launchable)" = "True" ] || { echo "FAIL: after grant, launchable should be true"; exit 1; }
[ "$(bob_launch_status)" = "200" ] || { echo "FAIL: after grant, launch should be 200"; exit 1; }
echo "PASS: granted — bob launches the restricted app"

# 5. admin severs the launch cap → blocked again
LAUNCH_CAP=$(curl -sf -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys,json
c=json.load(sys.stdin)
m=[x['id'] for x in c if x['logical']=='launch' and x['object_id']=='$PKG' and x['revoked_at'] is None]
print(m[0] if m else '')")
[ -n "$LAUNCH_CAP" ] || { echo "FAIL: no launch cap found to sever"; exit 1; }
curl -sf -b "$ACOOK" -X POST "http://localhost:$PORT/api/capabilities/$LAUNCH_CAP/sever" > /dev/null
[ "$(bob_launchable)" = "False" ] || { echo "FAIL: after sever, launchable should be false"; exit 1; }
S=$(bob_launch_status)
[ "$S" = "403" ] || { echo "FAIL: after sever, launch should be 403, got $S"; exit 1; }
echo "PASS: severed — bob blocked again (revoke is an ordinary capability sever)"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo
echo "OK — launch-as-capability passes (policy default + per-principal grant + sever)."
