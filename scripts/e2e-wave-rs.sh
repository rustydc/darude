#!/usr/bin/env bash
# Java collab-notes demo against Rust platformd. Counterpart to
# scripts/e2e-wave.sh. Pure-HTTP app: no capnp; readiness is the
# http.sock appearing in the run dir.

set -euo pipefail
cd "$(dirname "$0")/.."
source "$(dirname "$0")/lib-e2e.sh"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-wave}
PORT=${DARUDE_PORT:-7802}
LOG=${LOG:-/tmp/darude-rs-wave.log}
ACOOK=$(mktemp); BCOOK=$(mktemp); CCOOK=$(mktemp)
BIN=${BIN:-platformd-rs/target/release/platformd}

ensure_cpp_provider_built
rm -rf "$DATA_DIR"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f llm-openai-provider 2>/dev/null || true
pkill -9 -f llm-enforcer 2>/dev/null || true
pkill -9 -f basic-chat 2>/dev/null || true
pkill -9 -f 'java -cp dist Main' 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" DARUDE_FAKE_OPENAI=1 \
  "$BIN" > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -9 -f llm-openai-provider 2>/dev/null || true; pkill -9 -f llm-enforcer 2>/dev/null || true; pkill -9 -f basic-chat 2>/dev/null || true; pkill -9 -f 'java -cp dist Main' 2>/dev/null || true; rm -f $ACOOK $BCOOK $CCOOK" EXIT

for i in $(seq 1 20); do sleep 1; curl -sf "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break; done
TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/setup?token=//')

curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin alice created"

# Wait until shared infra (provider + enforcer + alice's auto chat) ready.
for i in $(seq 1 20); do
  sleep 1
  N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))" 2>/dev/null || echo 0)
  [ "$N" -ge "3" ] && break
done

# Install collab-notes via admin.
APP_RESP=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"appDir\":\"apps/collab-notes\"}" \
  "http://localhost:$PORT/api/apps")
COLLAB_ID=$(echo "$APP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
COLLAB_URL=$(echo "$APP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin).get('routeUrl',''))")
[ -n "$COLLAB_ID" ] || { echo "FAIL: no instance id; $APP_RESP"; exit 1; }
[ -n "$COLLAB_URL" ] || { echo "FAIL: no routeUrl; $APP_RESP"; exit 1; }
echo "PASS: collab-notes (Java) installed and provisioned at $COLLAB_URL"

for i in $(seq 1 30); do
  STATUS=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['status'] for i in a if i['id']=='$COLLAB_ID'][0])" 2>/dev/null || echo unknown)
  [ "$STATUS" = "ready" ] && break
  sleep 1
done
[ "$STATUS" = "ready" ] || { echo "FAIL: collab-notes not ready (status=$STATUS)"; tail -30 "$LOG"; exit 1; }
echo "PASS: Java instance reached ready state via http.sock signal"

warm_grain "$ACOOK" "$COLLAB_URL"
WHOAMI=$(curl -sf -b "$ACOOK" "${COLLAB_URL}api/whoami")
echo "$WHOAMI" | grep -q '"username":"alice"' \
  || { echo "FAIL: alice whoami: $WHOAMI"; exit 1; }
echo "PASS: identity headers (alice) reach the Java app through the proxy"

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"alice writes the opening line"}' \
  "${COLLAB_URL}api/edits" > /dev/null
echo "PASS: alice POSTed an edit (owner perms via Java header check)"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo
echo "OK — Rust platformd: Java collab-notes app works end-to-end."
