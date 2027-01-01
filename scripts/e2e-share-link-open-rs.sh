#!/usr/bin/env bash
# Anonymous + signup share links against the Rust platformd. Port of
# scripts/e2e-share-link-open.sh.

set -euo pipefail
cd "$(dirname "$0")/.."

# First-party chat/agent grains are now image-packaged (runtime: image),
# which run under runsc or crun. Default this run to the gVisor
# tier (the path proven in CI) so the imaged catalog launches; override
# DARUDE_DEFAULT_ISOLATION to exercise the host-kernel crun path.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-slo}
PORT=${DARUDE_PORT:-7801}
LOG=${LOG:-/tmp/darude-rs-slo.log}
ACOOK=$(mktemp); ANON1=$(mktemp); ANON2=$(mktemp); DAVECOOK=$(mktemp)
BIN=${BIN:-platformd-rs/target/release/platformd}

e2e_rm_data_dir "$DATA_DIR"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f llm-openai-provider 2>/dev/null || true
pkill -9 -f llm-enforcer 2>/dev/null || true
pkill -9 -f basic-chat 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -9 -f llm-openai-provider 2>/dev/null || true; pkill -9 -f llm-enforcer 2>/dev/null || true; pkill -9 -f basic-chat 2>/dev/null || true; rm -f $ACOOK $ANON1 $ANON2 $DAVECOOK" EXIT

for _ in $(seq 1 20); do sleep 1; curl -sf "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break; done
TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/setup?token=//')

curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null

LLM_ID=$(launch_fake_llm "$ACOOK" "$PORT")
[ -n "$LLM_ID" ] || { echo "FAIL: couldn't launch provider"; tail -50 "$LOG"; exit 1; }
ACHAT_ID=$(launch_basic_chat "$ACOOK" "$PORT" "$LLM_ID")
[ -n "$ACHAT_ID" ] || { echo "FAIL: couldn't launch alice's chat"; tail -50 "$LOG"; exit 1; }
for _ in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))" 2>/dev/null || echo 0); [ "$N" = "2" ] && break; done
ACHAT_URL=$(api_route_url "$ACOOK" "$PORT" "$ACHAT_ID")
warm_grain "$ACOOK" "$ACHAT_URL"
echo "PASS: alice up, chat ready at $ACHAT_URL"

# Three links: default (no anon, no signup), anon-allowed, signup-allowed.
DEFAULT=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"]}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share-link" | python3 -c "import sys,json;print(json.load(sys.stdin)['token'])")
ANON=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"],"allowAnonymous":true,"tag":"guest"}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share-link" | python3 -c "import sys,json;print(json.load(sys.stdin)['token'])")
SIGNUP=$(curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view","edit"],"allowSignup":true,"tag":"member"}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share-link" | python3 -c "import sys,json;print(json.load(sys.stdin)['token'])")
echo "PASS: created three links — default, anon-allowed, signup-allowed"

# Default link (no flags) bounces to /login.
LOC=$(curl -s -o /dev/null -w "%{http_code} %{redirect_url}" "http://localhost:$PORT/shared/$DEFAULT")
echo "$LOC" | grep -q "/login?next=" \
  || { echo "FAIL: default link should bounce to /login, got '$LOC'"; exit 1; }
echo "PASS: default link (no anon, no signup) bounces logged-out to /login"

# Accepting the invitation mints a guest session and opens the grain.
FINAL=$(accept_share_link "$ANON1" "http://localhost:$PORT/shared/$ANON")
echo "$FINAL" | grep -q "$ACHAT_URL" \
  || { echo "FAIL: anon redirect to grain; got '$FINAL'"; exit 1; }
echo "PASS: accepting as a guest opens the grain"

ANON_WHO=$(curl -s -b "$ANON1" "${ACHAT_URL}api/whoami")
echo "$ANON_WHO" | grep -qE '"username":"anon-' \
  || { echo "FAIL: anon username; got $ANON_WHO"; exit 1; }
echo "$ANON_WHO" | grep -qE '"shareTag":"guest"' \
  || { echo "FAIL: anon share tag; got $ANON_WHO"; exit 1; }
echo "PASS: anonymous visitor has ephemeral handle and inherits the link's tag"

