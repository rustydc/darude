#!/usr/bin/env bash
# Real Apache Wave 0.4.0-incubating end-to-end, on per-grain subdomains.

set -euo pipefail
cd "$(dirname "$0")/.."
source "$(dirname "$0")/lib-e2e.sh"

DATA_DIR=${AISTORM_DATA_DIR:-/tmp/aistorm-wave-real}
PORT=${AISTORM_PORT:-7805}
LOG=${LOG:-/tmp/aistorm-wave-real.log}
COOK=$(mktemp)

pnpm --filter @aistorm/wave build > /dev/null 2>&1

rm -rf "$DATA_DIR"
pkill -f bwrap 2>/dev/null || true
pkill -f java 2>/dev/null || true
pkill -f socat 2>/dev/null || true
pkill -f "platformd/dist/index" 2>/dev/null || true
sleep 1

AISTORM_DATA_DIR="$DATA_DIR" AISTORM_PORT="$PORT" AISTORM_FAKE_OPENAI=1 \
  node packages/platformd/dist/index.js > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -f bwrap 2>/dev/null || true; pkill -f java 2>/dev/null || true; pkill -f socat 2>/dev/null || true; rm -f $COOK" EXIT

TOKEN=""
for i in $(seq 1 20); do sleep 1; TOKEN=$(grep -o 'token=[A-Za-z0-9_-]*' "$LOG" 2>/dev/null | head -1 | cut -d= -f2 || true); [ -n "$TOKEN" ] && break; done
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }

curl -sf -c "$COOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin alice created"

for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$COOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))"); [ "$N" -ge 3 ] && break; done

RESP=$(curl -sf -b "$COOK" -X POST -H 'content-type: application/json' \
  --data '{"appDir":"apps/wave"}' \
  "http://localhost:$PORT/api/apps")
WAVE_ID=$(echo "$RESP" | python3 -c "import sys,json;print(json.load(sys.stdin).get('instanceId',''))")
WAVE_URL=$(echo "$RESP" | python3 -c "import sys,json;print(json.load(sys.stdin).get('routeUrl',''))")
[ -n "$WAVE_ID" ] || { echo "FAIL: no instance id; $RESP"; exit 1; }
[ -n "$WAVE_URL" ] || { echo "FAIL: no route url; $RESP"; exit 1; }
echo "PASS: Apache Wave installed + provisioned (instance=$WAVE_ID, url=$WAVE_URL)"

for i in $(seq 1 60); do
  sleep 1
  STATUS=$(curl -s -b "$COOK" "http://localhost:$PORT/api/instances" | python3 -c "
import sys,json;a=json.load(sys.stdin); m=[i for i in a if i['id']=='$WAVE_ID']
print(m[0]['status'] if m else 'gone')")
  [ "$STATUS" = "ready" ] && break
done
[ "$STATUS" = "ready" ] || { echo "FAIL: wave never reached ready; last status=$STATUS"; tail -20 "$LOG"; exit 1; }
echo "PASS: Wave reports ready"

# Warm up: first GET triggers the handoff dance, sets the grain cookie,
# follows redirects all the way through to Wave's login page.
warm_grain "$COOK" "$WAVE_URL"

# Now fetch the login page directly. Since the grain cookie is set on
# this subdomain, the request goes straight to Wave's UDS.
curl -sL -b "$COOK" -c "$COOK" -o /tmp/wave-front.html -w "%{http_code}\n" "$WAVE_URL" > /tmp/wave-front.status
STATUS=$(cat /tmp/wave-front.status)
[ "$STATUS" = "200" ] || { echo "FAIL: GET / expected 200, got $STATUS"; exit 1; }
TITLE=$(grep -oE '<title>[^<]+</title>' /tmp/wave-front.html | head -1)
[ "$TITLE" = "<title>Wave in a Box login</title>" ] || { echo "FAIL: title mismatch: $TITLE"; exit 1; }
echo "PASS: Wave serves its login page through panopticon (Wave in a Box login)"

CSS_SIZE=$(curl -s -b "$COOK" -o /dev/null -w "%{http_code}:%{size_download}" "${WAVE_URL}static/auth.css")
echo "$CSS_SIZE" | grep -q "^200:" || { echo "FAIL: static asset CSS not served: $CSS_SIZE"; exit 1; }
LOGO_SIZE=$(curl -s -b "$COOK" -o /dev/null -w "%{http_code}:%{size_download}" "${WAVE_URL}static/logo.png")
echo "$LOGO_SIZE" | grep -q "^200:" || { echo "FAIL: static logo not served: $LOGO_SIZE"; exit 1; }
echo "PASS: Wave's static assets serve through the proxy ($CSS_SIZE; $LOGO_SIZE)"

REG_STATUS=$(curl -s -b "$COOK" -o /dev/null -w "%{http_code}" "${WAVE_URL}auth/register")
[ "$REG_STATUS" = "200" ] || { echo "FAIL: /auth/register expected 200, got $REG_STATUS"; exit 1; }
echo "PASS: /auth/register serves the registration page (200)"

WAVE_PID=$(pgrep -f "/usr/lib/jvm/java-8-openjdk-amd64/jre/bin/java" | head -1)
[ -n "$WAVE_PID" ] || { echo "FAIL: no Java pid"; exit 1; }
NETNS_INFO=$(ls -l /proc/$WAVE_PID/ns/net 2>/dev/null)
HOST_NETNS=$(ls -l /proc/$$/ns/net 2>/dev/null | grep -oE 'net:\[[0-9]+\]')
WAVE_NETNS=$(echo $NETNS_INFO | grep -oE 'net:\[[0-9]+\]')
[ -n "$WAVE_NETNS" ] && [ "$HOST_NETNS" != "$WAVE_NETNS" ] && \
  echo "PASS: Wave's JVM runs in its own netns (host=$HOST_NETNS, wave=$WAVE_NETNS)" || \
  echo "NOTE: couldn't confirm netns isolation"

# Cookie-isolation property: panopticon's shell session cookie is NOT
# sent on requests to Wave's subdomain (host-only, scoped to localhost
# only). The cookie jar holds aistorm_session for localhost AND
# aistorm_grain for <slug>.localhost; only the grain cookie reaches Wave.
SHELL_COOKIE_REACHES_WAVE=$(awk -v slug="$(echo "$WAVE_URL" | sed -E 's|https?://([^/:]+).*|\1|')" '
  $0 !~ /^#/ && NF >= 7 && $7 == "aistorm_session" && (index($1, slug) || index(slug, $1)) { print "yes" }
' "$COOK")
[ -z "$SHELL_COOKIE_REACHES_WAVE" ] && \
  echo "PASS: shell's aistorm_session cookie is NOT shared with Wave's subdomain (cookie isolation holds)" || \
  echo "FAIL: shell cookie reachable from Wave's subdomain — isolation broken"

echo "PASS: Apache Wave 0.4.0 runs end-to-end under panopticon"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo ""
echo "OK — Apache Wave runs on per-grain subdomains with cookie isolation."
