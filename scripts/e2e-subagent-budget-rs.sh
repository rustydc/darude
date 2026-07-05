#!/usr/bin/env bash
# Per-child subagent budgets e2e (docs/subagents.md).
#
# When a chat spawns a subagent with `budgetTokens` set, it spawns a
# fresh llm-enforcer for the child (grain-addressed spawn), wires it
# under the parent's own llm cap, and points the child's llm at it —
# so the child runs `child chat → child enforcer(budget) → parent
# enforcer → provider`. A runaway child is capped at its own allowance
# instead of draining the parent's enforcer.
#
# Fixture: a minimal chat cluster (fake → enforcer → chat), so there's
# a sibling `enforcer` grain the chat can spawn. llm-fake is
# deterministic (`!tool` directives), so a child turn's token cost is
# fixed: one echo_ping directive costs 34 tokens.
#
# Asserts:
#   - a subagent with a TINY budget (5) whose turn costs 34 tokens is
#     rejected by its OWN enforcer ("budget exhausted (used 34/5)"),
#     and a distinct child enforcer instance was spawned for it
#   - a subagent with a GENEROUS budget (100000) runs the same turn to
#     completion (its delegated tool result rides back), with its own
#     separate enforcer
#   - the two children have DIFFERENT enforcer instances (per-child)
#   - the parent's own enforcer is unharmed: the parent keeps working
#     after a child exhausts (independence)
#   - budgetTokens=0 shares the parent's enforcer (no child enforcer
#     spawned) — the pre-existing behavior is preserved

set -euo pipefail
cd "$(dirname "$0")/.."

export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-subbudget-data}
PORT=${DARUDE_PORT:-7809}
LOG=${LOG:-/tmp/darude-rs-subbudget.log}
COOKIES=/tmp/darude-rs-subbudget.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}
FIX=scripts/fixtures/agent-budget

source "$(dirname "$0")/lib-e2e.sh"

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd..."
  (cd platformd-rs && cargo build --release --bin platformd --bins) || {
    echo "FAIL: cargo build"; exit 1; }
fi

# The fixture reuses the agent package's imaged enforcer + chat grains;
# stage those archives (built by scripts/pack-first-party.sh) into it.
for a in enforcer chat; do
  src="platformd-rs/crates/apps/agent/$a.tar"
  [ -f "$src" ] || { echo "FAIL: missing $src — run scripts/pack-first-party.sh"; exit 1; }
  cp "$src" "$FIX/$a.tar"
done

rm -rf "$DATA_DIR" "$COOKIES"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f /darude/bin/ 2>/dev/null || true
pkill -9 -f "release/llm-fake" 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PLATFORMD_PID=$!
trap "kill $PLATFORMD_PID 2>/dev/null || true; pkill -9 -f /darude/bin/ 2>/dev/null || true; pkill -9 -f 'release/llm-fake' 2>/dev/null || true" EXIT

for i in $(seq 1 30); do
  sleep 1
  curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && break
done
SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }

curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created"

api() { curl -sf -b "$COOKIES" "$@"; }

# --- launch the fixture cluster (provision:false, then launch once) ---
api -X POST -H 'content-type: application/json' \
  --data "{\"appDir\":\"$FIX\",\"provision\":false}" "http://localhost:$PORT/api/apps" >/dev/null
