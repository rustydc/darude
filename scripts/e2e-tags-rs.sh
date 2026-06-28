#!/usr/bin/env bash
# Delegation tags against Rust platformd. Counterpart to e2e-tags.sh.
# Asserts:
#   - alice's chat call audits with display_tag='alice'
#   - alice shares with bob (display_tag='agent' on the cap)
#   - bob's chat call audits with display_tag='bob [agent]'
#   - severing just the 'bob [agent]' sub-cap blocks bob's calls
#   - alice's own (different tag) channel keeps working

set -euo pipefail
cd "$(dirname "$0")/.."

# First-party chat/agent grains are now image-packaged (runtime: image),
# which run under crun/runsc, not bwrap. Default this run to the gVisor
# tier (the path proven in CI) so the imaged catalog launches; override
# DARUDE_DEFAULT_ISOLATION to exercise the host-kernel crun path.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

source "$(dirname "$0")/lib-e2e.sh"
seed_test_fixtures   # llm-fake

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-tags}
PORT=${DARUDE_PORT:-7803}
LOG=${LOG:-/tmp/darude-rs-tags.log}
ACOOK=$(mktemp); BCOOK=$(mktemp)
BIN=${BIN:-platformd-rs/target/release/platformd}

rm -rf "$DATA_DIR"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f llm-openai-provider 2>/dev/null || true
pkill -9 -f llm-enforcer 2>/dev/null || true
pkill -9 -f basic-chat 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
  "$BIN" > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -9 -f llm-openai-provider 2>/dev/null || true; pkill -9 -f llm-enforcer 2>/dev/null || true; pkill -9 -f basic-chat 2>/dev/null || true; rm -f $ACOOK $BCOOK" EXIT

for i in $(seq 1 20); do sleep 1; curl -sf "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break; done
TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/setup?token=//')

curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null

LLM_ID=$(launch_fake_llm "$ACOOK" "$PORT")
[ -n "$LLM_ID" ] || { echo "FAIL: couldn't launch provider"; tail -50 "$LOG"; exit 1; }
ACHAT_ID=$(launch_basic_chat "$ACOOK" "$PORT" "$LLM_ID")
[ -n "$ACHAT_ID" ] || { echo "FAIL: couldn't launch alice's chat"; tail -50 "$LOG"; exit 1; }
for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))" 2>/dev/null || echo 0); [ "$N" = "2" ] && break; done
ACHAT_URL=$(api_route_url "$ACOOK" "$PORT" "$ACHAT_ID")
warm_grain "$ACOOK" "$ACHAT_URL"
echo "PASS: alice up; her chat ready at $ACHAT_URL"

# Alice's chat call audits with display_tag='alice'.
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"hi alice"}' \
  "${ACHAT_URL}api/conversations/c1/send" > /dev/null
ALICE_TAG_ROW=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/audit?limit=20" | python3 -c "
import sys,json
a=json.load(sys.stdin)
for e in a:
  if e.get('display_tag') == 'alice' and e['operation'].startswith('llm.chat.v1') and e['status']=='ok':
    print(e['display_tag']); break")
[ "$ALICE_TAG_ROW" = "alice" ] \
  || { echo "FAIL: expected audit row tagged 'alice'; got '$ALICE_TAG_ROW'"; exit 1; }
echo "PASS: alice's call audited with display_tag='alice'"

# Create bob.
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://localhost:$PORT/api/users" > /dev/null
for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))" 2>/dev/null || echo 0); [ "$N" = "2" ] && break; done
curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' "http://localhost:$PORT/login" > /dev/null

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","permissions":["view","edit"],"displayTag":"agent"}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share" > /dev/null
echo "PASS: alice shared chat with bob (edit, tag='agent')"

TAG_ON_SHARE=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys,json
c=json.load(sys.stdin)
for x in c:
  if x['object_id']=='$ACHAT_ID' and x.get('logical')!='owner':
    print(x.get('display_tag')); break")
[ "$TAG_ON_SHARE" = "agent" ] \
  || { echo "FAIL: share cap display_tag='agent' expected; got '$TAG_ON_SHARE'"; exit 1; }
echo "PASS: share capability carries display_tag='agent'"

warm_grain "$BCOOK" "$ACHAT_URL"
curl -sf -b "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"hi from agent"}' \
  "${ACHAT_URL}api/conversations/c1/send" > /dev/null
BOB_TAG_ROW=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/audit?limit=20" | python3 -c "
import sys,json
a=json.load(sys.stdin)
for e in a:
  if e.get('display_tag') == 'bob [agent]' and e['operation'].startswith('llm.chat.v1') and e['status']=='ok':
    print(e['display_tag']); break")
[ "$BOB_TAG_ROW" = "bob [agent]" ] \
  || { echo "FAIL: expected audit row tagged 'bob [agent]'; got '$BOB_TAG_ROW'"; exit 1; }
echo "PASS: bob's call audited with display_tag='bob [agent]'"

BOB_TAG_CAP=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys,json
c=json.load(sys.stdin)
for x in c:
  if x.get('display_tag') == 'bob [agent]':
    print(x['id']); break")
[ -n "$BOB_TAG_CAP" ] || { echo "FAIL: no cap row for 'bob [agent]'"; exit 1; }
curl -sf -b "$ACOOK" -X POST "http://localhost:$PORT/api/capabilities/$BOB_TAG_CAP/sever" > /dev/null
echo "PASS: alice severed just the 'bob [agent]' sub-cap"

BOB_RESP=$(curl -s -b "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"hi again"}' \
  "${ACHAT_URL}api/conversations/c1/send")
echo "$BOB_RESP" | grep -qi 'revoke' \
  || { echo "FAIL: expected revoke; got $BOB_RESP"; exit 1; }
echo "PASS: bob's tagged-llm call returns revoke error"

# Alice's own tag channel still works.
curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"content":"alice still works"}' \
  "${ACHAT_URL}api/conversations/c1/send" > /dev/null
echo "PASS: alice's own (different tag) channel keeps working"

echo ""
echo "  audit tags observed:"
curl -s -b "$ACOOK" "http://localhost:$PORT/api/audit?limit=40" | python3 -c "
import sys,json
a=json.load(sys.stdin)
tags={}
for e in a:
  if e['operation'].startswith('llm.chat.v1'):
    k = e.get('display_tag') or '(none)'
    tags[k] = tags.get(k,0)+1
for k,v in sorted(tags.items()): print(f'    {k:24} x {v}')"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo
echo "OK — Rust platformd: delegation tags work end-to-end."
