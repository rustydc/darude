#!/usr/bin/env bash
# Shelf + Factory e2e — the user's home as a projection of the
# capability lattice (shelf.v1 / factory.v1, docs/shelf.md).
#
# Asserts:
#   - /api/shelf projects factory entries for launchable, visible
#     packages (hidden building blocks like llm-fake stay off it)
#   - launching an app (the HTTP door of the one factory pipeline)
#     makes a grain entry appear, derived from the owner cap
#   - presentation state: PATCH label override + hidden, POST reorder;
#     hidden entries stay in the HTTP view (flagged) for un-hide
#   - shelf.v1 reaches a GRAIN at handshake (cap-echo's `home` slot):
#     shelfLabels() lists the owner's shelf through the membrane, with
#     the label override visible and hidden entries filtered
#   - a grain spawns an app through a factory cap riding INSIDE a
#     shelf entry (shelfSpawn → factory.spawn): the new instance lands
#     owned by the grain's OWNER, on their shelf
#   - a share puts the grain on the RECIPIENT's shelf; severing the
#     share removes it (no shelf bookkeeping — the lattice IS the
#     shelf); the owner's entry is untouched

set -euo pipefail
cd "$(dirname "$0")/.."

# cap-echo is image-packaged; default to the gVisor tier like the other
# imaged-catalog e2es.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-shelf-data}
PORT=${DARUDE_PORT:-7806}
LOG=${LOG:-/tmp/darude-rs-shelf.log}
COOKIES=/tmp/darude-rs-shelf.cookies
BCOOK=/tmp/darude-rs-shelf-bob.cookies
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
  if curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1; then
    break
  fi
done
SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token in log"; cat "$LOG"; exit 1; }

curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created via /setup"

api() { curl -sf -b "$COOKIES" "$@"; }
shelf_json() { api "http://localhost:$PORT/api/shelf"; }

# --- 1. the pristine shelf: factories projected, hidden ones not ------
SHELF=$(shelf_json)
python3 - "$SHELF" <<'EOF'
import json, sys
sh = json.loads(sys.argv[1])
entries = sh["entries"]
kinds = {e["kind"] for e in entries}
assert kinds == {"factory"}, f"pristine shelf should be all factories, got {kinds}"
apps = {e["appId"] for e in entries}
assert "llm-fake" not in apps, "hidden building block leaked onto the shelf"
assert all(not e["hidden"] for e in entries)
EOF
echo "PASS: pristine shelf projects visible factories only"

# --- 2. launch = factory pipeline; grain entry appears ----------------
FAKE_ID=$(launch_fake_llm "$COOKIES" "$PORT")
CHAT_ID=$(launch_basic_chat "$COOKIES" "$PORT" "$FAKE_ID")
ECHO_ID=$(launch_app "$COOKIES" "$PORT" cap-echo echo-tool)
[ -n "$FAKE_ID" ] && [ -n "$CHAT_ID" ] && [ -n "$ECHO_ID" ] \
  || { echo "FAIL: launches"; tail -50 "$LOG"; exit 1; }

READY=0
for i in $(seq 1 45); do
  sleep 1
  READY=$(api "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))")
  [ "$READY" = "3" ] && break
done
[ "$READY" = "3" ] || { echo "FAIL: only $READY/3 ready"; tail -60 "$LOG"; exit 1; }

SHELF=$(shelf_json)
python3 - "$SHELF" "$CHAT_ID" "$ECHO_ID" <<'EOF'
import json, sys
sh, chat, echo = json.loads(sys.argv[1]), sys.argv[2], sys.argv[3]
grains = {e["refId"]: e for e in sh["entries"] if e["kind"] == "grain"}
assert chat in grains, "launched chat missing from shelf"
assert echo in grains, "launched cap-echo missing from shelf"
assert grains[chat]["ownerId"], "grain entry carries the owner"
EOF
echo "PASS: launched grains appear as shelf entries (owner caps drive the projection)"

