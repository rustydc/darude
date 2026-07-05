#!/usr/bin/env bash
# Powerbox consent flow e2e — a grain asks for a capability it was
# never wired with, the owner decides, approval rides the ordinary
# offer machinery (docs/powerbox.md).
#
# Uses cap-echo as both requester and receiver: requestCap() files a
# request through its powerbox_request.v1 cap; approved caps land on
# its accept_cap.v1 channel, which receivedCount() reports.
#
# Asserts:
#   - a grain files a request; it shows up in the owner's queue
#     (/api/powerbox/requests), scoped to the owner
#   - request() is idempotent while pending (retry ⇒ same id, one row)
#   - deny grants nothing (receivedCount stays 0) and clears the queue
#   - approve runs a real offer: the cap lands on the grain's
#     accept_cap.v1 channel (receivedCount rises), chained under the
#     approver's own access to the source
#   - a non-owner cannot decide another owner's request (403)
#   - severing the approver's source access transitively severs the
#     introduction (the delivered cap dies with it)

set -euo pipefail
cd "$(dirname "$0")/.."

export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-pbox-data}
PORT=${DARUDE_PORT:-7807}
LOG=${LOG:-/tmp/darude-rs-pbox.log}
COOKIES=/tmp/darude-rs-pbox.cookies
BCOOK=/tmp/darude-rs-pbox-bob.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

source "$(dirname "$0")/lib-e2e.sh"

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd..."
  (cd platformd-rs && cargo build --release --bin platformd --bins) || {
    echo "FAIL: cargo build"; exit 1; }
fi

rm -rf "$DATA_DIR" "$COOKIES" "$BCOOK"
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
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }

curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created"

api() { curl -sf -b "$COOKIES" "$@"; }
invoke() { # <grain> <method> <params-json>
  api -X POST -H 'content-type: application/json' \
    --data "{\"interface\":\"cap_echo.v1\",\"method\":\"$2\",\"params\":$3}" \
    "http://localhost:$PORT/api/grain/$1/invoke"
}

# --- launch: an llm-fake source + a cap-echo requester/receiver -------
FAKE_ID=$(launch_fake_llm "$COOKIES" "$PORT")
ECHO_ID=$(launch_app "$COOKIES" "$PORT" cap-echo asker)
[ -n "$FAKE_ID" ] && [ -n "$ECHO_ID" ] || { echo "FAIL: launches"; tail -40 "$LOG"; exit 1; }
READY=0
for i in $(seq 1 45); do
  sleep 1
  READY=$(api "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$READY" = "2" ] && break
done
[ "$READY" = "2" ] || { echo "FAIL: only $READY/2 ready"; tail -60 "$LOG"; exit 1; }
echo "PASS: llm-fake + cap-echo ready"

# Baseline: nothing received yet.
CNT=$(invoke "$ECHO_ID" receivedCount '{}' | python3 -c "import sys,json;print(json.load(sys.stdin)['result']['count'])")
[ "$CNT" = "0" ] || { echo "FAIL: expected 0 received, got $CNT"; exit 1; }

# --- 1. the grain files a request (twice — idempotent) ----------------
REQ1=$(invoke "$ECHO_ID" requestCap '{"interface":"llm.chat.v1","reason":"need a brain","label":"brain"}' \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['result']['requestId'])")
REQ2=$(invoke "$ECHO_ID" requestCap '{"interface":"llm.chat.v1","reason":"still need a brain","label":"brain"}' \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['result']['requestId'])")
[ -n "$REQ1" ] && [ "$REQ1" = "$REQ2" ] || { echo "FAIL: request not idempotent ($REQ1 vs $REQ2)"; exit 1; }
QUEUE=$(api "http://localhost:$PORT/api/powerbox/requests")
python3 - "$QUEUE" "$REQ1" "$ECHO_ID" <<'EOF'
import json, sys
q, rid, echo = json.loads(sys.argv[1]), sys.argv[2], sys.argv[3]
reqs = [r for r in q["requests"] if r["id"] == rid]
assert len(reqs) == 1, f"exactly one pending row expected, got {q['requests']}"
assert reqs[0]["instanceId"] == echo
assert reqs[0]["interface"] == "llm.chat.v1"
assert reqs[0]["label"] == "brain"
EOF
echo "PASS: grain filed a request; idempotent; visible in the owner's queue"

# --- 2. a non-owner can't decide it -----------------------------------
curl -sf -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://localhost:$PORT/api/users" > /dev/null
curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' \
  "http://localhost:$PORT/login" > /dev/null
