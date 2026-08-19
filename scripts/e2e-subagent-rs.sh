#!/usr/bin/env bash
# Attenuated-subagents e2e — spawn.v1 birth authority + subagent.v1.
#
# Drives the full chain with no network and no keys: llm-fake's
# directive mode (`!tool <name> <json>` in the user message) scripts
# the model deterministically, so a chat turn can be made to call
# `subagent_spawn`, which spawns a sibling basic-chat, delegates the
# selected tools + the llm backend as SpawnGrants, runs the task in
# the child, and returns the child's answer.
#
# Asserts:
#   - the parent's model can spawn a subagent that calls a DELEGATED
#     tool, and the tool's result rides all the way back up (child →
#     run() → mgr → parent's reply)
#   - the spawned child appears as an instance nested under the parent
#   - the child's tool call audits under the CHILD's own cap row —
#     a fresh grant parented to the parent's, not the parent's row
#   - a tool the parent did NOT delegate is unreachable in the child
#     ("no such tool"), even though the parent holds it
#   - severing the child's delegated row leaves the parent's own
#     access intact (independent sever)
#   - after severing the parent's stash row, a spawn that tries to
#     delegate it fails loudly (fail-closed, no orphan child)

set -euo pipefail
cd "$(dirname "$0")/.."


# First-party chat/agent grains are image-packaged (runtime: image),
# which run under runsc or crun. Default this run to the gVisor
# tier (the path proven in CI) so the imaged catalog launches; override
# DARUDE_DEFAULT_ISOLATION to exercise the host-kernel crun path.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-subagent-data}
PORT=${DARUDE_PORT:-7805}
LOG=${LOG:-/tmp/darude-rs-subagent.log}
COOKIES=/tmp/darude-rs-subagent.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

e2e_reset "$COOKIES"
start_platformd
e2e_setup_admin "$COOKIES"

# --- launch: fake llm → parent chat, plus two cap-echo tool grains --
FAKE_ID=$(launch_fake_llm "$COOKIES" "$PORT")
[ -n "$FAKE_ID" ] || { echo "FAIL: couldn't launch llm-fake"; tail -50 "$LOG"; exit 1; }
CHAT_ID=$(launch_basic_chat "$COOKIES" "$PORT" "$FAKE_ID")
[ -n "$CHAT_ID" ] || { echo "FAIL: couldn't launch chat"; tail -50 "$LOG"; exit 1; }
ECHO_ID=$(launch_app "$COOKIES" "$PORT" cap-echo echo-tool)
[ -n "$ECHO_ID" ] || { echo "FAIL: couldn't launch cap-echo"; tail -50 "$LOG"; exit 1; }
EXTRA_ID=$(launch_app "$COOKIES" "$PORT" cap-echo extra-tool)
[ -n "$EXTRA_ID" ] || { echo "FAIL: couldn't launch second cap-echo"; tail -50 "$LOG"; exit 1; }
echo "PASS: launched llm-fake + chat + two cap-echo tools"

e2e_wait_ready 4
echo "PASS: all four instances ready"

# Offer both tools into the parent chat's stash (handles: echo, extra).
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT_ID\",\"source\":\"$ECHO_ID\",\"label\":\"echo\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: offer echo"; exit 1; }
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT_ID\",\"source\":\"$EXTRA_ID\",\"label\":\"extra\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: offer extra"; exit 1; }
echo "PASS: offered echo + extra into the parent chat"

# The subagent task below embeds a directive for the CHILD's fake
# model: call the delegated echo tool.
TASK='hello child
!tool echo_ping {"msg": "storm"}'
SPAWN_ARGS=$(python3 - "$TASK" <<'EOF'
import json, sys
print(json.dumps({"task": sys.argv[1], "tools": ["echo"], "name": "worker"}))
EOF
)
REPLY=$(send_turn "spawn a worker
!tool subagent_spawn $SPAWN_ARGS")
echo "parent reply: $REPLY"

# The child's fake model closes with `fake-tools: [<results>]`; the
# delegated ping's result must be inside it, and the whole child
# answer must surface in the parent's reply. One grep proves the full
# round trip: parent model → mgr → spawn (grants) → child boot →
# child run() → child model → delegated caretaker → cap-echo → back.
echo "$REPLY" | grep -q 'pong: storm' \
  || { echo "FAIL: delegated tool result did not round-trip"; tail -60 "$LOG"; exit 1; }
echo "PASS: subagent called its delegated tool and the result came back"

# --- the child is a real, nested instance ---------------------------
CHILD_ID=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);m=[i for i in a if i.get('name')=='worker'];print(m[0]['id'] if m else '')")
[ -n "$CHILD_ID" ] || { echo "FAIL: no 'worker' instance"; exit 1; }
PARENT_OF_CHILD=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print([i.get('parent_id') or '' for i in a if i['id']=='$CHILD_ID'][0])")
[ "$PARENT_OF_CHILD" = "$CHAT_ID" ] \
  || { echo "FAIL: child parent=$PARENT_OF_CHILD, want $CHAT_ID"; exit 1; }
