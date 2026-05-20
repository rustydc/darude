#!/usr/bin/env bash
# URL-based sharing end-to-end on per-grain subdomains.

set -euo pipefail
cd "$(dirname "$0")/.."
source "$(dirname "$0")/lib-e2e.sh"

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

curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null
for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))"); [ "$N" = "3" ] && break; done
ACHAT_ID=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i['name']=='basic-chat'][0])")
ACHAT_URL=$(api_route_url "$ACOOK" "$PORT" "$ACHAT_ID")
warm_grain "$ACOOK" "$ACHAT_URL"
echo "PASS: alice up; her chat is at $ACHAT_URL"

for u in bob carol; do
  curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
    --data "{\"handle\":\"$u\",\"displayName\":\"${u^}\",\"password\":\"password456\"}" \
    "http://localhost:$PORT/api/users" > /dev/null
done
sleep 2
echo "PASS: bob + carol provisioned"

LINK_JSON=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"],"tag":"review","maxUses":5}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share-link")
TOKEN_PATH=$(echo "$LINK_JSON" | python3 -c "import sys,json;print(json.load(sys.stdin)['url'])")
TOKEN_VAL=$(echo "$LINK_JSON" | python3 -c "import sys,json;print(json.load(sys.stdin)['token'])")
echo "PASS: alice generated link $TOKEN_PATH (tag=review, view-only)"

LOCATION=$(curl -s -o /dev/null -w "%{http_code} %{redirect_url}" "http://localhost:$PORT$TOKEN_PATH")
ENC_TOKEN_PATH=$(python3 -c "import urllib.parse;print(urllib.parse.quote('$TOKEN_PATH',safe=''))")
case "$LOCATION" in
  "302 "*"/login?next=$ENC_TOKEN_PATH"*) echo "PASS: logged-out access redirects to /login?next=..." ;;
  *) echo "FAIL: expected redirect to /login?next=$ENC_TOKEN_PATH; got '$LOCATION'"; exit 1 ;;
esac

curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' \
  "http://localhost:$PORT/login" > /dev/null

# /shared/<token> for a logged-in user redirects DIRECTLY to the grain's
# _handoff_redeem (skipping the shell's /_handoff entirely; we already
# know who the user is from the shell session). curl -L follows the
# redirect chain; the grain cookie ends up in $BCOOK.
FINAL_STATUS=$(curl -sL -b "$BCOOK" -c "$BCOOK" -o /dev/null -w "%{http_code} %{url_effective}" "http://localhost:$PORT$TOKEN_PATH")
echo "$FINAL_STATUS" | grep -q "$ACHAT_URL" || { echo "FAIL: redeem didn't land at grain URL; got '$FINAL_STATUS'"; exit 1; }
echo "PASS: logged-in redeem landed at the grain ($FINAL_STATUS)"

BWHO=$(curl -s -b "$BCOOK" "${ACHAT_URL}api/whoami")
echo "$BWHO" | grep -q '"username":"bob"' || { echo "FAIL: whoami not for bob: $BWHO"; exit 1; }
echo "$BWHO" | grep -qE '"shareTag":"review"' || { echo "FAIL: share tag not surfaced: $BWHO"; exit 1; }
echo "PASS: bob has access; X-Aistorm-Share-Tag=review reaches the app"

PARENT_CHAIN_OK=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys,json
caps=json.load(sys.stdin); byId={c['id']:c for c in caps}
bobs=[c for c in caps if c['interface']=='http.route.v1' and c['parent_id'] and c['revoked_at'] is None]
if not bobs: print('no'); sys.exit()
b=bobs[0]; parent=byId[b['parent_id']]
print('yes' if parent.get('display_tag')=='review' else 'no')
")
[ "$PARENT_CHAIN_OK" = "yes" ] || { echo "FAIL: bob's cap should descend from a review-tagged parent"; exit 1; }
echo "PASS: bob's cap parents up to the review-tagged token cap (audit chain visible)"

curl -sf -c "$CCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"carol","password":"password456"}' "http://localhost:$PORT/login" > /dev/null
curl -sL -b "$CCOOK" -c "$CCOOK" -o /dev/null "http://localhost:$PORT$TOKEN_PATH"
CWHO=$(curl -sf -b "$CCOOK" "${ACHAT_URL}api/whoami")
echo "$CWHO" | grep -q '"username":"carol"' || { echo "FAIL: carol whoami: $CWHO"; exit 1; }
echo "PASS: carol redeems same link independently"

BUID=$(echo "$BWHO" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
CUID=$(echo "$CWHO" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
[ "$BUID" != "$CUID" ] || { echo "FAIL: bob and carol have same opaque uid"; exit 1; }
echo "PASS: bob's and carol's per-instance ids differ (${BUID:0:10}… vs ${CUID:0:10}…)"

curl -sf -b "$ACOOK" -X DELETE "http://localhost:$PORT/api/share-links/$TOKEN_VAL" > /dev/null
BSTAT=$(curl -sL -b "$BCOOK" -c "$BCOOK" -o /dev/null -w "%{http_code}" "${ACHAT_URL}api/whoami")
CSTAT=$(curl -sL -b "$CCOOK" -c "$CCOOK" -o /dev/null -w "%{http_code}" "${ACHAT_URL}api/whoami")
[ "$BSTAT" = "403" ] || { echo "FAIL: bob should be 403 after revoke, got $BSTAT"; exit 1; }
[ "$CSTAT" = "403" ] || { echo "FAIL: carol should be 403 after revoke, got $CSTAT"; exit 1; }
echo "PASS: revoke-the-link transitively severed bob AND carol (both 403)"

REDEEM_STAT=$(curl -s -b "$BCOOK" -o /tmp/redeem-stat -w "%{http_code}" "http://localhost:$PORT$TOKEN_PATH")
grep -qi "revoked" /tmp/redeem-stat || { echo "FAIL: revoked link should say revoked; got $(cat /tmp/redeem-stat)"; exit 1; }
echo "PASS: re-redeeming the revoked link is refused with status=revoked"

curl -sf -b "$ACOOK" "${ACHAT_URL}api/whoami" > /dev/null
echo "PASS: alice's direct access unaffected by the revoke"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo ""
echo "OK — URL-based sharing works end-to-end on subdomains."
