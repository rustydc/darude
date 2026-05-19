#!/usr/bin/env bash
# Anonymous redemption + signup-via-link end-to-end.
#
#   1. alice creates THREE links:
#        - default (login required)
#        - allow_anonymous=true
#        - allow_signup=true
#   2. logged-out visitor on default link  → 302 /login?next=
#   3. logged-out visitor on anon link     → auto-create anonymous user,
#                                           302 /app/<id>/, whoami username
#                                           starts with "anon-"
#   4. logged-out visitor on signup link   → 302 /signup?token=
#   5. POST /signup creates real user, logs in, lands in /app/<id>/
#      and that user can log in again later normally
#   6. revoking the anonymous link blocks the original anon visitor
#      AND blocks any future anonymous redemption attempt
#
# Demonstrates that anon and signup are just two branches on /shared/<token>
# atop the same parent_id capability chain — no policy code on the
# downstream path.

set -euo pipefail
cd "$(dirname "$0")/.."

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
  "http://127.0.0.1:$PORT/setup" > /dev/null
for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOK" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))"); [ "$N" = "3" ] && break; done
ACHAT=$(curl -s -b "$ACOOK" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i['name']=='basic-chat'][0])")
for i in $(seq 1 10); do curl -sf -b "$ACOOK" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami" > /dev/null 2>&1 && break; sleep 1; done
echo "PASS: alice up, chat ready"

# Three links: default, anon, signup
DEFAULT_LINK=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"],"tag":"default"}' \
  "http://127.0.0.1:$PORT/api/instances/$ACHAT/share-link" | python3 -c "import sys,json;j=json.load(sys.stdin);print(j['url'])")
ANON_LINK=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"],"tag":"public-view","allowAnonymous":true}' \
  "http://127.0.0.1:$PORT/api/instances/$ACHAT/share-link" | python3 -c "import sys,json;j=json.load(sys.stdin);print(j['url'])")
SIGNUP_RESP=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view","edit"],"tag":"join-link","allowSignup":true,"maxUses":10}' \
  "http://127.0.0.1:$PORT/api/instances/$ACHAT/share-link")
SIGNUP_LINK=$(echo "$SIGNUP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['url'])")
SIGNUP_TOKEN=$(echo "$SIGNUP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['token'])")
echo "PASS: created three links — default, anon-allowed, signup-allowed"

# Default link: logged-out → /login?next=
LOC=$(curl -s -o /dev/null -w "%{redirect_url}" "http://127.0.0.1:$PORT$DEFAULT_LINK")
echo "$LOC" | grep -q "/login?next=" || { echo "FAIL: default link should bounce to /login?next; got $LOC"; exit 1; }
echo "PASS: default link (no anon, no signup) bounces logged-out to /login"

# Anon link: logged-out → 302 /app/, cookie jar gets a session
LOC=$(curl -s -c "$ANONCOOK" -o /dev/null -w "%{redirect_url}" "http://127.0.0.1:$PORT$ANON_LINK")
echo "$LOC" | grep -q "/app/$ACHAT/" || { echo "FAIL: anon link should land at /app/$ACHAT/; got $LOC"; exit 1; }
echo "PASS: anon link redirects logged-out visitor straight to /app/"

