#!/usr/bin/env bash
# Publishing from a Workspace, end to end (docs/grain-updates.md): an agent
# holding a Workspace runs `darude-publish` there, an admin decides, and the
# app's grains are offered the update.
#
# Commands go in through workspace.v1 exec, the call an agent makes. The
# Workspace runs its real manifest and sidecar on a small stand-in image
# (busybox and GNU tar in place of the devcontainer), so this needs no
# network. Self-skips like e2e-update-rs.sh.

set -euo pipefail
cd "$(dirname "$0")/.."

skip() {
  echo "SKIP: $*"
  [ "${DARUDE_E2E_REQUIRE_GVISOR:-0}" = 1 ] && { echo "FAIL: must run here"; exit 1; }
  exit 0
}
fail() { echo "FAIL: $*"; tail -40 "$LOG"; exit 1; }

# The data dir is inside the workspace root, as in the Docker deployment.
WS=${DARUDE_E2E_ROOT:-/tmp/darude-publish-e2e}
DATA_DIR=$WS/data
PORT=${DARUDE_PORT:-7824}
LOG=${LOG:-/tmp/darude-publish-e2e.log}
COOKIES=/tmp/darude-publish-e2e.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

RUNSC=${DARUDE_RUNSC:-$(command -v runsc || true)}
[ -n "$RUNSC" ] || skip "runsc not installed"
for t in skopeo umoci busybox; do command -v "$t" >/dev/null || skip "$t not installed"; done
BUSYBOX=$(command -v busybox)
ldd "$BUSYBOX" >/dev/null 2>&1 && skip "busybox is not static"
rootless=(); [ "$(id -u)" = 0 ] || rootless=(--rootless)
"$RUNSC" --platform=systrap --ignore-cgroups "${rootless[@]}" --network=none "do" true \
  >/dev/null 2>&1 || skip "runsc can't execute here"

# shellcheck source=lib-e2e.sh
source scripts/lib-e2e.sh
BRIDGE=$PWD/platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge
[ -x "$BRIDGE" ] || (cd platformd-rs && cargo build --release -p darude-egress-bridge \
  --target x86_64-unknown-linux-musl)
[ -x "$BIN" ] || (cd platformd-rs && cargo build --release --bin platformd)
BIN=$(realpath "$BIN")
MUSL=x86_64-unknown-linux-musl
(cd platformd-rs && cargo build -q --release --target "$MUSL" -p darude-workspace-init)

e2e_rm_data_dir "$DATA_DIR"
rm -rf "$WS"
rm -f "$COOKIES"
WORK=$(mktemp -d)
mkdir -p "$DATA_DIR" "$WS/apps/workspace"

PLATFORMD_PID=""
boot() {
  DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" DARUDE_WORKSPACE="$WS" DARUDE_PATH_PROXY=1 \
    DARUDE_EGRESS_BRIDGE_STATIC="$BRIDGE" "$BIN" >> "$LOG" 2>&1 &
  PLATFORMD_PID=$!
  for _ in $(seq 1 60); do
    curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && return
    sleep 0.5
  done
  fail "platformd did not come up"
}
# Only the sandboxes under this run's own data dir.
reap() { pkill -9 -f "$DATA_DIR/" 2>/dev/null || true; }
cleanup() {
  [ -z "$PLATFORMD_PID" ] || kill "$PLATFORMD_PID" 2>/dev/null || true
  sleep 1; reap; rm -rf "$WORK"
}
trap cleanup EXIT


