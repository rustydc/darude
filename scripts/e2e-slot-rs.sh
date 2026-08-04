#!/usr/bin/env bash
# Typed `many:` requires slots e2e — runtime slot binding via the
# powerbox, on individually launched single-grain packages (no
# multi-grain wiring; install-time `from:` lists are gone).
#
# Cluster: llm-fake + llm-router + basic-chat, wired at launch
# (chat's `llm` require binds to the router via requiresBindings). The
# router's `providers` slot (`many: true`) starts legitimately EMPTY —
# every binding arrives at runtime through the powerbox.
#
# Asserts:
#   - the chat REFUSES an llm.chat.v1 cap on its accept channel
#     (a provider must not become an agent tool)
#   - a standalone llm.chat.v1 grain (llm-fake) powerbox-offered at the
#     router is AUTO-ROUTED into the `providers` slot (the slot is the
#     only channel — the router has no accept_cap.v1), minting a
#     labeled broker grant under logical='providers'
#   - the chat's model list picks up the new provider's catalog with no
#     restart anywhere (slot grant → session re-handshake → router
#     catalog rebuild → chat)
#   - a SECOND provider offered into the same slot grows the binding
#     set (0 → 1 → 2 grants) — the multi-binding semantics
#   - a chat turn routed to the slot-bound provider's model round-trips
#     through the full chain (chat → router → fake)
#   - SINGULAR slots are runtime-wired too (boot is not special): a
#     chat launches with its `llm` require UNBOUND, errors cleanly on
#     a turn, gets an llm powerbox-offered into slot `llm`, and works;
#     a second offer into the same slot REPLACES the binding — the old
#     grant is UNBOUND (logical cleared), never severed: rebinding
#     repoints the consumer without destroying the displaced authority,
#     which stays a live held grant severable explicitly

set -euo pipefail
cd "$(dirname "$0")/.."

# First-party chat/agent grains are image-packaged (runtime: image),
# which run under runsc or crun. Default this run to the gVisor
# tier (the path proven in CI) so the imaged catalog launches; override
# DARUDE_DEFAULT_ISOLATION to exercise the host-kernel crun path.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-slot-data}
PORT=${DARUDE_PORT:-7799}
LOG=${LOG:-/tmp/darude-rs-slot.log}
COOKIES=/tmp/darude-rs-slot.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

for app in llm-fake llm-router basic-chat; do
  [ -f "platformd-rs/crates/apps/$app/img.tar" ] \
    || { echo "FAIL: missing $app/img.tar — run scripts/pack-first-party.sh"; exit 1; }
done
e2e_reset "$COOKIES"
start_platformd
e2e_setup_admin "$COOKIES"

# --- launch fake + router + chat, wired chat → router ---------------
FAKE_ID=$(launch_fake_llm "$COOKIES" "$PORT") || { echo "FAIL: launch llm-fake"; exit 1; }
ROUTER_ID=$(launch_app "$COOKIES" "$PORT" llm-router router) || { echo "FAIL: launch router"; exit 1; }
CHAT_ID=$(launch_basic_chat "$COOKIES" "$PORT" "$ROUTER_ID") || { echo "FAIL: launch chat"; exit 1; }
[ -n "$FAKE_ID" ] && [ -n "$ROUTER_ID" ] && [ -n "$CHAT_ID" ] || { echo "FAIL: ids"; exit 1; }
e2e_wait_ready 3
echo "PASS: fake + router + chat up; chat's llm bound to the router at launch"

slot_grants() { # count of live providers-slot grants on the router
  python3 - "$DATA_DIR/control.sqlite" "$ROUTER_ID" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
print(c.execute(
    "SELECT COUNT(*) FROM capabilities WHERE subject_id=? "
    "AND logical='providers' AND revoked_at IS NULL",
    (sys.argv[2],)).fetchone()[0])
EOF
}

# --- the router's many: slot starts empty ---------------------------
[ "$(slot_grants)" = "0" ] || { echo "FAIL: providers slot not empty at launch"; exit 1; }
echo "PASS: the providers slot starts empty (no install-time wiring)"

