#!/usr/bin/env bash
# Demonstrates the runtime: command generalization end-to-end with a Java
# app under bwrap, plus the existing multi-user + sharing + tags story
# applied to that non-Node app.
#
#  1. fresh platformd → admin alice via setup token
#  2. admin POSTs /api/apps to install + provision collab-notes for alice
#  3. alice's instance comes up (Java under bwrap, no Cap'n Web client)
#  4. alice POSTs an edit; it appears in /api/doc with author=Alice
#  5. admin creates bob; alice shares with tag="reviewer", edit perm
#  6. bob POSTs an edit; doc shows author=Bob with shareTag=reviewer
#  7. carol redeems via an anon-allowed link (view-only): can read,
#     POST returns 403 from the JAVA app (header-based enforcement)
#  8. alice severs the share; bob's next POST fails with 403 from
#     the proxy (the http.route.v1 cap got cut, transitive sever)
#  9. clean shutdown

set -euo pipefail
cd "$(dirname "$0")/.."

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

# Wait for setup token
TOKEN=""
for i in $(seq 1 20); do sleep 1; TOKEN=$(grep -o 'token=[A-Za-z0-9_-]*' "$LOG" 2>/dev/null | head -1 | cut -d= -f2 || true); [ -n "$TOKEN" ] && break; done
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }

# Create admin
curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://127.0.0.1:$PORT/setup" > /dev/null
echo "PASS: admin alice created"

# Wait for shared infrastructure (provider+enforcer) AND alice's auto-provisioned chat
for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOK" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))"); [ "$N" -ge "3" ] && break; done

# Install + provision collab-notes for alice (one POST). This exercises
# the generic `runtime: command` path.
APP_RESP=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"appDir\":\"apps/collab-notes\"}" \
  "http://127.0.0.1:$PORT/api/apps")
COLLAB_ID=$(echo "$APP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
[ -n "$COLLAB_ID" ] || { echo "FAIL: provision returned no instance id; $APP_RESP"; exit 1; }
echo "PASS: collab-notes (Java) installed and provisioned ($COLLAB_ID via runtime: command)"

# Wait for the Java app to be ready (http.sock-based readiness, no
# handshake because the manifest has no requires/provides)
for i in $(seq 1 20); do
  STATUS=$(curl -s -b "$ACOOK" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['status'] for i in a if i['id']=='$COLLAB_ID'][0])")
  [ "$STATUS" = "ready" ] && break
  sleep 1
done
[ "$STATUS" = "ready" ] || { echo "FAIL: collab-notes not ready; status=$STATUS"; tail -20 "$LOG"; exit 1; }
echo "PASS: Java instance reached ready state via http.sock signal (no Cap'n Web handshake)"

# Alice POSTs an edit through the proxy
curl -sf -b "$ACOOK" "http://127.0.0.1:$PORT/app/$COLLAB_ID/api/whoami" > /tmp/awho.json
grep -q '"username":"alice"' /tmp/awho.json || { echo "FAIL: alice whoami not received in Java: $(cat /tmp/awho.json)"; exit 1; }
echo "PASS: identity headers (alice) reach the Java app through the proxy"

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"alice writes the opening line"}' \
  "http://127.0.0.1:$PORT/app/$COLLAB_ID/api/edits" > /dev/null
echo "PASS: alice POSTed an edit (owner perms via Java header check)"

# Make bob, alice shares with tag="reviewer" + edit
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://127.0.0.1:$PORT/api/users" > /dev/null
sleep 2
curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' "http://127.0.0.1:$PORT/login" > /dev/null

# Direct share to bob with tag="reviewer" and edit perms
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","permissions":["view","edit"],"tag":"reviewer"}' \
  "http://127.0.0.1:$PORT/api/instances/$COLLAB_ID/share" > /dev/null

