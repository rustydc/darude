#!/usr/bin/env bash
# gVisor isolation-tier e2e — proves the SUPERVISOR's gVisor launch path,
# not just the standalone spike. Boots platformd with
# DARUDE_DEFAULT_ISOLATION=gvisor, launches the real llm-fake grain, and
# asserts it reaches 'ready' under runtime=Runsc with the real
# session_bootstrap handshake completing (provides llm.chat.v1). Also
# asserts the generated OCI bundle carries the bwrap-parity view (host /usr
# bound, workspace at /darude/workspace, app-dir cwd) the multi-arg/workspace-binary
# runtimes depend on. Then launches the real web-fetch egress grain to prove
# proxied egress works under gVisor (the darude-egress-bridge listens on
# netstack lo and splices to the host forward-proxy UDS via --host-uds).
#
# Runs platformd as a non-root user when possible, so runsc goes through its
# --rootless userns remap (a gofer/sentry escape lands unprivileged, not root).
#
# Self-skips (exit 0) when runsc isn't installed, so it's safe in the main
# e2e chain on hosts without gVisor. See docs/isolation-tiers.md.

set -euo pipefail
cd "$(dirname "$0")/.."

RUNSC=${DARUDE_RUNSC:-$(command -v runsc || true)}
if [ -z "$RUNSC" ] || [ ! -x "$RUNSC" ]; then
  echo "SKIP: runsc not installed (set \$DARUDE_RUNSC or run scripts/setup-ubuntu.sh)"
  exit 0
fi

PLATFORM=${DARUDE_RUNSC_PLATFORM:-systrap}
IGNORE_CGROUPS=${DARUDE_RUNSC_IGNORE_CGROUPS:-1}

# Smoke-check that runsc can actually execute here. Some sandboxed CI
# runners ship/allow the binary but block the syscalls runsc needs
# (ptrace/seccomp/user-ns). In that case SKIP rather than fail the gate —
# the launch path is also covered by the darude-sandbox unit tests and the
# gvisor-session-spike. A real host runs the full assertion below.
IGNORE_FLAG=""; [ "$IGNORE_CGROUPS" = "1" ] && IGNORE_FLAG="--ignore-cgroups"
if ! "$RUNSC" --platform="$PLATFORM" $IGNORE_FLAG --network=none do true >/dev/null 2>&1; then
  echo "SKIP: runsc present but can't execute here (platform=$PLATFORM); skipping gVisor e2e"
  exit 0
fi

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-gvisor-e2e-data}
PORT=${DARUDE_PORT:-7811}
LOG=${LOG:-/tmp/darude-gvisor-e2e.log}
COOKIES=/tmp/darude-gvisor-e2e.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

source "$(dirname "$0")/lib-e2e.sh"

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd + llm-fake..."
  (cd platformd-rs && cargo build --release --bin platformd --bins) || {
    echo "FAIL: cargo build"; exit 1; }
fi
# llm-fake's manifest runs the release binary; make sure it exists.
[ -x platformd-rs/target/release/llm-fake ] || \
  (cd platformd-rs && cargo build --release -p darude-llm-fake)
# The egress scenario launches web-fetch under the grain bridge — a single
# static (musl) binary used by every tier (it must run inside an image rootfs
# too). Build it for the musl target if it isn't there yet.
BRIDGE=platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge
[ -x platformd-rs/target/release/web-fetch ] || \
  (cd platformd-rs && cargo build --release -p darude-web-fetch)
if [ ! -x "$BRIDGE" ]; then
  rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1 || true
  (cd platformd-rs && cargo build --release -p darude-egress-bridge --target x86_64-unknown-linux-musl)
fi

# The image-grain scenario (below) runs a real OCI-image grain whose app is a
# static busybox httpd. It must be *statically* linked to run inside the image
# rootfs (no host /usr there). Find one; the scenario self-skips if absent.
IMG_BUSYBOX=""
for b in /usr/bin/busybox /bin/busybox "$(command -v busybox 2>/dev/null || true)"; do
  [ -n "$b" ] && [ -x "$b" ] || continue
  if ! ldd "$b" >/dev/null 2>&1; then IMG_BUSYBOX="$b"; break; fi  # ldd fails ⇒ static
done

rm -rf "$DATA_DIR" "$COOKIES"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f "$RUNSC" 2>/dev/null || true
pkill -9 -f /darude/bin/ 2>/dev/null || true
sleep 1

