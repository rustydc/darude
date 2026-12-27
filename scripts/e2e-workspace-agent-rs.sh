#!/usr/bin/env bash
# Workspace-agent e2e — the agent-coding story, end to end:
#
#   an agent principal (@coder) is embodied in a workspace grain; sharing
#   a forgejo grain to @coder delivers the forgejo.v1 cap into the
#   workspace's `repos` slot, where it becomes a credential-free git
#   remote. Code pushed from inside the sandbox rides the cap — the only
#   authority (and identity) in the container — and severing the share
#   cuts it off. On top of that, viaAgent delegation: @coder's owner
#   delegates a READ-ONLY subset of @coder's authority to a second agent
#   (@reviewer, embodied in its own workspace), chained UNDER @coder's
#   cap — clone works, push is refused, severing the reviewer leaves the
#   coder intact, and severing the coder transitively kills the reviewer.
#
# Asserts (stage 1 — the coder):
#   1. forgejo + workspace grains launch under the gVisor tier
#   2. bind @coder to the workspace (a `many:`-slot grain is bindable)
#   3. share forgejo → @coder [read,write] auto-delivers into `repos`
#      (broker row: logical=repos, offerer=coder, chained under the share)
#   4. the repo is pre-cloned; git push from inside the workspace lands
#   5. the pushed file is readable back through forgejo.v1 (console)
#   6. the push is in the audit log as a gitRpc call on the delivered cap
#
# Asserts (stage 2 — the reviewer, attenuated delegation):
#   7. share viaAgent=@coder → @reviewer [read] chains UNDER @coder's cap
#   8. exceeding the delegator's rights (owner) is refused
#   9. the delivered cap carries rights ["read"] (attenuated, not full)
#  10. reviewer clone/log works; reviewer push is REFUSED (read-only cap)
#  11. severing the reviewer's share kills the reviewer, not the coder
#  12. severing @coder's share transitively kills the re-delegated
#      reviewer too — both workspaces lose the remote on one sever
#
# Self-skips (exit 0) when runsc can't run here or the forgejo/workspace
# image artifacts aren't staged (apps/forgejo/fetch.sh, apps/workspace/
# build.sh), so it's safe in the main e2e chain. On the CI gate the
# images ARE staged (the e2e-apps job), so DARUDE_E2E_REQUIRE_WORKSPACE_AGENT=1
# turns every skip into a failure — this script ran for 0 seconds and
# reported green on every hosted run before that.

set -euo pipefail
cd "$(dirname "$0")/.."

REQUIRE=${DARUDE_E2E_REQUIRE_WORKSPACE_AGENT:-0}
skip() {
  echo "SKIP: $*"
  if [ "$REQUIRE" = "1" ]; then
    echo "FAIL: DARUDE_E2E_REQUIRE_WORKSPACE_AGENT=1 — this e2e must run here, not skip"
    exit 1
  fi
  exit 0
}

RUNSC=${DARUDE_RUNSC:-$(command -v runsc || true)}
if [ -z "$RUNSC" ] || [ ! -x "$RUNSC" ]; then
  skip "runsc not installed (set \$DARUDE_RUNSC or run scripts/setup-ubuntu.sh)"
fi
PLATFORM=${DARUDE_RUNSC_PLATFORM:-systrap}
IGNORE_CGROUPS=${DARUDE_RUNSC_IGNORE_CGROUPS:-1}
IGNORE_FLAG=""; [ "$IGNORE_CGROUPS" = "1" ] && IGNORE_FLAG="--ignore-cgroups"
# Mirror the supervisor: a non-root platformd runs runsc --rootless, so a
# non-root probe must too (see e2e-gvisor-rs.sh for the history).
ROOTLESS_FLAG=""; [ "$(id -u)" != "0" ] && ROOTLESS_FLAG="--rootless"
if ! "$RUNSC" --platform="$PLATFORM" $IGNORE_FLAG $ROOTLESS_FLAG --network=none "do" true >/dev/null 2>&1; then
  skip "runsc present but can't execute here (platform=$PLATFORM, uid=$(id -u))"
fi
for f in apps/forgejo/img.tar apps/workspace/img.tar; do
  [ -s "$f" ] || skip "$f not staged (run the app's fetch.sh/build.sh)"
done
[ -d apps/forgejo/template ] || skip "apps/forgejo/template not sealed (run fetch.sh with platformd built)"

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-rs-wsagent}
PORT=${DARUDE_PORT:-7813}
LOG=${LOG:-/tmp/darude-rs-wsagent.log}
COOK=$(mktemp)
BIN=${BIN:-platformd-rs/target/release/platformd}
DB="$DATA_DIR/control.sqlite"

