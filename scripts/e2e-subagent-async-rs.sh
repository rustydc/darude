#!/usr/bin/env bash
# Async subagents e2e — subagent.v1 `start()` + durable `done` Trigger.
#
# Same no-network harness as e2e-subagent-keep-rs.sh: llm-fake's
# directive mode (`!tool <name> <json>` lines) scripts the model
# deterministically. This script proves the DETACHABLE-operation shape
# (docs/tool-calling-conventions.md) end-to-end:
#
#   - the parent mints a durable callback with self_notify_notifyMe,
#     then `worker_start(task, done: cap://N)` returns
#     (runId, conversationId) immediately — the child runs detached
#   - the child save()s the done trigger before accepting: the
#     saved_caps row's HOLDER is the child (it holds + fires) and the
#     sturdy_ref's PROVIDER is the parent (it hosts + restores the
#     trigger) — the params-direction host/holder bookkeeping
#   - on completion the fire routes through the platform's saved-cap
#     delivery: restore dials the PARENT's restorable.v1, rebuilds its
#     SelfTrigger, and re-enters the chat — the "[notification]" turn
#     lands with runId/conversationId/ok/result and gets its own reply
#   - the child's transcript carries the async task + its reply (the
#     durable record of the run)
#   - a non-durable `done` cap is refused loudly (nothing detaches)

set -euo pipefail
cd "$(dirname "$0")/.."

export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-subagent-async-data}
PORT=${DARUDE_PORT:-7807}
LOG=${LOG:-/tmp/darude-rs-subagent-async.log}
COOKIES=/tmp/darude-rs-subagent-async.cookies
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
sleep 1

start_platformd() {
  DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
  DARUDE_WORKSPACE="$(pwd)" \
    "$BIN" >> "$LOG" 2>&1 &
  PLATFORMD_PID=$!
  trap "kill $PLATFORMD_PID 2>/dev/null || true; pkill -9 -f /darude/bin/ 2>/dev/null || true" EXIT
  for i in $(seq 1 30); do
    sleep 1
    curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && break
  done
}

: > "$LOG"
start_platformd

SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token in log"; cat "$LOG"; exit 1; }

curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created via /setup"

api() { curl -sf -b "$COOKIES" "$@"; }

# --- launch: fake llm → parent chat ---------------------------------
FAKE_ID=$(launch_fake_llm "$COOKIES" "$PORT")
[ -n "$FAKE_ID" ] || { echo "FAIL: couldn't launch llm-fake"; tail -50 "$LOG"; exit 1; }
CHAT_ID=$(launch_basic_chat "$COOKIES" "$PORT" "$FAKE_ID")
[ -n "$CHAT_ID" ] || { echo "FAIL: couldn't launch chat"; tail -50 "$LOG"; exit 1; }
echo "PASS: launched llm-fake + chat"

READY=0
for i in $(seq 1 45); do
  sleep 1
  READY=$(api "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$READY" = "2" ] && break
done
[ "$READY" = "2" ] || { echo "FAIL: only $READY/2 ready"; tail -60 "$LOG"; exit 1; }
echo "PASS: both instances ready"

send_turn() { # <content>
  python3 - "$1" <<'EOF' > /tmp/darude-subagent-async-body.json
import json, sys
print(json.dumps({"content": sys.argv[1], "attachments": []}))
EOF
  api -X POST -H 'content-type: application/json' \
    --data @/tmp/darude-subagent-async-body.json \
    "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send"
}

tool_handles() {
  api "http://localhost:$PORT/app/$CHAT_ID/api/tools" \
    | python3 -c "import sys,json;print(' '.join(c['handle'] for c in json.load(sys.stdin)['caps']))"
}

# --- keep-spawn a worker (the child we then drive asynchronously) ---
REPLY=$(send_turn 'spawn a kept worker
!tool subagent_spawn {"task": "warm up", "tools": [], "name": "worker", "keep": true}')
echo "keep-spawn reply: $REPLY"
echo "$REPLY" | grep -q 'fake-agent: warm up' \
  || { echo "FAIL: keep-spawn task did not run"; tail -60 "$LOG"; exit 1; }
echo " $(tool_handles) " | grep -q " worker " \
  || { echo "FAIL: kept child not stashed"; exit 1; }
CHILD_ID=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);m=[i for i in a if i.get('name')=='worker'];print(m[0]['id'] if m else '')")
[ -n "$CHILD_ID" ] || { echo "FAIL: no 'worker' instance"; exit 1; }
echo "PASS: kept worker spawned + stashed"

