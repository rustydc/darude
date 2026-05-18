#!/usr/bin/env bash
# Drives the MVP success criterion end-to-end.
#
# Starts platformd with the FAKE-OPENAI flag (so we don't need a real key),
# waits for the chain to come up, sends a chat message, asserts both hops
# are audited, severs the chat caretaker, sends again, asserts the response
# is the CapabilityRevoked error and that enforcer + provider are untouched.

set -euo pipefail
cd "$(dirname "$0")/.."

DATA_DIR=${AISTORM_DATA_DIR:-/tmp/aistorm-e2e-data}
PORT=${AISTORM_PORT:-7787}
LOG=${LOG:-/tmp/aistorm-e2e.log}

rm -rf "$DATA_DIR"
pkill -f "platformd/dist/index" 2>/dev/null || true
pkill -f "/aistorm/bin/node" 2>/dev/null || true
sleep 1

AISTORM_DATA_DIR="$DATA_DIR" AISTORM_PORT="$PORT" AISTORM_FAKE_OPENAI=1 \
  node packages/platformd/dist/index.js > "$LOG" 2>&1 &
PLATFORMD_PID=$!
trap "kill $PLATFORMD_PID 2>/dev/null || true; pkill -f /aistorm/bin/node 2>/dev/null || true" EXIT

# Wait for /healthz + all three instances ready
for i in $(seq 1 30); do
  sleep 1
  if curl -sf "http://127.0.0.1:$PORT/healthz" > /dev/null 2>&1; then
    READY=$(curl -s "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
    [ "$READY" = "3" ] && break
  fi
done
[ "$READY" = "3" ] || { echo "FAIL: not all instances ready"; cat "$LOG"; exit 1; }
echo "PASS: all three instances ready"

CHAT_ID=$(curl -s "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i['name']=='basic-chat'][0])")
ENF_ID=$(curl -s "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i['name']=='llm-enforcer'][0])")
PROV_ID=$(curl -s "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i['name']=='llm-openai-provider'][0])")

# Wait briefly for chat HTTP socket
for i in $(seq 1 10); do
  if curl -sf "http://127.0.0.1:$PORT/app/$CHAT_ID/api/conversations" > /dev/null 2>&1; then break; fi
  sleep 1
done

# Send a message
REPLY=$(curl -s -X POST -H 'content-type: application/json' --data '{"content":"hello"}' "http://127.0.0.1:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "chat reply: $REPLY"
echo "$REPLY" | grep -q "fake-echo: hello" || { echo "FAIL: chat reply unexpected"; exit 1; }
echo "PASS: chat → enforcer → provider chain delivered a reply"

# Verify TWO hops in audit (one per caretaker — chat→enforcer and enforcer→provider)
HOPS=$(curl -s "http://127.0.0.1:$PORT/api/audit?limit=10" | python3 -c "import json,sys;a=json.load(sys.stdin);print(sum(1 for e in a if e['operation']=='complete' and e['status']=='ok'))")
[ "$HOPS" -ge "2" ] || { echo "FAIL: expected ≥2 ok 'complete' audits, got $HOPS"; exit 1; }
echo "PASS: $HOPS audit rows for the two-hop chain"

# Sever the chat's caretaker
CHAT_CAP=$(curl -s "http://127.0.0.1:$PORT/api/capabilities" | python3 -c "import sys,json;a=json.load(sys.stdin);print([c['id'] for c in a if c['subject_id']=='$CHAT_ID' and c['logical']=='llm'][0])")
curl -s -X POST "http://127.0.0.1:$PORT/api/capabilities/$CHAT_CAP/sever" > /dev/null
echo "severed chat's llm caretaker"

# Next call should fail
REPLY2=$(curl -s -X POST -H 'content-type: application/json' --data '{"content":"after"}' "http://127.0.0.1:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "post-sever reply: $REPLY2"
echo "$REPLY2" | grep -qi "revoke" || { echo "FAIL: expected revoke error"; exit 1; }
echo "PASS: severed cap raises revoke error"

# Enforcer + provider should still be 'ready'
STATUS=$(curl -s "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
echo "post-sever statuses: $STATUS"
echo "$STATUS" | grep -q "llm-enforcer=ready" || { echo "FAIL: enforcer not still ready"; exit 1; }
echo "$STATUS" | grep -q "llm-openai-provider=ready" || { echo "FAIL: provider not still ready"; exit 1; }
echo "PASS: enforcer and provider unaffected by chat's sever"

# clean shutdown
kill -TERM $PLATFORMD_PID
wait $PLATFORMD_PID 2>/dev/null || true
echo "PASS: clean shutdown"

echo ""
echo "OK — MVP success criterion satisfied."
