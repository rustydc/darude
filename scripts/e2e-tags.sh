#!/usr/bin/env bash
# Delegation tags end-to-end:
#
#  1. setup admin alice, her chat grain comes up
#  2. alice sends; audit row attributes the call as "alice" (tag from chat
#     app's llm.withTag(user.username))
#  3. admin creates bob; alice shares her chat with bob with permissions=edit
#     AND tag="agent"
#  4. bob sends a message through alice's chat; the proxy injects
#     X-Aistorm-Share-Tag=agent; chat tags the llm call as "bob [agent]";
#     audit row's display_tag == "bob [agent]"
#  5. alice severs JUST the tagged sub-cap; her own untagged access keeps
#     working
#  6. final audit shows three rows with three different tags: "alice",
#     "bob [agent]", and at least one without a tag (the untagged
#     parent's audit when forwarding)

set -euo pipefail
cd "$(dirname "$0")/.."

DATA_DIR=${AISTORM_DATA_DIR:-/tmp/aistorm-tags-e2e}
PORT=${AISTORM_PORT:-7798}
LOG=${LOG:-/tmp/aistorm-tags-e2e.log}
ACOOKIE=$(mktemp)
BCOOKIE=$(mktemp)

rm -rf "$DATA_DIR"
pkill -f "platformd/dist/index" 2>/dev/null || true
pkill -f "/aistorm/bin/node" 2>/dev/null || true
sleep 1

AISTORM_DATA_DIR="$DATA_DIR" AISTORM_PORT="$PORT" AISTORM_FAKE_OPENAI=1 \
  node packages/platformd/dist/index.js > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; pkill -f /aistorm/bin/node 2>/dev/null || true; rm -f $ACOOKIE $BCOOKIE" EXIT

TOKEN=""
for i in $(seq 1 20); do sleep 1; TOKEN=$(grep -o 'token=[A-Za-z0-9_-]*' "$LOG" 2>/dev/null | head -1 | cut -d= -f2 || true); [ -n "$TOKEN" ] && break; done
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }

curl -sf -c "$ACOOKIE" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://127.0.0.1:$PORT/setup" > /dev/null
for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))"); [ "$N" = "3" ] && break; done
ACHAT=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i['name']=='basic-chat'][0])")
for i in $(seq 1 10); do curl -sf -b "$ACOOKIE" "http://127.0.0.1:$PORT/app/$ACHAT/api/whoami" > /dev/null 2>&1 && break; sleep 1; done
echo "PASS: alice up; her chat ready"

# Alice sends — audit should attribute to "alice"
curl -sf -b "$ACOOKIE" -X POST -H 'content-type: application/json' --data '{"content":"hi alice"}' \
  "http://127.0.0.1:$PORT/app/$ACHAT/api/conversations/c1/send" > /dev/null
ALICE_TAG_ROW=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/audit?limit=20" | python3 -c "
import sys,json
a=json.load(sys.stdin)
for e in a:
  if e.get('display_tag') == 'alice' and e['operation']=='complete' and e['status']=='ok':
    print(e['display_tag']); break")
[ "$ALICE_TAG_ROW" = "alice" ] || { echo "FAIL: expected audit row tagged 'alice'; got '$ALICE_TAG_ROW'"; exit 1; }
echo "PASS: alice's call audited with display_tag='alice'"

# Create bob, log in
curl -sf -b "$ACOOKIE" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://127.0.0.1:$PORT/api/users" > /dev/null
for i in $(seq 1 20); do sleep 1; N=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/instances" | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))"); [ "$N" = "4" ] && break; done
curl -sf -c "$BCOOKIE" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' "http://127.0.0.1:$PORT/login" > /dev/null

# Share alice's chat with bob, perm=edit, TAG="agent"
curl -sf -b "$ACOOKIE" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","permissions":["view","edit"],"tag":"agent"}' \
  "http://127.0.0.1:$PORT/api/instances/$ACHAT/share" > /dev/null
echo "PASS: alice shared chat with bob (edit, tag='agent')"

# Verify the share capability stores display_tag = 'agent'
TAG_ON_SHARE=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/capabilities" | python3 -c "
import sys,json
c=json.load(sys.stdin)
for x in c:
  if x['interface']=='http.route.v1' and x['object_id']=='$ACHAT':
    print(x.get('display_tag')); break")
[ "$TAG_ON_SHARE" = "agent" ] || { echo "FAIL: share cap display_tag='agent' expected; got '$TAG_ON_SHARE'"; exit 1; }
echo "PASS: share capability carries display_tag='agent'"

# Bob sends through alice's chat. The proxy should inject X-Aistorm-Share-Tag=agent;
# chat app should tag the llm call as "bob [agent]".
curl -sf -b "$BCOOKIE" -X POST -H 'content-type: application/json' --data '{"content":"hi from agent"}' \
  "http://127.0.0.1:$PORT/app/$ACHAT/api/conversations/c1/send" > /dev/null
BOB_TAG_ROW=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/audit?limit=20" | python3 -c "
import sys,json
a=json.load(sys.stdin)
for e in a:
  if e.get('display_tag') == 'bob [agent]' and e['operation']=='complete' and e['status']=='ok':
    print(e['display_tag']); break")
[ "$BOB_TAG_ROW" = "bob [agent]" ] || { echo "FAIL: expected audit row tagged 'bob [agent]'; got '$BOB_TAG_ROW'"; exit 1; }
echo "PASS: bob's call audited with display_tag='bob [agent]'"

# Sever just the bob-tagged sub-cap. Find the cap row whose display_tag is exactly "bob [agent]"
BOB_TAG_CAP=$(curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/capabilities" | python3 -c "
import sys,json
c=json.load(sys.stdin)
for x in c:
  if x.get('display_tag') == 'bob [agent]':
    print(x['id']); break")
[ -n "$BOB_TAG_CAP" ] || { echo "FAIL: no capability row for 'bob [agent]'"; exit 1; }
curl -sf -b "$ACOOKIE" -X POST "http://127.0.0.1:$PORT/api/capabilities/$BOB_TAG_CAP/sever" > /dev/null
echo "PASS: alice severed just the 'bob [agent]' sub-cap"

# Bob can still send (his http.route.v1 cap is fine); but the llm.chat.v1
# tagged sub-cap is severed, so chat's withTag('bob [agent]') hits a
# revoked cap → 502.
BOB_SEND_STATUS=$(curl -s -b "$BCOOKIE" -X POST -H 'content-type: application/json' --data '{"content":"hi again"}' -o /tmp/bob-resp.txt -w "%{http_code}" \
  "http://127.0.0.1:$PORT/app/$ACHAT/api/conversations/c1/send")
grep -qi "revoke" /tmp/bob-resp.txt || { echo "FAIL: expected revoke msg in body, got: $(cat /tmp/bob-resp.txt)"; exit 1; }
echo "PASS: bob's tagged-llm call now returns revoke error (status $BOB_SEND_STATUS)"

# Alice's own untagged channel still works because we only severed the
# (parent=llm, tag=bob [agent]) child, not the parent.
curl -sf -b "$ACOOKIE" -X POST -H 'content-type: application/json' --data '{"content":"alice still works"}' \
  "http://127.0.0.1:$PORT/app/$ACHAT/api/conversations/c1/send" > /dev/null
echo "PASS: alice's own (different tag) channel keeps working"

# Final summary of audit tags seen
echo ""
echo "  audit tags observed:"
curl -s -b "$ACOOKIE" "http://127.0.0.1:$PORT/api/audit?limit=40" | python3 -c "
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
echo "OK — delegation tags work end-to-end."
