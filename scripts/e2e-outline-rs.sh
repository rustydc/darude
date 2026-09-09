#!/usr/bin/env bash
# Outline (team wiki with a bundled PostgreSQL) as an image grain against
# Rust platformd.
#
# What this covers that the other e2es don't:
#   - a grain that bundles its own database server: initdb + Outline's
#     migration chain on first boot (or a sealed template clone), with
#     readiness taken from outline-bridge's registerGrain — launched LAST
#     by start.sh, so "ready" means "fully provisioned",
#   - trusted-header auth with NO login page: alice's first navigation
#     rides the auto-login redirect (/auth/proxy, the injected catch-all
#     branch + the proxy plugin) and lands on the app with a 200,
#   - outline.v1 through the shell console — the same caretakered, audited
#     path an agent's tool call takes: listCollections, createDocument,
#     getDocument, search, changesSince, each as the principal the plugin
#     provisioned,
#   - the rights gate: a view-only share yields bob a cap whose
#     createDocument is refused in the bridge before any REST call, while
#     his reads work.
#
# Needs apps/outline/img.tar (apps/outline/fetch.sh — a full yarn build of
# Outline plus a bundled Postgres). Self-skips when it isn't built;
# DARUDE_E2E_REQUIRE_OUTLINE=1 (CI's e2e-apps leg, which stages the image)
# turns the skip into a failure.

set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

if [ ! -f apps/outline/img.tar ]; then
  if [ "${DARUDE_E2E_REQUIRE_OUTLINE:-0}" = "1" ]; then
    echo "FAIL: apps/outline/img.tar not built and DARUDE_E2E_REQUIRE_OUTLINE=1"
    exit 1
  fi
  echo "SKIP: apps/outline/img.tar not built (run apps/outline/fetch.sh)"
  exit 0
fi

# Image grains run under runsc or crun; default to the gVisor tier (the
# path CI proves), override DARUDE_DEFAULT_ISOLATION for crun.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-outline}
PORT=${DARUDE_PORT:-7815}
LOG=${LOG:-/tmp/darude-rs-outline.log}
COOKIES=/tmp/darude-rs-outline.cookies
BCOOK=/tmp/darude-rs-outline-bob.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}
# Cold boot = initdb + 291 migrations + Outline's server start, under
# gVisor; a sealed template clone is far quicker. Budget for the cold case.
READY_SECS=${DARUDE_E2E_OUTLINE_READY_SECS:-900}

e2e_reset "$COOKIES" "$BCOOK"
start_platformd
e2e_setup_admin "$COOKIES"

# --- install by appDir: the in-workspace install path --------------
APP_RESP=$(api -X POST -H 'content-type: application/json' \
  --data '{"appDir":"apps/outline"}' "http://localhost:$PORT/api/apps")
OUT_ID=$(echo "$APP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
OUT_URL=$(echo "$APP_RESP" | python3 -c "import sys,json;print(json.load(sys.stdin).get('routeUrl',''))")
[ -n "$OUT_ID" ] || { echo "FAIL: no instance id; $APP_RESP"; exit 1; }
[ -n "$OUT_URL" ] || { echo "FAIL: no routeUrl; $APP_RESP"; exit 1; }
echo "PASS: outline installed and provisioned at $OUT_URL"

STATUS=unknown
for i in $(seq 1 "$READY_SECS"); do
  STATUS=$(api "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['status'] for i in a if i['id']=='$OUT_ID'][0])" 2>/dev/null || echo unknown)
  [ "$STATUS" = "ready" ] && break
  case "$STATUS" in failed|stopped|exited) echo "FAIL: outline reached status=$STATUS"; tail -80 "$LOG"; exit 1 ;; esac
  [ $((i % 30)) = 0 ] && echo "  ... outline status=$STATUS after ${i}s"
  sleep 1
done
[ "$STATUS" = "ready" ] || { echo "FAIL: outline not ready after ${READY_SECS}s (status=$STATUS)"; tail -80 "$LOG"; exit 1; }
echo "PASS: bundled-Postgres grain reached ready (outline-bridge registered outline.v1)"