# Bob's queue is empty (he owns nothing).
BQ=$(curl -sf -b "$BCOOK" "http://localhost:$PORT/api/powerbox/requests")
echo "$BQ" | python3 -c "import sys,json;assert json.load(sys.stdin)['requests']==[], 'bob sees a request he does not own'"
# Bob can't approve alice's request.
BCODE=$(curl -s -b "$BCOOK" -o /dev/null -w "%{http_code}" -X POST -H 'content-type: application/json' \
  --data "{\"source\":\"$FAKE_ID\"}" \
  "http://localhost:$PORT/api/powerbox/requests/$REQ1/approve")
[ "$BCODE" = "403" ] || { echo "FAIL: non-owner approve returned $BCODE, want 403"; exit 1; }
echo "PASS: non-owner cannot decide the request (403), and doesn't see it"

# --- 3. deny grants nothing -------------------------------------------
DENY_REQ=$(invoke "$ECHO_ID" requestCap '{"interface":"llm.chat.v1","reason":"maybe","label":"maybe"}' \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['result']['requestId'])")
api -X POST "http://localhost:$PORT/api/powerbox/requests/$DENY_REQ/deny" > /dev/null
CNT=$(invoke "$ECHO_ID" receivedCount '{}' | python3 -c "import sys,json;print(json.load(sys.stdin)['result']['count'])")
[ "$CNT" = "0" ] || { echo "FAIL: deny delivered a cap (count=$CNT)"; exit 1; }
# The denied request is off the queue.
api "http://localhost:$PORT/api/powerbox/requests" \
  | python3 -c "import sys,json;assert not any(r['id']=='$DENY_REQ' for r in json.load(sys.stdin)['requests']), 'denied request still pending'"
echo "PASS: deny grants nothing and clears the queue"

# --- 4. approve delivers the cap --------------------------------------
api -X POST -H 'content-type: application/json' \
  --data "{\"source\":\"$FAKE_ID\"}" \
  "http://localhost:$PORT/api/powerbox/requests/$REQ1/approve" > /dev/null
# Delivery is synchronous through OfferCap, but the accept lands on the
# grain's session — poll a moment.
GOT=0
for i in $(seq 1 15); do
  sleep 1
  CNT=$(invoke "$ECHO_ID" receivedCount '{}' | python3 -c "import sys,json;print(json.load(sys.stdin)['result']['count'])")
  [ "$CNT" -ge 1 ] && { GOT=1; break; }
done
[ "$GOT" = "1" ] || { echo "FAIL: approved cap never arrived (count=$CNT)"; tail -40 "$LOG"; exit 1; }
# The request is now resolved (off the pending queue).
api "http://localhost:$PORT/api/powerbox/requests" \
  | python3 -c "import sys,json;assert not any(r['id']=='$REQ1' for r in json.load(sys.stdin)['requests']), 'approved request still pending'"
echo "PASS: approve ran a real offer — cap landed on the grain's accept channel"

# --- 5. severing the source access severs the introduction ------------
# The introduction chains under alice's owner cap on the source
# (llm-fake). Find that owner cap and sever it: the delivered cap must
# die with it (transitive sever), same broker machinery as any share.
FAKE_OWNER_CAP=$(api "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys, json
caps = json.load(sys.stdin)
me = [c for c in caps if c.get('object_id') == '$FAKE_ID' and c.get('logical') == 'owner' and not c.get('revoked_at')]
print(me[0]['id'] if me else '')")
[ -n "$FAKE_OWNER_CAP" ] || { echo "FAIL: no owner cap on the source"; exit 1; }
# The introduction cap: cap-echo (subject) → llm-fake (object), child of
# the owner cap.
INTRO_CAP=$(api "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys, json
caps = json.load(sys.stdin)
m = [c for c in caps if c.get('subject_id') == '$ECHO_ID' and c.get('object_id') == '$FAKE_ID' and not c.get('revoked_at')]
print(m[0]['id'] if m else '')")
[ -n "$INTRO_CAP" ] || { echo "FAIL: no introduction cap recorded"; exit 1; }
api -X POST "http://localhost:$PORT/api/capabilities/$FAKE_OWNER_CAP/sever" > /dev/null
# The introduction cap is now transitively severed: its own revoked_at
# stays null (only the directly-severed owner cap is stamped), but its
# effective `severed` — computed by walking the parent chain — flips.
STILL=$(api "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys, json
caps = json.load(sys.stdin)
m = [c for c in caps if c.get('id') == '$INTRO_CAP']
assert m, 'introduction cap vanished from the table'
print('severed' if m[0].get('severed') else 'live')")
[ "$STILL" = "severed" ] || { echo "FAIL: introduction survived the source sever ($STILL)"; exit 1; }
echo "PASS: severing the approver's source access transitively severed the introduction"

echo
echo "ALL PASS: powerbox consent e2e"
