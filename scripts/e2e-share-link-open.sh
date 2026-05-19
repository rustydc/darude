#!/usr/bin/env bash
# Anonymous redemption + signup-via-link end-to-end on per-grain subdomains.

set -euo pipefail
cd "$(dirname "$0")/.."
source "$(dirname "$0")/lib-e2e.sh"

DATA_DIR=${AISTORM_DATA_DIR:-/tmp/aistorm-open-e2e}
PORT=${AISTORM_PORT:-7801}
LOG=${LOG:-/tmp/aistorm-open-e2e.log}
ACOOK=$(mktemp); ANONCOOK=$(mktemp); SIGNUPCOOK=$(mktemp); RETURNCOOK=$(mktemp)

rm -rf "$DATA_DIR"
pkill -f "platformd/dist/index" 2>/dev/null || true
pkill -f "/aistorm/bin/node" 2>/dev/null || true
sleep 1

AISTORM_DATA_DIR="$DATA_DIR" AISTORM_PORT="$PORT" AISTORM_FAKE_OPENAI=1 \
  node packages/platformd/dist/index.js > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -f /aistorm/bin/node 2>/dev/null || true; rm -f $ACOOK $ANONCOOK $SIGNUPCOOK $RETURNCOOK" EXIT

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
echo "PASS: alice up, chat ready at $ACHAT_URL"

DEFAULT_LINK=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"],"tag":"default"}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share-link" | python3 -c "import sys,json;j=json.load(sys.stdin);print(j['url'])")
ANON_LINK=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"],"tag":"public-view","allowAnonymous":true}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share-link" | python3 -c "import sys,json;j=json.load(sys.stdin);print(j['url'])")
SIGNUP_RESP=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view","edit"],"tag":"join-link","allowSignup":true,"maxUses":10}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share-link")
SIGNUP_LINK=$(echo "$SIGNUP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['url'])")
SIGNUP_TOKEN=$(echo "$SIGNUP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['token'])")
echo "PASS: created three links — default, anon-allowed, signup-allowed"

LOC=$(curl -s -o /dev/null -w "%{redirect_url}" "http://localhost:$PORT$DEFAULT_LINK")
echo "$LOC" | grep -q "/login?next=" || { echo "FAIL: default link should bounce to /login?next; got $LOC"; exit 1; }
echo "PASS: default link (no anon, no signup) bounces logged-out to /login"

# Anon link: GET /shared/<token> when logged out → anon user created
# server-side, redirect to grain handoff, curl -L follows.
FINAL=$(curl -sL -c "$ANONCOOK" -b "$ANONCOOK" -o /dev/null -w "%{http_code} %{url_effective}" "http://localhost:$PORT$ANON_LINK")
echo "$FINAL" | grep -q "$ACHAT_URL" || { echo "FAIL: anon link should land at $ACHAT_URL; got $FINAL"; exit 1; }
echo "PASS: anon link redirects logged-out visitor straight to grain"

ANON_WHO=$(curl -s -b "$ANONCOOK" "${ACHAT_URL}api/whoami")
echo "$ANON_WHO" | grep -qE '"username":"anon-' || { echo "FAIL: anon whoami: $ANON_WHO"; exit 1; }
echo "$ANON_WHO" | grep -q '"shareTag":"public-view"' || { echo "FAIL: anon share-tag: $ANON_WHO"; exit 1; }
echo "PASS: anonymous visitor has ephemeral handle and inherits the link's tag"

