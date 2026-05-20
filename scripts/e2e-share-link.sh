#!/usr/bin/env bash
# URL-based sharing end-to-end:
#
#   1. alice creates a share LINK (not a direct share) with tag="review" and
#      view-only perms. Server returns /shared/<token>.
#   2. Bob (logged out) visits /shared/<token> → 302 to /login?next=/shared/<token>.
#   3. Bob logs in; POST /login returns {next} so the client knows where to go.
#   4. Bob GETs /shared/<token>: 302 to /app/<chat>/. Behind the scenes the
#      broker created a CHILD capability row (parent_id = the token's cap).
#   5. Bob opens /app/<chat>/api/whoami: 200, X-Aistorm-Share-Tag injected.
#   6. Alice REVOKES the link. Bob's next request: 403 (transitive sever).
#   7. Carol (a fresh user) tries the same URL: also fails (token revoked).
#
# Demonstrates: parent_id chain + transitive sever doing all the work; no
# new policy code; bob's per-user cap is a real row visible in the
# capabilities table.

set -euo pipefail
cd "$(dirname "$0")/.."

DATA_DIR=${AISTORM_DATA_DIR:-/tmp/aistorm-link-e2e}
PORT=${AISTORM_PORT:-7800}
LOG=${LOG:-/tmp/aistorm-link-e2e.log}
ACOOK=$(mktemp); BCOOK=$(mktemp); CCOOK=$(mktemp)

rm -rf "$DATA_DIR"
pkill -f "platformd/dist/index" 2>/dev/null || true
pkill -f "/aistorm/bin/node" 2>/dev/null || true
sleep 1

AISTORM_DATA_DIR="$DATA_DIR" AISTORM_PORT="$PORT" AISTORM_FAKE_OPENAI=1 \
  node packages/platformd/dist/index.js > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -f /aistorm/bin/node 2>/dev/null || true; rm -f $ACOOK $BCOOK $CCOOK" EXIT

TOKEN=""
for i in $(seq 1 20); do sleep 1; TOKEN=$(grep -o 'token=[A-Za-z0-9_-]*' "$LOG" 2>/dev/null | head -1 | cut -d= -f2 || true); [ -n "$TOKEN" ] && break; done
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }

# Create admin alice; bob and carol later.
curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://127.0.0.1:$PORT/setup" > /dev/null
for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOK" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))"); [ "$N" = "3" ] && break; done
ACHAT=$(curl -s -b "$ACOOK" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i['name']=='basic-chat'][0])")
for i in $(seq 1 10); do curl -sf -b "$ACOOK" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami" > /dev/null 2>&1 && break; sleep 1; done
echo "PASS: alice up, her chat is ready"

# Create bob + carol (admin-only endpoint).
for u in bob carol; do
  curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
    --data "{\"handle\":\"$u\",\"displayName\":\"${u^}\",\"password\":\"password456\"}" \
    "http://127.0.0.1:$PORT/api/users" > /dev/null
done
sleep 2
echo "PASS: bob + carol provisioned"

# Alice creates a share link with tag="review", view-only.
LINK_JSON=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"],"tag":"review","maxUses":5}' \
  "http://127.0.0.1:$PORT/api/instances/$ACHAT/share-link")
TOKEN_PATH=$(echo "$LINK_JSON" | python3 -c "import sys,json;print(json.load(sys.stdin)['url'])")
TOKEN_VAL=$(echo "$LINK_JSON" | python3 -c "import sys,json;print(json.load(sys.stdin)['token'])")
echo "PASS: alice generated link $TOKEN_PATH (tag=review, view-only)"

# Logged-out: GET /shared/<token> should 302 to /login?next=<urlencoded(/shared/<token>)>
LOCATION=$(curl -s -o /dev/null -w "%{http_code} %{redirect_url}" "http://127.0.0.1:$PORT$TOKEN_PATH")
ENC_TOKEN_PATH=$(python3 -c "import urllib.parse;print(urllib.parse.quote('$TOKEN_PATH',safe=''))")
case "$LOCATION" in
  "302 "*"/login?next=$ENC_TOKEN_PATH"*) echo "PASS: logged-out access redirects to /login?next=..." ;;
  *) echo "FAIL: expected redirect to /login?next=$ENC_TOKEN_PATH; got '$LOCATION'"; exit 1 ;;
esac

# Bob logs in.
curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' \
  "http://127.0.0.1:$PORT/login" > /dev/null