# --- async drive: mint a durable callback, start the task -----------
# Cap-ref numbering is deterministic: the turn's tools register in
# stash order then extras — notify=cap://1, worker=cap://2,
# self_notify=cap://3, subagent=cap://4 — so notifyMe's returned
# callback is cap://5. The closing fake-tools echo proves the mapping
# held.
REPLY2=$(send_turn 'kick off an async job
!tool self_notify_notifyMe {"memo": "worker finished", "wake": "immediate"}
!tool worker_start {"task": "async job please", "done": "cap://5"}')
echo "async-start reply: $REPLY2"
echo "$REPLY2" | grep -q 'cap://5' \
  || { echo "FAIL: notifyMe did not return the expected cap-ref"; exit 1; }
echo "$REPLY2" | grep -q 'runId' \
  || { echo "FAIL: worker_start did not return a runId"; tail -60 "$LOG"; exit 1; }
echo "PASS: worker_start returned (runId, conversationId) immediately"

# --- the completion fires back into the parent ----------------------
# The child's detached agent turn finishes, fires the saved trigger,
# and the platform's saved-cap delivery restores the parent's
# SelfTrigger (restorable.v1) and re-enters the chat: a
# "[notification]" user turn with the completion payload, then the
# model's reply to it.
PARENT_DB="$DATA_DIR/instances/$CHAT_ID/state/chat.db"
FIRED=""
for i in $(seq 1 45); do
  sleep 1
  FIRED=$(python3 - "$PARENT_DB" <<'EOF' 2>/dev/null || true
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
rows = c.execute(
    "SELECT content FROM messages WHERE conversation_id='c1' AND role='user'").fetchall()
for (content,) in rows:
    if "[notification] worker finished" in content and "ok=true" in content:
        print("yes")
        break
EOF
)
  [ "$FIRED" = "yes" ] && break
done
[ "$FIRED" = "yes" ] \
  || { echo "FAIL: completion never re-entered the parent"; tail -80 "$LOG"; exit 1; }
python3 - "$PARENT_DB" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
rows = c.execute(
    "SELECT content FROM messages WHERE conversation_id='c1' AND role='user'").fetchall()
texts = [content for (content,) in rows]
hit = next(t for t in texts if "[notification] worker finished" in t)
assert "runId=" in hit, hit
assert "conversationId=" in hit, hit
assert "result=fake-agent: async job please" in hit, hit
EOF
echo "PASS: fired turn carries runId/conversationId/ok/result"

# --- vat bookkeeping: the sturdy ref points at the PARENT -----------
# The callback is minted in the parent, crosses to the model's loop (in
# the llm grain) as a notifyMe result nested under a params cap, then
# rides worker_start into the child. The save must record the PARENT as
# the token's provider (restore dials it to rebuild the SelfTrigger) —
# vat propagation across nested crossings; the parent's provider_id
# (the llm grain) would be wrong. The saved_caps holder label is the
# vat the callback was first vended to (the llm grain).
python3 - "$DATA_DIR/control.sqlite" "$CHAT_ID" "$FAKE_ID" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
rows = c.execute(
    "SELECT token, provider_id FROM sturdy_refs WHERE interface='trigger.v1'").fetchall()
assert rows, "no trigger.v1 sturdy_ref minted"
assert any(p == sys.argv[2] for (_, p) in rows), \
    f"sturdy_ref provider should be the parent {sys.argv[2]}, got {rows}"
tokens = [t for (t, p) in rows if p == sys.argv[2]]
saved = c.execute(
    "SELECT holder_id, token FROM saved_caps WHERE token IN (%s)"
    % ",".join("?" * len(tokens)), tokens).fetchall()
assert saved, "no saved_caps row for the callback token"
assert any(h == sys.argv[3] for (h, _) in saved), \
    f"saved_caps holder should be the llm grain {sys.argv[3]}, got {saved}"
EOF
echo "PASS: sturdy_ref provider = parent (trigger.v1); saved_caps row recorded"

# --- the child's transcript is the durable record -------------------
CHILD_DB="$DATA_DIR/instances/$CHILD_ID/state/chat.db"
python3 - "$CHILD_DB" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
rows = c.execute("SELECT role, content FROM messages").fetchall()
assert any(r == "user" and "async job please" in t for r, t in rows), rows
assert any(r == "assistant" and "fake-agent: async job please" in t for r, t in rows), rows
EOF
echo "PASS: child transcript has the async task + its reply"

# --- a non-durable done cap is refused ------------------------------
# cap://4 is the parent's in-process subagent-mgr tool cap — it has no
# Persistent.save, so the child's save() fails and start() must refuse
# rather than detach a run whose completion would silently die.
REPLY3=$(send_turn 'try a bogus callback
!tool worker_start {"task": "doomed", "done": "cap://4"}')
echo "$REPLY3" | grep -q 'not durable' \
  || { echo "FAIL: non-durable done trigger was not refused: $REPLY3"; exit 1; }
echo "PASS: non-durable done trigger is refused loudly"

echo
echo "ALL PASS"