json() { python3 -c "import sys,json;d=json.load(sys.stdin);print($1)"; }
post() { # post <path> [json] → body; the HTTP status lands in $WORK/code
  curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' --data "${2:-{\}}" \
    -o "$WORK/body" -w '%{http_code}' "http://localhost:$PORT$1" > "$WORK/code"
  cat "$WORK/body"
}
code() { cat "$WORK/code"; }
# in_ws <shell script> → its output; its exit code lands in $WORK/exit
in_ws() {
  python3 - "$1" > "$WORK/req" <<'PY'
import json, sys
print(json.dumps({"interface": "workspace.v1", "method": "exec", "params": {
    "req": {"argv": ["busybox", "sh", "-c", sys.argv[1]]}, "timeoutMs": 60000}}))
PY
  curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' --data @"$WORK/req" \
    "http://localhost:$PORT/api/grain/$WSI/invoke" > "$WORK/reply"
  python3 - "$WORK/reply" "$WORK/exit" <<'PY'
import base64, json, sys
r = json.load(open(sys.argv[1]))
v = r.get("result", r)
if "exit" not in v:
    sys.exit(f"exec failed: {r}")
open(sys.argv[2], "w").write(str((v["exit"] or {}).get("code", 0)))
data = (v["output"] or {}).get("$blob", {}).get("data", "")
sys.stdout.write(base64.b64decode(data).decode())
PY
}
exited() { [ "$(cat "$WORK/exit")" = "$1" ] || fail "exit $(cat "$WORK/exit"), wanted $1: $2"; }
queue() { api "http://localhost:$PORT/api/publish/requests"; }
release() { api "http://localhost:$PORT/api/instances/$1/release"; }
serves() { # serves <instance> <text>
  for _ in $(seq 1 80); do
    [ "$(curl -s --unix-socket "$DATA_DIR/instances/$1/run/http.sock" http://x/index.html 2>/dev/null)" = "$2" ] \
      && return 0
    sleep 0.5
  done
  fail "$1 never served $2"
}

: > "$LOG"
cp apps/workspace/darude.app.yaml "$WS/apps/workspace/"
printf '#!/bin/busybox sh\nexec busybox httpd -f -p 7681 -h /tmp\n' > "$WORK/ttyd"
chmod +x "$WORK/ttyd"
bash scripts/pack-app-image.sh --busybox --bin /usr/bin/tar:/bin/tar \
  --bin "$PWD/platformd-rs/target/$MUSL/release/workspace-init:/usr/local/bin/workspace-init" \
  --symlink workspace-init:/usr/local/bin/darude-publish \
  --add "$WORK/ttyd:/usr/local/bin/ttyd" --out "$WS/apps/workspace/img.tar" > "$WORK/pack.log" 2>&1 \
  || fail "pack the workspace: $(tail -3 "$WORK/pack.log")"
