#!/usr/bin/env bash
# Typed `many:` requires slots e2e — the multi-provider agent wiring.
#
# Asserts:
#   - the agent package launches with 8 grains (openai + anthropic +
#     router + enforcer + chat + 3 tools), wired chat → enforcer →
#     router → { openai, anthropic } via `from:` lists
#   - the router instance holds one `providers` broker grant per
#     wired sibling (logical = "providers", labels = grain ids)
#   - a standalone llm.chat.v1 grain (llm-fake) can be powerbox-offered
#     INTO the router's `providers` slot at runtime, and the chat's
#     model list picks up its catalog without any restart (slot grant →
#     session re-handshake → router catalog rebuild → enforcer → chat)
#   - the chat itself REFUSES an llm.chat.v1 cap on its accept channel
#     (a provider must not become an agent tool)
#   - auto-routing binds a slot when it's the only channel, and a chat
#     turn routed to the fake provider's model round-trips through the
#     full chain

set -euo pipefail
cd "$(dirname "$0")/.."


# First-party chat/agent grains are now image-packaged (runtime: image),
# which run under crun/runsc, not bwrap. Default this run to the gVisor
# tier (the path proven in CI) so the imaged catalog launches; override
# DARUDE_DEFAULT_ISOLATION to exercise the host-kernel crun path.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-slot-data}
PORT=${DARUDE_PORT:-7799}
LOG=${LOG:-/tmp/darude-rs-slot.log}
COOKIES=/tmp/darude-rs-slot.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

source "$(dirname "$0")/lib-e2e.sh"
seed_test_fixtures   # llm-fake

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd..."
  (cd platformd-rs && cargo build --release --bin platformd --bins) || {
    echo "FAIL: cargo build"; exit 1; }
fi

rm -rf "$DATA_DIR" "$COOKIES"
pkill -9 -f "$BIN" 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PLATFORMD_PID=$!
trap 'kill $PLATFORMD_PID 2>/dev/null || true' EXIT

for i in $(seq 1 30); do
  sleep 1
  curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && break
done
SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token in log"; cat "$LOG"; exit 1; }
curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created via /setup"

api() { curl -sf -b "$COOKIES" "$@"; }
jqpy() { python3 -c "import sys,json;$1"; }

# --- launch the agent cluster ---------------------------------------
AGENT_PKG=$(find_package "$COOKIES" "$PORT" agent)
[ -n "$AGENT_PKG" ] || { echo "FAIL: agent package not in catalog"; exit 1; }
api -X POST -H 'content-type: application/json' --data '{"name":"agent"}' \
  "http://localhost:$PORT/api/apps/$AGENT_PKG/launch" >/dev/null \
  || { echo "FAIL: launch agent"; exit 1; }

for i in $(seq 1 60); do
  READY=$(api "http://localhost:$PORT/api/instances" | jqpy "
a=json.load(sys.stdin)
print(sum(1 for i in a if i.get('app_id')=='agent' and i['status']=='ready'))")
  [ "${READY:-0}" -ge 8 ] && break
  sleep 1
done
[ "${READY:-0}" -ge 8 ] || { echo "FAIL: agent grains ready=$READY/8"; exit 1; }
echo "PASS: agent cluster up (8 grains: openai+anthropic+router+enforcer+chat+3 tools)"

agent_grain() {
  api "http://localhost:$PORT/api/instances" | jqpy "
a=json.load(sys.stdin)
m=[i['id'] for i in a if i.get('app_id')=='agent' and i.get('grain_id')=='$1']
print(m[0] if m else '')"
}
ROUTER_ID=$(agent_grain router)
CHAT_ID=$(agent_grain chat)
[ -n "$ROUTER_ID" ] && [ -n "$CHAT_ID" ] || { echo "FAIL: router/chat ids"; exit 1; }

# --- the from: list minted one providers grant per sibling ----------
LABELS=$(python3 - "$DATA_DIR/control.sqlite" "$ROUTER_ID" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
rows = c.execute(
    "SELECT offer_label FROM capabilities WHERE subject_id=? "
    "AND logical='providers' AND revoked_at IS NULL ORDER BY offer_label",
    (sys.argv[2],)).fetchall()
print(",".join(r[0] or "" for r in rows))
EOF
)
[ "$LABELS" = "anthropic,openai" ] || {
  echo "FAIL: router providers grants = [$LABELS], want [anthropic,openai]"; exit 1; }
echo "PASS: router holds a labeled providers grant per from: sibling"

# --- the chat refuses llm.chat.v1 on its accept channel -------------
FAKE_ID=$(launch_fake_llm "$COOKIES" "$PORT") || { echo "FAIL: launch llm-fake"; exit 1; }
REFUSE=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT_ID\",\"source\":\"$FAKE_ID\",\"interface\":\"llm.chat.v1\",\"slot\":\"\"}" \
  "http://localhost:$PORT/api/powerbox/offer")
echo "$REFUSE" | grep -q "model backend" || {
  echo "FAIL: chat accepted an llm.chat.v1 tool offer: $REFUSE"; exit 1; }
echo "PASS: chat refuses an llm.chat.v1 cap on the tool channel"

# --- offer the fake provider into the router's slot (auto-routed) ---
# No `slot` passed: the router's `providers` slot is the only channel
# (the router has no accept_cap.v1), so auto-routing must bind it.
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$ROUTER_ID\",\"source\":\"$FAKE_ID\",\"interface\":\"llm.chat.v1\",\"label\":\"fake\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: slot offer"; exit 1; }
N=$(python3 - "$DATA_DIR/control.sqlite" "$ROUTER_ID" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
print(c.execute(
    "SELECT COUNT(*) FROM capabilities WHERE subject_id=? "
    "AND logical='providers' AND revoked_at IS NULL",
    (sys.argv[2],)).fetchone()[0])
EOF
)
[ "$N" = "3" ] || { echo "FAIL: providers grants after offer = $N, want 3"; exit 1; }
echo "PASS: powerbox offer auto-routed into the providers slot (3 bindings)"

# --- the chat's model list picks the new provider up live -----------
# No restart anywhere: the slot bind re-handshakes the router, whose
# catalog rebuild folds in the fake provider's listModels; the chat
# reads it through the enforcer.
MODELS=""
for i in $(seq 1 20); do
  MODELS=$(api "http://localhost:$PORT/app/$CHAT_ID/api/models" || true)
  echo "$MODELS" | grep -q "gpt-4o-mini-fake" && break
  sleep 1
done
echo "$MODELS" | grep -q "gpt-4o-mini-fake" || {
  echo "FAIL: chat model list lacks the slot-bound provider: $MODELS"; exit 1; }
echo "PASS: chat model list includes the slot-bound provider's catalog"

# --- a chat turn routed to the new provider round-trips -------------
api -X PUT -H 'content-type: application/json' \
  --data '{"model":"gpt-4o-mini-fake"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/models/select" >/dev/null || true
REPLY=$(api -X POST -H 'content-type: application/json' \
  --data '{"content":"hello"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "chat reply: $REPLY"
# The agent chat has tool caps stashed (search/fetch/code auto-offers),
# so the turn runs the provider's agent() loop — llm-fake answers
# "fake-agent: ..." there ("fake-echo: ..." is its plain chat() shape).
# Either prefix proves the turn landed on the slot-bound provider.
echo "$REPLY" | grep -qE "fake-(agent|echo)" || {
  echo "FAIL: chat turn did not route to the slot-bound provider"; exit 1; }
echo "PASS: chat → enforcer → router → slot-bound provider round-trip"

echo
echo "OK — typed \`many:\` requires slots pass end to end."