# Bob redeems by visiting /shared/<token> → 302 to /app/<id>/
LOCATION=$(curl -s -b "$BCOOK" -o /dev/null -w "%{http_code} %{redirect_url}" "http://127.0.0.1:$PORT$TOKEN_PATH")
case "$LOCATION" in
  "302 "*"/app/$ACHAT/"*) echo "PASS: logged-in redeem returned 302 to /app/$ACHAT/" ;;
  *) echo "FAIL: expected redirect to /app/$ACHAT/; got '$LOCATION'"; exit 1 ;;
esac

# Bob now hits the grain directly (cookies set, child cap created server-side).
BWHO=$(curl -s -b "$BCOOK" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami")
echo "$BWHO" | grep -q '"username":"bob"' || { echo "FAIL: whoami not for bob: $BWHO"; exit 1; }
echo "$BWHO" | grep -q '"shareTag":"review"' || { echo "$BWHO" | grep -q "review" || { echo "FAIL: share tag not surfaced: $BWHO"; exit 1; }; }
echo "PASS: bob has access; X-Aistorm-Share-Tag=review reaches the app"

# Verify the parent_id chain: bob's cap descends from the token's parent cap.
PARENT_CHAIN_OK=$(curl -s -b "$ACOOK" "http://127.0.0.1:$PORT/api/capabilities" | python3 -c "
import sys,json
caps=json.load(sys.stdin); byId={c['id']:c for c in caps}
# find bob's redemption cap (subject = bob's user id, parent != null, interface = http.route.v1, not revoked)
bobs=[c for c in caps if c['interface']=='http.route.v1' and c['parent_id'] and c['revoked_at'] is None]
if not bobs: print('no'); sys.exit()
b=bobs[0]; parent=byId[b['parent_id']]
print('yes' if parent.get('display_tag')=='review' else 'no')
")
[ "$PARENT_CHAIN_OK" = "yes" ] || { echo "FAIL: bob's cap should descend from a review-tagged parent"; exit 1; }
echo "PASS: bob's cap parents up to the review-tagged token cap (audit chain visible)"

# Carol redeems the same link (max_uses=5, plenty)
curl -sf -c "$CCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"carol","password":"password456"}' "http://127.0.0.1:$PORT/login" > /dev/null
curl -s -b "$CCOOK" -o /dev/null "http://127.0.0.1:$PORT$TOKEN_PATH"
CWHO=$(curl -s -b "$CCOOK" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami")
echo "$CWHO" | grep -q '"username":"carol"' || { echo "FAIL: carol whoami: $CWHO"; exit 1; }
echo "PASS: carol redeems same link independently"

# Bob and carol's per-instance ids are DIFFERENT (unlinkability holds).
BUID=$(echo "$BWHO" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
CUID=$(echo "$CWHO" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
[ "$BUID" != "$CUID" ] || { echo "FAIL: bob and carol have same opaque uid"; exit 1; }
echo "PASS: bob's and carol's per-instance ids differ (${BUID:0:10}… vs ${CUID:0:10}…)"

# Revoke the link. Bob AND carol should lose access transitively.
curl -sf -b "$ACOOK" -X DELETE "http://127.0.0.1:$PORT/api/share-links/$TOKEN_VAL" > /dev/null
BSTAT=$(curl -s -b "$BCOOK" -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami")
CSTAT=$(curl -s -b "$CCOOK" -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami")
[ "$BSTAT" = "403" ] || { echo "FAIL: bob should be 403 after revoke, got $BSTAT"; exit 1; }
[ "$CSTAT" = "403" ] || { echo "FAIL: carol should be 403 after revoke, got $CSTAT"; exit 1; }
echo "PASS: revoke-the-link transitively severed bob AND carol (both 403)"

# Token itself is dead — a fresh GET on the URL fails clean.
REDEEM_STAT=$(curl -s -b "$BCOOK" -o /tmp/redeem-stat -w "%{http_code}" "http://127.0.0.1:$PORT$TOKEN_PATH")
grep -qi "revoked" /tmp/redeem-stat || { echo "FAIL: revoked link should say revoked; got $(cat /tmp/redeem-stat)"; exit 1; }
echo "PASS: re-redeeming the revoked link is refused with status=revoked"

# Alice's own access never depended on the link; she still works.
curl -sf -b "$ACOOK" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami" > /dev/null
echo "PASS: alice's direct access unaffected by the revoke"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo ""
echo "OK — URL-based sharing works end-to-end."