# The launcher must have taken the image path: no host /usr, its own node
# and Postgres.
BUNDLE="$DATA_DIR/instances/$OUT_ID/run/oci-bundle/config.json"
if [ -f "$BUNDLE" ]; then
  python3 - "$BUNDLE" <<'PYEOF' || { echo "FAIL: outline bundle is not a self-contained image"; exit 1; }
import json, sys
c = json.load(open(sys.argv[1]))
dests = {m["destination"] for m in c["mounts"]}
assert "/usr" not in dests, "host /usr bound — outline bundles its own node + postgres"
assert "/darude/workspace" not in dests, "workspace bound into an image grain"
PYEOF
  echo "PASS: outline runs from its own image rootfs (bundled node + Postgres, no host /usr)"
fi

# --- trusted-header auth, no login page ------------------------------
# alice's first navigation: shell handoff -> grain -> (no accessToken
# cookie, X-Darude-Username present) -> /auth/proxy mints the session ->
# back to the app. follow_handoff walks the whole chain by hand and the
# jar picks up Outline's accessToken along the way.
read -r CODE FINAL <<<"$(follow_handoff "$COOKIES" "$OUT_URL")"
[ "$CODE" = "200" ] || { echo "FAIL: alice's first navigation ended $CODE at $FINAL"; tail -40 "$LOG"; exit 1; }
# Now signed in: the app page itself, no redirect.
CODE=$(curl -s -o /tmp/darude-outline-page.html -w '%{http_code}' -b "$COOKIES" "$OUT_URL")
[ "$CODE" = "200" ] || { echo "FAIL: outline page returned $CODE once signed in"; tail -40 "$LOG"; exit 1; }
grep -qi 'outline' /tmp/darude-outline-page.html \
  || { echo "FAIL: response body doesn't look like Outline's app page"; exit 1; }
rm -f /tmp/darude-outline-page.html
echo "PASS: identity headers auto-log alice in (autologin redirect + proxy plugin), no login page"

# --- outline.v1 through the console (the agent's path) ---------------
invoke() { # <jar> <method> <params-json>
  curl -s -b "$1" -X POST -H 'content-type: application/json' \
    --data "{\"interface\":\"outline.v1\",\"method\":\"$2\",\"params\":$3}" \
    "http://localhost:$PORT/api/grain/$OUT_ID/invoke"
}

COLS=$(invoke "$COOKIES" listCollections '{}')
COL_ID=$(echo "$COLS" | python3 -c "import sys,json;r=json.load(sys.stdin);c=r['result']['collections'];print(c[0]['id'] if c else '')" 2>/dev/null || true)
[ -n "$COL_ID" ] || { echo "FAIL: listCollections gave no collection (the provisioned team's welcome collection is expected): $COLS"; tail -40 "$LOG"; exit 1; }
echo "PASS: listCollections as alice ($COL_ID)"

NEEDLE="zebra-quokka-e2e-$$"
CREATED=$(invoke "$COOKIES" createDocument \
  "{\"req\":{\"collectionId\":\"$COL_ID\",\"title\":\"E2E note\",\"text\":\"# Hello\\n\\n$NEEDLE\",\"publish\":true}}")
DOC_ID=$(echo "$CREATED" | python3 -c "import sys,json;print(json.load(sys.stdin)['result']['doc']['id'])" 2>/dev/null || true)
[ -n "$DOC_ID" ] || { echo "FAIL: createDocument: $CREATED"; tail -40 "$LOG"; exit 1; }
echo "PASS: createDocument as alice ($DOC_ID)"

GOT=$(invoke "$COOKIES" getDocument "{\"id\":\"$DOC_ID\"}")
echo "$GOT" | python3 -c "
import sys, json
d = json.load(sys.stdin)['result']['doc']
assert d['id'] == '$DOC_ID', d
assert '$NEEDLE' in d['text'], d['text']
assert d['collectionId'] == '$COL_ID', d
assert d['updatedAt'] > 0, d
" || { echo "FAIL: getDocument: $GOT"; exit 1; }
echo "PASS: getDocument round-trips the body, collection and timestamp"