# Rootless: the whole point is that platformd (hence runsc) need not be root.
# When we're root, drop platformd to a non-root user so runsc actually goes
# through its --rootless userns remap (the supervisor auto-enables --rootless
# off the effective uid). On a host where we can't drop, run as-is and skip
# the rootless assertion rather than fail the gate.
RUN_AS=""; EXPECT_ROOTLESS=0
if [ "$(id -u)" = "0" ]; then
  for u in "${DARUDE_E2E_USER:-}" ubuntu nobody; do
    [ -n "$u" ] && id "$u" >/dev/null 2>&1 && { RUN_AS="$u"; break; }
  done
  if [ -n "$RUN_AS" ] && command -v runuser >/dev/null 2>&1; then
    EXPECT_ROOTLESS=1
    echo "running platformd as non-root '$RUN_AS' (exercises rootless runsc)"
  else
    RUN_AS=""
    echo "NOTE: no non-root user/runuser available; platformd stays root, rootless path not exercised"
  fi
else
  EXPECT_ROOTLESS=1  # already non-root → supervisor auto-enables --rootless
fi

mkdir -p "$DATA_DIR"

# Image-grain fixtures (seeded before the chown so $RUN_AS owns them too):
#   - The OCI rootfs cache slot stage_image_rootfs() reads. Pre-seeding a
#     rootfs here (a static busybox + a known index page) makes the launch
#     hermetic — a cache hit, so the supervisor never shells out to
#     skopeo/umoci or touches a registry. The digest is the cache key only
#     (stage_image_rootfs doesn't verify it), so a fixed fake digest is fine.
#   - A throwaway app dir under the workspace with a `runtime: image` manifest,
#     installed via POST /api/apps.
IMG_HEX=0000000000000000000000000000000000000000000000000000000000000001
IMG_REF="darude.test/itest@sha256:$IMG_HEX"
IMG_ROOTFS="$DATA_DIR/runsc/images/sha256-$IMG_HEX/rootfs"
IMG_APP_DIR="apps/itest-image"
IMG_MARKER="DARUDE-IMAGE-INGRESS-OK"
if [ -n "$IMG_BUSYBOX" ]; then
  mkdir -p "$IMG_ROOTFS"/{bin,srv,tmp,etc} "$IMG_ROOTFS"/darude/{run,state,bin}
  cp "$IMG_BUSYBOX" "$IMG_ROOTFS/bin/busybox"
  echo "$IMG_MARKER" > "$IMG_ROOTFS/srv/index.html"
  rm -rf "$IMG_APP_DIR"
  mkdir -p "$IMG_APP_DIR"
  cat > "$IMG_APP_DIR/darude.app.yaml" <<YAML
id: itest-image
name: itest-image
version: 0.0.1
default_grain: app
grains:
  - id: app
    auto_start: true
    runtime:
      type: image
      image: "$IMG_REF"
      command: ["/bin/busybox", "httpd", "-f", "-v", "-p", "8080", "-h", "/srv"]
      port: 8080
    routes:
      - { path: /, type: http }
    requires:
      net: { egress: true }
YAML
fi

[ -n "$RUN_AS" ] && chown -R "$RUN_AS" "$DATA_DIR"

echo "runsc: $("$RUNSC" --version | head -1)"
# Parent shell expands these into literal env assignments (the values must be
# baked in: a runuser child won't inherit the parent's shell variables).
ENVV=(
  DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" DARUDE_WORKSPACE="$(pwd)" PATH="$PATH"
  DARUDE_DEFAULT_ISOLATION=gvisor DARUDE_RUNSC="$RUNSC"
  DARUDE_RUNSC_PLATFORM="${DARUDE_RUNSC_PLATFORM:-systrap}"
)
# Deliberately do NOT force DARUDE_RUNSC_IGNORE_CGROUPS: let the supervisor
# auto-detect a writable cgroup-v2 subtree and decide. Only pass it through if
# the operator set it explicitly (override).
[ -n "${DARUDE_RUNSC_IGNORE_CGROUPS:-}" ] && \
  ENVV+=(DARUDE_RUNSC_IGNORE_CGROUPS="$DARUDE_RUNSC_IGNORE_CGROUPS")
if [ -n "$RUN_AS" ]; then
  runuser -u "$RUN_AS" -- env "${ENVV[@]}" "$BIN" > "$LOG" 2>&1 &
else
  env "${ENVV[@]}" "$BIN" > "$LOG" 2>&1 &
