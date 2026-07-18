#!/usr/bin/env bash
# Rust-platformd MVP e2e — counterpart to scripts/e2e-mvp.sh.
#
# Same assertions as the TS script:
#   - all three instances reach 'ready'
#   - basic-chat reverse-proxies to a working chain
#   - a chat message round-trips and returns "fake-agent: Alice: hello"
#   - >= 2 audit hops recorded (chat-caretaker + enforcer-caretaker)
#   - severing the chat's llm cap blocks subsequent chat calls
#   - enforcer + provider stay 'ready' after the sever
#
# Unlike the TS script, this one performs /setup first to mint an
# admin + session cookie — the API endpoints in the Rust port are all
# auth-gated, matching the TS server.ts policy (only /healthz is open).

set -euo pipefail
cd "$(dirname "$0")/.."


# First-party chat/agent grains are now image-packaged (runtime: image),
# which run under crun/runsc, not bwrap. Default this run to the gVisor
# tier (the path proven in CI) so the imaged catalog launches; override
# DARUDE_DEFAULT_ISOLATION to exercise the host-kernel crun path.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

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

rm -rf "$DATA_DIR" "$COOKIES"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f /darude/bin/ 2>/dev/null || true
pkill -9 -f llm-openai-provider 2>/dev/null || true
pkill -9 -f llm-enforcer 2>/dev/null || true
pkill -9 -f basic-chat 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PLATFORMD_PID=$!
trap "kill $PLATFORMD_PID 2>/dev/null || true; pkill -9 -f /darude/bin/ 2>/dev/null || true; pkill -9 -f llm-openai-provider 2>/dev/null || true; pkill -9 -f llm-enforcer 2>/dev/null || true; pkill -9 -f basic-chat 2>/dev/null || true" EXIT

# Wait for /healthz and grab the printed setup token.
for i in $(seq 1 30); do
  sleep 1
  if curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1; then
    break
  fi
done
SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token in log"; cat "$LOG"; exit 1; }

# Create admin + session cookie. -c COOKIES persists Set-Cookie.
curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created via /setup"

api() { curl -sf -b "$COOKIES" "$@"; }

# Users land empty. Admin launches the chain explicitly:
#   llm-fake → enforcer → basic-chat. The two-hop caretaker chain
#   (chat-caretaker → enforcer-caretaker → fake) is what the audit
#   assertion below verifies. llm-fake is a tiny Rust grain that
#   advertises llm.chat.v1 and returns "fake-echo: ..." responses
#   without any network — the no-key, no-egress stand-in for the real
#   llm-openai-provider.
LLM_ID=$(launch_fake_llm "$COOKIES" "$PORT")
[ -n "$LLM_ID" ] || { echo "FAIL: couldn't launch llm-fake"; tail -50 "$LOG"; exit 1; }
ENF_ID=$(launch_enforcer "$COOKIES" "$PORT" "$LLM_ID")
[ -n "$ENF_ID" ] || { echo "FAIL: couldn't launch enforcer"; tail -50 "$LOG"; exit 1; }
CHAT_ID=$(launch_basic_chat "$COOKIES" "$PORT" "$ENF_ID")
[ -n "$CHAT_ID" ] || { echo "FAIL: couldn't launch chat"; tail -50 "$LOG"; exit 1; }
echo "PASS: launched provider + enforcer + chat ($CHAT_ID)"

# Wait for all 3 instances ready.
READY=0
for i in $(seq 1 30); do
  sleep 1
  READY=$(api "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$READY" = "3" ] && break
done
[ "$READY" = "3" ] || { echo "FAIL: only $READY/3 ready"; tail -50 "$LOG"; exit 1; }
echo "PASS: all three instances ready"

# Send a message through the chain.
REPLY=$(api -X POST -H 'content-type: application/json' \
  --data '{"content":"hello"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
# basic-chat is multi-user: each user turn is prefixed with the sender's
# display name (here "Alice") so the model — and the fake echo — see it.
echo "chat reply: $REPLY"
# The reply rides the agent() path — basic-chat always has at least
# the platform notify tool stashed — and llm-fake's no-directive agent
# turn echoes the (author-prefixed) user message.
echo "$REPLY" | grep -q 'fake-agent: Alice: hello' \
  || { echo "FAIL: chat reply unexpected"; exit 1; }
# Reply provenance: the provider-reported model rides AgentResponse
# up through the enforcer relay into the reply JSON.
echo "$REPLY" | grep -q '"model":"gpt-4o-mini-fake"' \
  || { echo "FAIL: reported model missing from reply"; exit 1; }
echo "PASS: chat → enforcer → provider chain delivered a reply"

# Audit: at least 2 ok 'chat' rows (chat-caretaker + enforcer-caretaker).
# The Rust generic caretaker records each forwarded call as
# "<interface>#<method_id>" (here llm.chat.v1#0), not the TS port's
# "complete" — count the ok chat hops in that shape.
HOPS=$(api "http://localhost:$PORT/api/audit?limit=10" \
  | python3 -c "import json,sys;a=json.load(sys.stdin);print(sum(1 for e in a if e['operation'].startswith('llm.chat.v1') and e['status']=='ok'))")
[ "$HOPS" -ge "2" ] \
  || { echo "FAIL: expected >=2 ok llm.chat.v1 audits, got $HOPS"; exit 1; }
echo "PASS: $HOPS audit rows for the two-hop chain"

# Sever chat's llm caretaker.
CHAT_CAP=$(api "http://localhost:$PORT/api/capabilities" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print([c['id'] for c in a if c['subject_id']=='$CHAT_ID' and c['logical']=='llm'][0])")
api -X POST "http://localhost:$PORT/api/capabilities/$CHAT_CAP/sever" > /dev/null
echo "severed chat's llm caretaker"

# Subsequent call should surface a revoke error.
REPLY2=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"content":"after"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "post-sever reply: $REPLY2"
echo "$REPLY2" | grep -qi 'revoke' \
  || { echo "FAIL: expected revoke in reply"; exit 1; }
echo "PASS: severed cap raises revoke error"

# Enforcer + provider unaffected.
STATUS=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
echo "post-sever statuses: $STATUS"
echo "$STATUS" | grep -q 'llm-enforcer=ready' \
  || { echo "FAIL: enforcer not still ready"; exit 1; }
echo "$STATUS" | grep -q 'llm-fake=ready' \
  || { echo "FAIL: llm-fake not still ready"; exit 1; }
echo "PASS: enforcer and llm-fake unaffected by chat's sever"

kill -TERM $PLATFORMD_PID
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — Rust platformd passes the MVP success criterion."
