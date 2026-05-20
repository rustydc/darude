#!/usr/bin/env bash
# Java collab-notes demo on per-grain subdomains.

set -euo pipefail
cd "$(dirname "$0")/.."
source "$(dirname "$0")/lib-e2e.sh"

DATA_DIR=${AISTORM_DATA_DIR:-/tmp/aistorm-wave-e2e}
PORT=${AISTORM_PORT:-7802}
LOG=${LOG:-/tmp/aistorm-wave-e2e.log}
ACOOK=$(mktemp); BCOOK=$(mktemp); CCOOK=$(mktemp)

rm -rf "$DATA_DIR"
pkill -f "platformd/dist/index" 2>/dev/null || true
pkill -f "/aistorm/bin/node" 2>/dev/null || true
pkill -f "java -cp dist Main" 2>/dev/null || true
sleep 1

AISTORM_DATA_DIR="$DATA_DIR" AISTORM_PORT="$PORT" AISTORM_FAKE_OPENAI=1 \
  node packages/platformd/dist/index.js > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -f /aistorm/bin/node 2>/dev/null || true; pkill -f 'java -cp dist Main' 2>/dev/null || true; rm -f $ACOOK $BCOOK $CCOOK" EXIT

TOKEN=""
for i in $(seq 1 20); do sleep 1; TOKEN=$(grep -o 'token=[A-Za-z0-9_-]*' "$LOG" 2>/dev/null | head -1 | cut -d= -f2 || true); [ -n "$TOKEN" ] && break; done
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }

curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin alice created"

for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))"); [ "$N" -ge "3" ] && break; done

APP_RESP=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"appDir\":\"apps/collab-notes\"}" \
  "http://localhost:$PORT/api/apps")
COLLAB_ID=$(echo "$APP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
COLLAB_URL=$(echo "$APP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin).get('routeUrl',''))")
[ -n "$COLLAB_ID" ] || { echo "FAIL: provision returned no instance id; $APP_RESP"; exit 1; }
[ -n "$COLLAB_URL" ] || { echo "FAIL: provision returned no routeUrl; $APP_RESP"; exit 1; }
echo "PASS: collab-notes (Java) installed and provisioned at $COLLAB_URL"

for i in $(seq 1 20); do
  STATUS=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['status'] for i in a if i['id']=='$COLLAB_ID'][0])")
  [ "$STATUS" = "ready" ] && break
  sleep 1
done
[ "$STATUS" = "ready" ] || { echo "FAIL: collab-notes not ready; status=$STATUS"; tail -20 "$LOG"; exit 1; }
echo "PASS: Java instance reached ready state via http.sock signal"

warm_grain "$ACOOK" "$COLLAB_URL"
curl -sf -b "$ACOOK" "${COLLAB_URL}api/whoami" > /tmp/awho.json
grep -q '"username":"alice"' /tmp/awho.json || { echo "FAIL: alice whoami not received: $(cat /tmp/awho.json)"; exit 1; }
echo "PASS: identity headers (alice) reach the Java app through the proxy"

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"alice writes the opening line"}' \
  "${COLLAB_URL}api/edits" > /dev/null
echo "PASS: alice POSTed an edit (owner perms via Java header check)"

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://localhost:$PORT/api/users" > /dev/null
sleep 2
curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' "http://localhost:$PORT/login" > /dev/null

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","permissions":["view","edit"],"tag":"reviewer"}' \
  "http://localhost:$PORT/api/instances/$COLLAB_ID/share" > /dev/null

warm_grain "$BCOOK" "$COLLAB_URL"
curl -sf -b "$BCOOK" "${COLLAB_URL}api/whoami" > /tmp/bwho.json
grep -q '"shareTag":"reviewer"' /tmp/bwho.json || { echo "FAIL: bob share tag missing: $(cat /tmp/bwho.json)"; exit 1; }
echo "PASS: shared user gets X-Aistorm-Share-Tag (Java sees it natively)"

curl -sf -b "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"bob, reviewing"}' \
  "${COLLAB_URL}api/edits" > /dev/null
echo "PASS: bob POSTed an edit through the shared chain"

DOC=$(curl -sf -b "$ACOOK" "${COLLAB_URL}api/doc")
echo "$DOC" | python3 -c "
import sys,json
d=json.load(sys.stdin)
seen={(e['handle'], e['shareTag']) for e in d['edits']}
assert ('alice', None) in seen, f'no alice edit: {seen}'
assert ('bob', 'reviewer') in seen, f'no bob[reviewer] edit: {seen}'
"
echo "PASS: document shows attributed multi-user edits (alice, bob [reviewer])"

ANON_RESP=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"],"tag":"public-read","allowAnonymous":true}' \
  "http://localhost:$PORT/api/instances/$COLLAB_ID/share-link")
ANON_URL=$(echo "$ANON_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['url'])")
curl -sL -c "$CCOOK" -b "$CCOOK" -o /dev/null "http://localhost:$PORT$ANON_URL"
CDOC=$(curl -sf -b "$CCOOK" "${COLLAB_URL}api/doc")
echo "$CDOC" | grep -q '"alice"' || { echo "FAIL: carol can't read doc"; exit 1; }
CARSTATUS=$(curl -s -b "$CCOOK" -X POST -H 'content-type: application/json' --data '{"content":"i shouldnt edit"}' -o /tmp/carol-fail -w "%{http_code}" "${COLLAB_URL}api/edits")
[ "$CARSTATUS" = "403" ] || { echo "FAIL: anon view-only POST should be 403; got $CARSTATUS"; exit 1; }
echo "PASS: anonymous viewer can read; POST blocked by Java's perms check (403)"

BOB_CAP=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys,json
caps=json.load(sys.stdin)
me = [c for c in caps if c['interface']=='http.route.v1' and c['object_id']=='$COLLAB_ID' and c['display_tag']=='reviewer']
print(me[0]['id'] if me else '')")
[ -n "$BOB_CAP" ] || { echo "FAIL: no reviewer cap found"; exit 1; }
curl -sf -b "$ACOOK" -X POST "http://localhost:$PORT/api/capabilities/$BOB_CAP/sever" > /dev/null
# After sever, bob's grain cookie is stale: checkAppAccess returns null,
# the grain clears his cookie and 302s to /_handoff which itself 403s
# because bob no longer has access. Follow with -L to see the final 403.
BOBSTATUS=$(curl -sL -b "$BCOOK" -c "$BCOOK" -o /dev/null -w "%{http_code}" "${COLLAB_URL}api/whoami")
[ "$BOBSTATUS" = "403" ] || { echo "FAIL: severed bob should be 403, got $BOBSTATUS"; exit 1; }
echo "PASS: severing bob's share blocks him at the proxy (transitive HTTP cap revocation)"

curl -sf -b "$ACOOK" "${COLLAB_URL}api/whoami" > /dev/null
echo "PASS: alice's direct access unaffected"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo ""
echo "OK — Wave-shaped Java app works on subdomains."