e2e_rm_data_dir "$DATA_DIR"
pkill -9 -f "$BIN" 2>/dev/null || true
sleep 1

DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
DARUDE_WORKSPACE="$(pwd)" \
DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}" \
DARUDE_RUNSC_IGNORE_CGROUPS="$IGNORE_CGROUPS" \
  "$BIN" > "$LOG" 2>&1 &
PID=$!
trap "kill $PID 2>/dev/null || true; rm -f $COOK" EXIT

for _ in $(seq 1 20); do
  sleep 1
  curl -sf "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break
done
TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/setup?token=//')
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }
curl -sf -c "$COOK" -X POST -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"password123\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: platformd up (gVisor default), admin alice created"

# --- helpers --------------------------------------------------------------

# One-row sqlite query; extra args bind ?N placeholders. Prints col0 ('' if
# no row).
sq() {
  python3 - "$DB" "$@" <<'EOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
row = c.execute(sys.argv[2], sys.argv[3:]).fetchone()
print("" if row is None or row[0] is None else row[0])
EOF
}

# Install an app dir; echoes "<primary-instance-id>". POST /api/apps both
# installs and provisions.
install_app() {
  local dir="$1" grain="${2:-}"
  local resp
  resp=$(curl -sf -b "$COOK" -X POST -H 'content-type: application/json' \
    --data "{\"appDir\":\"$dir\"}" "http://localhost:$PORT/api/apps")
  python3 - "$grain" <<EOF
import json, sys
d = json.loads('''$resp''')
grain = sys.argv[1]
if grain:
    for i in d.get("instances", []):
        if i.get("grainId") == grain:
            print(i["instanceId"]); sys.exit()
print(d["instanceId"])
EOF
}

wait_ready() { # <count> [timeout]
  local want="$1" t="${2:-120}" n=0
  for _ in $(seq 1 "$t"); do
    sleep 1
    n=$(curl -s -b "$COOK" "http://localhost:$PORT/api/instances" \
      | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))" 2>/dev/null || echo 0)
    [ "$n" -ge "$want" ] && return 0
  done
  echo "FAIL: only $n/$want instances ready" >&2
  tail -80 "$LOG" >&2
  return 1
}

# Invoke a grain method through the shell console (the same caretakered,
# audited path the Console tab uses).
console_invoke() { # <grain> <interface> <method> <params-json>
  local grain="$1" iface="$2" method="$3" params="$4"
  curl -s -b "$COOK" -X POST -H 'content-type: application/json' \
    --data "{\"interface\":\"$iface\",\"method\":\"$method\",\"params\":$params}" \
    "http://localhost:$PORT/api/grain/$grain/invoke"
}

# Invoke a method on a capability RETURNED by a prior console call — its
# cap-stash:// ref, driven straight through the console via `capRef` (no
# grain/interface needed; the cap knows its own). This exercises the
# returned-cap-as-call-target path.
cap_invoke() { # <cap-ref> <method> <params-json>
  local ref="$1" method="$2" params="$3"
  curl -s -b "$COOK" -X POST -H 'content-type: application/json' \
    --data "{\"capRef\":\"$ref\",\"method\":\"$method\",\"params\":$params}" \
    "http://localhost:$PORT/api/grain/_/invoke"
}

# Run a shell command inside a workspace grain via workspace.v1: launch()
# returns a Process cap, then we drive THAT returned cap directly —
# polling Process.info() through capRef until it exits. Echoes the exit
# code; 124 = poll timeout, 125 = launch refused. (Output still tees to
# the grain's stdout /proc/1/fd/1 so failures show in the platformd log.)
ws_run() { # <workspace-grain-id> <command> [timeout-s]
  local grain="$1" cmd="$2" t="${3:-90}"
  local params resp ref code
  params=$(python3 -c "import json,sys;print(json.dumps({'req':{'argv':['bash','-lc','( '+sys.argv[1]+' ) >/proc/1/fd/1 2>&1'],'pty':False}}))" "$cmd")
  resp=$(console_invoke "$grain" workspace.v1 launch "$params")
  ref=$(echo "$resp" | python3 -c "import sys,json
d=json.load(sys.stdin)
print(d.get('result',{}).get('process','') if d.get('ok') else '')" 2>/dev/null)
  [ -n "$ref" ] || { echo "ws_run launch failed: $resp" >&2; echo 125; return 0; }
  for _ in $(seq 1 "$t"); do
    sleep 1
    code=$(cap_invoke "$ref" info '{}' | python3 -c "
import json, sys
try:
    d = json.load(sys.stdin)
    if not d.get('ok'): print('ERR'); sys.exit()
    info = d['result']['info']
    print('RUNNING' if info.get('running') else info.get('exitCode'))
except Exception:
    print('ERR')
" 2>/dev/null || echo ERR)
    case "$code" in RUNNING|ERR) continue ;; *) echo "$code"; return 0 ;; esac
  done
  echo 124
}