# --- 3. presentation state: label, hide, reorder ----------------------
api -X PATCH -H 'content-type: application/json' \
  --data '{"label":"My Chat"}' \
  "http://localhost:$PORT/api/shelf/g:$CHAT_ID" > /dev/null
api -X PATCH -H 'content-type: application/json' \
  --data '{"hidden":true}' \
  "http://localhost:$PORT/api/shelf/g:$FAKE_ID" > /dev/null
api -X POST -H 'content-type: application/json' \
  --data "{\"entryIds\":[\"g:$ECHO_ID\",\"g:$CHAT_ID\"]}" \
  "http://localhost:$PORT/api/shelf/reorder" > /dev/null

SHELF=$(shelf_json)
python3 - "$SHELF" "$CHAT_ID" "$FAKE_ID" "$ECHO_ID" <<'EOF'
import json, sys
sh, chat, fake, echo = json.loads(sys.argv[1]), *sys.argv[2:5]
entries = sh["entries"]
byid = {e["entryId"]: e for e in entries}
assert byid[f"g:{chat}"]["label"] == "My Chat", "label override lost"
assert byid[f"g:{fake}"]["hidden"] is True, "hidden flag lost (HTTP keeps hidden entries for un-hide)"
order = [e["entryId"] for e in entries]
assert order.index(f"g:{echo}") < order.index(f"g:{chat}"), f"reorder not honored: {order}"
EOF
echo "PASS: label override + hide + reorder stick"

# --- 4. shelf.v1 reaches a grain; hidden entries are filtered ---------
LABELS=$(api -X POST -H 'content-type: application/json' \
  --data '{"interface":"cap_echo.v1","method":"shelfLabels","params":{}}' \
  "http://localhost:$PORT/api/grain/$ECHO_ID/invoke")
python3 - "$LABELS" <<'EOF'
import json, sys
r = json.loads(sys.argv[1])
labels = r["result"]["labels"]
assert "My Chat" in labels, f"grain-side shelf missing the relabeled chat: {labels}"
assert "llm-fake" not in labels, f"hidden entry leaked to the grain: {labels}"
EOF
echo "PASS: grain walks its owner's shelf via shelf.v1 (labels + hidden filter)"

# --- 5. a grain spawns through a factory riding in a shelf entry ------
# 5a. A hidden package (basic-chat is a building block) projects no
# factory entry, so a grain can't reach it through the shelf at all;
# and the shared spawn pipeline refuses a bindings-less launch of a
# package whose interface requires are unbound (fail loudly, never
# boot half-provisioned) — asserted at the HTTP door of the same
# spawn_from_package core factory.spawn uses.
BASIC_PKG=$(find_package "$COOKIES" "$PORT" basic-chat)
REFUSED=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data "{\"interface\":\"cap_echo.v1\",\"method\":\"shelfSpawn\",\"params\":{\"appId\":\"$BASIC_PKG\",\"name\":\"nope\"}}" \
  "http://localhost:$PORT/api/grain/$ECHO_ID/invoke")
echo "$REFUSED" | grep -q "no factory entry" \
  || { echo "FAIL: hidden package reachable through the shelf: $REFUSED"; exit 1; }
UNBOUND=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{}' "http://localhost:$PORT/api/apps/$BASIC_PKG/launch")
echo "$UNBOUND" | grep -q "unbound" \
  || { echo "FAIL: unbound-requires launch not refused: $UNBOUND"; exit 1; }
echo "PASS: hidden factories unreachable from grains; unbound requires refused"

# 5b. A self-contained package spawns clean. The fixture is installed
# by the admin mid-test, so this also proves new installs project onto
# already-materialized shelves with no re-provisioning.
api -X POST -H 'content-type: application/json' \
  --data '{"appDir":"scripts/fixtures/shelf-spawn-target","provision":false}' \
  "http://localhost:$PORT/api/apps" > /dev/null