ANON2=$(mktemp)
curl -sL -c "$ANON2" -b "$ANON2" -o /dev/null "http://localhost:$PORT$ANON_LINK"
WHO2=$(curl -s -b "$ANON2" "${ACHAT_URL}api/whoami")
UID1=$(echo "$ANON_WHO" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
UID2=$(echo "$WHO2" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
[ "$UID1" != "$UID2" ] || { echo "FAIL: two anon visitors got same opaque uid"; exit 1; }
echo "PASS: two anonymous visitors get distinct opaque ids (${UID1:0:10}…, ${UID2:0:10}…)"
rm -f "$ANON2"

STATUS=$(curl -s -b "$ANONCOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"anon try"}' -o /dev/null -w "%{http_code}" "${ACHAT_URL}api/conversations/c1/send")
[ "$STATUS" = "403" ] || { echo "FAIL: anon send should be 403, got $STATUS"; exit 1; }
echo "PASS: anonymous visitor is read-only (send → 403)"

LOC=$(curl -s -o /dev/null -w "%{redirect_url}" "http://localhost:$PORT$SIGNUP_LINK")
echo "$LOC" | grep -q "/signup?token=" || { echo "FAIL: signup link should bounce to /signup?token; got $LOC"; exit 1; }
echo "PASS: signup link bounces logged-out visitor to /signup?token=..."

RESP=$(curl -sf -c "$SIGNUPCOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$SIGNUP_TOKEN\",\"handle\":\"dave\",\"displayName\":\"Dave\",\"password\":\"davepass1\"}" \
  "http://localhost:$PORT/signup")
RESP_INST=$(echo "$RESP" | python3 -c "import sys,json;print(json.load(sys.stdin).get('instanceId',''))")
[ "$RESP_INST" = "$ACHAT_ID" ] || { echo "FAIL: signup didn't redeem to chat; got $RESP"; exit 1; }
echo "PASS: signup created dave + redeemed in one shot"

warm_grain "$SIGNUPCOOK" "$ACHAT_URL"
DAVE_WHO=$(curl -s -b "$SIGNUPCOOK" "${ACHAT_URL}api/whoami")
echo "$DAVE_WHO" | grep -q '"username":"dave"' || { echo "FAIL: dave whoami: $DAVE_WHO"; exit 1; }
echo "$DAVE_WHO" | grep -q '"edit"' || { echo "FAIL: dave didn't get edit perm: $DAVE_WHO"; exit 1; }
echo "PASS: dave has access + the link's edit permission"

curl -sf -b "$SIGNUPCOOK" -X POST "http://localhost:$PORT/logout" > /dev/null
LOGIN_RESP=$(curl -sf -c "$RETURNCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"dave","password":"davepass1"}' \
  "http://localhost:$PORT/login")
LOGIN_HANDLE=$(echo "$LOGIN_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin).get('user',{}).get('handle',''))")
[ "$LOGIN_HANDLE" = "dave" ] || { echo "FAIL: dave can't log back in: $LOGIN_RESP"; exit 1; }
echo "PASS: dave's account is permanent — he can log in again later"

ANON_TOKEN=$(echo "$ANON_LINK" | sed 's|/shared/||')
curl -sf -b "$ACOOK" -X DELETE "http://localhost:$PORT/api/share-links/$ANON_TOKEN" > /dev/null
STATUS=$(curl -sL -b "$ANONCOOK" -c "$ANONCOOK" -o /dev/null -w "%{http_code}" "${ACHAT_URL}api/whoami")
[ "$STATUS" = "403" ] || { echo "FAIL: existing anon should be 403 after revoke, got $STATUS"; exit 1; }
NEWANON=$(mktemp)
curl -s -c "$NEWANON" -o /tmp/anon-refused -w "%{http_code}" "http://localhost:$PORT$ANON_LINK" > /dev/null
grep -qi "revoked" /tmp/anon-refused || { echo "FAIL: new anon should be refused; got $(cat /tmp/anon-refused)"; exit 1; }
echo "PASS: revoking the anon link blocks existing AND future visitors"
rm -f "$NEWANON"

warm_grain "$RETURNCOOK" "$ACHAT_URL"
STATUS=$(curl -s -b "$RETURNCOOK" -o /dev/null -w "%{http_code}" "${ACHAT_URL}api/whoami")
[ "$STATUS" = "200" ] || { echo "FAIL: dave should still have access via the signup link's chain, got $STATUS"; exit 1; }
echo "PASS: dave (signup-link chain) unaffected by revoking the anon link"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo ""
echo "OK — anonymous + signup link flows work on subdomains."