echo "PASS: child instance exists, nested under the parent chat"

# --- the child's call audited under the CHILD's own cap row ---------
read -r CHILD_ECHO_CAP PARENT_ECHO_CAP <<<"$(python3 - "$DATA_DIR/control.sqlite" "$CHILD_ID" "$CHAT_ID" "$ECHO_ID" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
child = c.execute(
    "SELECT id, parent_id FROM capabilities "
    "WHERE subject_id=? AND object_id=? AND display_tag='powerbox:spawn'",
    (sys.argv[2], sys.argv[4])).fetchone()
parent = c.execute(
    "SELECT id FROM capabilities WHERE subject_id=? AND object_id=?",
    (sys.argv[3], sys.argv[4])).fetchone()
assert child and parent, (child, parent)
# The child row must chain under the parent's own grant.
assert child[1] == parent[0], f"child parent_id={child[1]}, want {parent[0]}"
print(child[0], parent[0])
EOF
)"
echo "PASS: child grant row chains under the parent's echo grant"

# Audit rows are buffered and flushed on a timer; a GET /api/audit
# flushes first, so this read sees the child's just-made call.
api "http://localhost:$PORT/api/audit?limit=1" >/dev/null || true
# The call may execute through a DELEGATION row chained under the
# child's grant (a branded cap handed to the llm mints a crossing
# child; the invoke audits under that more-precise leaf). Attribution
# holds through parent_id: count audit rows anywhere in the child
# cap's transitive chain.
AUDITED=$(python3 - "$DATA_DIR/control.sqlite" "$CHILD_ECHO_CAP" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
n = c.execute(
    "WITH RECURSIVE chain(id) AS ("
    "  SELECT ? UNION ALL"
    "  SELECT c.id FROM capabilities c JOIN chain ch ON c.parent_id = ch.id)"
    "SELECT COUNT(*) FROM audit_events "
    "WHERE caretaker_id IN (SELECT id FROM chain) "
    "  AND status='ok' AND operation LIKE 'cap_echo.v1%'",
    (sys.argv[2],)).fetchone()[0]
print(n)
EOF
)
[ "$AUDITED" -ge 1 ] \
  || { echo "FAIL: no audit row under the child's cap chain"; exit 1; }
echo "PASS: child's tool call audited under the child's cap chain ($AUDITED row(s))"

# --- a tool the parent did NOT delegate is out of reach -------------
TASK2='try the other tool
!tool extra_ping {"msg": "sneak"}'
SPAWN_ARGS2=$(python3 - "$TASK2" <<'EOF'
import json, sys
print(json.dumps({"task": sys.argv[1], "tools": ["echo"], "name": "worker2"}))
EOF
)
REPLY2=$(send_turn "spawn another
!tool subagent_spawn $SPAWN_ARGS2")
echo "non-delegated reply: $REPLY2"
echo "$REPLY2" | grep -q 'no such tool' \
  || { echo "FAIL: non-delegated tool should be unknown in the child"; exit 1; }
echo "$REPLY2" | grep -q 'pong: sneak' \
  && { echo "FAIL: non-delegated tool was callable!"; exit 1; }
echo "PASS: non-delegated tool is unreachable in the child"

# --- independent sever: cut the child's row, parent unaffected ------
api -X POST "http://localhost:$PORT/api/capabilities/$CHILD_ECHO_CAP/sever" >/dev/null
REPLY3=$(send_turn "parent still works
!tool echo_ping {\"msg\": \"parent-direct\"}")
echo "$REPLY3" | grep -q 'pong: parent-direct' \
  || { echo "FAIL: severing the child's row broke the parent's own cap"; exit 1; }
echo "PASS: severing the child's delegation leaves the parent's access intact"

# --- fail-closed: spawning with a severed cap is refused ------------
api -X POST "http://localhost:$PORT/api/capabilities/$PARENT_ECHO_CAP/sever" >/dev/null
SPAWN_ARGS3=$(python3 - "unused" <<'EOF'
import json, sys
print(json.dumps({"task": "!tool echo_ping {}", "tools": ["echo"], "name": "worker3"}))
EOF
)
REPLY4=$(send_turn "spawn after sever
!tool subagent_spawn $SPAWN_ARGS3")
echo "post-sever spawn reply: $REPLY4"
# Pull-first stash: the sever poked the parent's Self.watch and the
# stash sync REMOVED the dead tool (the push-era stash kept a stale
# hook until the platform refused at mint time). Either refusal is
# fail-closed; the stash-miss is the expected, earlier one.
echo "$REPLY4" | grep -qiE 'sever|revoke|no stashed tool matches' \
  || { echo "FAIL: spawn with a severed grant should fail loudly"; exit 1; }
WORKER3=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i.get('name')=='worker3'))")
[ "$WORKER3" = "0" ] \
  || { echo "FAIL: a half-provisioned worker3 was left behind"; exit 1; }
echo "PASS: spawn with a severed grant fails closed (no orphan child)"

kill -TERM $PLATFORMD_PID
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — attenuated subagents: birth authority, per-child audit, independent + fail-closed sever."
