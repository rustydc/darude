#!/usr/bin/env bash
# Delegation tags on per-grain subdomains.

set -euo pipefail
cd "$(dirname "$0")/.."
source "$(dirname "$0")/lib-e2e.sh"

DATA_DIR=${AISTORM_DATA_DIR:-/tmp/aistorm-tags-e2e}
PORT=${AISTORM_PORT:-7798}
LOG=${LOG:-/tmp/aistorm-tags-e2e.log}
ACOOK=$(mktemp); BCOOK=$(mktemp)

rm -rf "$DATA_DIR"
pkill -f "platformd/dist/index" 2>/dev/null || true
pkill -f "/aistorm/bin/node" 2>/dev/null || true
sleep 1

AISTORM_DATA_DIR="$DATA_DIR" AISTORM_PORT="$PORT" AISTORM_FAKE_OPENAI=1 \
  node packages/platformd/dist/index.js > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -f /aistorm/bin/node 2>/dev/null || true; rm -f $ACOOK $BCOOK" EXIT

TOKEN=""
for i in $(seq 1 20); do sleep 1; TOKEN=$(grep -o 'token=[A-Za-z0-9_-]*' "$LOG" 2>/dev/null | head -1 | cut -d= -f2 || true); [ -n "$TOKEN" ] && break; done
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }

curl -sf -c "$ACOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null
for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))"); [ "$N" = "3" ] && break; done
ACHAT_ID=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i['name']=='basic-chat'][0])")
ACHAT_URL=$(api_route_url "$ACOOK" "$PORT" "$ACHAT_ID")
warm_grain "$ACOOK" "$ACHAT_URL"
echo "PASS: alice up; her chat ready at $ACHAT_URL"

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' --data '{"content":"hi alice"}' \
  "${ACHAT_URL}api/conversations/c1/send" > /dev/null
ALICE_TAG_ROW=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/audit?limit=20" | python3 -c "
import sys,json
a=json.load(sys.stdin)
for e in a:
  if e.get('display_tag') == 'alice' and e['operation']=='complete' and e['status']=='ok':
    print(e['display_tag']); break")
[ "$ALICE_TAG_ROW" = "alice" ] || { echo "FAIL: expected audit row tagged 'alice'; got '$ALICE_TAG_ROW'"; exit 1; }
echo "PASS: alice's call audited with display_tag='alice'"

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://localhost:$PORT/api/users" > /dev/null
for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))"); [ "$N" = "4" ] && break; done
curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' "http://localhost:$PORT/login" > /dev/null

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","permissions":["view","edit"],"tag":"agent"}' \
  "http://localhost:$PORT/api/instances/$ACHAT_ID/share" > /dev/null
echo "PASS: alice shared chat with bob (edit, tag='agent')"

TAG_ON_SHARE=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys,json
c=json.load(sys.stdin)
for x in c:
  if x['interface']=='http.route.v1' and x['object_id']=='$ACHAT_ID':
    print(x.get('display_tag')); break")
[ "$TAG_ON_SHARE" = "agent" ] || { echo "FAIL: share cap display_tag='agent' expected; got '$TAG_ON_SHARE'"; exit 1; }
echo "PASS: share capability carries display_tag='agent'"

warm_grain "$BCOOK" "$ACHAT_URL"
curl -sf -b "$BCOOK" -X POST -H 'content-type: application/json' --data '{"content":"hi from agent"}' \
  "${ACHAT_URL}api/conversations/c1/send" > /dev/null
BOB_TAG_ROW=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/audit?limit=20" | python3 -c "
import sys,json
a=json.load(sys.stdin)
for e in a:
  if e.get('display_tag') == 'bob [agent]' and e['operation']=='complete' and e['status']=='ok':
    print(e['display_tag']); break")
[ "$BOB_TAG_ROW" = "bob [agent]" ] || { echo "FAIL: expected audit row tagged 'bob [agent]'; got '$BOB_TAG_ROW'"; exit 1; }
echo "PASS: bob's call audited with display_tag='bob [agent]'"

BOB_TAG_CAP=$(curl -s -b "$ACOOK" "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys,json
c=json.load(sys.stdin)
for x in c:
  if x.get('display_tag') == 'bob [agent]':
    print(x['id']); break")
[ -n "$BOB_TAG_CAP" ] || { echo "FAIL: no capability row for 'bob [agent]'"; exit 1; }
curl -sf -b "$ACOOK" -X POST "http://localhost:$PORT/api/capabilities/$BOB_TAG_CAP/sever" > /dev/null
echo "PASS: alice severed just the 'bob [agent]' sub-cap"

BOB_SEND_STATUS=$(curl -s -b "$BCOOK" -X POST -H 'content-type: application/json' --data '{"content":"hi again"}' -o /tmp/bob-resp.txt -w "%{http_code}" "${ACHAT_URL}api/conversations/c1/send")
grep -qi "revoke" /tmp/bob-resp.txt || { echo "FAIL: expected revoke msg in body, got: $(cat /tmp/bob-resp.txt)"; exit 1; }
echo "PASS: bob's tagged-llm call now returns revoke error (status $BOB_SEND_STATUS)"

curl -sf -b "$ACOOK" -X POST -H 'content-type: application/json' --data '{"content":"alice still works"}' \
  "${ACHAT_URL}api/conversations/c1/send" > /dev/null
echo "PASS: alice's own (different tag) channel keeps working"

echo ""
echo "  audit tags observed:"
curl -s -b "$ACOOK" "http://localhost:$PORT/api/audit?limit=40" | python3 -c "
import sys,json
a=json.load(sys.stdin)
tags={}
for e in a:
  if e['operation']=='complete':
    k = e.get('display_tag') or '(none)'
    tags[k] = tags.get(k,0)+1
for k,v in sorted(tags.items()): print(f'    {k:24} × {v}')"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo ""
echo "OK — delegation tags work end-to-end on subdomains."
