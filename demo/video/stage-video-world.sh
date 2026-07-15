#!/usr/bin/env bash
# Stage the KEYLESS video world for recording docs/demo-video.md.
#
# Assumes scripts/demo-seed.sh has run (the family grains exist). Adds:
#   - a fresh basic-chat ("TARS") wired to a fresh llm-fake, so every
#     vignette turn is driven by $DARUDE_STATE_DIR/demo_script.json
#     through the REAL agent loop (tools, membrane, audit) — no API key
#   - all six family caps offered into it (same labels as the seed)
#   - @tars rebound to it (persona + avatar reach the chat header)
#   - a second scripted chat ("CASE") with a READ-ONLY mealie cap for
#     the Vignette II refusal scene
#
# Idempotent-ish: reuses instances it already created (by name).
# Prints the instance ids + writes demo/video/world.env for the
# recorder.

set -euo pipefail
cd "$(dirname "$0")/../.."
ROOT="$(pwd)"

PORT=${DARUDE_PORT:-7777}
BASE="http://${DARUDE_SHELL_HOST:-localhost:$PORT}"
DATA_DIR=${DARUDE_DATA_DIR:-$ROOT/data}
COOKIES=$ROOT/.demo-seed.parent.cookies
ADMIN_HANDLE=${ADMIN_HANDLE:-dev}
ADMIN_PASSWORD=${ADMIN_PASSWORD:-dev-password-1234}

api() { curl -sf -b "$COOKIES" "$@"; }
jq_py() { python3 -c "import sys,json;$1"; }
die() { echo "stage-video: FAIL: $*" >&2; exit 1; }
note() { echo "stage-video: $*"; }

rm -f "$COOKIES"
curl -sf -c "$COOKIES" -X POST -H 'content-type: application/json' \
  --data "{\"handle\":\"$ADMIN_HANDLE\",\"password\":\"$ADMIN_PASSWORD\"}" \
  "$BASE/login" >/dev/null || die "login"

