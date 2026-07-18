#!/usr/bin/env bash
# Spawned-children surfacing e2e — derived (ancestor-walk) access.
#
# Spawned grains are grain-held: no user ever gets a capability row on
# them. Access for humans derives at request time from the nearest
# ancestor instance the user holds (owners.rs check_app_access_full /
# list_instances_for_user). One rule: whoever can reach a grain can
# reach everything it spawned — with the ancestor grant's own rights,
# and revoked the moment that grant is severed.
#
# Asserts, all with a NON-admin owner (admins bypass the filters):
#   - a spawned child appears in the owner's /api/instances, nested
#     under the parent chat
#   - the owner can open the child's UI and read the transcript
#   - a stranger gets nothing; a view-only share of the PARENT yields
#     view-only access to the child (reads 200, writes 403)
#   - severing the share blanks the subtree for the grantee at the
#     next request; the owner is unaffected
#   - severing the child's ownership row (the parent grain's hold)
#     kills the child's caps but NOT the human's window — the
#     transcript stays readable for post-mortem audit

set -euo pipefail
cd "$(dirname "$0")/.."

export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-subagent-surface-data}
PORT=${DARUDE_PORT:-7807}
LOG=${LOG:-/tmp/darude-rs-subagent-surface.log}
ACOOKIES=/tmp/darude-rs-surface-alice.cookies
BCOOKIES=/tmp/darude-rs-surface-bob.cookies
CCOOKIES=/tmp/darude-rs-surface-carol.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

source "$(dirname "$0")/lib-e2e.sh"

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd..."
  (cd platformd-rs && cargo build --release --bin platformd --bins) || {
    echo "FAIL: cargo build"; exit 1; }
fi

rm -rf "$DATA_DIR" "$ACOOKIES" "$BCOOKIES" "$CCOOKIES"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f /darude/bin/ 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PLATFORMD_PID=$!
trap "kill $PLATFORMD_PID 2>/dev/null || true; pkill -9 -f /darude/bin/ 2>/dev/null || true" EXIT

for i in $(seq 1 30); do
  sleep 1
  curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && break
done
SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token in log"; cat "$LOG"; exit 1; }

curl -sf -c "$ACOOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin alice created via /setup"

aapi() { curl -sf -b "$ACOOKIES" "$@"; }
bapi() { curl -sf -b "$BCOOKIES" "$@"; }
capi() { curl -sf -b "$CCOOKIES" "$@"; }

# Alice (admin) mints two regular users; each logs in.
for u in bob carol; do
  aapi -X POST -H 'content-type: application/json' \
    --data "{\"handle\":\"$u\",\"displayName\":\"$u\",\"password\":\"hunter2hunter2\"}" \
    "http://localhost:$PORT/api/users" >/dev/null \
    || { echo "FAIL: create user $u"; exit 1; }
done
curl -sf -c "$BCOOKIES" -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"hunter2hunter2"}' \
  "http://localhost:$PORT/login" >/dev/null
curl -sf -c "$CCOOKIES" -H 'content-type: application/json' \
  --data '{"handle":"carol","password":"hunter2hunter2"}' \
  "http://localhost:$PORT/login" >/dev/null
echo "PASS: non-admin bob + carol created and logged in"

# Bob builds his own little cluster: fake llm → chat, plus a cap-echo
# tool offered into the chat (the agent loop needs at least one tool
# before the subagent manager is vended).
FAKE_ID=$(launch_fake_llm "$BCOOKIES" "$PORT")
CHAT_ID=$(launch_basic_chat "$BCOOKIES" "$PORT" "$FAKE_ID")
ECHO_ID=$(launch_app "$BCOOKIES" "$PORT" cap-echo echo-tool)
[ -n "$FAKE_ID" ] && [ -n "$CHAT_ID" ] && [ -n "$ECHO_ID" ] \
  || { echo "FAIL: bob couldn't launch the cluster"; tail -50 "$LOG"; exit 1; }

READY=0
for i in $(seq 1 45); do
  sleep 1
  READY=$(bapi "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$READY" = "3" ] && break
done
[ "$READY" = "3" ] || { echo "FAIL: only $READY/3 of bob's instances ready"; tail -60 "$LOG"; exit 1; }
bapi -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT_ID\",\"source\":\"$ECHO_ID\",\"label\":\"echo\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null \
  || { echo "FAIL: bob's offer"; exit 1; }
echo "PASS: bob's cluster up (fake llm + chat + echo tool)"

# Bob's model spawns a one-shot child (keep not needed — surfacing is
# independent of keep; the instance persists either way).
TASK='hello child
!tool echo_ping {"msg": "kid"}'
SPAWN_ARGS=$(python3 - "$TASK" <<'EOF'
import json, sys
print(json.dumps({"task": sys.argv[1], "tools": ["echo"], "name": "worker"}))
EOF
)
python3 - "spawn a worker
!tool subagent_spawn $SPAWN_ARGS" <<'EOF' > /tmp/darude-surface-body.json
import json, sys
print(json.dumps({"content": sys.argv[1]}))
EOF
REPLY=$(bapi -X POST -H 'content-type: application/json' \
  --data @/tmp/darude-surface-body.json \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "$REPLY" | grep -q 'pong: kid' \
  || { echo "FAIL: spawn did not round-trip: $REPLY"; tail -60 "$LOG"; exit 1; }
echo "PASS: bob's model spawned a subagent"

# --- the child surfaces to its NON-admin owner ----------------------
read -r CHILD_ID CHILD_PARENT <<<"$(bapi "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);m=[i for i in a if i.get('name')=='worker'];print(m[0]['id'], m[0].get('parent_id') or '') if m else print('', '')")"
[ -n "$CHILD_ID" ] || { echo "FAIL: bob (non-admin) does not see the child"; exit 1; }
[ "$CHILD_PARENT" = "$CHAT_ID" ] \
  || { echo "FAIL: child parent=$CHILD_PARENT, want $CHAT_ID"; exit 1; }
