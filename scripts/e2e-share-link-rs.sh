#!/usr/bin/env bash
# URL-based sharing e2e against the Rust platformd.
# Port of scripts/e2e-share-link.sh — same shape, /shared/<token> with
# subdomain dispatch via /_handoff_redeem.

set -euo pipefail
cd "$(dirname "$0")/.."

# First-party chat/agent grains are now image-packaged (runtime: image),
# which run under crun/runsc, not bwrap. Default this run to the gVisor
# tier (the path proven in CI) so the imaged catalog launches; override
# DARUDE_DEFAULT_ISOLATION to exercise the host-kernel crun path.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

source "$(dirname "$0")/lib-e2e.sh"
seed_test_fixtures   # llm-fake

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-sl}
PORT=${DARUDE_PORT:-7800}
LOG=${LOG:-/tmp/darude-rs-sl.log}
ACOOK=$(mktemp); BCOOK=$(mktemp); CCOOK=$(mktemp)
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
trap "kill $PID 2>/dev/null || true; pkill -9 -f llm-openai-provider 2>/dev/null || true; pkill -9 -f llm-enforcer 2>/dev/null || true; pkill -9 -f basic-chat 2>/dev/null || true; rm -f $ACOOK $BCOOK $CCOOK" EXIT

for i in $(seq 1 20); do sleep 1; curl -sf "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break; done
TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/setup?token=//')
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; exit 1; }

curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null

LLM_ID=$(launch_fake_llm "$ACOOK" "$PORT")
[ -n "$LLM_ID" ] || { echo "FAIL: couldn't launch provider"; tail -50 "$LOG"; exit 1; }
ACHAT_ID=$(launch_basic_chat "$ACOOK" "$PORT" "$LLM_ID")
[ -n "$ACHAT_ID" ] || { echo "FAIL: couldn't launch alice's chat"; tail -50 "$LOG"; exit 1; }
for i in $(seq 1 20); do
  sleep 1
  N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))" 2>/dev/null || echo 0)
  [ "$N" = "2" ] && break
done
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
echo "PASS: alice generated link $TOKEN_PATH (tag=review, view-only)"

# Logged-out access redirects to /login?next=...
STATUS_LINE=$(curl -s -o /dev/null -w "%{http_code} %{redirect_url}" "http://localhost:$PORT$TOKEN_PATH")
ENC_PATH=$(python3 -c "import urllib.parse;print(urllib.parse.quote('$TOKEN_PATH',safe=''))")
echo "$STATUS_LINE" | grep -q "/login?next=$ENC_PATH" \
  || { echo "FAIL: logged-out redirect; got '$STATUS_LINE'"; exit 1; }
echo "PASS: logged-out access redirects to /login?next=..."

curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' \
  "http://localhost:$PORT/login" > /dev/null

# Logged-in redeem follows redirects to the grain URL.
FINAL=$(curl -sL -b "$BCOOK" -c "$BCOOK" -o /dev/null -w "%{http_code} %{url_effective}" "http://localhost:$PORT$TOKEN_PATH")
echo "$FINAL" | grep -q "$ACHAT_URL" \
  || { echo "FAIL: redeem didn't land at grain URL; got '$FINAL'"; exit 1; }
echo "PASS: logged-in redeem landed at the grain ($FINAL)"

BWHO=$(curl -s -b "$BCOOK" "${ACHAT_URL}api/whoami")
echo "$BWHO" | grep -q '"username":"bob"' \
  || { echo "FAIL: whoami not bob: $BWHO"; exit 1; }
echo "$BWHO" | grep -qE '"shareTag":"review"' \
  || { echo "FAIL: share tag not surfaced: $BWHO"; exit 1; }
echo "PASS: bob has access; X-Darude-Share-Tag=review reaches the app"

# carol redeems same link independently.
curl -sf -c "$CCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"carol","password":"password456"}' \
  "http://localhost:$PORT/login" > /dev/null
curl -sL -b "$CCOOK" -c "$CCOOK" -o /dev/null "http://localhost:$PORT$TOKEN_PATH"
CWHO=$(curl -s -b "$CCOOK" "${ACHAT_URL}api/whoami")
echo "$CWHO" | grep -q '"username":"carol"' \
  || { echo "FAIL: carol whoami: $CWHO"; exit 1; }
BOB_UID=$(echo "$BWHO" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
CAROL_UID=$(echo "$CWHO" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
[ "$BOB_UID" != "$CAROL_UID" ] \
  || { echo "FAIL: bob and carol got same user id"; exit 1; }
echo "PASS: carol redeems same link independently; user ids differ ($BOB_UID vs $CAROL_UID)"

# Revoke the link's parent cap → both lose access.
LINK_TOKEN=$(echo "$LINK_JSON" | python3 -c "import sys,json;print(json.load(sys.stdin)['token'])")
PARENT_CAP=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys,json
caps=json.load(sys.stdin)
# Parent token cap: object=$ACHAT_ID, display_tag='review' (it now
# chains under alice's owner cap, so it is NOT parentless).
m=[c for c in caps if c['object_id']=='$ACHAT_ID' and c['display_tag']=='review' and c.get('logical')!='owner']
print(m[0]['id'] if m else '')
")
[ -n "$PARENT_CAP" ] || { echo "FAIL: no parent cap"; exit 1; }
curl -sf -b "$ACOOK" -X POST "http://localhost:$PORT/api/capabilities/$PARENT_CAP/sever" > /dev/null

STATUS=$(curl -sL -b "$BCOOK" -c "$BCOOK" -o /dev/null -w "%{http_code}" "$ACHAT_URL")
[ "$STATUS" = "403" ] || { echo "FAIL: bob should be 403 post-revoke, got $STATUS"; exit 1; }
STATUS=$(curl -sL -b "$CCOOK" -c "$CCOOK" -o /dev/null -w "%{http_code}" "$ACHAT_URL")
[ "$STATUS" = "403" ] || { echo "FAIL: carol should be 403 post-revoke, got $STATUS"; exit 1; }
echo "PASS: revoke transitively severs bob AND carol"

# Alice (creator) still has direct access.
curl -sL -b "$ACOOK" -c "$ACOOK" -o /dev/null "$ACHAT_URL"
AWHO=$(curl -s -b "$ACOOK" "${ACHAT_URL}api/whoami")
echo "$AWHO" | grep -q '"username":"alice"' \
  || { echo "FAIL: alice lost access after revoke: $AWHO"; exit 1; }
echo "PASS: alice's direct access unaffected by the link revoke"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo
echo "OK — Rust platformd passes URL-based sharing end-to-end."