# --- an llm can't become one of the chat's TOOLS --------------------
# The chat is pull-first (no accept channel): a tool-channel offer of
# an llm.chat.v1 mints a grant, but the chat's stash policy (a model
# backend must not become a tool) keeps it out of the tool list. The
# grant simply sits held — visible in discovery, never lowered.
TOOLS_BEFORE=$(api "http://localhost:$PORT/app/$CHAT_ID/api/tools")
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT_ID\",\"source\":\"$FAKE_ID\",\"interface\":\"llm.chat.v1\",\"slot\":\"\",\"label\":\"sneaky\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: grant-only tool offer errored"; exit 1; }
sleep 2
TOOLS_AFTER=$(api "http://localhost:$PORT/app/$CHAT_ID/api/tools")
[ "$TOOLS_BEFORE" = "$TOOLS_AFTER" ] || {
  echo "FAIL: an llm.chat.v1 offer changed the tool list: $TOOLS_AFTER"; exit 1; }
echo "PASS: an llm offered on the tool channel never becomes a tool (policy)"

# --- offer the fake provider into the router's slot (auto-routed) ---
# No `slot` passed: the router's `providers` slot is the only channel
# (the router has no accept_cap.v1), so auto-routing must bind it.
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$ROUTER_ID\",\"source\":\"$FAKE_ID\",\"interface\":\"llm.chat.v1\",\"label\":\"fake\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: slot offer"; exit 1; }
[ "$(slot_grants)" = "1" ] || { echo "FAIL: providers grants = $(slot_grants), want 1"; exit 1; }
echo "PASS: powerbox offer auto-routed into the providers slot"

# --- the chat's model list picks the new provider up live -----------
# No restart anywhere: the slot bind re-handshakes the router, whose
# catalog rebuild folds in the fake provider's listModels; the chat
# reads it through its router binding.
MODELS=""
for _ in $(seq 1 20); do
  MODELS=$(api "http://localhost:$PORT/app/$CHAT_ID/api/models" || true)
  echo "$MODELS" | grep -q "gpt-4o-mini-fake" && break
  sleep 1
done
echo "$MODELS" | grep -q "gpt-4o-mini-fake" || {
  echo "FAIL: chat model list lacks the slot-bound provider: $MODELS"; exit 1; }
echo "PASS: chat model list includes the slot-bound provider's catalog"

# --- a second provider grows the binding set (many semantics) -------
FAKE2_ID=$(launch_fake_llm "$COOKIES" "$PORT") || { echo "FAIL: launch second llm-fake"; exit 1; }
e2e_wait_ready 4
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$ROUTER_ID\",\"source\":\"$FAKE2_ID\",\"interface\":\"llm.chat.v1\",\"label\":\"fake2\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: second slot offer"; exit 1; }
[ "$(slot_grants)" = "2" ] || { echo "FAIL: providers grants = $(slot_grants), want 2"; exit 1; }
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
[ "$LABELS" = "fake,fake2" ] || {
  echo "FAIL: providers labels = [$LABELS], want [fake,fake2]"; exit 1; }
echo "PASS: a second offer grew the slot to 2 labeled bindings"

# --- a chat turn routed to the slot-bound provider round-trips ------
api -X PUT -H 'content-type: application/json' \
  --data '{"model":"gpt-4o-mini-fake"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/models/select" >/dev/null || true