boot
e2e_setup_admin "$COOKIES"
post /api/apps '{"appDir":"apps/workspace"}' >/dev/null
WSI=$(find_instance_by_app "$COOKIES" "$PORT" workspace)
for _ in $(seq 1 60); do
  [ "$(api "http://localhost:$PORT/api/instances" | json "[i['status'] for i in d if i['id']=='$WSI'][0]")" = ready ] && break
  sleep 0.5
done

# app <version> → write version <version> of the app in the workspace
app() {
  in_ws "mkdir -p ~/hello/rootfs/bin ~/hello/rootfs/www && cd ~/hello &&
    cp /bin/busybox rootfs/bin/busybox && echo hello-$1 > rootfs/www/index.html &&
    printf 'id: hello\nname: Hello\nversion: \"$1\"\nruntime:\n  type: image\n  image: darude.local/hello\n  archive: img.tar\n  command: [/bin/busybox, httpd, -f, -p, \"8080\", -h, /www]\n  port: 8080\nroutes:\n  - { path: /, type: http }\n${2:-}' > darude.app.yaml" > "$WORK/out"
  exited 0 "$(cat "$WORK/out")"
}

# ---- A new app -------------------------------------------------------------
app 1.0
OUT=$(in_ws 'darude-publish ~/hello --note "says hello"'); exited 0 "$OUT"
grep -q 'Hello 1.0, a new app' <<<"$OUT" || fail "said: $OUT"
api "http://localhost:$PORT/api/apps" | grep -q '"hello"' && fail "installed before anyone agreed"
[ "$(queue | json "(d['requests'][0]['note'], d['requests'][0]['instanceId'])")" = "('says hello', '$WSI')" ] \
  || fail "queue: $(queue)"
ID=$(queue | json "d['requests'][0]['id']")
curl -s -X POST -o /dev/null -w '%{http_code}' "http://localhost:$PORT/api/publish/requests/$ID/approve" \
  | grep -q 401 || fail "anyone can approve"
post "/api/publish/requests/$ID/approve" >/dev/null; [ "$(code)" = 200 ] || fail "publish: $(cat "$WORK/body")"
APP=$(find_instance_by_app "$COOKIES" "$PORT" hello)
serves "$APP" hello-1.0
[ "$(in_ws "darude-publish --status $ID")" = published ] || fail "status after publishing"
echo "PASS: a new app built in the Workspace runs once an admin publishes it"

OUT=$(in_ws 'darude-publish ~/hello'); exited 1 "$OUT"
grep -q 'already published' <<<"$OUT" || fail "said: $OUT"
echo "PASS: resubmitting the same app is recognized"

# ---- An update, waited for -------------------------------------------------
app 1.1 'requires: { net: { egress: [example.com] } }\n'
in_ws 'darude-publish ~/hello --wait' > "$WORK/waited" & WAITER=$!
for _ in $(seq 1 60); do [ "$(queue | json "len(d['requests'])")" = 1 ] && break; sleep 0.5; done
[ "$(queue | json "[(r['currentVersion'], r['version'], r['access'], r['grains']) for r in d['requests']]")" \
  = "[('1.0', '1.1', ['Internet access to example.com'], 1)]" ] || fail "queue: $(queue)"
post "/api/publish/requests/$(queue | json "d['requests'][0]['id']")/approve" >/dev/null
[ "$(code)" = 200 ] || fail "publish: $(cat "$WORK/body")"
wait "$WAITER"; grep -q 'Published' "$WORK/waited" || fail "--wait said: $(cat "$WORK/waited")"
serves "$APP" hello-1.0
echo "PASS: publishing an update changes no running grain"
post "/api/instances/$APP/update" "$(release "$APP" | json "json.dumps({'releaseId': d['available']['releaseId'], 'acceptAccess': d['available']['addedAccess']})")" >/dev/null
[ "$(code)" = 200 ] || fail "update: $(cat "$WORK/body")"
serves "$APP" hello-1.1
echo "PASS: its owner updates to the published version"

# ---- Denied, and revoked ---------------------------------------------------
app 1.2
in_ws 'darude-publish ~/hello' >/dev/null; ID=$(queue | json "d['requests'][0]['id']")
post "/api/publish/requests/$ID/deny" >/dev/null; [ "$(code)" = 200 ] || fail "deny"
[ "$(in_ws "darude-publish --status $ID")" = denied ] || fail "status after denying"
[ -z "$(ls "$DATA_DIR/submissions")" ] || fail "denied files kept"
OUT=$(in_ws 'cd ~/hello && sed -i "s/^id: .*/id: workspace/" darude.app.yaml && darude-publish .')
grep -q 'ships with Darude' <<<"$OUT" || fail "said: $OUT"
echo "PASS: denied submissions go away, and built-in apps can't be replaced"

CAP=$(api "http://localhost:$PORT/api/capabilities" \
  | json "[c['id'] for c in d if c.get('display_tag')=='platform:publish'][0]")
post "/api/capabilities/$CAP/sever" >/dev/null; [ "$(code)" = 200 ] || fail "sever: $(code)"
app 1.3
OUT=$(in_ws 'darude-publish ~/hello'); exited 1 "$OUT"
grep -q 'revoked' <<<"$OUT" || fail "said: $OUT"
echo "PASS: revoking the Workspace's permission stops it"

echo "ALL PASS"
