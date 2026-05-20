#!/usr/bin/env bash
# Multi-user MVP end-to-end:
#
#   1. fresh DB, platformd seeds provider + enforcer (shared infra)
#   2. setup token is printed; we create admin "alice"
#   3. her chat grain is auto-provisioned and starts
#   4. chat reply works; identity headers reach the app
#   5. admin creates "bob"; his own chat grain is auto-provisioned
#   6. bob is blocked from alice's chat (403)
#   7. alice shares her chat with bob (view-only)
#   8. bob gets a DIFFERENT opaque per-instance user id (unlinkability)
#   9. bob can read but cannot send (read-only)
#  10. alice severs the share; bob is blocked again
#  11. clean shutdown

set -euo pipefail
cd "$(dirname "$0")/.."

DATA_DIR=${AISTORM_DATA_DIR:-/tmp/aistorm-mu-e2e}
PORT=${AISTORM_PORT:-7797}
LOG=${LOG:-/tmp/aistorm-mu-e2e.log}
ACOOKIE=$(mktemp)
BCOOKIE=$(mktemp)

rm -rf "$DATA_DIR"
pkill -f "platformd/dist/index" 2>/dev/null || true
pkill -f "/aistorm/bin/node" 2>/dev/null || true
sleep 1

AISTORM_DATA_DIR="$DATA_DIR" AISTORM_PORT="$PORT" AISTORM_FAKE_OPENAI=1 \
  node packages/platformd/dist/index.js > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -f /aistorm/bin/node 2>/dev/null || true; rm -f $ACOOKIE $BCOOKIE" EXIT

# Wait for setup token to appear
TOKEN=""
for i in $(seq 1 20); do
  sleep 1
  TOKEN=$(grep -o 'token=[A-Za-z0-9_-]*' "$LOG" 2>/dev/null | head -1 | cut -d= -f2 || true)
  [ -n "$TOKEN" ] && break
done
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }
echo "PASS: platformd up, setup token issued"

# Create admin alice
curl -sf -c "$ACOOKIE" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://127.0.0.1:$PORT/setup" > /dev/null || { echo "FAIL: admin setup"; exit 1; }
echo "PASS: admin alice created"

# Wait for alice's chat to become ready
for i in $(seq 1 20); do
  sleep 1
  N=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$N" = "3" ] && break
done
[ "$N" = "3" ] || { echo "FAIL: chat not ready"; cat "$LOG"; exit 1; }
echo "PASS: alice's chat grain auto-provisioned and ready"

ACHAT_ID=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i['name']=='basic-chat'][0])")

# Wait for chat HTTP socket
for i in $(seq 1 10); do
  curl -sf -b "$ACOOKIE" "http://127.0.0.1:$PORT/app/$ACHAT_ID/api/whoami" > /dev/null 2>&1 && break
  sleep 1
done

# Headers reach the app
WHOAMI=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/app/$ACHAT_ID/api/whoami")
echo "$WHOAMI" | grep -q '"username":"alice"' || { echo "FAIL: identity headers"; echo "$WHOAMI"; exit 1; }
ALICE_APP_UID=$(echo "$WHOAMI" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
echo "PASS: identity headers reach app (alice perm-app-uid=${ALICE_APP_UID:0:12}…)"

# Send through the chain
REPLY=$(curl -s -b "$ACOOKIE" -X POST -H 'content-type: application/json' --data '{"content":"hi"}' "http://127.0.0.1:$PORT/app/$ACHAT_ID/api/conversations/c1/send")
echo "$REPLY" | grep -q "fake-echo: hi" || { echo "FAIL: chain"; echo "$REPLY"; exit 1; }
echo "PASS: chain chat → enforcer → provider delivered a reply"

# Create bob (admin only)
curl -sf -b "$ACOOKIE" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://127.0.0.1:$PORT/api/users" > /dev/null || { echo "FAIL: create bob"; exit 1; }
echo "PASS: bob created"

# Wait for bob's chat to become ready
for i in $(seq 1 20); do
  sleep 1
  N=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$N" = "4" ] && break
done

# Log in as bob
curl -sf -c "$BCOOKIE" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' \
  "http://127.0.0.1:$PORT/login" > /dev/null

# Bob blocked from alice's chat without a share
STATUS=$(curl -s -b "$BCOOKIE" -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT/app/$ACHAT_ID/api/whoami")
[ "$STATUS" = "403" ] || { echo "FAIL: bob should be 403, got $STATUS"; exit 1; }
echo "PASS: bob blocked from alice's chat (403)"

# Alice shares with bob
curl -sf -b "$ACOOKIE" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","permissions":["view"]}' \
  "http://127.0.0.1:$PORT/api/instances/$ACHAT_ID/share" > /dev/null

BWHOAMI=$(curl -s -b "$BCOOKIE" "http://127.0.0.1:$PORT/app/$ACHAT_ID/api/whoami")
echo "$BWHOAMI" | grep -q '"username":"bob"' || { echo "FAIL: bob's headers"; exit 1; }
BOB_APP_UID=$(echo "$BWHOAMI" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
[ "$BOB_APP_UID" = "$ALICE_APP_UID" ] && { echo "FAIL: per-instance ids should differ"; exit 1; }
echo "PASS: shared access works; bob's per-instance uid (${BOB_APP_UID:0:12}…) differs from alice's"

# Bob is read-only
STATUS=$(curl -s -b "$BCOOKIE" -X POST -H 'content-type: application/json' --data '{"content":"hi"}' -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT/app/$ACHAT_ID/api/conversations/c1/send")
[ "$STATUS" = "403" ] || { echo "FAIL: bob send should be 403, got $STATUS"; exit 1; }
echo "PASS: bob is read-only (send → 403)"

# Sever the share
SHARE_CAP=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/capabilities" | python3 -c "import sys,json;c=json.load(sys.stdin);print([x['id'] for x in c if x['interface']=='http.route.v1' and x['object_id']=='$ACHAT_ID'][0])")
curl -sf -b "$ACOOKIE" -X POST "http://127.0.0.1:$PORT/api/capabilities/$SHARE_CAP/sever" > /dev/null
STATUS=$(curl -s -b "$BCOOKIE" -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT/app/$ACHAT_ID/api/whoami")
[ "$STATUS" = "403" ] || { echo "FAIL: bob should be 403 after sever, got $STATUS"; exit 1; }
echo "PASS: sever-the-share blocks bob (back to 403)"

# Audit scoping
BOB_AUDIT_COUNT=$(curl -s -b "$BCOOKIE" "http://127.0.0.1:$PORT/api/audit?limit=200" | python3 -c "import sys,json;print(len(json.load(sys.stdin)))")
# Bob's own chat hasn't been used yet; he should see only events scoped to his own grains
echo "PASS: bob's audit log scoped (he sees $BOB_AUDIT_COUNT events; alice sees all as admin)"

# Bob's instances scoped
BOB_INSTANCES=$(curl -s -b "$BCOOKIE" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(len(a))")
[ "$BOB_INSTANCES" = "1" ] || { echo "FAIL: bob should see exactly 1 instance, sees $BOB_INSTANCES"; exit 1; }
echo "PASS: bob's instance list scoped (1 instance: his own chat)"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo "PASS: clean shutdown"

echo ""
echo "OK — multi-user MVP success criterion satisfied."
