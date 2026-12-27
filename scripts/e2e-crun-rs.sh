#!/usr/bin/env bash
# Host-kernel tier e2e — proves the HostKernel → Crun cell. With the legacy
# host-kernel opt-out (DARUDE_DEFAULT_ISOLATION=bwrap; the platform default is
# gVisor), every grain is host-kernel, so it resolves to crun: the same image
# ABI as the gVisor path (staged + digest-verified rootfs, the unified grain
# bridge), but run by crun on the real kernel from a per-instance cloned
# rootfs. Builds a real local OCI image (no registry), uploads it, and asserts
# it reaches ready under runtime=Crun with live HTTP ingress.
#
# Self-skips (exit 0) when crun / skopeo / umoci / a static busybox aren't
# available, so it's safe in the e2e chain on a bare host. The launch path is
# also covered by darude-sandbox/platformd unit tests.

set -euo pipefail
cd "$(dirname "$0")/.."

CRUN=${DARUDE_CRUN:-$(command -v crun || true)}
if [ -z "$CRUN" ] || [ ! -x "$CRUN" ]; then
  echo "SKIP: crun not installed (apt-get install crun)"; exit 0
fi
for t in skopeo umoci; do
  command -v "$t" >/dev/null 2>&1 || { echo "SKIP: $t not installed"; exit 0; }
done
BUSYBOX=""
for b in /usr/bin/busybox /bin/busybox "$(command -v busybox 2>/dev/null || true)"; do
  [ -n "$b" ] && [ -x "$b" ] || continue
  if ! ldd "$b" >/dev/null 2>&1; then BUSYBOX="$b"; break; fi  # static
done
[ -n "$BUSYBOX" ] || { echo "SKIP: no static busybox (apt-get install busybox-static)"; exit 0; }

# Smoke: can crun actually create a container here? Some environments ship the
# binary but can't run it — notably hybrid cgroup v1+v2 layouts ("cgroups in
# hybrid mode not supported") and nested sandboxes. SKIP rather than fail the
# gate; the (HostKernel, Image)→Crun wiring is also covered by unit tests, and
# a real host / CI (pure cgroup-v2) runs the full assertion below.
SMOKE=$(mktemp -d)
mkdir -p "$SMOKE/rootfs/bin" && cp "$BUSYBOX" "$SMOKE/rootfs/bin/busybox"
smoke_ok=0
if ( cd "$SMOKE" && "$CRUN" spec >/dev/null 2>&1 ); then
  python3 -c "import json;c=json.load(open('$SMOKE/config.json'));c['process']['args']=['/bin/busybox','true'];c['process']['terminal']=False;json.dump(c,open('$SMOKE/config.json','w'))"
  ( cd "$SMOKE" && "$CRUN" --root "$SMOKE/state" run smoke >/dev/null 2>&1 ) && smoke_ok=1
fi
rm -rf "$SMOKE"
if [ "$smoke_ok" != 1 ]; then
  echo "SKIP: crun present but can't create a container here (e.g. hybrid cgroups); crun path covered by unit tests"
  exit 0
fi

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-crun-e2e-data}
PORT=${DARUDE_PORT:-7813}
LOG=${LOG:-/tmp/darude-crun-e2e.log}
COOKIES=/tmp/darude-crun-e2e.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}
MARKER="DARUDE-CRUN-INGRESS-OK"
APP_DIR="apps/itest-crun"

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd..."
  (cd platformd-rs && cargo build --release --bin platformd) || { echo "FAIL: cargo build"; exit 1; }
fi
# The grain bridge (static musl) is required for the image grain's ingress.
BRIDGE=platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge
if [ ! -x "$BRIDGE" ]; then
  rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1 || true
  (cd platformd-rs && cargo build --release -p darude-egress-bridge --target x86_64-unknown-linux-musl)
fi

e2e_rm_data_dir "$DATA_DIR"
rm -rf "$COOKIES" "$APP_DIR"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f "$CRUN" 2>/dev/null || true
sleep 1

