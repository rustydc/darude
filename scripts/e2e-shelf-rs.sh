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

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

e2e_reset "$COOKIES" "$BCOOK"
start_platformd
e2e_setup_admin "$COOKIES"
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

e2e_wait_ready 3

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
# 5a. A hidden package (llm-fake is a test grain) projects no
# factory entry, so a grain can't reach it through the shelf at all.
# (Boot-time requires are GONE: a bindings-less launch of a package
# with unbound interface requires now SUCCEEDS — every slot is wired
# at runtime through the powerbox; the slot e2e covers that story.)
FAKE_PKG=$(find_package "$COOKIES" "$PORT" llm-fake)
REFUSED=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data "{\"interface\":\"cap_echo.v1\",\"method\":\"shelfSpawn\",\"params\":{\"appId\":\"$FAKE_PKG\",\"name\":\"nope\"}}" \
  "http://localhost:$PORT/api/grain/$ECHO_ID/invoke")
echo "$REFUSED" | grep -q "no factory entry" \
  || { echo "FAIL: hidden package reachable through the shelf: $REFUSED"; exit 1; }
BASIC_PKG=$(find_package "$COOKIES" "$PORT" basic-chat)
UNBOUND=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{}' "http://localhost:$PORT/api/apps/$BASIC_PKG/launch")
echo "$UNBOUND" | grep -q '"ok":true' \
  || { echo "FAIL: unbound launch should succeed (runtime wiring): $UNBOUND"; exit 1; }
echo "PASS: hidden factories unreachable from grains; unbound launch is runtime-wired"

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

# --- 8. named shelf shared WITH A GRAIN (the agent leg) ---------------
# Alice curates a named shelf, puts cap-echo on it, and shares the
# shelf with her CHAT grain: the shelves.v1 grant lands in the chat's
# Self.held() stash, lowers into the model's tool list (handle from the
# shelf name), and list() through the lowered tool projects the item.
# Revoking the share removes the tool again — the stash is a live
# projection of held authority.
NSHELF=$(api -X POST -H 'content-type: application/json' \
  --data '{"name":"toolbox"}' "http://localhost:$PORT/api/shelves" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['id'])")
[ -n "$NSHELF" ] || { echo "FAIL: create named shelf"; exit 1; }
api -X POST -H 'content-type: application/json' \
  --data "{\"instanceId\":\"$ECHO_ID\",\"label\":\"echo tool\"}" \
  "http://localhost:$PORT/api/shelves/$NSHELF/items" > /dev/null
SHARE_CAP=$(api -X POST -H 'content-type: application/json' \
  --data "{\"instanceId\":\"$CHAT_ID\",\"rights\":[\"view\"]}" \
  "http://localhost:$PORT/api/shelves/$NSHELF/share" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['capabilityId'])")
[ -n "$SHARE_CAP" ] || { echo "FAIL: share shelf with the chat grain"; exit 1; }

# The chat's Self.watch fires on the grant; its stash re-syncs and the
# toolbox tool appears in /api/tools.
GOT=0
for _ in $(seq 1 30); do
  TOOLS=$(api "http://localhost:$PORT/app/$CHAT_ID/api/tools" || true)
  if echo "$TOOLS" | grep -q "toolbox"; then GOT=1; break; fi
  sleep 1
done
[ "$GOT" = "1" ] || { echo "FAIL: shelf tool never reached the chat's stash: $TOOLS"; tail -30 "$LOG"; exit 1; }
echo "PASS: shelf share landed in the agent's tool list (pull via Self)"
echo "chat tools: $TOOLS"

# Drive a fake-agent turn that CALLS the lowered tool: toolbox_list
# projects the shelf's items — the item label rides back in the reply.
# (expand first: with many tools the loop parks defs behind expand();
# when eager, the expand call reports idempotently and list still runs.)
REPLY=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"content":"walk the shelf\n!tool expand {\"handle\":\"toolbox\"}\n!tool toolbox_list {}"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "$REPLY" | grep -q "echo tool" \
  || { echo "FAIL: toolbox_list did not project the item; got $REPLY"; tail -30 "$LOG"; exit 1; }
echo "PASS: the model listed the shelf through the lowered tool (item label came back)"

# A view-only share must refuse mutation through the same tool.
REPLY=$(curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"content":"try removing\n!tool toolbox_remove {\"entryId\":\"nope\"}"}' \
  "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send")
echo "$REPLY" | grep -qi "edit" \
  || { echo "FAIL: view-only share should refuse remove; got $REPLY"; exit 1; }
echo "PASS: a view-only shelf share refuses mutation from the agent"

# Revoke the share: the tool disappears from the stash projection.
api -X DELETE "http://localhost:$PORT/api/shelves/$NSHELF/shares/$SHARE_CAP" > /dev/null
GONE=0
for _ in $(seq 1 30); do
  TOOLS=$(api "http://localhost:$PORT/app/$CHAT_ID/api/tools" || true)
  if ! echo "$TOOLS" | grep -q "toolbox"; then GONE=1; break; fi
  sleep 1
done
[ "$GONE" = "1" ] || { echo "FAIL: revoked shelf share still in the tool list: $TOOLS"; exit 1; }
echo "PASS: revoking the shelf share removed the agent's tool"

echo
echo "ALL PASS: shelf/factory e2e"