# --- stage 1: the coder ---------------------------------------------------

FORGE_ID=$(install_app apps/forgejo)
[ -n "$FORGE_ID" ] || { echo "FAIL: forgejo install"; exit 1; }
WS1_ID=$(install_app apps/workspace)
[ -n "$WS1_ID" ] || { echo "FAIL: workspace install"; exit 1; }
wait_ready 2 180   # forgejo + workspace
echo "PASS: forgejo ($FORGE_ID) + workspace ($WS1_ID) ready under gVisor"

CODER_ID=$(curl -sf -b "$COOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"coder","displayName":"Coder"}' \
  "http://localhost:$PORT/api/service-accounts" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['serviceAccount']['id'])")
[ -n "$CODER_ID" ] || { echo "FAIL: create @coder"; exit 1; }
echo "PASS: agent principal @coder created ($CODER_ID)"

BIND=$(curl -s -b "$COOK" -X POST -H 'content-type: application/json' \
  --data "{\"instanceId\":\"$WS1_ID\"}" \
  "http://localhost:$PORT/api/service-accounts/$CODER_ID/bind")
echo "$BIND" | grep -q '"ok":true' || { echo "FAIL: bind coder→workspace: $BIND"; exit 1; }
echo "PASS: @coder embodied in the workspace (a many:-slot grain is bindable)"

SHARE=$(curl -s -b "$COOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"coder","permissions":["read","write"],"displayTag":"agent"}' \
  "http://localhost:$PORT/api/instances/$FORGE_ID/share")
CODER_CAP=$(echo "$SHARE" | python3 -c "import sys,json;print(json.load(sys.stdin)['capabilityId'])")
DELIVERED=$(echo "$SHARE" | python3 -c "import sys,json;print(json.load(sys.stdin)['delivered'])")
[ "$DELIVERED" = "1" ] || { echo "FAIL: share not delivered: $SHARE"; exit 1; }
echo "PASS: forgejo shared to @coder [read,write]; delivered to its workspace"

# The delivery is a broker row: the workspace's `repos` slot, offered by
# the agent, chained under the share (sever the share → the slot dies).
WS1_SLOT_CAP=$(sq "SELECT id FROM capabilities WHERE subject_id=?1 AND object_id=?2 AND logical='repos' AND revoked_at IS NULL" "$WS1_ID" "$FORGE_ID")
[ -n "$WS1_SLOT_CAP" ] || { echo "FAIL: no repos-slot cap row"; exit 1; }
OFFERER=$(sq "SELECT offerer_username FROM capabilities WHERE id=?1" "$WS1_SLOT_CAP")
PARENT=$(sq "SELECT parent_id FROM capabilities WHERE id=?1" "$WS1_SLOT_CAP")
[ "$OFFERER" = "coder" ] || { echo "FAIL: slot offerer=$OFFERER, want coder"; exit 1; }
[ "$PARENT" = "$CODER_CAP" ] || { echo "FAIL: slot parent=$PARENT, want $CODER_CAP"; exit 1; }
echo "PASS: repos slot bound (cap $WS1_SLOT_CAP, offerer=@coder, chained under the share)"

# Pre-clone happens off the handshake; wait until the tree exists.
CODE=1
for _ in $(seq 1 12); do
  CODE=$(ws_run "$WS1_ID" 'cd ~/repos/*/ && git rev-parse --is-inside-work-tree' 30)
  [ "$CODE" = "0" ] && break
  sleep 3
done
[ "$CODE" = "0" ] || { echo "FAIL: repo not pre-cloned (exit $CODE)"; tail -40 "$LOG"; exit 1; }
echo "PASS: repo pre-cloned into ~/repos (credential-free loopback remote)"

CODE=$(ws_run "$WS1_ID" 'cd ~/repos/*/ && git config user.name coder && git config user.email coder@darude.local && echo "hello from the agent" > AGENT.md && git add AGENT.md && git commit -q -m "agent: add AGENT.md" && git push -q origin HEAD' 90)
[ "$CODE" = "0" ] || { echo "FAIL: agent push exit $CODE"; tail -40 "$LOG"; exit 1; }
echo "PASS: git push from inside the sandbox — the cap is the only credential"

# Read the file back through forgejo.v1 (console, as the owner).
GETF=$(console_invoke "$FORGE_ID" forgejo.v1 getFile '{"path":"AGENT.md","ref":""}')
echo "$GETF" | grep -q '"ok":true' || { echo "FAIL: getFile: $GETF"; exit 1; }
echo "$GETF" | python3 -c "
import sys, json, base64
d = json.load(sys.stdin)
c = d['result']['file']['content']
raw = base64.b64decode(c) if isinstance(c, str) else bytes(c)
assert b'hello from the agent' in raw, raw
" || { echo "FAIL: AGENT.md content mismatch: $GETF"; exit 1; }
echo "PASS: pushed content readable back through forgejo.v1"

# The push is audited on the delivered cap. The generic caretaker is
# interface-blind, so operations log as interface#ordinal — gitRpc is
# forgejo.v1#18 (the receive-pack POST).
AUDIT=$(curl -s -b "$COOK" "http://localhost:$PORT/api/audit?limit=500")
echo "$AUDIT" | python3 -c "
import sys, json
rows = json.load(sys.stdin)
assert any(r.get('operation') == 'forgejo.v1#18' and r.get('caretaker_id') == '$WS1_SLOT_CAP' and r.get('status') == 'ok' for r in rows), 'no gitRpc (forgejo.v1#18) audit row on the delivered cap'
" || { echo "FAIL: push not in audit log for cap $WS1_SLOT_CAP"; exit 1; }
echo "PASS: the push is in the audit log, on the agent's delivered cap"

# --- stage 2: the reviewer (attenuated delegation) -------------------------

WS_PKG=$(find_package "$COOK" "$PORT" workspace)
WS2_RESP=$(curl -sf -b "$COOK" -X POST -H 'content-type: application/json' \
  --data '{"name":"reviewer-ws"}' "http://localhost:$PORT/api/apps/$WS_PKG/launch")
WS2_ID=$(echo "$WS2_RESP" | python3 -c "
import sys, json
d = json.load(sys.stdin)
for i in d.get('instances', []):
    if i.get('grainId') == 'workspace':
        print(i['instanceId']); break
else:
    print(d['instanceId'])
")
[ -n "$WS2_ID" ] || { echo "FAIL: reviewer workspace launch"; exit 1; }
wait_ready 3 180   # + the reviewer's workspace
echo "PASS: reviewer workspace ready ($WS2_ID)"

REVIEWER_ID=$(curl -sf -b "$COOK" -X POST -H 'content-type: application/json' \
  --data '{"handle":"reviewer","displayName":"Reviewer"}' \
  "http://localhost:$PORT/api/service-accounts" \
  | python3 -c "import sys,json;print(json.load(sys.stdin)['serviceAccount']['id'])")
curl -sf -b "$COOK" -X POST -H 'content-type: application/json' \
  --data "{\"instanceId\":\"$WS2_ID\"}" \
  "http://localhost:$PORT/api/service-accounts/$REVIEWER_ID/bind" > /dev/null
echo "PASS: agent principal @reviewer created + embodied in its own workspace"

# Delegating MORE than the delegator holds is refused.
STATUS=$(curl -s -b "$COOK" -o /dev/null -w "%{http_code}" -X POST -H 'content-type: application/json' \
  --data '{"handle":"reviewer","permissions":["read","owner"],"viaAgent":"coder"}' \
  "http://localhost:$PORT/api/instances/$FORGE_ID/share")
[ "$STATUS" = "403" ] || { echo "FAIL: over-delegation should be 403, got $STATUS"; exit 1; }
echo "PASS: delegation can only attenuate — [read,owner] via @coder refused"

share_via_coder() {
  curl -s -b "$COOK" -X POST -H 'content-type: application/json' \
    --data '{"handle":"reviewer","permissions":["read"],"viaAgent":"@coder","displayTag":"reviewer"}' \
    "http://localhost:$PORT/api/instances/$FORGE_ID/share"
}
RSHARE=$(share_via_coder)
RCAP=$(echo "$RSHARE" | python3 -c "import sys,json;print(json.load(sys.stdin)['capabilityId'])")
[ -n "$RCAP" ] || { echo "FAIL: viaAgent share: $RSHARE"; exit 1; }
RPARENT=$(sq "SELECT parent_id FROM capabilities WHERE id=?1" "$RCAP")
[ "$RPARENT" = "$CODER_CAP" ] || { echo "FAIL: reviewer share parent=$RPARENT, want @coder's cap $CODER_CAP"; exit 1; }
echo "PASS: @reviewer's share chains UNDER @coder's cap (parent=$RPARENT)"

# The delivered slot cap is attenuated to ["read"] — not the interface's
# full [read, write].
WS2_SLOT_RIGHTS=$(sq "SELECT rights_json FROM capabilities WHERE subject_id=?1 AND object_id=?2 AND logical='repos' AND revoked_at IS NULL" "$WS2_ID" "$FORGE_ID")
[ "$WS2_SLOT_RIGHTS" = '["read"]' ] || { echo "FAIL: reviewer slot rights=$WS2_SLOT_RIGHTS, want [\"read\"]"; exit 1; }
echo "PASS: delivered cap attenuated to [read] (share perms ∩ declared rights)"

CODE=1
for _ in $(seq 1 12); do
  CODE=$(ws_run "$WS2_ID" 'cd ~/repos/*/ && git log --oneline -1 >/dev/null' 30)
  [ "$CODE" = "0" ] && break
  sleep 3
done
[ "$CODE" = "0" ] || { echo "FAIL: reviewer clone/log exit $CODE"; exit 1; }
echo "PASS: reviewer clone + log works (read rides the attenuated cap)"

CODE=$(ws_run "$WS2_ID" 'cd ~/repos/*/ && git config user.name reviewer && git config user.email r@darude.local && echo tweak >> AGENT.md && git commit -qam "reviewer tweak" && git push -q origin HEAD' 60)
[ "$CODE" != "0" ] || { echo "FAIL: reviewer push should be refused"; exit 1; }
echo "PASS: reviewer push REFUSED (read-only cap can't even advertise receive-pack)"

# Independent sever: the reviewer dies, the coder doesn't.
curl -sf -b "$COOK" -X POST "http://localhost:$PORT/api/capabilities/$RCAP/sever" > /dev/null
CODE=$(ws_run "$WS2_ID" 'cd ~/repos/*/ && git fetch -q origin' 60)
[ "$CODE" != "0" ] || { echo "FAIL: reviewer fetch should fail after sever"; exit 1; }
CODE=$(ws_run "$WS1_ID" 'cd ~/repos/*/ && echo more >> AGENT.md && git commit -qam "agent: more" && git push -q origin HEAD' 90)
[ "$CODE" = "0" ] || { echo "FAIL: coder push broken by reviewer sever (exit $CODE)"; exit 1; }
echo "PASS: severing @reviewer's share kills the reviewer only — @coder still pushes"

# Transitive sever: re-delegate, then sever @coder's share — the whole
# subtree (coder's slot, reviewer's re-delegated share, reviewer's slot)
# dies at once. Transitive sever is computed on the parent chain at use
# time (only the directly-severed row carries revoked_at), so the honest
# proof is behavioral: the next capability use fails for BOTH agents.
RSHARE=$(share_via_coder)
RCAP2=$(echo "$RSHARE" | python3 -c "import sys,json;print(json.load(sys.stdin)['capabilityId'])")
[ -n "$RCAP2" ] || { echo "FAIL: re-delegation: $RSHARE"; exit 1; }
RPARENT2=$(sq "SELECT parent_id FROM capabilities WHERE id=?1" "$RCAP2")
[ "$RPARENT2" = "$CODER_CAP" ] || { echo "FAIL: re-delegation not chained under @coder ($RPARENT2)"; exit 1; }
curl -sf -b "$COOK" -X POST "http://localhost:$PORT/api/capabilities/$CODER_CAP/sever" > /dev/null
CODE=$(ws_run "$WS1_ID" 'cd ~/repos/*/ && git fetch -q origin' 60)
[ "$CODE" != "0" ] || { echo "FAIL: coder fetch should fail after its share severed"; exit 1; }
CODE=$(ws_run "$WS2_ID" 'cd ~/repos/*/ && git fetch -q origin' 60)
[ "$CODE" != "0" ] || { echo "FAIL: reviewer fetch should fail after transitive sever"; exit 1; }
echo "PASS: one sever of @coder's share transitively cut off both agents"

kill -TERM $PID
wait $PID 2>/dev/null || true
echo
echo "OK — agent-coding workspace + attenuated reviewer delegation, end to end."