# Bob POSTs an edit; the Java app sees X-Aistorm-Share-Tag=reviewer
curl -sf -b "$BCOOK" "http://127.0.0.1:$PORT/app/$COLLAB_ID/api/whoami" > /tmp/bwho.json
grep -q '"shareTag":"reviewer"' /tmp/bwho.json || { echo "FAIL: bob share tag missing: $(cat /tmp/bwho.json)"; exit 1; }
echo "PASS: shared user gets X-Aistorm-Share-Tag (Java sees it natively)"

curl -sf -b "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"bob, reviewing"}' \
  "http://127.0.0.1:$PORT/app/$COLLAB_ID/api/edits" > /dev/null
echo "PASS: bob POSTed an edit through the shared chain"

# Verify the document has both edits with proper attribution
DOC=$(curl -sf -b "$ACOOK" "http://127.0.0.1:$PORT/app/$COLLAB_ID/api/doc")
echo "$DOC" | python3 -c "
import sys,json
d=json.load(sys.stdin)
seen={(e['handle'], e['shareTag']) for e in d['edits']}
assert ('alice', None) in seen, f'no alice edit: {seen}'
assert ('bob', 'reviewer') in seen, f'no bob[reviewer] edit: {seen}'
"
echo "PASS: document shows attributed multi-user edits (alice, bob [reviewer])"

# Carol via anon-allowed view-only link
ANON_RESP=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"],"tag":"public-read","allowAnonymous":true}' \
  "http://127.0.0.1:$PORT/api/instances/$COLLAB_ID/share-link")
ANON_URL=$(echo "$ANON_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['url'])")
curl -s -c "$CCOOK" -o /dev/null "http://127.0.0.1:$PORT$ANON_URL"
CDOC=$(curl -sf -b "$CCOOK" "http://127.0.0.1:$PORT/app/$COLLAB_ID/api/doc")
echo "$CDOC" | grep -q '"alice"' || { echo "FAIL: carol can't read doc"; exit 1; }
# Posting must 403 — Java enforces from headers
CARSTATUS=$(curl -s -b "$CCOOK" -X POST -H 'content-type: application/json' --data '{"content":"i shouldnt edit"}' -o /tmp/carol-fail -w "%{http_code}" "http://127.0.0.1:$PORT/app/$COLLAB_ID/api/edits")
[ "$CARSTATUS" = "403" ] || { echo "FAIL: anon view-only POST should be 403; got $CARSTATUS"; exit 1; }
echo "PASS: anonymous viewer can read; POST blocked by Java's perms check (403)"

# Sever bob's share — POST from bob should hit 403 at the proxy
BOB_CAP=$(curl -s -b "$ACOOK" "http://127.0.0.1:$PORT/api/capabilities" | python3 -c "
import sys,json
caps=json.load(sys.stdin)
me = [c for c in caps if c['interface']=='http.route.v1' and c['object_id']=='$COLLAB_ID' and c['display_tag']=='reviewer']
print(me[0]['id'] if me else '')")
[ -n "$BOB_CAP" ] || { echo "FAIL: no reviewer cap found"; exit 1; }
curl -sf -b "$ACOOK" -X POST "http://127.0.0.1:$PORT/api/capabilities/$BOB_CAP/sever" > /dev/null
BOBSTATUS=$(curl -s -b "$BCOOK" -X POST -H 'content-type: application/json' --data '{"content":"after sever"}' -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT/app/$COLLAB_ID/api/edits")
[ "$BOBSTATUS" = "403" ] || { echo "FAIL: severed bob should be 403, got $BOBSTATUS"; exit 1; }
echo "PASS: severing bob's share blocks him at the proxy (transitive HTTP cap revocation)"

# Alice still works
curl -sf -b "$ACOOK" "http://127.0.0.1:$PORT/app/$COLLAB_ID/api/whoami" > /dev/null
echo "PASS: alice's direct access unaffected"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo ""
echo "OK — Wave-shaped Java app works under bwrap; runtime: command end-to-end."