pkg_for() {
  api "$BASE/api/apps" | jq_py "
a=json.load(sys.stdin)
m=[p['id'] for p in a if p.get('app_id')=='$1']
print(m[-1] if m else '')"
}
inst_by_name() {
  api "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
m=[i['id'] for i in a if i.get('name')=='$1']
print(m[0] if m else '')"
}
inst_by_app_name() { # app_id name
  api "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
m=[i['id'] for i in a if i.get('app_id')=='$1' and i.get('name')=='$2']
print(m[0] if m else '')"
}
wait_ready() {
  local id="$1" n="${2:-60}" i st
  for ((i=0; i<n; i++)); do
    st=$(api "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
m=[i['status'] for i in a if i['id']=='$id']
print(m[0] if m else 'gone')")
    [ "$st" = ready ] && return 0
    sleep 1
  done
  return 1
}
launch() { # pkg name extra_json
  api -X POST -H 'content-type: application/json' \
    --data "{\"name\":\"$2\"${3:+,$3}}" "$BASE/api/apps/$1/launch" \
    | jq_py "print(json.load(sys.stdin)['instanceId'])"
}
offer() { # target source label rights_json_or_empty
  local body="{\"target\":\"$1\",\"source\":\"$2\",\"label\":\"$3\"}"
  [ -n "${4:-}" ] && body="{\"target\":\"$1\",\"source\":\"$2\",\"label\":\"$3\",\"rights\":$4}"
  api -X POST -H 'content-type: application/json' --data "$body" \
    "$BASE/api/powerbox/offer" >/dev/null
}

# Fresh package rows so the chats serve the CURRENT basic-chat build
# (the catalog pins content at install — docs/grain-authoring.md §7).
api -X POST -H 'content-type: application/json' \
  --data '{"appDir":"platformd-rs/crates/apps/basic-chat","provision":false}' \
  "$BASE/api/apps" >/dev/null || true
api -X POST -H 'content-type: application/json' \
  --data '{"appDir":"platformd-rs/crates/apps/llm-fake","provision":false}' \
  "$BASE/api/apps" >/dev/null || true
CHAT_PKG=$(pkg_for basic-chat); FAKE_PKG=$(pkg_for llm-fake)
[ -n "$CHAT_PKG" ] && [ -n "$FAKE_PKG" ] || die "basic-chat/llm-fake not installed"

# --- TARS (video) -----------------------------------------------------
FAKE_TARS=$(inst_by_app_name llm-fake "fake-tars")
[ -n "$FAKE_TARS" ] || FAKE_TARS=$(launch "$FAKE_PKG" "fake-tars")
wait_ready "$FAKE_TARS" || die "fake-tars not ready"
VTARS=$(inst_by_app_name basic-chat "TARS")
[ -n "$VTARS" ] || VTARS=$(launch "$CHAT_PKG" "TARS" "\"requiresBindings\":{\"llm\":\"$FAKE_TARS\"}")
wait_ready "$VTARS" || die "video TARS not ready"
note "video TARS: $VTARS (llm-fake: $FAKE_TARS)"

# --- CASE (video) -----------------------------------------------------
FAKE_CASE=$(inst_by_app_name llm-fake "fake-case")
[ -n "$FAKE_CASE" ] || FAKE_CASE=$(launch "$FAKE_PKG" "fake-case")
wait_ready "$FAKE_CASE" || die "fake-case not ready"
VCASE=$(inst_by_app_name basic-chat "CASE")
[ -n "$VCASE" ] || VCASE=$(launch "$CHAT_PKG" "CASE" "\"requiresBindings\":{\"llm\":\"$FAKE_CASE\"}")
wait_ready "$VCASE" || die "video CASE not ready"
note "video CASE: $VCASE (llm-fake: $FAKE_CASE)"

# --- offers -----------------------------------------------------------
find_grain() { # app_id
  api "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
m=[i['id'] for i in a if i.get('app_id')=='$1' and i.get('status') in ('ready','starting','hibernated','stopped')]
print(m[0] if m else '')"
}
MEALIE=$(find_grain mealie); PP=$(find_grain photoprism); MEMOS=$(find_grain memos)
GRIST=$(find_grain grist); MF=$(find_grain miniflux); HD=$(find_grain hedgedoc)
# board is NOT offered directly: it reaches the chat through the
# @tars agent-share (rebind below), so board posts attribute to @tars.
for pair in "groceries:$MEALIE" "photos:$PP" "budget:$GRIST" "feeds:$MF" "trip:$HD"; do
  label="${pair%%:*}"; src="${pair#*:}"
  [ -n "$src" ] || { note "WARN: no grain for $label"; continue; }
  offer "$VTARS" "$src" "$label" "" && note "offered $label -> video TARS" \
    || note "offered $label (already there?)"
done
[ -n "$MEALIE" ] && { offer "$VCASE" "$MEALIE" groceries '["read"]' \
  && note "offered READ-ONLY groceries -> video CASE" || true; }

# --- @tars persona on the video chat ----------------------------------
TARS_SA=$(api "$BASE/api/service-accounts" | jq_py "
d=json.load(sys.stdin)
arr=d if isinstance(d,list) else d.get('serviceAccounts',d.get('agents',[]))
m=[a['id'] for a in arr if a.get('handle')=='tars']
print(m[0] if m else '')" || true)
if [ -n "$TARS_SA" ]; then
  api -X POST "$BASE/api/service-accounts/$TARS_SA/unbind" >/dev/null 2>&1 || true
  api -X POST -H 'content-type: application/json' \
    --data "{\"instanceId\":\"$VTARS\"}" \
    "$BASE/api/service-accounts/$TARS_SA/bind" >/dev/null \
    && note "@tars now embodied by the video chat" \
    || note "WARN: could not rebind @tars"
  if [ -f demo/video/tars-avatar.png ]; then
    curl -sf -b "$COOKIES" -X PUT -H 'content-type: image/png' \
      --data-binary @demo/video/tars-avatar.png \
      "$BASE/api/service-accounts/$TARS_SA/avatar" >/dev/null \
      && note "@tars avatar set" || note "WARN: avatar upload failed"
  fi
else
  note "WARN: no @tars service account found"
fi

# --- demo scripts into the fakes' state dirs ---------------------------
for f in tars case; do
  src="demo/video/demo-script-$f.json"
  id_var="FAKE_TARS"; [ "$f" = case ] && id_var="FAKE_CASE"
  id="${!id_var}"
  if [ -f "$src" ]; then
    mkdir -p "$DATA_DIR/instances/$id/state"
    cp "$src" "$DATA_DIR/instances/$id/state/demo_script.json"
    note "installed $src -> $f fake"
  fi
done

cat > demo/video/world.env <<EOF
VTARS=$VTARS
VCASE=$VCASE
FAKE_TARS=$FAKE_TARS
FAKE_CASE=$FAKE_CASE
MEALIE=$MEALIE
PP=$PP
MEMOS=$MEMOS
GRIST=$GRIST
MF=$MF
HD=$HD
BASE=$BASE
EOF
note "wrote demo/video/world.env"
