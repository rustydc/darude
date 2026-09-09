#!/usr/bin/env bash
# Per-child subagent budgets e2e (docs/subagents.md).
#
# When a chat spawns a subagent with `budgetTokens` set, it spawns a
# fresh llm-enforcer for the child (the standalone llm-enforcer
# package, addressed by packageId — the chat's manifest spawner scope
# names it), wires it under the parent's own llm cap, and points the
# child's llm at it — so the child runs `child chat → child
# enforcer(budget) → parent enforcer → provider`. A runaway child is
# capped at its own allowance instead of draining the parent's
# enforcer.
#
# Cluster: individually launched single-grain packages wired
# post-launch (powerbox offers) — fake → enforcer → chat — no multi-grain
# fixture. llm-fake is deterministic (`!tool` directives), so a child
# turn's token cost is fixed: one echo_ping directive costs 34 tokens.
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
#   - the enforcer's ledger is DURABLE: a kept (re-drivable) child whose
#     enforcer has exhausted its budget is still refused — before the
#     call — after that enforcer is stopped and woken by the next call

set -euo pipefail
cd "$(dirname "$0")/.."

export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-subbudget-data}
PORT=${DARUDE_PORT:-7809}
LOG=${LOG:-/tmp/darude-rs-subbudget.log}
COOKIES=/tmp/darude-rs-subbudget.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

# The catalog serves each package's own image archive; make sure the
# ones this run launches are packed (scripts/pack-first-party.sh).
for app in llm-fake llm-enforcer basic-chat cap-echo; do
  [ -f "platformd-rs/crates/apps/$app/img.tar" ] \
    || { echo "FAIL: missing $app/img.tar — run scripts/pack-first-party.sh"; exit 1; }
done
e2e_reset "$COOKIES"
start_platformd
e2e_setup_admin "$COOKIES"

# --- launch the chain: fake → enforcer → chat, plus the echo tool ----
FAKE=$(launch_fake_llm "$COOKIES" "$PORT")
[ -n "$FAKE" ] || { echo "FAIL: launch llm-fake"; tail -40 "$LOG"; exit 1; }
ENF=$(launch_enforcer "$COOKIES" "$PORT" "$FAKE")
[ -n "$ENF" ] || { echo "FAIL: launch llm-enforcer"; tail -40 "$LOG"; exit 1; }
CHAT=$(launch_basic_chat "$COOKIES" "$PORT" "$ENF")
ECHO=$(launch_app "$COOKIES" "$PORT" cap-echo echotool)
[ -n "$CHAT" ] && [ -n "$ECHO" ] || { echo "FAIL: launch"; tail -40 "$LOG"; exit 1; }

e2e_wait_ready 4

# Offer the echo tool into the chat — this puts the chat on the agentic
# path (has_tools), where its model can call subagent_spawn.
api -X POST -H 'content-type: application/json' \
  --data "{\"target\":\"$CHAT\",\"source\":\"$ECHO\",\"label\":\"echo\"}" \
  "http://localhost:$PORT/api/powerbox/offer" >/dev/null
sleep 2
echo "PASS: fake → enforcer → chat chain up; echo tool offered into the chat"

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
python3 - "$(api "http://localhost:$PORT/api/instances")" "$CHAT" <<'EOF'
import json, sys
insts = json.loads(sys.argv[1])
chat_id = sys.argv[2]
# Per-child enforcers are named "<child> (budget)".
budget_enforcers = sorted(i["name"] for i in insts if i["name"].endswith("(budget)"))
assert "tiny (budget)" in budget_enforcers, budget_enforcers
assert "rich (budget)" in budget_enforcers, budget_enforcers
tiny = next(i for i in insts if i["name"] == "tiny (budget)")
rich = next(i for i in insts if i["name"] == "rich (budget)")
assert tiny["id"] != rich["id"], "the two children must have DIFFERENT enforcers"
# Both nested under the parent chat that spawned them.
assert tiny["parent_id"] == chat_id and rich["parent_id"] == chat_id, \
    "child enforcers nest under the parent chat"
EOF
echo "PASS: each child spawned its own distinct enforcer, nested under the parent"

# --- 4. the parent's own enforcer is unharmed (independence) ----------
# A plain parent turn still works after a child exhausted its budget —
# the child's cap didn't deplete the parent's (unlimited) enforcer.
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

# --- 6. the ledger is durable: an exhausted enforcer stays exhausted --
# A budgeted child kept as a re-drivable tool (`keep`), so the SAME child
# — and so the same per-child enforcer — can be driven again after that
# enforcer has been stopped and woken. The first turn is refused AFTER
# the call (the 34 tokens are booked, then capped: "used 34/5"); every
# later turn is refused BEFORE the call ("refusing before the call").
# Without a durable ledger the woken enforcer would start from zero, let
# the 34-token turn through to the model, and only then refuse it — the
# post-call message again. With one it never makes the call.
DUR=$(send "spawn
!tool subagent_spawn $(python3 -c "import json,sys;print(json.dumps({'task':sys.argv[1],'tools':['echo'],'name':'durable','budgetTokens':5,'keep':True}))" "$CTASK")")
echo "$DUR" | grep -q 'budget exhausted (used 34/5)' \
  || { echo "FAIL: kept child not capped by its own budget: $DUR"; tail -40 "$LOG"; exit 1; }
echo "$DUR" | grep -q 'refusing before the call' \
  && { echo "FAIL: the first turn should be refused AFTER the call, not before: $DUR"; exit 1; }
RUN_ARGS=$(python3 -c "import json,sys;print(json.dumps({'task':sys.argv[1]}))" "$CTASK")
AGAIN=$(send "drive it again
!tool durable_run $RUN_ARGS")
echo "$AGAIN" | grep -q 'budget exhausted (used 34/5); refusing before the call' \
  || { echo "FAIL: re-drive should be refused before the call: $AGAIN"; tail -40 "$LOG"; exit 1; }
echo "PASS: kept child exhausted at 34/5; its re-drive is refused before the call"

DENF=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);m=[i for i in a if i['name']=='durable (budget)'];print(m[0]['id'] if m else '')")
[ -n "$DENF" ] || { echo "FAIL: no 'durable (budget)' enforcer instance"; exit 1; }
api -X POST "http://localhost:$PORT/api/instances/$DENF/stop" >/dev/null
ST=unknown
for _ in $(seq 1 30); do
  ST=$(api "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['status'] for i in a if i['id']=='$DENF'][0])" 2>/dev/null || echo unknown)
  [ "$ST" = "stopped" ] && break
  sleep 1
done
[ "$ST" = "stopped" ] || { echo "FAIL: durable (budget) enforcer did not stop (status=$ST)"; tail -40 "$LOG"; exit 1; }
echo "PASS: the kept child's enforcer is stopped (hibernated)"

# The next re-drive wakes the enforcer through the child's caretaker; a
# fresh process, the same state dir — the ledger must come back with it.
WOKEN=$(send "drive it after its enforcer slept
!tool durable_run $RUN_ARGS")
echo "$WOKEN" | grep -q 'budget exhausted (used 34/5); refusing before the call' \
  || { echo "FAIL: the ledger did not survive the enforcer's hibernation: $WOKEN"; tail -60 "$LOG"; exit 1; }
ST=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['status'] for i in a if i['id']=='$DENF'][0])" 2>/dev/null || echo unknown)
[ "$ST" = "ready" ] || { echo "FAIL: the woken enforcer should be ready again (status=$ST)"; exit 1; }
echo "PASS: the woken enforcer reloaded its ledger — still exhausted, refused before the call"

echo
echo "ALL PASS: per-child subagent budget e2e"