fi
PLATFORMD_PID=$!
cleanup() {
  set +e
  kill "$PLATFORMD_PID" 2>/dev/null
  pkill -9 -f "$BIN" 2>/dev/null      # platformd may be a runuser grandchild
  pkill -9 -f "$RUNSC" 2>/dev/null
  rm -rf "$IMG_APP_DIR" 2>/dev/null   # throwaway image-grain manifest dir
  return 0
}
trap cleanup EXIT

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

# Launch the real llm-fake grain — non-compose, no egress → gVisor tier.
INSTANCE=$(launch_fake_llm "$COOKIES" "$PORT")
echo "launched llm-fake instance: $INSTANCE"

# Wait for ready.
READY=0
for i in $(seq 1 40); do
  sleep 1
  ST=$(curl -s -b "$COOKIES" "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
  if echo "$ST" | grep -q 'llm-fake=ready'; then READY=1; echo "statuses: $ST"; break; fi
done
[ "$READY" = 1 ] || { echo "FAIL: llm-fake never reached ready"; echo "--- log ---"; tail -30 "$LOG"; exit 1; }
echo "PASS: llm-fake reached ready under the gVisor tier"

# tracing colorizes even when writing to a file, so strip ANSI before
# matching structured fields like `runtime=Runsc`.
loggrep() { sed -r 's/\x1b\[[0-9;]*m//g' "$LOG" | grep -qE "$1"; }

# Assert it really went through the gVisor launcher + handshook.
loggrep 'runtime=Runsc' || { echo "FAIL: not launched under runtime=Runsc"; exit 1; }
echo "PASS: supervisor selected runtime=Runsc"

loggrep 'session opened.*llm\.chat\.v1' \
  || { echo "FAIL: session_bootstrap handshake didn't complete (no provides llm.chat.v1)"; tail -20 "$LOG"; exit 1; }
echo "PASS: real session_bootstrap completed across the gVisor boundary (provides llm.chat.v1)"

# And that runsc actually ran (defense against a silent fallback).
pgrep -f "$RUNSC" >/dev/null && echo "PASS: runsc sandbox process is live" || true

# Rootless: when platformd runs non-root, the supervisor must have launched
# runsc with --rootless (else the gofer fails on newuidmap). The log records
# the decision; the live runsc cmdline carries the flag.
if [ "$EXPECT_ROOTLESS" = 1 ]; then
  loggrep 'gvisor: runsc launch.*rootless=true' \
    || { echo "FAIL: platformd is non-root but runsc wasn't launched --rootless"; tail -20 "$LOG"; exit 1; }
  pgrep -af "$RUNSC" | grep -q -- '--rootless' \
    || { echo "FAIL: live runsc process missing --rootless"; exit 1; }
  echo "PASS: grain runs rootless (platformd as '${RUN_AS:-$(id -un)}', runsc --rootless)"
fi

# Cgroup limits: the supervisor auto-decides. The log records the call; we
# assert it made a coherent choice and report it. On a host with a delegated
# cgroup-v2 subtree it enforces (cgroupsPath set, no --ignore-cgroups); on one
# without (this container, or rootless w/o delegation) it falls back to
# --ignore-cgroups rather than hard-failing — that fallback is the property
# under test here.
loggrep 'gvisor: runsc launch.*ignore_cgroups=(true|false)' \
  || { echo "FAIL: supervisor logged no cgroup decision"; tail -20 "$LOG"; exit 1; }
if sed -r 's/\x1b\[[0-9;]*m//g' "$LOG" | grep -q 'gvisor: runsc launch.*ignore_cgroups=false'; then
  pgrep -af "$RUNSC" | grep -q -- '--ignore-cgroups' \
    && { echo "FAIL: chose to enforce but passed --ignore-cgroups"; exit 1; }
  echo "PASS: cgroup-v2 limits enforced (delegated subtree; cgroupsPath nested under platformd)"
else
  echo "PASS: no writable cgroup-v2 here → limits advisory via graceful --ignore-cgroups (no hard fail)"
fi

# The generated OCI bundle proves the bwrap-parity launcher ran: the host
# /usr is bound read-only (so interpreters + shared libs resolve), the
# workspace is bound at /darude/workspace, and the cwd is the grain's app
# dir — the plumbing a multi-arg / workspace-binary grain depends on. (docs/isolation-tiers.md)
BUNDLE=$(find "$DATA_DIR/instances" -name config.json -path '*/oci-bundle/*' 2>/dev/null | head -1)
[ -n "$BUNDLE" ] || { echo "FAIL: no OCI bundle config.json written"; exit 1; }
python3 - "$BUNDLE" <<'PY' || { echo "FAIL: OCI bundle missing bwrap-parity binds"; exit 1; }
import json, sys
c = json.load(open(sys.argv[1]))
dests = {m["destination"] for m in c["mounts"]}
assert "/usr" in dests, "host /usr not bound (interpreters/libs would be missing)"
assert "/darude/workspace" in dests, "workspace not bound at /darude/workspace"
assert c["process"]["cwd"].startswith("/darude/workspace/"), "cwd not in the app dir"
PY
echo "PASS: OCI bundle binds /usr + workspace with app-dir cwd (multi-arg/workspace-binary plumbing)"

# ---- Egress under gVisor ---------------------------------------------------
# Launch the real web-fetch grain (requires: net.egress). Under gVisor it
# runs inside its darude-egress-bridge: the bridge listens on 127.0.0.1
# (gVisor's netstack lo, up under --network=none) and splices to the host
# forward-proxy UDS through --host-uds=all. Reaching 'ready' means the
# bridge launched under runsc, spawned the inner grain, and the inner grain
# completed session_bootstrap (provides web.fetch.v1) across the boundary.
WF_INSTANCE=$(launch_app "$COOKIES" "$PORT" web-fetch)
echo "launched web-fetch instance: $WF_INSTANCE"
WF_READY=0
for i in $(seq 1 40); do
  sleep 1
  ST=$(curl -s -b "$COOKIES" "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
  if echo "$ST" | grep -q 'web-fetch=ready'; then WF_READY=1; echo "statuses: $ST"; break; fi
done
[ "$WF_READY" = 1 ] || { echo "FAIL: web-fetch never reached ready under gVisor egress"; tail -40 "$LOG"; exit 1; }
echo "PASS: egress grain reached ready under gVisor (bridge launched + handshook)"

loggrep 'session opened.*web\.fetch\.v1' \
  || { echo "FAIL: web-fetch session_bootstrap didn't complete"; tail -20 "$LOG"; exit 1; }
echo "PASS: web-fetch session_bootstrap completed across the gVisor boundary"

# Its OCI bundle proves the egress wiring: argv[0] is the bridge, the host
# forward-proxy UDS is reachable (the run dir carrying egress.sock is bound
# rw at /darude/run), and the host trust store is bound so the grain can
# verify TLS through the proxy tunnel.
WF_BUNDLE="$DATA_DIR/instances/$WF_INSTANCE/run/oci-bundle/config.json"
[ -f "$WF_BUNDLE" ] || { echo "FAIL: no OCI bundle for web-fetch"; exit 1; }
python3 - "$WF_BUNDLE" <<'PY' || { echo "FAIL: web-fetch bundle missing egress wiring"; exit 1; }
import json, sys
c = json.load(open(sys.argv[1]))
args = c["process"]["args"]
assert args and args[0].endswith("darude-egress-bridge"), f"argv0 not the egress bridge: {args[:1]}"
assert "--uds" in args and any(a.endswith("egress.sock") for a in args), "bridge not pointed at egress.sock"
m = {x["destination"]: x for x in c["mounts"]}
run = m.get("/darude/run"); assert run and "rw" in run["options"], "run dir (egress.sock) not bound rw"
env = dict(e.split("=", 1) for e in c["process"]["env"] if "=" in e)
assert env.get("HTTPS_PROXY", "").startswith("http://127.0.0.1:"), f"HTTPS_PROXY not at the bridge: {env.get('HTTPS_PROXY')}"
assert "/etc/ssl" in m, "host trust store not bound (TLS verification would fail)"
PY
echo "PASS: web-fetch bundle wires the egress bridge → host UDS + trust store"

# ---- Image packaging + ingress under gVisor --------------------------------
# Boot a real OCI-image grain: a static busybox httpd serving a known page,
# wrapped by the grain bridge for HTTP ingress (http.sock → 127.0.0.1:8080)
# and proxied egress. Proves the whole image path — stage_image_rootfs (a
# cache hit on the pre-seeded rootfs) → gvisor_oci_spec_image → runsc launch —
# the image rootfs shape (its own /usr, overlay-writable root, no host binds),
# and *live* ingress through the bridge. Self-skips without a static busybox.
if [ -z "$IMG_BUSYBOX" ]; then
  echo "SKIP: no static busybox (apt-get install busybox-static) → image-grain scenario"
else
  # Install + launch the image app (admin-only POST /api/apps installs from a
  # workspace dir and brings up its auto_start grains).
  INSTALL_RESP=$(curl -s -b "$COOKIES" -H 'content-type: application/json' \
    --data "{\"appDir\":\"$IMG_APP_DIR\"}" \
    -w '\n[http %{http_code}]' "http://localhost:$PORT/api/apps")
  echo "$INSTALL_RESP" | grep -q '\[http 2' \
    || { echo "FAIL: image app install (POST /api/apps): $INSTALL_RESP"; tail -30 "$LOG"; exit 1; }

  IMG_READY=0
  for i in $(seq 1 60); do
    sleep 1
    ST=$(curl -s -b "$COOKIES" "http://localhost:$PORT/api/instances" \
      | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
    if echo "$ST" | grep -q 'itest-image=ready'; then IMG_READY=1; echo "statuses: $ST"; break; fi
  done
  [ "$IMG_READY" = 1 ] || { echo "FAIL: image grain never reached ready"; tail -40 "$LOG"; exit 1; }
  echo "PASS: image grain reached ready under gVisor (busybox httpd in an OCI image)"

  IMG_INST=$(find_instance_by_app "$COOKIES" "$PORT" itest-image)

  # The OCI bundle proves the *image* launcher ran (not the binary one): the
  # image's own rootfs is the root (the cache slot), made overlay-writable; no
  # host /usr or workspace is bound; the bridge is bound in and carries both
  # ingress (--http-sock) and egress (--uds) flags.
  IMG_BUNDLE="$DATA_DIR/instances/$IMG_INST/run/oci-bundle/config.json"
  [ -f "$IMG_BUNDLE" ] || { echo "FAIL: no OCI bundle for image grain"; exit 1; }
  python3 - "$IMG_BUNDLE" <<'PY' || { echo "FAIL: image bundle wrong shape"; exit 1; }
import json, sys
c = json.load(open(sys.argv[1]))
root = c["root"]
assert "runsc/images/sha256-" in root["path"], f"root is not the image rootfs: {root['path']}"
assert root.get("readonly") is False, "image root should be overlay-writable (readonly=false)"
m = {x["destination"]: x for x in c["mounts"]}
assert "/usr" not in m, "image grain must NOT bind host /usr (it carries its own)"
assert "/darude/workspace" not in m, "image grain must NOT bind the workspace"
assert "/darude/bin/darude-egress-bridge" in m, "grain bridge not bound into the image"
for d in ("/darude/run", "/darude/state"):
    assert d in m and "rw" in m[d]["options"], f"{d} not bound rw"
args = c["process"]["args"]
assert args[0] == "/darude/bin/darude-egress-bridge", f"argv0 not the bridge: {args[:1]}"
assert "--http-sock" in args and "--http-to" in args, "ingress flags missing"
assert "--uds" in args and any(a.endswith("egress.sock") for a in args), "egress flags missing"
# The inner image command survives after the `--` separator.
i = args.index("--")
assert args[i+1:i+3] == ["/bin/busybox", "httpd"], f"inner cmd wrong: {args[i+1:i+3]}"
PY
  echo "PASS: image bundle has the image-rootfs shape + unified bridge (ingress + egress)"

  # Live ingress: dial the grain's http.sock directly (the path the per-grain
  # reverse proxy uses) — the bridge forwards it to busybox httpd inside the
  # image, which serves the known page. End-to-end proof of the in-image
  # ingress bridge across the gVisor boundary.
  HTTP_SOCK="$DATA_DIR/instances/$IMG_INST/run/http.sock"
  [ -S "$HTTP_SOCK" ] || { echo "FAIL: grain http.sock not bound at $HTTP_SOCK"; exit 1; }
  BODY=""
  for i in $(seq 1 15); do
    BODY=$(curl -s --unix-socket "$HTTP_SOCK" http://itest/ 2>/dev/null || true)
    echo "$BODY" | grep -q "$IMG_MARKER" && break
    sleep 1
  done
  echo "$BODY" | grep -q "$IMG_MARKER" \
    || { echo "FAIL: ingress through http.sock didn't reach busybox (got: $BODY)"; tail -40 "$LOG"; exit 1; }
  echo "PASS: live HTTP ingress — http.sock → bridge → busybox httpd in the image"
fi

kill -TERM $PLATFORMD_PID 2>/dev/null || true
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — supervisor launches a real grain under gVisor and completes the session handshake."
exit 0
