#!/usr/bin/env bash
# Grain updates, end to end (docs/grain-updates.md): real sandboxes, real
# images, real data directories.
#
#   uploaded app:  owner updates → new code, same data; owner undoes → old
#                  code, old data; a release that won't start is rejected on
#                  a copy; new access has to be accepted
#   built-in app:  a rebuild is picked up at the next start; one that breaks
#                  is rolled back with its data and not retried
#   crash:         a platform killed mid-update boots on the old release
#
# The app is static busybox: its /app.sh IS the version, so every release
# here can share one manifest, which is how first-party rebuilds look.
# Self-skips without runsc, skopeo, umoci or a static busybox
# (DARUDE_E2E_REQUIRE_GVISOR=1 turns the skip into a failure).

set -euo pipefail
cd "$(dirname "$0")/.."

skip() {
  echo "SKIP: $*"
  [ "${DARUDE_E2E_REQUIRE_GVISOR:-0}" = 1 ] && { echo "FAIL: must run here"; exit 1; }
  exit 0
}
fail() { echo "FAIL: $*"; tail -40 "$LOG"; exit 1; }

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-update-e2e}
PORT=${DARUDE_PORT:-7823}
LOG=${LOG:-/tmp/darude-update-e2e.log}
COOKIES=/tmp/darude-update-e2e.cookies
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

e2e_rm_data_dir "$DATA_DIR"
rm -f "$COOKIES"
WORK=$(mktemp -d)
WS=$WORK/ws
mkdir -p "$DATA_DIR" "$WS/apps/builtin" "$WORK/uploaded"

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

# build <app-dir> <app-id> <app.sh body> [requires-yaml]
build() {
  local dir="$1" id="$2" body="$3" requires="${4:-}" b
  b=$(mktemp -d -p "$WORK")
  umoci init --layout "$b/L" >/dev/null
  umoci new --image "$b/L:img" >/dev/null
  umoci unpack --rootless --image "$b/L:img" "$b/bundle" >/dev/null
  mkdir -p "$b/bundle/rootfs/bin"
  cp "$BUSYBOX" "$b/bundle/rootfs/bin/busybox"
  # The state dir doubles as the document root, so a request shows both
  # which code is running (/code) and what the data looks like (/notes).
  printf 'export PATH=/bin\nbusybox mkdir -p /darude/state/web; cd /darude/state/web\n%s\n' "$body" \
    > "$b/bundle/rootfs/app.sh"
  echo 'exec busybox httpd -f -p 8080 -h /darude/state/web' >> "$b/bundle/rootfs/app.sh"
  umoci repack --image "$b/L:img" "$b/bundle" >/dev/null
  rm -f "$dir/img.tar"
  skopeo copy -q "oci:$b/L:img" "oci-archive:$dir/img.tar"
  cat > "$dir/darude.app.yaml" <<YAML
id: $id
name: $id
version: "1.0.0"
runtime:
  type: image
  image: "darude.test/$id"
  archive: img.tar
  command: ["/bin/busybox", "sh", "/app.sh"]
  port: 8080
routes:
  - { path: /, type: http }
$requires
YAML
  rm -rf "$b"
}
V1='echo v1 > code; [ -f notes ] || echo original > notes'
V2='echo v2 > code; [ "$(busybox cat notes)" = original ] && echo migrated-by-v2 > notes'
BROKEN='echo ruined > notes; echo "cannot read config" >&2; exit 3'

json() { python3 -c "import sys,json;d=json.load(sys.stdin);print($1)"; }
# post <path> [json] → body; the HTTP status lands in $WORK/code
post() {
  curl -s -b "$COOKIES" -X POST -H 'content-type: application/json' --data "${2:-{\}}" \
    -o "$WORK/body" -w '%{http_code}' "http://localhost:$PORT$1" > "$WORK/code"
  cat "$WORK/body"
}
upload() { # upload <path>
  tar -C "$WORK/uploaded" -cf "$WORK/pkg.tar" .
  curl -s -b "$COOKIES" -H 'content-type: application/octet-stream' \
    --data-binary @"$WORK/pkg.tar" "http://localhost:$PORT$1"
}
code() { cat "$WORK/code"; }
release() { api "http://localhost:$PORT/api/instances/$1/release"; }
read_file() { curl -s --unix-socket "$DATA_DIR/instances/$1/run/http.sock" "http://x/$2" 2>/dev/null; }
# serves <instance> <code> <notes>
serves() {
  for _ in $(seq 1 80); do
    [ "$(read_file "$1" code)" = "$2" ] && [ "$(read_file "$1" notes)" = "$3" ] && return 0
    sleep 0.5
  done
  fail "wanted code=$2 notes=$3, got code=$(read_file "$1" code) notes=$(read_file "$1" notes)"
}
wait_status() {
  for _ in $(seq 1 80); do
    [ "$(api "http://localhost:$PORT/api/instances" \
      | json "[i['status'] for i in d if i['id']=='$1'][0]")" = "$2" ] && return 0
    sleep 0.25
  done
  fail "$1 never became $2"
}
update() { # update <instance> <accepted-access-json>
  post "/api/instances/$1/update" \
    "{\"releaseId\":\"$(release "$1" | json "d['available']['releaseId']")\",\"acceptAccess\":$2}"
}