# Second anon visitor gets a different opaque id.
accept_share_link "$ANON2" "http://localhost:$PORT/shared/$ANON" > /dev/null
ANON1_UID=$(echo "$ANON_WHO" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
ANON2_UID=$(curl -s -b "$ANON2" "${ACHAT_URL}api/whoami" | python3 -c "import sys,json;print(json.load(sys.stdin)['userId'])")
[ "$ANON1_UID" != "$ANON2_UID" ] \
  || { echo "FAIL: two anon visitors got same opaque id"; exit 1; }
echo "PASS: two anonymous visitors get distinct opaque ids ($ANON1_UID, $ANON2_UID)"

# Anon visitor is view-only (no run permission on the link).
STATUS=$(curl -s -b "$ANON1" -X POST -H 'content-type: application/json' \
  --data '{"content":"hi"}' -o /dev/null -w "%{http_code}" \
  "${ACHAT_URL}api/conversations/c1/send")
[ "$STATUS" = "403" ] || { echo "FAIL: anon should be 403 on send, got $STATUS"; exit 1; }
echo "PASS: anonymous visitor is read-only (send → 403)"

# Signup link: logged-out visitor sees /signup?token=...
LOC=$(curl -s -o /dev/null -w "%{http_code} %{redirect_url}" "http://localhost:$PORT/shared/$SIGNUP")
echo "$LOC" | grep -q "/signup?token=" \
  || { echo "FAIL: signup-link should redirect to /signup; got '$LOC'"; exit 1; }
echo "PASS: signup link bounces logged-out visitor to /signup?token=..."

# Sign up + redeem in one POST.
RESP=$(curl -sf -c "$DAVECOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$SIGNUP\",\"handle\":\"dave\",\"displayName\":\"Dave\",\"password\":\"password789\"}" \
  "http://localhost:$PORT/signup")
echo "$RESP" | grep -q '"user"' \
  || { echo "FAIL: signup didn't return user; got $RESP"; exit 1; }
echo "PASS: signup created dave + redeemed in one shot"

# Dave can read alice's shared grain.
SIGNUP_TARGET=$(echo "$RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['routeUrl'])")
follow_handoff "$DAVECOOK" "$SIGNUP_TARGET" > /dev/null
DWHO=$(curl -s -b "$DAVECOOK" "${ACHAT_URL}api/whoami")
echo "$DWHO" | grep -q '"username":"dave"' \
  || { echo "FAIL: dave whoami; got $DWHO"; exit 1; }
echo "$DWHO" | grep -qE '"shareTag":"member"' \
  || { echo "FAIL: dave's share tag; got $DWHO"; exit 1; }
echo "$DWHO" | grep -q '"edit"' || { echo "FAIL: missing editor permission"; exit 1; }
STATUS=$(curl -s -o /dev/null -w '%{http_code}' -b "$DAVECOOK" \
  -X POST -H 'content-type: application/json' --data '{"content":"hi"}' \
  "${ACHAT_URL}api/conversations/c1/send")
[ "$STATUS" = "403" ] || { echo "FAIL: edit without run should be 403 on send, got $STATUS"; exit 1; }
echo "PASS: dave can edit but cannot run the agent"

# Revoking the anon link blocks existing AND new visitors.
ANON_PARENT=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys,json
caps=json.load(sys.stdin)
m=[c for c in caps if c['object_id']=='$ACHAT_ID' and c['display_tag']=='guest' and c.get('logical')!='owner']
print(m[0]['id'] if m else '')
")
[ -n "$ANON_PARENT" ] || { echo "FAIL: no anon-link parent cap"; exit 1; }
curl -sf -b "$ACOOK" -X POST "http://localhost:$PORT/api/capabilities/$ANON_PARENT/sever" > /dev/null
STATUS=$(follow_handoff "$ANON1" "$ACHAT_URL" | cut -d" " -f1)
[ "$STATUS" = "403" ] || { echo "FAIL: anon1 should be 403 post-revoke, got $STATUS"; exit 1; }
echo "PASS: revoking the anon link blocks existing visitors"

# Dave is unaffected (different parent cap chain — signup link).
warm_grain "$DAVECOOK" "$ACHAT_URL"
DWHO2=$(curl -s -b "$DAVECOOK" "${ACHAT_URL}api/whoami")
echo "$DWHO2" | grep -q '"username":"dave"' \
  || { echo "FAIL: dave lost access; got $DWHO2"; exit 1; }
echo "PASS: dave (signup-link chain) unaffected by revoking the anon link"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo
echo "OK — Rust platformd: anonymous + signup share-link flows work."
