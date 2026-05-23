#!/usr/bin/env bash
# Rust-platformd MVP e2e — counterpart to scripts/e2e-mvp.sh.
#
# Same assertions as the TS script:
#   - all three instances reach 'ready'
#   - basic-chat reverse-proxies to a working chain
#   - a chat message round-trips and returns "fake-echo: hello"
#   - >= 2 audit hops recorded (chat-caretaker + enforcer-caretaker)
#   - severing the chat's llm cap blocks subsequent chat calls
#   - enforcer + provider stay 'ready' after the sever
#
# Unlike the TS script, this one performs /setup first to mint an
# admin + session cookie — the API endpoints in the Rust port are all
# auth-gated, matching the TS server.ts policy (only /healthz is open).

set -euo pipefail
cd "$(dirname "$0")/.."

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-e2e-data}
PORT=${DARUDE_PORT:-7797}
LOG=${LOG:-/tmp/darude-rs-e2e.log}
COOKIES=/tmp/darude-rs-e2e.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

source "$(dirname "$0")/lib-e2e.sh"

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd..."
  (cd platformd-rs && cargo build --release --bin platformd --bins) || {
    echo "FAIL: cargo build"; exit 1; }
fi
ensure_cpp_provider_built

rm -rf "$DATA_DIR" "$COOKIES"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f /darude/bin/ 2>/dev/null || true
pkill -9 -f llm-openai-provider 2>/dev/null || true
pkill -9 -f llm-enforcer 2>/dev/null || true
pkill -9 -f basic-chat 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" DARUDE_FAKE_OPENAI=1 \
  "$BIN" > "$LOG" 2>&1 &
PLATFORMD_PID=$!
trap "kill $PLATFORMD_PID 2>/dev/null || true; pkill -9 -f /darude/bin/ 2>/dev/null || true; pkill -9 -f llm-openai-provider 2>/dev/null || true; pkill -9 -f llm-enforcer 2>/dev/null || true; pkill -9 -f basic-chat 2>/dev/null || true" EXIT

# Wait for /healthz and grab the printed setup token.
for i in $(seq 1 30); do
  sleep 1
  if curl -sf "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1; then
    break
  fi
done
SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token in log"; cat "$LOG"; exit 1; }

# Create admin + session cookie. -c COOKIES persists Set-Cookie.
curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://127.0.0.1:$PORT/setup" > /dev/null
echo "PASS: admin created via /setup"

api() { curl -sf -b "$COOKIES" "$@"; }

# Users land empty; launch basic-chat explicitly. The platform seeds
# its package on first run, so it's already in /api/apps for the
# launch endpoint. llm.chat.v1 auto-binds to the enforcer singleton.
CHAT_PKG=$(api "http://127.0.0.1:$PORT/api/apps" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print([p['id'] for p in a if p['app_id']=='basic-chat'][0])")
[ -n "$CHAT_PKG" ] || { echo "FAIL: basic-chat package not in /api/apps"; tail -50 "$LOG"; exit 1; }
LAUNCH=$(api -X POST -H 'content-type: application/json' \
  --data '{"name":"basic-chat"}' \
  "http://127.0.0.1:$PORT/api/apps/$CHAT_PKG/launch")
CHAT_ID=$(echo "$LAUNCH" | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
[ -n "$CHAT_ID" ] || { echo "FAIL: launch didn't return instanceId; got $LAUNCH"; exit 1; }
echo "PASS: launched basic-chat as $CHAT_ID"

# Wait for all 3 instances ready (provider + enforcer + the chat we
# just launched).
READY=0
for i in $(seq 1 30); do
  sleep 1
  READY=$(api "http://127.0.0.1:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$READY" = "3" ] && break
done
[ "$READY" = "3" ] || { echo "FAIL: only $READY/3 ready"; tail -50 "$LOG"; exit 1; }
echo "PASS: all three instances ready"

# Send a message through the chain.
REPLY=$(api -X POST -H 'content-type: application/json' \
  --data '{"content":"hello"}' \
  "http://127.0.0.1:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "chat reply: $REPLY"
echo "$REPLY" | grep -q 'fake-echo: hello' \
  || { echo "FAIL: chat reply unexpected"; exit 1; }
echo "PASS: chat → enforcer → provider chain delivered a reply"

# Audit: at least 2 ok 'chat' rows (chat-caretaker + enforcer-caretaker).
HOPS=$(api "http://127.0.0.1:$PORT/api/audit?limit=10" \
  | python3 -c "import json,sys;a=json.load(sys.stdin);print(sum(1 for e in a if e['operation']=='complete' and e['status']=='ok'))")
[ "$HOPS" -ge "2" ] \
  || { echo "FAIL: expected >=2 ok 'complete' audits, got $HOPS"; exit 1; }
echo "PASS: $HOPS audit rows for the two-hop chain"

# Sever chat's llm caretaker.
CHAT_CAP=$(api "http://127.0.0.1:$PORT/api/capabilities" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print([c['id'] for c in a if c['subject_id']=='$CHAT_ID' and c['logical']=='llm'][0])")
api -X POST "http://127.0.0.1:$PORT/api/capabilities/$CHAT_CAP/sever" > /dev/null
echo "severed chat's llm caretaker"

# Subsequent call should surface a revoke error.
REPLY2=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"content":"after"}' \
  "http://127.0.0.1:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "post-sever reply: $REPLY2"
echo "$REPLY2" | grep -qi 'revoke' \
  || { echo "FAIL: expected revoke in reply"; exit 1; }
echo "PASS: severed cap raises revoke error"

# Enforcer + provider unaffected.
STATUS=$(api "http://127.0.0.1:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
echo "post-sever statuses: $STATUS"
echo "$STATUS" | grep -q 'llm-enforcer=ready' \
  || { echo "FAIL: enforcer not still ready"; exit 1; }
echo "$STATUS" | grep -q 'llm-openai-provider=ready' \
  || { echo "FAIL: provider not still ready"; exit 1; }
echo "PASS: enforcer and provider unaffected by chat's sever"

kill -TERM $PLATFORMD_PID
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — Rust platformd passes the MVP success criterion."