REPLY=$(api -X POST -H 'content-type: application/json' \
  --data '{"content":"hello"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "chat reply: $REPLY"
# No tools are stashed, so the turn is the provider's plain chat()
# shape ("fake-echo: ..."); "fake-agent: ..." is its agent() shape.
# Either prefix proves the turn landed on the slot-bound provider.
echo "$REPLY" | grep -qE "fake-(agent|echo)" || {
  echo "FAIL: chat turn did not route to the slot-bound provider"; exit 1; }
echo "PASS: chat → router → slot-bound provider round-trip"

# --- singular slots: launch unbound, wire at runtime, rebind --------
# Boot is not special: a chat launches with its singular `llm` require
# UNBOUND (this used to fail the launch), errors cleanly per-turn, and
# is wired by powerbox-offering an llm into the named slot.
CHAT2_ID=$(launch_app "$COOKIES" "$PORT" basic-chat bare-chat) \
  || { echo "FAIL: unbound chat launch refused"; exit 1; }
[ -n "$CHAT2_ID" ] || { echo "FAIL: unbound chat launch"; exit 1; }
e2e_wait_ready 5
echo "PASS: a chat launches with its singular llm slot unbound"

UNBOUND=$(api -X POST -H 'content-type: application/json' \
  --data '{"content":"hello"}' \
  "http://localhost:$PORT/app/$CHAT2_ID/api/conversations/c1/send" || true)
echo "$UNBOUND" | grep -qE "fake-(agent|echo)" && {
  echo "FAIL: unbound chat answered a turn: $UNBOUND"; exit 1; }
echo "PASS: the unbound chat errors cleanly on a turn"

chat2_llm_grants() { # live grants on the chat's singular llm slot
  python3 - "$DATA_DIR/control.sqlite" "$CHAT2_ID" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
print(c.execute(
    "SELECT COUNT(*) FROM capabilities WHERE subject_id=? "
    "AND logical='llm' AND revoked_at IS NULL",
    (sys.argv[2],)).fetchone()[0])
EOF
}

# Wire it: offer the fake into the chat's singular `llm` slot (explicit
# slot pick — the chat also has an accept channel, so auto-routing
# would refuse to guess).
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT2_ID\",\"source\":\"$FAKE_ID\",\"slot\":\"llm\",\"label\":\"llm\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: singular-slot offer"; exit 1; }
[ "$(chat2_llm_grants)" = "1" ] || { echo "FAIL: llm grants = $(chat2_llm_grants), want 1"; exit 1; }
sleep 2
REPLY2=$(api -X POST -H 'content-type: application/json' \
  --data '{"content":"hello again"}' \
  "http://localhost:$PORT/app/$CHAT2_ID/api/conversations/c1/send")
echo "$REPLY2" | grep -qE "fake-(agent|echo)" || {
  echo "FAIL: chat did not pick up the runtime-wired llm: $REPLY2"; exit 1; }
echo "PASS: powerbox-wiring the singular llm slot brings the chat to life"

# Rebind: a second offer into the same singular slot REPLACES the
# binding. The old grant is UNBOUND, not severed: exactly one grant
# remains IN the slot, while the displaced one stays a live held grant
# (logical cleared) — rebinding repoints the consumer, it does not
# destroy the displaced authority (that stays an explicit sever).
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT2_ID\",\"source\":\"$FAKE2_ID\",\"slot\":\"llm\",\"label\":\"llm\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: singular-slot rebind offer"; exit 1; }
[ "$(chat2_llm_grants)" = "1" ] || {
  echo "FAIL: llm grants after rebind = $(chat2_llm_grants), want 1 (old binding unbound)"; exit 1; }
python3 - "$DATA_DIR/control.sqlite" "$CHAT2_ID" "$FAKE_ID" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
rows = c.execute(
    "SELECT logical, revoked_at IS NULL FROM capabilities "
    "WHERE subject_id=? AND object_id=?",
    (sys.argv[2], sys.argv[3])).fetchall()
assert rows, "the displaced grant row must still exist"
for logical, live in rows:
    assert live == 1, "the displaced grant must stay LIVE (unbound, not severed)"
    assert logical is None, f"the displaced grant must leave the slot (logical={logical!r})"
EOF
echo "PASS: the displaced binding stays a live held grant (unbound, not severed)"
# The swap (sever → grant → re-handshake → the grain's own re-pull) is
# eventually consistent; a turn in the window may still error. Assert
# the chat RECOVERS promptly, not that no request ever lands in it.
REPLY3=""
for _ in $(seq 1 15); do
  REPLY3=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
    --data '{"content":"once more"}' \
    "http://localhost:$PORT/app/$CHAT2_ID/api/conversations/c1/send" || true)
  echo "$REPLY3" | grep -qE "fake-(agent|echo)" && break
  sleep 1
done
echo "$REPLY3" | grep -qE "fake-(agent|echo)" || {
  echo "FAIL: chat did not recover after a singular-slot rebind: $REPLY3"; exit 1; }
echo "PASS: rebinding the singular slot replaces the old binding (1 live grant)"

echo
echo "OK — requires slots are runtime-wired end to end (many: and singular)."
