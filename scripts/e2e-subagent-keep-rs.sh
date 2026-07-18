#!/usr/bin/env bash
# Long-lived subagents e2e — spawn.v1 `keep` + subagent.v1 re-drive.
#
# Same no-network harness as e2e-subagent-rs.sh: llm-fake's directive
# mode (`!tool <name> <json>` lines in the user message) scripts the
# model deterministically. This script proves the KEEP path — the
# durable half of docs/subagents.md's "long-lived children":
#
#   - `subagent_spawn(..., keep: true)` runs the task AND leaves the
#     child stashed as a `<name>_run` tool in the parent
#   - the keep grant is a durable broker row (display_tag
#     `powerbox:<child>`) parented under the parent's ownership row
#   - `worker_run` re-drives the SAME child instance (no new spawn)
#   - passing `conversationId` continues a prior thread in the child
#     (context retention), a fresh call starts a new thread
#   - `blobs` on worker_run lands as an attachment on the child's
#     task turn
#   - the hold survives a full platformd restart: the replay-on-ready
#     re-stashes the tool and the next run wakes the child
#   - severing the keep row cuts the re-drive path with a clean
#     revocation error while the parent's own tools keep working
#   - keep without a name is refused (the name is the tool handle)

set -euo pipefail
cd "$(dirname "$0")/.."

# First-party chat/agent grains are image-packaged (runtime: image),
# which run under crun/runsc, not bwrap. Default this run to the gVisor
# tier (the path proven in CI) so the imaged catalog launches; override
# DARUDE_DEFAULT_ISOLATION to exercise the host-kernel crun path.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-subagent-keep-data}
PORT=${DARUDE_PORT:-7806}
LOG=${LOG:-/tmp/darude-rs-subagent-keep.log}
COOKIES=/tmp/darude-rs-subagent-keep.cookies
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

# --- launch: fake llm → parent chat, plus a cap-echo tool grain -----
FAKE_ID=$(launch_fake_llm "$COOKIES" "$PORT")
[ -n "$FAKE_ID" ] || { echo "FAIL: couldn't launch llm-fake"; tail -50 "$LOG"; exit 1; }
CHAT_ID=$(launch_basic_chat "$COOKIES" "$PORT" "$FAKE_ID")
[ -n "$CHAT_ID" ] || { echo "FAIL: couldn't launch chat"; tail -50 "$LOG"; exit 1; }
ECHO_ID=$(launch_app "$COOKIES" "$PORT" cap-echo echo-tool)
[ -n "$ECHO_ID" ] || { echo "FAIL: couldn't launch cap-echo"; tail -50 "$LOG"; exit 1; }
echo "PASS: launched llm-fake + chat + cap-echo"

READY=0
for i in $(seq 1 45); do
  sleep 1
  READY=$(api "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$READY" = "3" ] && break
done
[ "$READY" = "3" ] || { echo "FAIL: only $READY/3 ready"; tail -60 "$LOG"; exit 1; }
echo "PASS: all three instances ready"

api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT_ID\",\"source\":\"$ECHO_ID\",\"label\":\"echo\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: offer echo"; exit 1; }
echo "PASS: offered echo into the parent chat"

# One chat turn. First line dodges the multi-user "Name: " prefix;
# !tool directives on later lines reach llm-fake verbatim.
send_turn() { # <content> [attachments-json]
  local content="$1" attachments="${2:-[]}"
  python3 - "$content" "$attachments" <<'EOF' > /tmp/darude-subagent-keep-body.json
import json, sys
print(json.dumps({"content": sys.argv[1], "attachments": json.loads(sys.argv[2])}))
EOF
  api -X POST -H 'content-type: application/json' \
    --data @/tmp/darude-subagent-keep-body.json \
    "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send"
}

# The parent's current tool handles, for asserting the kept child
# appears (and reappears after restart) in the stash.
tool_handles() {
  api "http://localhost:$PORT/app/$CHAT_ID/api/tools" \
    | python3 -c "import sys,json;print(' '.join(c['handle'] for c in json.load(sys.stdin)['caps']))"
}

# --- keep-spawn: run the task AND keep the child as a tool ----------
TASK='hello child
!tool echo_ping {"msg": "first"}'
SPAWN_ARGS=$(python3 - "$TASK" <<'EOF'
import json, sys
print(json.dumps({"task": sys.argv[1], "tools": ["echo"], "name": "worker", "keep": True}))
EOF
)
REPLY=$(send_turn "spawn a kept worker
!tool subagent_spawn $SPAWN_ARGS")
echo "keep-spawn reply: $REPLY"
echo "$REPLY" | grep -q 'pong: first' \
  || { echo "FAIL: keep-spawn task did not round-trip"; tail -60 "$LOG"; exit 1; }
echo "PASS: keep-spawn ran the first task in the child"

CHILD_ID=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);m=[i for i in a if i.get('name')=='worker'];print(m[0]['id'] if m else '')")
[ -n "$CHILD_ID" ] || { echo "FAIL: no 'worker' instance"; exit 1; }