PKG=$(find_package "$COOKIES" "$PORT" agent-budget)
[ -n "$PKG" ] || { echo "FAIL: fixture not installed"; exit 1; }
CHAT=$(api -X POST -H 'content-type: application/json' --data '{}' \
  "http://localhost:$PORT/api/apps/$PKG/launch" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
ECHO=$(launch_app "$COOKIES" "$PORT" cap-echo echotool)
[ -n "$CHAT" ] && [ -n "$ECHO" ] || { echo "FAIL: launch"; tail -40 "$LOG"; exit 1; }

READY=0
for i in $(seq 1 60); do
  sleep 1
  READY=$(api "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$READY" -ge 4 ] && break
done
[ "$READY" -ge 4 ] || { echo "FAIL: only $READY/4 ready"; tail -60 "$LOG"; exit 1; }

# Offer the echo tool into the chat — this puts the chat on the agentic
# path (has_tools), where its model can call subagent_spawn.
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT\",\"source\":\"$ECHO\",\"label\":\"echo\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null
sleep 2
echo "PASS: fixture cluster up; echo tool offered into the chat"

send() {
  curl -s --max-time 90 -b "$COOKIES" -X POST -H 'content-type: application/json' \
    --data "$(python3 -c "import json,sys;print(json.dumps({'content':sys.argv[1]}))" "$1")" \
    "http://localhost:$PORT/app/$CHAT/api/conversations/c1/send"
}

# The child's task calls its delegated echo tool once — a fixed 34-token
# turn under llm-fake. Same task for both children; only the budget
# differs.
CTASK=$'do it\n!tool echo_ping {"msg":"storm"}'
spawn_args() { # <name> <budget>
  python3 -c "import json,sys;print(json.dumps({'task':sys.argv[1],'tools':['echo'],'name':sys.argv[2],'budgetTokens':int(sys.argv[3])}))" \
    "$CTASK" "$1" "$2"
}

# --- 1. tiny budget: the child's own enforcer rejects the turn --------
TINY=$(send "spawn
!tool subagent_spawn $(spawn_args tiny 5)")
echo "$TINY" | grep -q 'budget exhausted (used 34/5)' \
  || { echo "FAIL: tiny child not capped by its own budget: $TINY"; tail -40 "$LOG"; exit 1; }
echo "PASS: a 5-token child is rejected by its own enforcer at 34 tokens"

# --- 2. generous budget: the same turn completes ----------------------
RICH=$(send "spawn
!tool subagent_spawn $(spawn_args rich 100000)")
echo "$RICH" | grep -q 'pong: storm' \
  || { echo "FAIL: generous child's tool result did not round-trip: $RICH"; tail -40 "$LOG"; exit 1; }
echo "PASS: a 100000-token child runs the same turn to completion (tool result rode back)"

# --- 3. each child got its OWN distinct enforcer ----------------------
python3 - "$(api "http://localhost:$PORT/api/instances")" <<'EOF'
import json, sys
insts = json.loads(sys.argv[1])
# Per-child enforcers are named "<child> (budget)".
budget_enforcers = sorted(i["name"] for i in insts if i["name"].endswith("(budget)"))
assert "tiny (budget)" in budget_enforcers, budget_enforcers
assert "rich (budget)" in budget_enforcers, budget_enforcers
tiny = next(i for i in insts if i["name"] == "tiny (budget)")
rich = next(i for i in insts if i["name"] == "rich (budget)")
assert tiny["id"] != rich["id"], "the two children must have DIFFERENT enforcers"
# Both nested under the parent chat that spawned them.
chats = [i["id"] for i in insts if i["name"] == "budget-test (chat)"]
assert tiny["parent_id"] in chats and rich["parent_id"] in chats, "child enforcers nest under the parent chat"
EOF
echo "PASS: each child spawned its own distinct enforcer, nested under the parent"

# --- 4. the parent's own enforcer is unharmed (independence) ----------
# A plain parent turn still works after a child exhausted its budget —
# the child's cap didn't deplete the parent's (generous) enforcer.
PLAIN=$(send "just say hi")
# The parent is on the agentic path (echo tool offered), so a plain
# turn returns "fake-agent: done". The point is it SUCCEEDS — the
# parent's own enforcer wasn't exhausted by the child.
echo "$PLAIN" | grep -qi 'budget exhausted' \
  && { echo "FAIL: parent's enforcer exhausted by a child: $PLAIN"; exit 1; }
echo "$PLAIN" | grep -q 'fake-agent' \
  || { echo "FAIL: parent turn broke after a child exhausted: $PLAIN"; exit 1; }
echo "PASS: parent keeps working after a child exhausts (budgets are independent)"

# --- 5. budgetTokens=0 shares the parent's enforcer -------------------
BEFORE=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;print(sum(1 for i in json.load(sys.stdin) if i['name'].endswith('(budget)')))")
SHARED=$(send "spawn
!tool subagent_spawn $(spawn_args shared 0)")
echo "$SHARED" | grep -q 'pong: storm' \
  || { echo "FAIL: shared-enforcer child failed: $SHARED"; exit 1; }
AFTER=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;print(sum(1 for i in json.load(sys.stdin) if i['name'].endswith('(budget)')))")
[ "$AFTER" = "$BEFORE" ] \
  || { echo "FAIL: budget=0 spawned an enforcer ($BEFORE → $AFTER)"; exit 1; }
echo "PASS: budgetTokens=0 shares the parent's enforcer (no child enforcer spawned)"

echo
echo "ALL PASS: per-child subagent budget e2e"
