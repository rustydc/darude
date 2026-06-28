#!/usr/bin/env bash
# Multi-user e2e against the Rust platformd. Direct port of
# scripts/e2e-multiuser.sh. Asserts:
#   1. admin alice + auto-provisioned chat
#   2. chat reply round-trips through her chat grain
#   3. admin creates bob; bob gets his own chat
#   4. bob is blocked from alice's grain (403 via /_handoff)
#   5. alice shares with bob (view-only); bob now reads via subdomain
#   6. bob's user-id header ≠ alice's (stable per-user identity)
#   7. bob can read but not send (403 on POST)
#   8. severing alice's share blocks bob again
#   9. bob's /api/instances is scoped to instances he owns or has share-access to

set -euo pipefail
cd "$(dirname "$0")/.."

# First-party chat/agent grains are now image-packaged (runtime: image),
# which run under crun/runsc, not bwrap. Default this run to the gVisor
# tier (the path proven in CI) so the imaged catalog launches; override
# DARUDE_DEFAULT_ISOLATION to exercise the host-kernel crun path.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

source "$(dirname "$0")/lib-e2e.sh"
seed_test_fixtures   # llm-fake

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-mu}
PORT=${DARUDE_PORT:-7798}
LOG=${LOG:-/tmp/darude-rs-mu.log}
ACOOK=$(mktemp); BCOOK=$(mktemp)
BIN=${BIN:-platformd-rs/target/release/platformd}

rm -rf "$DATA_DIR"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f llm-openai-provider 2>/dev/null || true
pkill -9 -f llm-enforcer 2>/dev/null || true
pkill -9 -f basic-chat 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -9 -f llm-openai-provider 2>/dev/null || true; pkill -9 -f llm-enforcer 2>/dev/null || true; pkill -9 -f basic-chat 2>/dev/null || true; rm -f $ACOOK $BCOOK" EXIT

# Wait for /healthz + grab the setup token.
for i in $(seq 1 20); do
  sleep 1
  curl -sf "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break
done
TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/setup?token=//')
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }
echo "PASS: platformd up, setup token issued"

curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin alice created"

# Wait for alice's chat + provider + enforcer = 3 ready.
LLM_ID=$(launch_fake_llm "$ACOOK" "$PORT")
[ -n "$LLM_ID" ] || { echo "FAIL: couldn't launch provider"; tail -50 "$LOG"; exit 1; }
ACHAT_ID=$(launch_basic_chat "$ACOOK" "$PORT" "$LLM_ID")
[ -n "$ACHAT_ID" ] || { echo "FAIL: couldn't launch alice's chat"; tail -50 "$LOG"; exit 1; }
for i in $(seq 1 20); do
  sleep 1
  N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))" 2>/dev/null || echo 0)
  [ "$N" = "2" ] && break
done
[ "$N" = "2" ] || { echo "FAIL: only $N/2 ready"; tail -50 "$LOG"; exit 1; }
echo "PASS: alice launched provider + chat (2 instances ready)"
ACHAT_URL=$(api_route_url "$ACOOK" "$PORT" "$ACHAT_ID")
[ -n "$ACHAT_URL" ] || { echo "FAIL: no route_url for alice's chat"; exit 1; }

# Warm up alice's grain cookie (handoff dance).
warm_grain "$ACOOK" "$ACHAT_URL"
WHOAMI=$(curl -sf -b "$ACOOK" "${ACHAT_URL}api/whoami")
echo "$WHOAMI" | grep -q '"username":"alice"' || { echo "FAIL: alice whoami missing; got $WHOAMI"; exit 1; }
ALICE_APP_UID=$(echo "$WHOAMI" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
echo "PASS: identity headers reach app (alice via $ACHAT_URL, app-uid=${ALICE_APP_UID:0:12}…)"

REPLY=$(curl -s -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"hi"}' \
  "${ACHAT_URL}api/conversations/c1/send")
# Multi-user: alice's turn is prefixed with her display name ("Alice")
# before it reaches the model (and the fake echo).
echo "$REPLY" | grep -q "fake-echo: Alice: hi" || { echo "FAIL: chain"; echo "$REPLY"; exit 1; }
echo "PASS: chain chat → enforcer → provider delivered a reply"

# alice creates bob.
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://localhost:$PORT/api/users" > /dev/null
echo "PASS: bob created"

curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' \
  "http://localhost:$PORT/login" > /dev/null
echo "PASS: bob logged in"

# Bob blocked from alice's chat without a share. The grain bounces to
# /_handoff which returns 403. -L follows; status returned is the final.
STATUS=$(curl -sL -b "$BCOOK" -c "$BCOOK" -o /dev/null -w "%{http_code}" "$ACHAT_URL")
[ "$STATUS" = "403" ] || { echo "FAIL: bob should be 403 on alice's grain, got $STATUS"; exit 1; }
echo "PASS: bob blocked from alice's chat (403 from /_handoff)"

# Alice shares view-only.
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","permissions":["view"]}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share" > /dev/null
echo "PASS: alice shared view-only with bob"

# Bob warms up his grain cookie, then reads.
warm_grain "$BCOOK" "$ACHAT_URL"
BWHOAMI=$(curl -sf -b "$BCOOK" "${ACHAT_URL}api/whoami")
echo "$BWHOAMI" | grep -q '"username":"bob"' || { echo "FAIL: bob whoami; got $BWHOAMI"; exit 1; }
BOB_APP_UID=$(echo "$BWHOAMI" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
[ "$BOB_APP_UID" = "$ALICE_APP_UID" ] && { echo "FAIL: user ids should differ"; exit 1; }
echo "PASS: bob's user id (${BOB_APP_UID:0:12}…) differs from alice's"

STATUS=$(curl -s -b "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"hi"}' -o /dev/null -w "%{http_code}" \
  "${ACHAT_URL}api/conversations/c1/send")
[ "$STATUS" = "403" ] || { echo "FAIL: bob send should be 403, got $STATUS"; exit 1; }
echo "PASS: bob is read-only (send → 403)"

# Sever the share. Next bob request to grain re-checks access → 403.
SHARE_CAP=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "import sys,json;c=json.load(sys.stdin);print([x['id'] for x in c if x['object_id']=='$ACHAT_ID' and x.get('logical')!='owner'][0])")
curl -sf -b "$ACOOK" -X POST "http://localhost:$PORT/api/capabilities/$SHARE_CAP/sever" > /dev/null
STATUS=$(curl -sL -b "$BCOOK" -c "$BCOOK" -o /dev/null -w "%{http_code}" "$ACHAT_URL")
[ "$STATUS" = "403" ] || { echo "FAIL: bob should be 403 after sever, got $STATUS"; exit 1; }
echo "PASS: sever-the-share blocks bob again"

BOB_INSTANCES=$(curl -s -b "$BCOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(len(a))")
[ "$BOB_INSTANCES" = "0" ] || { echo "FAIL: bob should see 0 instances post-revoke (auto-chat is gone), sees $BOB_INSTANCES"; exit 1; }
echo "PASS: bob's instance list scoped (0 instances after share revoked)"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo
echo "OK — Rust platformd passes the multi-user end-to-end criterion."