# Build a local OCI image from a static busybox httpd and write the app dir.
mkdir -p "$APP_DIR"
B=$(mktemp -d)
umoci init --layout "$B/L" >/dev/null
umoci new --image "$B/L:img" >/dev/null
umoci unpack --rootless --image "$B/L:img" "$B/bundle" >/dev/null
mkdir -p "$B/bundle/rootfs/bin" "$B/bundle/rootfs/srv"
cp "$BUSYBOX" "$B/bundle/rootfs/bin/busybox"
echo "$MARKER" > "$B/bundle/rootfs/srv/index.html"
umoci repack --image "$B/L:img" "$B/bundle" >/dev/null
DIGEST=$(python3 -c "import json;print(json.load(open('$B/L/index.json'))['manifests'][0]['digest'])")
skopeo copy "oci:$B/L:img" "oci-archive:$APP_DIR/img.tar" >/dev/null 2>&1
rm -rf "$B"
cat > "$APP_DIR/darude.app.yaml" <<YAML
id: itest-crun
name: itest-crun
version: 0.0.1
runtime:
  type: image
  image: "darude.test/itest-crun@$DIGEST"
  archive: "img.tar"
  command: ["/bin/busybox", "httpd", "-f", "-v", "-p", "8080", "-h", "/srv"]
  port: 8080
routes:
  - { path: /, type: http }
YAML

# Run platformd as non-root when we're root, so crun goes through its rootless
# single-uid userns (a gofer/escape lands unprivileged).
RUN_AS=""
if [ "$(id -u)" = "0" ]; then
  for u in "${DARUDE_E2E_USER:-}" ubuntu nobody; do
    [ -n "$u" ] && id "$u" >/dev/null 2>&1 && { RUN_AS="$u"; break; }
  done
fi

mkdir -p "$DATA_DIR"
[ -n "$RUN_AS" ] && { chown -R "$RUN_AS" "$DATA_DIR"; chmod -R a+rX "$APP_DIR"; }

echo "crun: $("$CRUN" --version | head -1)"
# Explicitly opt into the legacy host-kernel class (the platform default is
# now gVisor) → the grain resolves to HostKernel → Crun.
ENVV=(
  DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" DARUDE_WORKSPACE="$(pwd)" PATH="$PATH"
  DARUDE_CRUN="$CRUN" DARUDE_DEFAULT_ISOLATION=bwrap
)
if [ -n "$RUN_AS" ] && command -v runuser >/dev/null 2>&1; then
  runuser -u "$RUN_AS" -- env "${ENVV[@]}" "$BIN" > "$LOG" 2>&1 &
else
  env "${ENVV[@]}" "$BIN" > "$LOG" 2>&1 &
fi
PLATFORMD_PID=$!
cleanup() {
  set +e
  kill "$PLATFORMD_PID" 2>/dev/null
  pkill -9 -f "$BIN" 2>/dev/null
  pkill -9 -f "$CRUN" 2>/dev/null
  rm -rf "$APP_DIR" 2>/dev/null
  return 0
}
trap cleanup EXIT

for _ in $(seq 1 30); do
  sleep 1
  curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && break
done
TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }
curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created"

# Upload the package.
TGZ=$(mktemp --suffix=.tgz); tar -czf "$TGZ" -C "$APP_DIR" .
RESP=$(curl -s -b "$COOKIES" -H 'content-type: application/octet-stream' \
  --data-binary @"$TGZ" -w '\n[http %{http_code}]' "http://localhost:$PORT/api/apps/upload")
rm -f "$TGZ"
echo "$RESP" | grep -q '\[http 2' || { echo "FAIL: upload: $RESP"; tail -30 "$LOG"; exit 1; }