: > "$LOG"
build "$WORK/uploaded" itest-upload "$V1"
build "$WS/apps/builtin" itest-builtin "$V1"
boot
e2e_setup_admin "$COOKIES"

# ---- Uploaded app: the owner decides ---------------------------------------
upload /api/apps/upload >/dev/null
UP=$(find_instance_by_app "$COOKIES" "$PORT" itest-upload)
PKG=$(find_package "$COOKIES" "$PORT" itest-upload)
serves "$UP" v1 original

build "$WORK/uploaded" itest-upload "$V2"
upload "/api/apps/$PKG/releases" | grep -q '"new":true' || fail "publish v2"
post "/api/instances/$UP/restart" >/dev/null; sleep 2
serves "$UP" v1 original
[ "$(release "$UP" | json "d['available']['automatic']")" = False ] || fail "v2 should wait"
echo "PASS: publishing changes no running grain, even across a restart"

update "$UP" '[]' >/dev/null; [ "$(code)" = 200 ] || fail "update: $(cat "$WORK/body")"
serves "$UP" v2 migrated-by-v2
echo "PASS: owner's update runs the new code (same manifest, new image) on the grain's data"

echo later > "$DATA_DIR/instances/$UP/state/web/notes"
post "/api/instances/$UP/rollback" >/dev/null; [ "$(code)" = 200 ] || fail "undo: $(cat "$WORK/body")"
serves "$UP" v1 original
[ "$(cat "$DATA_DIR/instances/$UP/state.pre-rollback/web/notes")" = later ] || fail "displaced data lost"
echo "PASS: undo restores the old code with the old data, and keeps what it replaced"

build "$WORK/uploaded" itest-upload "$BROKEN"
upload "/api/apps/$PKG/releases" | grep -q '"new":true' || fail "publish broken"
echo precious > "$DATA_DIR/instances/$UP/state/web/notes"
update "$UP" '[]' > "$WORK/said"; [ "$(code)" = 409 ] || fail "broken update answered $(code)"
grep -q 'cannot read config' "$WORK/said" || fail "no reason given: $(cat "$WORK/said")"
serves "$UP" v1 precious
for _ in $(seq 1 40); do compgen -G "$DATA_DIR/instances/rehearsal-*" >/dev/null || break; sleep 0.5; done
compgen -G "$DATA_DIR/instances/rehearsal-*" >/dev/null && fail "rehearsal left behind"
echo "PASS: a release that won't start is rejected on a copy, with its own error"

build "$WORK/uploaded" itest-upload "$V2" 'requires: { net: { egress: true } }'
upload "/api/apps/$PKG/releases" | grep -q '"new":true' || fail "publish egress"
update "$UP" '[]' >/dev/null; [ "$(code)" = 409 ] || fail "new access went through unaccepted"
serves "$UP" v1 precious
update "$UP" "$(release "$UP" | json "json.dumps(d['available']['addedAccess'])")" >/dev/null
[ "$(code)" = 200 ] || fail "accepted update: $(cat "$WORK/body")"
serves "$UP" v2 precious
echo "PASS: an update that adds internet access needs that accepted"

sed -i 's/^id: .*/id: something-else/' "$WORK/uploaded/darude.app.yaml"
upload "/api/apps/$PKG/releases" | grep -q 'something-else' || fail "foreign package accepted"
echo "PASS: another app's package can't be published here"
# Change the image but keep the digest it claims.
python3 - "$WORK/uploaded/img.tar" <<'PY'
import io, json, sys, tarfile
files = {m.name: tarfile.open(sys.argv[1]).extractfile(m).read()
         for m in tarfile.open(sys.argv[1]) if m.isfile()}
