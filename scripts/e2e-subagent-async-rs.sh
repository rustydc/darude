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
#   - the child save()s the done trigger before accepting; the vat
#     bookkeeping records the PARENT as the sturdy_ref provider (it
#     hosts + restores the trigger) across the nested crossings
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

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

e2e_reset "$COOKIES"
start_platformd
e2e_setup_admin "$COOKIES"

# --- launch: fake llm → parent chat ---------------------------------
FAKE_ID=$(launch_fake_llm "$COOKIES" "$PORT")
[ -n "$FAKE_ID" ] || { echo "FAIL: couldn't launch llm-fake"; tail -50 "$LOG"; exit 1; }
CHAT_ID=$(launch_basic_chat "$COOKIES" "$PORT" "$FAKE_ID")
[ -n "$CHAT_ID" ] || { echo "FAIL: couldn't launch chat"; tail -50 "$LOG"; exit 1; }
ECHO_ID=$(launch_app "$COOKIES" "$PORT" cap-echo echo-tool)
[ -n "$ECHO_ID" ] || { echo "FAIL: couldn't launch cap-echo"; tail -50 "$LOG"; exit 1; }
echo "PASS: launched llm-fake + chat + cap-echo"

e2e_wait_ready 3
echo "PASS: all three instances ready"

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
# Cap-refs are handle-named (cap://<handle>, stable across turns):
# notifyMe's returned Trigger has no label, so its handle comes from
# the interface — trigger.v1 → cap://trigger_v1. The closing
# fake-tools echo proves the mapping held.
REPLY2=$(send_turn 'kick off an async job
!tool self_notify_notifyMe {"memo": "worker finished", "wake": "immediate"}
!tool worker_start {"task": "async job please", "done": "cap://trigger_v1"}')
echo "async-start reply: $REPLY2"
echo "$REPLY2" | grep -q 'cap://trigger_v1' \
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
for _ in $(seq 1 45); do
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
# (the llm grain) would be wrong. The saved_caps holder is the CHILD:
# it is the vat that calls save() on the delivered `done` cap before
# accepting the detached run (v2 crossings attribute the save to the
# calling vat — the one that would re-vend it at its handshake).
python3 - "$DATA_DIR/control.sqlite" "$CHAT_ID" "$CHILD_ID" <<'EOF'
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
    f"saved_caps holder should be the saving child {sys.argv[3]}, got {saved}"
EOF
echo "PASS: sturdy_ref provider = parent (trigger.v1); saved_caps holder = child"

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
# cap-echo's session_trigger_source.v1 mints a real trigger.v1 that serves no
# Recreatable, so it passes the dispatch-time interface check but the
# child's save() fails — start() must refuse rather than detach a run
# whose completion would silently die. (Offered only now: it
# isn't part of the durable path above.)
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT_ID\",\"source\":\"$ECHO_ID\",\"interface\":\"session_trigger_source.v1\",\"label\":\"mortal\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: offer trigger source"; exit 1; }
REPLY3=$(send_turn 'try a bogus callback
!tool mortal_mint {}
!tool worker_start {"task": "doomed", "done": "cap://trigger_v1"}')
echo "$REPLY3" | grep -q 'not durable' \
  || { echo "FAIL: non-durable done trigger was not refused: $REPLY3"; exit 1; }
echo "PASS: non-durable done trigger is refused loudly"

echo
echo "ALL PASS"