READY=0
for _ in $(seq 1 60); do
  sleep 1
  ST=$(curl -s -b "$COOKIES" "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
  if echo "$ST" | grep -q 'itest-crun=ready'; then READY=1; echo "statuses: $ST"; break; fi
done
if [ "$READY" != 1 ]; then
  echo "FAIL: crun image grain never reached ready"
  tail -40 "$LOG"
  # The child's stdout/stderr (crun's own error included) go to the grain
  # log, not platformd's; without it a launch failure is just "exited 1".
  for f in "$DATA_DIR"/instances/*/log; do
    [ -f "$f" ] || continue
    echo "--- grain log: $f"; tail -40 "$f"
  done
  exit 1
fi
echo "PASS: image grain reached ready on the host kernel"

# grep reads to EOF (no -q): under pipefail, a -q early exit closes the pipe
# while sed still holds buffered output, sed dies on EPIPE, and a MATCHED
# pattern reports failure — a timing flake seen on hosted CI.
loggrep() { sed -r 's/\x1b\[[0-9;]*m//g' "$LOG" | grep -E "$1" >/dev/null; }
loggrep 'runtime=Crun' || { echo "FAIL: not launched under runtime=Crun"; tail -20 "$LOG"; exit 1; }
loggrep 'crun: launch' || { echo "FAIL: build_crun_command path not taken"; tail -20 "$LOG"; exit 1; }
echo "PASS: supervisor selected runtime=Crun (host kernel, no gVisor)"
pgrep -f "$CRUN" >/dev/null && echo "PASS: crun sandbox process is live" || true

INST=$(find_instance_by_app "$COOKIES" "$PORT" itest-crun)
# The bundle has the image-rootfs shape (own /usr, no host binds) and a
# per-instance cloned rootfs (writable, not the shared cache).
BUNDLE="$DATA_DIR/instances/$INST/run/oci-bundle/config.json"
[ -f "$BUNDLE" ] || { echo "FAIL: no OCI bundle"; exit 1; }
python3 - "$BUNDLE" "$DATA_DIR/instances/$INST/run/oci-bundle/rootfs" <<'PY' || { echo "FAIL: crun bundle shape"; exit 1; }
import json, sys, os
c = json.load(open(sys.argv[1]))
assert c["root"]["path"].endswith("oci-bundle/rootfs"), f"root not the per-instance clone: {c['root']['path']}"
assert os.path.isfile(os.path.join(sys.argv[2], "bin/busybox")), "cloned rootfs missing busybox"
m = {x["destination"] for x in c["mounts"]}
assert "/usr" not in m, "image grain must not bind host /usr"
assert "/darude/run" in m and "/darude/state" in m, "run/state not bound"
PY
echo "PASS: per-instance cloned image rootfs, no host /usr bind"

# Live ingress through the grain bridge → busybox httpd in the image.
HTTP_SOCK="$DATA_DIR/instances/$INST/run/http.sock"
[ -S "$HTTP_SOCK" ] || { echo "FAIL: grain http.sock not bound"; exit 1; }
BODY=""
for _ in $(seq 1 15); do
  BODY=$(curl -s --unix-socket "$HTTP_SOCK" http://itest/ 2>/dev/null || true)
  echo "$BODY" | grep -q "$MARKER" && break
  sleep 1
done
echo "$BODY" | grep -q "$MARKER" \
  || { echo "FAIL: ingress didn't reach busybox (got: $BODY)"; tail -40 "$LOG"; exit 1; }
echo "PASS: live HTTP ingress — http.sock → bridge → busybox httpd (host-kernel crun)"

# Graceful stop of a native grain. Launched directly by crun it is PID 1 of
# its pid namespace, where an unhandled SIGTERM is dropped — the runtime's
# handler must exit it, not the sweep's SIGKILL after the grace period.
if [ -f platformd-rs/crates/apps/llm-fake/img.tar ]; then
  FAKE=$(launch_app "$COOKIES" "$PORT" llm-fake)
  fake_status() {
    curl -s -b "$COOKIES" "http://localhost:$PORT/api/instances" \
      | python3 -c "import sys,json;print([i['status'] for i in json.load(sys.stdin) if i['id']=='$FAKE'][0])"
  }
  wait_fake() { # <status> <seconds>
    for _ in $(seq 1 "$2"); do
      [ "$(fake_status)" = "$1" ] && return 0
      sleep 1
    done
    return 1
  }
  wait_fake ready 60 || { echo "FAIL: llm-fake never reached ready"; tail -40 "$LOG"; exit 1; }
  python3 - "$DATA_DIR/instances/$FAKE/run/oci-bundle/config.json" <<'PY' || { echo "FAIL: llm-fake is not PID 1"; exit 1; }
import json, sys
assert json.load(open(sys.argv[1]))["process"]["args"] == ["/llm-fake"]
PY
  curl -sf -b "$COOKIES" -X POST "http://localhost:$PORT/api/instances/$FAKE/stop" >/dev/null
  # Long enough for the SIGKILL escalation, so a regression is seen as one.
  wait_fake stopped 40 || { echo "FAIL: llm-fake did not stop"; tail -40 "$LOG"; exit 1; }
  if loggrep 'SIGTERM ignored'; then
    echo "FAIL: native grain ignored SIGTERM and was killed"; exit 1
  fi
  echo "PASS: native grain (PID 1) exits on SIGTERM"
else
  echo "SKIP: graceful-stop check (run scripts/pack-first-party.sh)"
fi

kill -TERM $PLATFORMD_PID 2>/dev/null || true
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — (HostKernel, Image) → Crun: image grain runs on the host kernel with live ingress."
exit 0