# Search indexes synchronously (a tsvector trigger), but give it a moment.
HIT=0
for _ in $(seq 1 10); do
  FOUND=$(invoke "$COOKIES" search "{\"req\":{\"query\":\"$NEEDLE\"}}")
  if echo "$FOUND" | python3 -c "
import sys, json
rs = json.load(sys.stdin)['result']['resp']['results']
sys.exit(0 if any(r['documentId'] == '$DOC_ID' for r in rs) else 1)
" 2>/dev/null; then HIT=1; break; fi
  sleep 1
done
[ "$HIT" = 1 ] || { echo "FAIL: search never found the new document: $FOUND"; exit 1; }
echo "PASS: search finds the new document"

# The change feed (events.list, cursor-paged) sees the creation.
SEEN=0
for _ in $(seq 1 10); do
  CH=$(invoke "$COOKIES" changesSince '{"req":{"sinceMillis":0}}')
  if echo "$CH" | python3 -c "
import sys, json
r = json.load(sys.stdin)['result']['resp']
cs = [c for c in r['changes'] if c['documentId'] == '$DOC_ID']
assert cs, 'no change for the new document'
assert any(str(c['kind']).lower().startswith('creat') for c in cs), cs
assert r['nextCursor'] > 0, r
" 2>/dev/null; then SEEN=1; break; fi
  sleep 1
done
[ "$SEEN" = 1 ] || { echo "FAIL: changesSince never reported the creation: $CH"; exit 1; }
echo "PASS: changesSince reports the creation with an advancing cursor"

# --- the rights gate: a view-only share is read-only at the cap -------
curl -sf -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","displayName":"Bob","password":"password456"}' \
  "http://localhost:$PORT/api/users" > /dev/null
curl -sf -c "$BCOOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","password":"password456"}' \
  "http://localhost:$PORT/login" > /dev/null
curl -sf -b "$COOKIES" -X POST -H 'content-type: application/json' \
  --data '{"handle":"bob","permissions":["view"]}' \
  "http://localhost:$PORT/api/instances/$OUT_ID/share" > /dev/null
echo "PASS: bob created and given a view-only share"

# bob's session provisions bob as his own Outline user (Viewer) and reads.
BGOT=$(invoke "$BCOOK" getDocument "{\"id\":\"$DOC_ID\"}")
echo "$BGOT" | python3 -c "
import sys, json
d = json.load(sys.stdin)['result']['doc']
assert '$NEEDLE' in d['text'], d
" || { echo "FAIL: bob's view-only cap could not read: $BGOT"; tail -40 "$LOG"; exit 1; }
echo "PASS: bob reads through his view-only cap (provisioned as his own Outline user)"

DENIED=$(invoke "$BCOOK" createDocument \
  "{\"req\":{\"collectionId\":\"$COL_ID\",\"title\":\"sneak\",\"text\":\"nope\",\"publish\":true}}")
echo "$DENIED" | grep -q 'read-only' \
  || { echo "FAIL: bob's view-only cap should refuse createDocument: $DENIED"; exit 1; }
echo "PASS: view-only cap refuses createDocument in the bridge (no write right)"

# The capnp surface came up on the same session as the web UI.
loggrep() { sed -r 's/\x1b\[[0-9;]*m//g' "$LOG" | grep -E "$1" >/dev/null; }
loggrep '(session opened|platform channel opened).*outline\.v1' \
  || { echo "FAIL: outline-bridge never provided outline.v1"; tail -30 "$LOG"; exit 1; }
echo "PASS: outline-bridge provides outline.v1 alongside the web UI"

kill -TERM $PLATFORMD_PID
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — Rust platformd: Outline (bundled-Postgres image grain) works end-to-end."