echo " $(tool_handles) " | grep -q " worker " \
  || { echo "FAIL: kept child not in the parent's tool stash"; exit 1; }
echo "PASS: kept child is stashed as tool handle 'worker'"

# --- the keep grant is a durable row under the ownership row --------
KEEP_CAP=$(python3 - "$DATA_DIR/control.sqlite" "$CHAT_ID" "$CHILD_ID" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
keep = c.execute(
    "SELECT id, parent_id FROM capabilities "
    "WHERE subject_id=? AND object_id=? AND display_tag LIKE 'powerbox:%' "
    "AND revoked_at IS NULL",
    (sys.argv[2], sys.argv[3])).fetchone()
own = c.execute(
    "SELECT id FROM capabilities "
    "WHERE subject_id=? AND object_id=? AND display_tag LIKE 'spawn:%'",
    (sys.argv[2], sys.argv[3])).fetchone()
assert keep and own, (keep, own)
assert keep[1] == own[0], f"keep parent_id={keep[1]}, want ownership row {own[0]}"
print(keep[0])
EOF
)
[ -n "$KEEP_CAP" ] || { echo "FAIL: no keep grant row"; exit 1; }
echo "PASS: keep grant row exists, parented under the ownership row"

# --- re-drive: worker_run reaches the SAME child, no new spawn ------
N_BEFORE=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;print(len(json.load(sys.stdin)))")
TASK2='follow-up
!tool echo_ping {"msg": "redrive"}'
RUN_ARGS=$(python3 - "$TASK2" <<'EOF'
import json, sys
print(json.dumps({"task": sys.argv[1]}))
EOF
)
REPLY2=$(send_turn "drive the worker again
!tool worker_run $RUN_ARGS")
echo "re-drive reply: $REPLY2"
echo "$REPLY2" | grep -q 'pong: redrive' \
  || { echo "FAIL: re-drive did not reach the child's delegated tool"; tail -60 "$LOG"; exit 1; }
N_AFTER=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;print(len(json.load(sys.stdin)))")
[ "$N_BEFORE" = "$N_AFTER" ] \
  || { echo "FAIL: re-drive created a new instance ($N_BEFORE -> $N_AFTER)"; exit 1; }
echo "PASS: worker_run re-drove the same child (no new instance)"

# --- conversation continuation: same thread, growing context --------
# The child's transcript is its ordinary chat store; assert against
# it directly (same style as the control.sqlite reads — index-exact,
# no HTTP shape in the way). The owner-facing HTTP path into a child
# is covered by e2e-subagent-surface-rs.sh.
CHILD_DB="$DATA_DIR/instances/$CHILD_ID/state/chat.db"
child_conv() { # newest subagent conversation: "<id> <message count>"
  python3 - "$CHILD_DB" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
row = c.execute(
    "SELECT id FROM conversations WHERE title != 'new chat' "
    "ORDER BY seq DESC LIMIT 1").fetchone()
n = c.execute(
    "SELECT COUNT(*) FROM messages WHERE conversation_id=?", (row[0],)).fetchone()[0]
print(row[0], n)
EOF
}
read -r CONV_ID CONV_MSGS <<<"$(child_conv)"
[ -n "$CONV_ID" ] || { echo "FAIL: no child conversation"; exit 1; }
RUN_ARGS3=$(python3 - "$CONV_ID" <<'EOF'
import json, sys
print(json.dumps({"task": "and one more thing", "conversationId": sys.argv[1]}))
EOF
)
REPLY3=$(send_turn "continue that thread
!tool worker_run $RUN_ARGS3")
echo "$REPLY3" | grep -q "\"conversationId\\\\\":\\\\\"$CONV_ID" \
  || { echo "FAIL: run did not report continuing $CONV_ID: $REPLY3"; exit 1; }
read -r CONV_ID_AFTER CONV_MSGS_AFTER <<<"$(child_conv)"
[ "$CONV_ID_AFTER" = "$CONV_ID" ] \
  || { echo "FAIL: continuation started a new thread ($CONV_ID -> $CONV_ID_AFTER)"; exit 1; }
[ "$CONV_MSGS_AFTER" = "$((CONV_MSGS + 2))" ] \
  || { echo "FAIL: continuation: $CONV_MSGS -> $CONV_MSGS_AFTER msgs, want +2"; exit 1; }
echo "PASS: conversationId continues the child's thread ($CONV_MSGS -> $CONV_MSGS_AFTER msgs)"

# An unknown conversationId must fail loudly, never silently fork.
RUN_ARGS_BAD='{"task": "where am I", "conversationId": "no-such-thread"}'
REPLY_BAD=$(send_turn "bad thread
!tool worker_run $RUN_ARGS_BAD")
echo "$REPLY_BAD" | grep -q 'no conversation' \
  || { echo "FAIL: unknown conversationId did not error"; exit 1; }
echo "PASS: unknown conversationId is a clean error"

# --- blobs: an attachment rides worker_run into the child's turn ----
NOTE_B64=$(printf 'the launch code is 1234' | base64)
ATTACHMENTS=$(python3 - "$NOTE_B64" <<'EOF'
import json, sys
print(json.dumps([{"mimeType": "text/plain", "fileName": "note.txt", "data": sys.argv[1]}]))
EOF
)
# The attachment on THIS message registers as blob://1 for the turn.
send_turn 'pass the file along
!tool worker_run {"task": "read the attached note", "blobs": ["blob://1"]}' "$ATTACHMENTS" >/dev/null
BLOB_FILE=$(python3 - "$CHILD_DB" <<'EOF'
import json, sqlite3, sys
c = sqlite3.connect(sys.argv[1])
row = c.execute(
    "SELECT id FROM conversations WHERE title != 'new chat' "
    "ORDER BY seq DESC LIMIT 1").fetchone()
atts = c.execute(
    "SELECT attachments FROM messages WHERE conversation_id=? AND idx=0",
    (row[0],)).fetchone()[0]
parsed = json.loads(atts) if atts else []
print(parsed[0]["fileName"] if parsed else "")
EOF
)
[ "$BLOB_FILE" = "note.txt" ] \
  || { echo "FAIL: blob did not land as a child attachment (got '$BLOB_FILE')"; exit 1; }
echo "PASS: blobs param lands as an attachment on the child's task turn"

# --- the hold survives a platformd restart --------------------------
kill "$PLATFORMD_PID"
wait "$PLATFORMD_PID" 2>/dev/null || true
pkill -9 -f /darude/bin/ 2>/dev/null || true
sleep 1
start_platformd
curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data '{"handle":"alice","password":"hunter2hunter2"}' \
  "http://localhost:$PORT/login" > /dev/null
echo "PASS: platformd restarted, logged back in"

# The first /api/tools request wakes the parent; the replay-on-ready
# then re-delivers the keep grant into its stash. Poll for it.
RESTASHED=0
for i in $(seq 1 45); do
  sleep 1
  if echo " $(tool_handles 2>/dev/null || true) " | grep -q " worker "; then
    RESTASHED=1
    break
  fi
done
[ "$RESTASHED" = "1" ] \
  || { echo "FAIL: kept child not re-stashed after restart"; tail -60 "$LOG"; exit 1; }
echo "PASS: replay re-stashed the kept child after restart"

TASK4='back from the dead
!tool echo_ping {"msg": "revived"}'
RUN_ARGS4=$(python3 - "$TASK4" <<'EOF'
import json, sys
print(json.dumps({"task": sys.argv[1]}))
EOF
)
REPLY4=$(send_turn "drive the worker post-restart
!tool worker_run $RUN_ARGS4")
echo "post-restart reply: $REPLY4"
echo "$REPLY4" | grep -q 'pong: revived' \
  || { echo "FAIL: post-restart re-drive failed"; tail -60 "$LOG"; exit 1; }
echo "PASS: post-restart worker_run woke the child and ran the task"

# --- sever the keep row: re-drive dies, parent's own tools live -----
api -X POST "http://localhost:$PORT/api/capabilities/$KEEP_CAP/sever" >/dev/null
REPLY5=$(send_turn 'try the dead worker
!tool worker_run {"task": "anyone home?"}')
echo "$REPLY5" | grep -qi 'revoked' \
  || { echo "FAIL: severed keep row should surface a revocation error"; exit 1; }
REPLY6=$(send_turn 'parent still works
!tool echo_ping {"msg": "parent-direct"}')
echo "$REPLY6" | grep -q 'pong: parent-direct' \
  || { echo "FAIL: severing the keep row broke the parent's own cap"; exit 1; }
echo "PASS: severed keep row → clean revocation; parent unaffected"

# --- keep without a name is refused ---------------------------------
REPLY7=$(send_turn 'nameless keeper
!tool subagent_spawn {"task": "x", "tools": [], "name": "", "keep": true}')
echo "$REPLY7" | grep -q 'keep needs a name' \
  || { echo "FAIL: keep without a name should be refused"; exit 1; }
echo "PASS: keep without a name is refused"

echo
echo "ALL PASS"
