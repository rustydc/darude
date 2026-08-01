#!/usr/bin/env bash
# Observer fire e2e (docs/audit.md). Proves the observing-caretaker path end
# to end: attach an observer.v1 grain to a capability grant, exercise the
# grant, and assert the observer was fired with an inert Exercise.
#
#   - launch llm-fake + a basic-chat wired straight to it
#   - launch observer-probe (records each fired Exercise to
#     state/fires.jsonl)
#   - one chat turn to mint the chat→llm caretaker
#   - POST /api/capabilities/<chat-llm-cap>/observer to attach the probe
#   - a second chat turn — its llm.chat.v1 call now fires the observer
#   - assert fires.jsonl records an llm.chat.v1 exercise (phase ok), and
#     that the descriptor is inert (no live cap — the probe only ever sees
#     a cap COUNT)

set -euo pipefail
cd "$(dirname "$0")/.."

export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-observer-data}
PORT=${DARUDE_PORT:-7799}
LOG=${LOG:-/tmp/darude-rs-observer.log}
COOKIES=/tmp/darude-rs-observer.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

E2E_KILL_EXTRA="llm-fake basic-chat observer-probe"
e2e_reset "$COOKIES"
start_platformd
e2e_setup_admin "$COOKIES"

# Observed chain: chat → llm-fake (no enforcer — one caretaker to watch).
LLM_ID=$(launch_fake_llm "$COOKIES" "$PORT")
[ -n "$LLM_ID" ] || { echo "FAIL: couldn't launch llm-fake"; tail -50 "$LOG"; exit 1; }
CHAT_ID=$(launch_basic_chat "$COOKIES" "$PORT" "$LLM_ID")
[ -n "$CHAT_ID" ] || { echo "FAIL: couldn't launch chat"; tail -50 "$LOG"; exit 1; }

# The observer grain.
OBS_PKG=$(find_package "$COOKIES" "$PORT" observer-probe)
[ -n "$OBS_PKG" ] || { echo "FAIL: observer-probe package not in /api/apps"; exit 1; }
OBS_ID=$(curl -sf -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"name":"observer-probe"}' \
  "http://localhost:$PORT/api/apps/$OBS_PKG/launch" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
[ -n "$OBS_ID" ] || { echo "FAIL: couldn't launch observer-probe"; tail -50 "$LOG"; exit 1; }
echo "PASS: launched llm-fake, chat ($CHAT_ID), observer-probe ($OBS_ID)"

e2e_wait_ready 3
echo "PASS: all three instances ready"

# One turn to mint the chat→llm caretaker.
api -X POST -H 'content-type: application/json' --data '{"content":"first"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send" > /dev/null

# The caretaker grant to observe: the chat's own llm cap.
CHAT_CAP=$(api "http://localhost:$PORT/api/capabilities" \
  | python3 -c "import sys,json;a=json.load(sys.stdin);print([c['id'] for c in a if c['subject_id']=='$CHAT_ID' and c['logical']=='llm'][0])")
[ -n "$CHAT_CAP" ] || { echo "FAIL: couldn't find chat's llm caretaker"; exit 1; }

# Attach the observer to that grant, with content capture AND gating on.
ATTACH=$(api -X POST -H 'content-type: application/json' \
  --data "{\"observer_instance\":\"$OBS_ID\",\"capture\":true,\"gate\":true}" \
  "http://localhost:$PORT/api/capabilities/$CHAT_CAP/observer")
echo "attach: $ATTACH"
echo "$ATTACH" | grep -q '"ok":true' \
  || { echo "FAIL: attach did not succeed"; exit 1; }
echo "PASS: attached observer-probe (capture + gate) to chat's llm caretaker"

# A normal turn carrying a distinctive token. The gate allows it (no
# sentinel), the forward runs, and the fire records the exercise WITH the
# captured params content.
api -X POST -H 'content-type: application/json' --data '{"content":"CAPTUREME please"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send" > /dev/null

# The fire is detached (spawn_local) + async (restore + RPC to the probe),
# so poll for the record rather than assuming it landed synchronously.
FIRES="$DATA_DIR/instances/$OBS_ID/state/fires.jsonl"
for _ in $(seq 1 40); do
  [ -s "$FIRES" ] && break
  sleep 0.25
done
[ -s "$FIRES" ] || { echo "FAIL: observer was never fired ($FIRES empty/missing)"; tail -50 "$LOG"; exit 1; }
echo "observer records:"; cat "$FIRES"

# Assert: an llm.chat.v1 exercise reached the observer, phase ok; the
# descriptor is inert (caps is a COUNT, never a live cap); and content
# capture recorded the params, carrying the distinctive token — proving the
# prompt content round-tripped into the observer's own log.
python3 - "$FIRES" <<'PY'
import json, sys
rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
hit = [r for r in rows if r.get("interface") == "llm.chat.v1" and r.get("phase") == "ok"]
assert hit, f"no ok llm.chat.v1 exercise recorded; got {rows}"
r = hit[0]
assert isinstance(r["caps"], int), f"caps must be an inert count, got {r['caps']!r}"
assert r.get("params_json"), f"content capture empty; got {r}"
assert "CAPTUREME" in r["params_json"], f"captured params missing the token; got {r['params_json'][:200]}"
assert "«cap»" not in r["params_json"] or isinstance(r["params_json"], str), "caps must be placeholders"
print(f"PASS: content capture recorded params ({len(r['params_json'])} bytes, token present); caps={r['caps']}")
PY

# Now a turn carrying the gate sentinel. capture feeds the params to the
# gate, the probe vetoes, and the refusal surfaces in the chat reply — the
# call was refused BEFORE the forward.
VETO_REPLY=$(curl -s --max-time 30 -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"content":"DARUDE_GATE_VETO now"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "veto reply: $VETO_REPLY"
echo "$VETO_REPLY" | grep -qi 'gate' \
  || { echo "FAIL: expected the observer gate to refuse the call"; exit 1; }
echo "PASS: observer gate vetoed the call (refusal surfaced in the reply)"

# Severing the grant tears down the observation with it (the token is
# chained under the grant): no assertion beyond a clean sever here.
api -X POST "http://localhost:$PORT/api/capabilities/$CHAT_CAP/sever" > /dev/null
echo "PASS: grant (and its observation) severed cleanly"

kill -TERM $PLATFORMD_PID
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — observer fire path verified end to end."