digest = json.loads(files["index.json"])["manifests"][0]["digest"].removeprefix("sha256:")
files["blobs/sha256/" + digest] += b" "
with tarfile.open(sys.argv[1], "w", format=tarfile.USTAR_FORMAT) as out:
    for name, data in files.items():
        info = tarfile.TarInfo(name)
        info.size = len(data)
        out.addfile(info, io.BytesIO(data))
PY
BEFORE=$(ls "$DATA_DIR/packages")
for path in "/api/apps/$PKG/releases" /api/apps/upload; do
  upload "$path" | grep -q "don't match their digests" || fail "forged image accepted at $path"
done
[ "$(ls "$DATA_DIR/packages")" = "$BEFORE" ] || fail "a refused upload left files behind"
echo "PASS: an image that doesn't match its digest is refused"

# ---- Built-in app: updates itself ------------------------------------------
post /api/apps '{"appDir":"apps/builtin"}' >/dev/null
BI=$(find_instance_by_app "$COOKIES" "$PORT" itest-builtin)
serves "$BI" v1 original
build "$WS/apps/builtin" itest-builtin "$V2"
post "/api/instances/$BI/restart" >/dev/null
serves "$BI" v2 migrated-by-v2
echo "PASS: a rebuilt built-in app is picked up at the next start"

for _ in $(seq 1 40); do
  [ "$(release "$BI" | json "bool(d['rollback'])")" = True ] && break; sleep 0.5
done
echo precious > "$DATA_DIR/instances/$BI/state/web/notes"
build "$WS/apps/builtin" itest-builtin "$BROKEN"
post "/api/instances/$BI/restart" >/dev/null
for _ in $(seq 1 60); do
  [ "$(release "$BI" | json "(d['available'] or {}).get('lastError') is not None")" = True ] && break
  sleep 0.5
done
wait_status "$BI" ready
[ "$(read_file "$BI" code)" = v2 ] || fail "not back on v2"
[ "$(read_file "$BI" notes)" = precious ] || fail "the broken release's data survived"
post "/api/instances/$BI/restart" >/dev/null; sleep 1; wait_status "$BI" ready
[ "$(grep -c 'update rolled back' "$LOG")" = 1 ] || fail "a failed release was retried by itself"
echo "PASS: a broken built-in update is rolled back once, not retried"

# ---- A stopped grain is really stopped -------------------------------------
# SIGKILLing the launcher used to orphan the sandbox behind it.
post "/api/instances/$UP/stop" >/dev/null; wait_status "$UP" stopped
post "/api/instances/$UP/wake" >/dev/null; serves "$UP" v2 precious
pkill -9 -f "runsc .*run .*$UP" || fail "no launcher found to kill"
wait_status "$UP" stopped
for _ in $(seq 1 20); do pgrep -f "instances/$UP/" >/dev/null || break; sleep 0.5; done
pgrep -af "instances/$UP/" && fail "sandbox outlived its launcher"
echo "PASS: killing a grain's launcher takes its sandbox with it"

# ---- Platform killed mid-update --------------------------------------------
post "/api/instances/$UP/wake" >/dev/null; serves "$UP" v2 precious
build "$WORK/uploaded" itest-upload 'echo v3 > code; echo half-done > notes; busybox sleep 600' \
  'requires: { net: { egress: true } }'
upload "/api/apps/$PKG/releases" | grep -q '"new":true' || fail "publish slow"
FROM=$(release "$UP" | json "d['current']['releaseId']")
update "$UP" '[]' >/dev/null 2>&1 & POST_PID=$!
for _ in $(seq 1 60); do compgen -G "$DATA_DIR/instances/rehearsal-*/state/web" >/dev/null && break; sleep 0.25; done
compgen -G "$DATA_DIR/instances/rehearsal-*" >/dev/null || fail "the rehearsal never started"
kill -9 "$PLATFORMD_PID"; wait "$PLATFORMD_PID" 2>/dev/null || true
wait "$POST_PID" || true
reap; sleep 1
boot
serves "$UP" v2 precious
[ "$(release "$UP" | json "d['current']['releaseId']")" = "$FROM" ] || fail "release moved"
compgen -G "$DATA_DIR/instances/rehearsal-*" >/dev/null && fail "rehearsal survived the reboot"
[ -e "$DATA_DIR/instances/$UP/state.pre-update.tmp" ] && fail "partial copy survived the reboot"
echo "PASS: a platform killed mid-update boots on the old release"

echo "ALL PASS"