TARGET_PKG=$(find_package "$COOKIES" "$PORT" shelf-spawn-target)
[ -n "$TARGET_PKG" ] || { echo "FAIL: fixture package not installed"; exit 1; }
SPAWNED=$(api -X POST -H 'content-type: application/json' \
  --data "{\"interface\":\"cap_echo.v1\",\"method\":\"shelfSpawn\",\"params\":{\"appId\":\"$TARGET_PKG\",\"name\":\"spawned-by-echo\"}}" \
  "http://localhost:$PORT/api/grain/$ECHO_ID/invoke" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['result']['instanceId'])")
[ -n "$SPAWNED" ] || { echo "FAIL: shelfSpawn returned no instance"; exit 1; }
OWNER=$(api "http://localhost:$PORT/api/instances" \
  | python3 -c "
import sys, json
a = json.load(sys.stdin)
m = [i for i in a if i['id'] == '$SPAWNED']
print(m[0]['owner_id'] if m else '')")
ME=$(api "http://localhost:$PORT/api/me" | python3 -c "import sys,json;print(json.load(sys.stdin)['id'])")
[ "$OWNER" = "$ME" ] || { echo "FAIL: spawned instance owned by '$OWNER', not alice '$ME'"; exit 1; }
SHELF=$(shelf_json)
echo "$SHELF" | python3 -c "
import sys, json
sh = json.load(sys.stdin)
assert any(e['refId'] == '$SPAWNED' for e in sh['entries'] if e['kind'] == 'grain'), 'spawned grain not on the shelf'
"
echo "PASS: grain spawned an app through the factory cap; instance owned by alice, on her shelf"

# --- 6. shares project onto the recipient's shelf; sever removes ------
LINK_JSON=$(api -X POST -H 'content-type: application/json' \
  --data '{"permissions":["view"],"tag":"shelf-test","maxUses":2,"allowSignup":true}' \
  "http://localhost:$PORT/api/instances/$CHAT_ID/share-link")
TOKEN=$(echo "$LINK_JSON" | python3 -c "import sys,json;print(json.load(sys.stdin)['token'])")
curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"bob\",\"displayName\":\"Bob\",\"password\":\"password456\"}" \
  "http://localhost:$PORT/signup" > /dev/null
BOB_SHELF=$(curl -sf -b "$BCOOK" "http://localhost:$PORT/api/shelf")
python3 - "$BOB_SHELF" "$CHAT_ID" <<'EOF'
import json, sys
sh, chat = json.loads(sys.argv[1]), sys.argv[2]
grains = [e["refId"] for e in sh["entries"] if e["kind"] == "grain"]
assert grains == [chat], f"bob's shelf should be exactly the shared chat, got {grains}"
EOF
echo "PASS: share-link signup lands the shared grain (only) on bob's shelf"

BOB_ID=$(curl -sf -b "$BCOOK" "http://localhost:$PORT/api/me" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['id'])")
BOB_CAP=$(api "http://localhost:$PORT/api/capabilities" | python3 -c "
import sys, json
caps = json.load(sys.stdin)
m = [c for c in caps if c.get('subject_id') == '$BOB_ID' and c.get('object_id') == '$CHAT_ID' and not c.get('revoked_at')]
print(m[0]['id'] if m else '')")
[ -n "$BOB_CAP" ] || { echo "FAIL: couldn't find bob's cap on the chat"; exit 1; }
api -X POST "http://localhost:$PORT/api/capabilities/$BOB_CAP/sever" > /dev/null
BOB_SHELF=$(curl -sf -b "$BCOOK" "http://localhost:$PORT/api/shelf")
echo "$BOB_SHELF" | python3 -c "
import sys, json
sh = json.load(sys.stdin)
grains = [e for e in sh['entries'] if e['kind'] == 'grain']
assert grains == [], f'severed share still on the shelf: {grains}'
"
SHELF=$(shelf_json)
echo "$SHELF" | python3 -c "
import sys, json
sh = json.load(sys.stdin)
assert any(e['refId'] == '$CHAT_ID' for e in sh['entries']), 'owner lost her own entry'
"
echo "PASS: sever removed the entry from bob's shelf; alice's untouched"

echo
echo "ALL PASS: shelf/factory e2e"