echo "PASS: child listed for its non-admin owner, nested under the chat"

TRANSCRIPT=$(bapi "http://localhost:$PORT/app/$CHILD_ID/api/conversations")
echo "$TRANSCRIPT" | grep -q 'hello child' \
  || { echo "FAIL: bob can't read the child transcript: $TRANSCRIPT"; exit 1; }
echo "PASS: owner opens the child's UI and reads the transcript"

# Admin still sees everything.
aapi "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);assert any(i.get('name')=='worker' for i in a)" \
  || { echo "FAIL: admin lost sight of the child"; exit 1; }

# --- stranger: nothing; view-only share of the PARENT: view child ---
CAROL_CODE=$(curl -s -o /dev/null -w '%{http_code}' -b "$CCOOKIES" \
  "http://localhost:$PORT/app/$CHILD_ID/api/conversations")
[ "$CAROL_CODE" = "403" ] \
  || { echo "FAIL: stranger carol got $CAROL_CODE on the child, want 403"; exit 1; }
echo "PASS: stranger is denied the child"

bapi -X POST -H 'content-type: application/json' \
  --data '{"handle":"carol","permissions":["view"]}' \
  "http://localhost:$PORT/api/instances/$CHAT_ID/share" >/dev/null \
  || { echo "FAIL: bob's share to carol"; exit 1; }
capi "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);assert any(i.get('name')=='worker' for i in a)" \
  || { echo "FAIL: carol's share of the chat doesn't surface the child"; exit 1; }
capi "http://localhost:$PORT/app/$CHILD_ID/api/conversations" | grep -q 'hello child' \
  || { echo "FAIL: carol can't read the child transcript"; exit 1; }
# View-only means view-only in the child too: writes bounce.
WRITE_CODE=$(curl -s -o /dev/null -w '%{http_code}' -b "$CCOOKIES" \
  -X POST -H 'content-type: application/json' --data '{"content":"hi"}' \
  "http://localhost:$PORT/app/$CHILD_ID/api/conversations/c1/send")
[ "$WRITE_CODE" = "403" ] \
  || { echo "FAIL: view-only carol wrote to the child ($WRITE_CODE)"; exit 1; }
echo "PASS: view-only share of the parent = view-only child (read 200, write 403)"

# --- sever the share: the subtree view dies at the next request -----
SHARE_CAP=$(python3 - "$DATA_DIR/control.sqlite" "$CHAT_ID" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
row = c.execute(
    "SELECT c.id FROM capabilities c JOIN users u ON u.id = c.subject_id "
    "WHERE u.handle='carol' AND c.object_id=? AND c.revoked_at IS NULL",
    (sys.argv[2],)).fetchone()
print(row[0] if row else '')
EOF
)
[ -n "$SHARE_CAP" ] || { echo "FAIL: no share row for carol"; exit 1; }
aapi -X POST "http://localhost:$PORT/api/capabilities/$SHARE_CAP/sever" >/dev/null
CAROL_CODE2=$(curl -s -o /dev/null -w '%{http_code}' -b "$CCOOKIES" \
  "http://localhost:$PORT/app/$CHILD_ID/api/conversations")
[ "$CAROL_CODE2" = "403" ] \
  || { echo "FAIL: severed share still admits carol ($CAROL_CODE2)"; exit 1; }
capi "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);assert not any(i.get('name')=='worker' for i in a)" \
  || { echo "FAIL: severed share still lists the child for carol"; exit 1; }
bapi "http://localhost:$PORT/app/$CHILD_ID/api/conversations" | grep -q 'hello child' \
  || { echo "FAIL: severing carol's share broke the owner"; exit 1; }
echo "PASS: severing the parent share blanks the subtree for carol only"

# --- severed child ownership row ≠ lost transcript ------------------
OWN_CAP=$(python3 - "$DATA_DIR/control.sqlite" "$CHAT_ID" "$CHILD_ID" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
row = c.execute(
    "SELECT id FROM capabilities WHERE subject_id=? AND object_id=? "
    "AND display_tag LIKE 'spawn:%'",
    (sys.argv[2], sys.argv[3])).fetchone()
print(row[0] if row else '')
EOF
)
[ -n "$OWN_CAP" ] || { echo "FAIL: no ownership row"; exit 1; }
aapi -X POST "http://localhost:$PORT/api/capabilities/$OWN_CAP/sever" >/dev/null
bapi "http://localhost:$PORT/app/$CHILD_ID/api/conversations" | grep -q 'hello child' \
  || { echo "FAIL: severing the child's caps should not hide its transcript"; exit 1; }
echo "PASS: after the parent's hold is severed, the transcript stays auditable"

echo
echo "ALL PASS"