# Anon's whoami: username starts with "anon-", share tag surfaced
ANON_WHO=$(curl -s -b "$ANONCOOK" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami")
echo "$ANON_WHO" | grep -qE '"username":"anon-' || { echo "FAIL: anon whoami: $ANON_WHO"; exit 1; }
echo "$ANON_WHO" | grep -q '"shareTag":"public-view"' || { echo "FAIL: anon share-tag: $ANON_WHO"; exit 1; }
echo "PASS: anonymous visitor has ephemeral handle and inherits the link's tag"

# Two anonymous visitors get DIFFERENT opaque uids
ANON2=$(mktemp)
curl -s -c "$ANON2" -o /dev/null "http://127.0.0.1:$PORT$ANON_LINK"
WHO2=$(curl -s -b "$ANON2" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami")
UID1=$(echo "$ANON_WHO" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
UID2=$(echo "$WHO2" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
[ "$UID1" != "$UID2" ] || { echo "FAIL: two anon visitors got same opaque uid"; exit 1; }
echo "PASS: two anonymous visitors get distinct opaque ids (${UID1:0:10}…, ${UID2:0:10}…)"
rm -f "$ANON2"

# Anon viewer is read-only; sending should 403
STATUS=$(curl -s -b "$ANONCOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"anon try"}' -o /dev/null -w "%{http_code}" \
  "http://127.0.0.1:$PORT/app/$ACHAT/api/conversations/c1/send")
[ "$STATUS" = "403" ] || { echo "FAIL: anon send should be 403, got $STATUS"; exit 1; }
echo "PASS: anonymous visitor is read-only (send → 403)"

# Signup link: logged-out → 302 /signup?token=
LOC=$(curl -s -o /dev/null -w "%{redirect_url}" "http://127.0.0.1:$PORT$SIGNUP_LINK")
echo "$LOC" | grep -q "/signup?token=" || { echo "FAIL: signup link should bounce to /signup?token; got $LOC"; exit 1; }
echo "PASS: signup link bounces logged-out visitor to /signup?token=..."

# Submit signup
RESP=$(curl -sf -c "$SIGNUPCOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$SIGNUP_TOKEN\",\"handle\":\"dave\",\"displayName\":\"Dave\",\"password\":\"davepass1\"}" \
  "http://127.0.0.1:$PORT/signup")
RESP_INST=$(echo "$RESP" | python3 -c "import sys,json;print(json.load(sys.stdin).get('instanceId',''))")
[ "$RESP_INST" = "$ACHAT" ] || { echo "FAIL: signup didn't redeem to chat; got $RESP"; exit 1; }
echo "PASS: signup created dave + redeemed in one shot"

# Dave can hit /app/ with his cookie, edit permission granted
DAVE_WHO=$(curl -s -b "$SIGNUPCOOK" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami")
echo "$DAVE_WHO" | grep -q '"username":"dave"' || { echo "FAIL: dave whoami: $DAVE_WHO"; exit 1; }
echo "$DAVE_WHO" | grep -q '"permissions"' | head -1
echo "$DAVE_WHO" | grep -q '"edit"' || { echo "FAIL: dave didn't get edit perm: $DAVE_WHO"; exit 1; }
echo "PASS: dave has access + the link's edit permission"

# Dave can log out and log back in via /login (account is permanent)
curl -sf -b "$SIGNUPCOOK" -X POST "http://127.0.0.1:$PORT/logout" > /dev/null
LOGIN_RESP=$(curl -sf -c "$RETURNCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"dave","password":"davepass1"}' \
  "http://127.0.0.1:$PORT/login")
LOGIN_HANDLE=$(echo "$LOGIN_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin).get('user',{}).get('handle',''))")
[ "$LOGIN_HANDLE" = "dave" ] || { echo "FAIL: dave can't log back in: $LOGIN_RESP"; exit 1; }
echo "PASS: dave's account is permanent — he can log in again later"

# Revoke the anon link: original anon visitor and future anon visitors blocked
ANON_TOKEN=$(echo "$ANON_LINK" | sed 's|/shared/||')
curl -sf -b "$ACOOK" -X DELETE "http://127.0.0.1:$PORT/api/share-links/$ANON_TOKEN" > /dev/null
STATUS=$(curl -s -b "$ANONCOOK" -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami")
[ "$STATUS" = "403" ] || { echo "FAIL: existing anon should be 403 after revoke, got $STATUS"; exit 1; }
# A new visitor trying the anon link gets refused at the redemption step.
NEWANON=$(mktemp)
curl -s -c "$NEWANON" -o /tmp/anon-refused -w "%{http_code}" "http://127.0.0.1:$PORT$ANON_LINK" > /dev/null
grep -qi "revoked" /tmp/anon-refused || { echo "FAIL: new anon should be refused; got $(cat /tmp/anon-refused)"; exit 1; }
echo "PASS: revoking the anon link blocks existing AND future visitors"
rm -f "$NEWANON"

# Dave's redemption (via signup link, separate parent) is unaffected
STATUS=$(curl -s -b "$RETURNCOOK" -o /dev/null -w "%{http_code}" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami")
[ "$STATUS" = "200" ] || { echo "FAIL: dave should still have access via the signup link's chain, got $STATUS"; exit 1; }
echo "PASS: dave (signup-link chain) unaffected by revoking the anon link"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo ""
echo "OK — anonymous + signup link flows work end-to-end."
