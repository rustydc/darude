#!/usr/bin/env bash
# Reset the demo world to a pristine take: run between recording
# attempts. Assumes stage-video-world.sh has run (world.env exists).
#
#   - trip doc emptied (via a hidden scripted turn, so it rides the
#     same real bridge path)
#   - video TARS + CASE conversations wiped (fresh chat.db)
#   - grocery list back to the six seed items (two checked)
#   - board back to the four seed notes (tars posts removed)
#   - Lake Weekend album emptied (the scripted turn refills it)
set -euo pipefail
cd "$(dirname "$0")/../.."
. demo/video/world.env
J=.demo-seed.parent.cookies
DATA_DIR=${DARUDE_DATA_DIR:-$PWD/data}
api() { curl -sf -b "$J" "$@"; }
note() { echo "reset-take: $*"; }

# 1. trip doc → empty (hidden turn in demo-script-tars.json)
api -X POST --max-time 60 -H 'content-type: application/json' \
  --data '{"content":"housekeeping reset trip doc"}' \
  "$BASE/app/$VTARS/api/conversations/c1/send" >/dev/null 2>&1 || true
note "trip doc cleared"

# 2. wipe both chats' state (conversations, stash labels persist via
#    broker replay, so tools come back on wake)
for id in "$VTARS" "$VCASE"; do
  api -X POST "$BASE/api/instances/$id/stop" >/dev/null || true
done
sleep 4
rm -f "$DATA_DIR/instances/$VTARS/state/chat.db" \
      "$DATA_DIR/instances/$VCASE/state/chat.db"
for id in "$VTARS" "$VCASE"; do
  api -X POST "$BASE/api/instances/$id/restart" >/dev/null || true
done
# Recording must not race the offer replay: wait until the toolbox is
# fully repopulated (6 caps for TARS, 4 for CASE).
for pair in "$VTARS:6" "$VCASE:1"; do
  id="${pair%%:*}"; want="${pair#*:}"
  for i in $(seq 1 60); do
    n=$(curl -s --max-time 10 -b "$J" "$BASE/app/$id/api/tools" \
      | python3 -c "import sys,json;print(len(json.load(sys.stdin).get('caps',[])))" 2>/dev/null || echo 0)
    [ "${n:-0}" -ge "$want" ] && break
    sleep 2
  done
  echo "reset-take: $id stash: $n caps"
done
note "chat transcripts wiped"

# 3. grocery list → seed state
python3 - "$J" "$BASE/app/$MEALIE" <<'PYEOF'
import json, subprocess, sys, time
jar, base = sys.argv[1], sys.argv[2]
def req(m, p, b=None):
    cmd = ["curl", "-s", "--max-time", "180", "-b", jar, "-X", m,
           "-H", "content-type: application/json", f"{base}{p}"]
    if b is not None: cmd[-1:-1] = ["--data", json.dumps(b)]
    out = subprocess.run(cmd, capture_output=True, text=True).stdout
    return json.loads(out) if out.strip() else None
# First touch may be a hibernation wake — retry until the grain answers.
lists = None
for _ in range(6):
    lists = req("GET", "/api/households/shopping/lists")
    if isinstance(lists, dict) and "items" in lists:
        break
    time.sleep(10)
if not (isinstance(lists, dict) and "items" in lists):
    raise SystemExit(f"mealie not answering: {str(lists)[:120]}")
lid = [l["id"] for l in lists["items"] if l["name"] == "Groceries"][0]
full = req("GET", f"/api/households/shopping/lists/{lid}")
for it in full.get("listItems", []):
    req("DELETE", f"/api/households/shopping/items/{it['id']}")
for note_text, checked in [("milk", False), ("bananas", False), ("coffee beans", True),
                           ("paper towels", False), ("greek yogurt", True), ("olive oil", False)]:
    item = req("POST", "/api/households/shopping/items",
               {"shoppingListId": lid, "note": note_text, "isFood": False, "quantity": 1})
    if checked:
        entry = item["createdItems"][0]
        req("PUT", f"/api/households/shopping/items/{entry['id']}", {**entry, "checked": True})
print("reset-take: grocery list reseeded")
PYEOF

# 4. board → remove tars posts (keep the four family seed notes)
python3 - "$J" "$BASE/app/$MEMOS" <<'PYEOF'
import json, subprocess, sys
jar, base = sys.argv[1], sys.argv[2]
def req(m, p):
    out = subprocess.run(["curl", "-s", "-b", jar, "-X", m, f"{base}{p}"],
                         capture_output=True, text=True).stdout
    return json.loads(out) if out.strip() else None
memos = req("GET", "/api/v1/memos?pageSize=50").get("memos", [])
n = 0
for m in memos:
    if m.get("creator", "").endswith("/tars"):
        req("DELETE", f"/api/v1/{m['name']}")
        n += 1
print(f"reset-take: removed {n} tars board posts")
PYEOF

# 5. album → empty (photo uids baked in the demo script refill it)
UIDS=$(python3 -c "
import json
d=json.load(open('demo/video/demo-script-tars.json'))
for t in d['turns']:
    for s in t['steps']:
        if s['tool']=='photos_addToAlbum' and len(s['args'].get('photoUids',[]))>1:
            print(json.dumps(s['args'])); break
")
ALBUM=$(echo "$UIDS" | python3 -c "import sys,json;print(json.load(sys.stdin)['albumUid'])")
PHOTOS=$(echo "$UIDS" | python3 -c "import sys,json;print(json.dumps({'photos':json.load(sys.stdin)['photoUids']}))")
curl -s -b "$J" -X DELETE -H 'content-type: application/json' \
  --data "$PHOTOS" "$BASE/app/$PP/api/v1/albums/$ALBUM/photos" >/dev/null || true
note "album emptied"

note "take is pristine"
