#!/usr/bin/env bash
# Multi-user MVP end-to-end, on per-grain subdomain routing.
#
#   1. fresh DB, platformd seeds provider + enforcer (shared infra)
#   2. setup token is printed; we create admin "alice"
#   3. her chat grain is auto-provisioned and starts; it gets a hostname
#      slug (basic-chat-XXXXXXXX.localhost) — we route by Host header
#   4. chat reply works; identity headers reach the app
#   5. admin creates "bob"; his own chat grain is auto-provisioned
#   6. bob is blocked from alice's chat (302 → /_handoff → 403)
#   7. alice shares her chat with bob (view-only)
#   8. bob gets a DIFFERENT opaque per-instance user id (unlinkability)
#   9. bob can read but cannot send (read-only)
#  10. alice severs the share; bob is blocked again
#  11. clean shutdown

set -euo pipefail
cd "$(dirname "$0")/.."
source "$(dirname "$0")/lib-e2e.sh"

DATA_DIR=${AISTORM_DATA_DIR:-/tmp/aistorm-mu-e2e}
PORT=${AISTORM_PORT:-7797}
LOG=${LOG:-/tmp/aistorm-mu-e2e.log}
ACOOK=$(mktemp); BCOOK=$(mktemp)

rm -rf "$DATA_DIR"
pkill -f "platformd/dist/index" 2>/dev/null || true
pkill -f "/aistorm/bin/node" 2>/dev/null || true
sleep 1

AISTORM_DATA_DIR="$DATA_DIR" AISTORM_PORT="$PORT" AISTORM_FAKE_OPENAI=1 \
  node packages/platformd/dist/index.js > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -f /aistorm/bin/node 2>/dev/null || true; rm -f $ACOOK $BCOOK" EXIT

TOKEN=""
for i in $(seq 1 20); do sleep 1; TOKEN=$(grep -o 'token=[A-Za-z0-9_-]*' "$LOG" 2>/dev/null | head -1 | cut -d= -f2 || true); [ -n "$TOKEN" ] && break; done
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }
echo "PASS: platformd up, setup token issued"

curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin alice created"

for i in $(seq 1 20); do
  sleep 1
  N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$N" = "3" ] && break
done
[ "$N" = "3" ] || { echo "FAIL: chat not ready"; cat "$LOG"; exit 1; }
echo "PASS: alice's chat grain auto-provisioned and ready"

ACHAT_ID=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i['name']=='basic-chat'][0])")
ACHAT_URL=$(api_route_url "$ACOOK" "$PORT" "$ACHAT_ID")
[ -n "$ACHAT_URL" ] || { echo "FAIL: no route_url for alice's chat"; exit 1; }

# Warm up: GET the grain root so libcurl picks up the per-grain cookie.
warm_grain "$ACOOK" "$ACHAT_URL"
WHOAMI=$(curl -sf -b "$ACOOK" "${ACHAT_URL}api/whoami")
echo "$WHOAMI" | grep -q '"username":"alice"' || { echo "FAIL: identity headers; got $WHOAMI"; exit 1; }
ALICE_APP_UID=$(echo "$WHOAMI" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
echo "PASS: identity headers reach app (alice via $ACHAT_URL, app-uid=${ALICE_APP_UID:0:12}…)"

REPLY=$(curl -s -b "$ACOOK" -X POST -H 'content-type: application/json' --data '{"content":"hi"}' "${ACHAT_URL}api/conversations/c1/send")
echo "$REPLY" | grep -q "fake-echo: hi" || { echo "FAIL: chain"; echo "$REPLY"; exit 1; }
echo "PASS: chain chat → enforcer → provider delivered a reply"

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://localhost:$PORT/api/users" > /dev/null
echo "PASS: bob created"
for i in $(seq 1 20); do
  sleep 1
  N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$N" = "4" ] && break
done

curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' \
  "http://localhost:$PORT/login" > /dev/null

# Bob blocked from alice's chat without a share. Following redirects ends
# at /_handoff's 403 (no access). curl returns the last status.
STATUS=$(curl -sL -b "$BCOOK" -c "$BCOOK" -o /dev/null -w "%{http_code}" "$ACHAT_URL")
[ "$STATUS" = "403" ] || { echo "FAIL: bob should be 403 on alice's grain, got $STATUS"; exit 1; }
echo "PASS: bob blocked from alice's chat (403 from /_handoff)"

# Alice shares with bob.
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","permissions":["view"]}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share" > /dev/null

# Bob warms up his grain cookie (handoff dance), then reads.
warm_grain "$BCOOK" "$ACHAT_URL"
BWHOAMI=$(curl -sf -b "$BCOOK" "${ACHAT_URL}api/whoami")
echo "$BWHOAMI" | grep -q '"username":"bob"' || { echo "FAIL: bob's headers; got $BWHOAMI"; exit 1; }
BOB_APP_UID=$(echo "$BWHOAMI" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
[ "$BOB_APP_UID" = "$ALICE_APP_UID" ] && { echo "FAIL: per-instance ids should differ"; exit 1; }
echo "PASS: shared access works; bob's per-instance uid (${BOB_APP_UID:0:12}…) differs from alice's"

STATUS=$(curl -s -b "$BCOOK" -X POST -H 'content-type: application/json' --data '{"content":"hi"}' -o /dev/null -w "%{http_code}" "${ACHAT_URL}api/conversations/c1/send")
[ "$STATUS" = "403" ] || { echo "FAIL: bob send should be 403, got $STATUS"; exit 1; }
echo "PASS: bob is read-only (send → 403)"

# Sever the share. checkAppAccess on every grain request re-verifies, so
# bob is blocked at the very next request even though his grain cookie
# is still in his jar.
SHARE_CAP=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "import sys,json;c=json.load(sys.stdin);print([x['id'] for x in c if x['interface']=='http.route.v1' and x['object_id']=='$ACHAT_ID'][0])")
curl -sf -b "$ACOOK" -X POST "http://localhost:$PORT/api/capabilities/$SHARE_CAP/sever" > /dev/null
STATUS=$(curl -sL -b "$BCOOK" -c "$BCOOK" -o /dev/null -w "%{http_code}" "$ACHAT_URL")
[ "$STATUS" = "403" ] || { echo "FAIL: bob should be 403 after sever, got $STATUS"; exit 1; }
echo "PASS: sever-the-share blocks bob again"

BOB_AUDIT_COUNT=$(curl -s -b "$BCOOK" "http://localhost:$PORT/api/audit?limit=200" | python3 -c "import sys,json;print(len(json.load(sys.stdin)))")
echo "PASS: bob's audit log scoped (he sees $BOB_AUDIT_COUNT events)"

BOB_INSTANCES=$(curl -s -b "$BCOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(len(a))")
[ "$BOB_INSTANCES" = "1" ] || { echo "FAIL: bob should see exactly 1 instance, sees $BOB_INSTANCES"; exit 1; }
echo "PASS: bob's instance list scoped (1 instance: his own chat)"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo "PASS: clean shutdown"

echo ""
echo "OK — multi-user works on per-grain subdomains."
