#!/usr/bin/env bash
# gVisor isolation-tier e2e — proves the SUPERVISOR's gVisor launch path,
# not just the standalone spike. Boots platformd WITHOUT setting
# DARUDE_DEFAULT_ISOLATION (gVisor is the shipped default — this script
# asserts exactly that), launches the real llm-fake grain, and
# asserts it reaches 'ready' under runtime=Runsc with the real
# session_bootstrap handshake completing (provides llm.chat.v1). Also
# asserts the generated OCI bundle carries the image-grain shape — the image
# is the rootfs, so NOTHING of the host is bound in and the root is
# overlay-writable. Then launches the real web-fetch egress grain to prove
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

# A skip is a pass on a dev box that simply lacks gVisor. On the CI gate it
# must not be: the gVisor tier is the shipped default, and a skip there
# means the platform's isolation boundary went untested while the job
# stayed green. DARUDE_E2E_REQUIRE_GVISOR=1 turns every skip into a FAIL.
REQUIRE=${DARUDE_E2E_REQUIRE_GVISOR:-0}
skip() {
  echo "SKIP: $*"
  if [ "$REQUIRE" = "1" ]; then
    echo "FAIL: DARUDE_E2E_REQUIRE_GVISOR=1 — the gVisor e2e must run here, not skip"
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

# Smoke-check that runsc can actually execute here. Some sandboxed CI
# runners ship/allow the binary but block the syscalls runsc needs
# (ptrace/seccomp/user-ns). The probe must mirror what the supervisor
# will do at launch: a non-root platformd runs runsc --rootless (a
# single-uid userns, no newuidmap), so a non-root probe must too —
# without it, runsc reaches for newuidmap, fails, and the whole e2e
# used to self-skip on every hosted runner (which run as a non-root
# user) while looking like an environment limitation.
IGNORE_FLAG=""; [ "$IGNORE_CGROUPS" = "1" ] && IGNORE_FLAG="--ignore-cgroups"
ROOTLESS_FLAG=""; [ "$(id -u)" != "0" ] && ROOTLESS_FLAG="--rootless"
if ! "$RUNSC" --platform="$PLATFORM" $IGNORE_FLAG $ROOTLESS_FLAG --network=none "do" true >/dev/null 2>&1; then
  skip "runsc present but can't execute here (platform=$PLATFORM, uid=$(id -u)); skipping gVisor e2e"
fi

DATA_DIR=${DARUDE_DATA_DIR:-/tmp/darude-gvisor-e2e-data}
PORT=${DARUDE_PORT:-7811}
LOG=${LOG:-/tmp/darude-gvisor-e2e.log}
COOKIES=/tmp/darude-gvisor-e2e.cookies
BIN=${BIN:-platformd-rs/target/release/platformd}

# shellcheck source=lib-e2e.sh
source "$(dirname "$0")/lib-e2e.sh"

if [ ! -x "$BIN" ]; then
  echo "rebuilding platformd..."
  (cd platformd-rs && cargo build --release --bin platformd --bins) || {
    echo "FAIL: cargo build"; exit 1; }
fi
# Every grain is an image: llm-fake and web-fetch launch from the archives
# scripts/pack-first-party.sh produces next to their manifests.
for a in platformd-rs/crates/apps/llm-fake/img.tar platformd-rs/crates/apps/web-fetch/img.tar; do
  [ -f "$a" ] || { echo "FAIL: missing $a — run scripts/pack-first-party.sh"; exit 1; }
done
# The egress scenario launches web-fetch under the grain bridge — one static
# (musl) binary, bound into whichever image rootfs needs it.
BRIDGE=platformd-rs/target/x86_64-unknown-linux-musl/release/darude-egress-bridge
if [ ! -x "$BRIDGE" ]; then
  rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1 || true
  (cd platformd-rs && cargo build --release -p darude-egress-bridge --target x86_64-unknown-linux-musl)
fi

# The image-grain scenario (below) builds a real local OCI image (no registry)
# from a static busybox httpd and installs it via `runtime.archive`, exercising
# stage_image_rootfs' skopeo-copy + digest-verify + umoci-unpack path. It needs
# a *static* busybox (to run in the image rootfs, which has no host /usr) plus
# skopeo + umoci; the scenario self-skips if any are absent.
IMG_BUSYBOX=""
for b in /usr/bin/busybox /bin/busybox "$(command -v busybox 2>/dev/null || true)"; do
  [ -n "$b" ] && [ -x "$b" ] || continue
  if ! ldd "$b" >/dev/null 2>&1; then IMG_BUSYBOX="$b"; break; fi  # ldd fails ⇒ static
done
IMG_TOOLS=1
for t in skopeo umoci; do command -v "$t" >/dev/null 2>&1 || IMG_TOOLS=0; done

e2e_rm_data_dir "$DATA_DIR"
rm -f "$COOKIES"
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

IMG_APP_DIR="apps/itest-image"   # throwaway image-grain app (built below)
IMG_MARKER="DARUDE-IMAGE-INGRESS-OK"

[ -n "$RUN_AS" ] && chown -R "$RUN_AS" "$DATA_DIR"

echo "runsc: $("$RUNSC" --version | head -1)"
# Parent shell expands these into literal env assignments (the values must be
# baked in: a runuser child won't inherit the parent's shell variables).
# No DARUDE_DEFAULT_ISOLATION here — gVisor is the platform default, and
# this e2e proves the flip (a regression back to host-kernel-by-default
# would fail the runtime=Runsc asserts below).
ENVV=(
  DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" DARUDE_WORKSPACE="$(pwd)" PATH="$PATH"
  DARUDE_RUNSC="$RUNSC"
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
  rm -rf "$IMG_APP_DIR" apps/itest-llmfake 2>/dev/null   # throwaway image-grain app dirs
  return 0
}
trap cleanup EXIT

for _ in $(seq 1 30); do
  sleep 1
  curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && break
done
SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || { echo "FAIL: no setup token"; cat "$LOG"; exit 1; }
curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "{\"token\":\"$SETUP_TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  "http://localhost:$PORT/setup" > /dev/null
echo "PASS: admin created"

# Launch the real llm-fake grain — no egress, no grant → gVisor tier.
INSTANCE=$(launch_fake_llm "$COOKIES" "$PORT")
echo "launched llm-fake instance: $INSTANCE"

# Wait for ready.
READY=0
for _ in $(seq 1 40); do
  sleep 1
  ST=$(curl -s -b "$COOKIES" "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
  if echo "$ST" | grep -q 'llm-fake=ready'; then READY=1; echo "statuses: $ST"; break; fi
done
[ "$READY" = 1 ] || { echo "FAIL: llm-fake never reached ready"; echo "--- log ---"; tail -30 "$LOG"; exit 1; }
echo "PASS: llm-fake reached ready under the gVisor tier"

# tracing colorizes even when writing to a file, so strip ANSI before
# matching structured fields like `runtime=Runsc`.
# grep reads to EOF (no -q): under pipefail, a -q early exit closes the pipe
# while sed still holds buffered output, sed dies on EPIPE, and a MATCHED
# pattern reports failure — a timing flake seen on hosted CI.
loggrep() { sed -r 's/\x1b\[[0-9;]*m//g' "$LOG" | grep -E "$1" >/dev/null; }

# Assert it really went through the gVisor launcher + handshook.
loggrep 'runtime=Runsc' || { echo "FAIL: not launched under runtime=Runsc"; exit 1; }
echo "PASS: supervisor selected runtime=Runsc"

# v1 grains log the session handshake with the provided interface;
# an ABI v2 grain's equivalent evidence is its registration announce
# (dial-in + announced llm.chat.v1 across the sandbox boundary).
loggrep '(session opened|platform channel opened|grain v2: announced).*llm\.chat\.v1' \
  || { echo "FAIL: grain handshake/registration didn't complete (no llm.chat.v1)"; tail -20 "$LOG"; exit 1; }
echo "PASS: real grain handshake completed across the gVisor boundary (llm.chat.v1)"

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
if sed -r 's/\x1b\[[0-9;]*m//g' "$LOG" | grep 'gvisor: runsc launch.*ignore_cgroups=false' >/dev/null; then
  pgrep -af "$RUNSC" | grep -q -- '--ignore-cgroups' \
    && { echo "FAIL: chose to enforce but passed --ignore-cgroups"; exit 1; }
  echo "PASS: cgroup-v2 limits enforced (delegated subtree; cgroupsPath nested under platformd)"
else
  echo "PASS: no writable cgroup-v2 here → limits advisory via graceful --ignore-cgroups (no hard fail)"
fi

# The generated OCI bundle proves the image-grain shape: the image IS the
# rootfs, so nothing of the host filesystem is bound in (no host /usr, no
# workspace) and the OCI root is overlay-writable rather than a mutated shared
# dir. Only the platform's run + state dirs are bound, both writable.
# (docs/isolation-tiers.md)
BUNDLE=$(find "$DATA_DIR/instances" -name config.json -path '*/oci-bundle/*' 2>/dev/null | head -1)
[ -n "$BUNDLE" ] || { echo "FAIL: no OCI bundle config.json written"; exit 1; }
python3 - "$BUNDLE" <<'PY' || { echo "FAIL: OCI bundle is not a self-contained image grain"; exit 1; }
import json, sys
c = json.load(open(sys.argv[1]))
dests = {m["destination"] for m in c["mounts"]}
assert "/usr" not in dests, "host /usr bound — the image should carry its own"
assert "/darude/workspace" not in dests, "workspace bound into an image grain"
assert not c["process"]["cwd"].startswith("/darude/workspace"), "cwd points into the workspace"
assert c["root"]["readonly"] is False, "image root should be overlay-writable"
rw = {m["destination"] for m in c["mounts"] if "rw" in m.get("options", [])}
assert {"/darude/run", "/darude/state"} <= rw, f"run+state not bound rw: {rw}"
PY
echo "PASS: OCI bundle is a self-contained image grain (no host binds, overlay-writable root)"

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
for _ in $(seq 1 40); do
  sleep 1
  ST=$(curl -s -b "$COOKIES" "http://localhost:$PORT/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
  if echo "$ST" | grep -q 'web-fetch=ready'; then WF_READY=1; echo "statuses: $ST"; break; fi
done
[ "$WF_READY" = 1 ] || { echo "FAIL: web-fetch never reached ready under gVisor egress"; tail -40 "$LOG"; exit 1; }
echo "PASS: egress grain reached ready under gVisor (bridge launched + handshook)"

loggrep '(session opened|platform channel opened|grain v2: announced).*web\.fetch\.v1' \
  || { echo "FAIL: web-fetch handshake/registration didn't complete"; tail -20 "$LOG"; exit 1; }
echo "PASS: web-fetch handshake completed across the gVisor boundary"

# Its OCI bundle proves the egress wiring: argv[0] is the bridge and the host
# forward-proxy UDS is reachable (the run dir carrying egress.sock is bound rw
# at /darude/run). No host trust store is bound — web-fetch links rustls with
# compiled-in webpki roots, so TLS through the proxy tunnel verifies with
# nothing from the host.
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
assert "/etc/ssl" not in m, "host trust store bound — the image should be self-contained"
PY
echo "PASS: web-fetch bundle wires the egress bridge → host UDS (no host trust store)"

# ---- Image packaging + ingress under gVisor --------------------------------
# Build a real local OCI image (no registry) from a static busybox httpd, then
# install it via `runtime.archive`. Exercises the whole image path for real:
# stage_image_rootfs' skopeo-copy + digest-verify + umoci-unpack →
# gvisor_oci_spec_image → runsc launch; the image rootfs shape (its own /usr,
# overlay-writable root, no host binds); and *live* HTTP ingress through the
# grain bridge. Self-skips without static busybox + skopeo + umoci.
if [ -z "$IMG_BUSYBOX" ] || [ "$IMG_TOOLS" != 1 ]; then
  echo "SKIP: need static busybox + skopeo + umoci → image-grain scenario"
  [ "$REQUIRE" = "1" ] && { echo "FAIL: DARUDE_E2E_REQUIRE_GVISOR=1 — image-grain scenario must run"; exit 1; }
else
  # Build an OCI image from a busybox rootfs: umoci layout → populate rootfs →
  # repack → oci-archive in the app dir. Pin the manifest to the *built* digest
  # so stage_image_rootfs verifies it (a mismatch would fail the launch).
  rm -rf "$IMG_APP_DIR"; mkdir -p "$IMG_APP_DIR"
  IMG_BUILD=$(mktemp -d)
  umoci init --layout "$IMG_BUILD/L" >/dev/null
  umoci new --image "$IMG_BUILD/L:img" >/dev/null
  umoci unpack --rootless --image "$IMG_BUILD/L:img" "$IMG_BUILD/bundle" >/dev/null
  mkdir -p "$IMG_BUILD/bundle/rootfs/bin" "$IMG_BUILD/bundle/rootfs/srv"
  cp "$IMG_BUSYBOX" "$IMG_BUILD/bundle/rootfs/bin/busybox"
  echo "$IMG_MARKER" > "$IMG_BUILD/bundle/rootfs/srv/index.html"
  umoci repack --image "$IMG_BUILD/L:img" "$IMG_BUILD/bundle" >/dev/null
  IMG_DIGEST=$(python3 -c "import json;print(json.load(open('$IMG_BUILD/L/index.json'))['manifests'][0]['digest'])")
  skopeo copy "oci:$IMG_BUILD/L:img" "oci-archive:$IMG_APP_DIR/img.tar" >/dev/null 2>&1
  rm -rf "$IMG_BUILD"
  cat > "$IMG_APP_DIR/darude.app.yaml" <<YAML
id: itest-image
name: itest-image
version: 0.0.1
runtime:
  type: image
  image: "darude.test/itest@$IMG_DIGEST"
  archive: "img.tar"
  command: ["/bin/busybox", "httpd", "-f", "-v", "-p", "8080", "-h", "/srv"]
  port: 8080
routes:
  - { path: /, type: http }
requires:
  net: { egress: true }
YAML
  # The app dir holds the image bytes; make it readable by the (non-root)
  # platformd user that will skopeo-copy them.
  [ -n "$RUN_AS" ] && chmod -R a+rX "$IMG_APP_DIR"
  # Install + launch by *uploading* the package: a tar of the app dir (manifest
  # + img.tar) streamed to POST /api/apps/upload, which extracts it into the
  # platform's data dir and installs it (external, image-only) — no registry,
  # no workspace write. This exercises the upload route + external install end
  # to end.
  PKG_TARBALL=$(mktemp --suffix=.tgz)
  tar -czf "$PKG_TARBALL" -C "$IMG_APP_DIR" .
  INSTALL_RESP=$(curl -s -b "$COOKIES" -H 'content-type: application/octet-stream' \
    --data-binary @"$PKG_TARBALL" \
    -w '\n[http %{http_code}]' "http://localhost:$PORT/api/apps/upload")
  rm -f "$PKG_TARBALL"
  echo "$INSTALL_RESP" | grep -q '\[http 2' \
    || { echo "FAIL: image app upload (POST /api/apps/upload): $INSTALL_RESP"; tail -30 "$LOG"; exit 1; }
  echo "PASS: package uploaded as a tarball + installed (no registry, no workspace write)"

  IMG_READY=0
  for _ in $(seq 1 60); do
    sleep 1
    ST=$(curl -s -b "$COOKIES" "http://localhost:$PORT/api/instances" \
      | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
    if echo "$ST" | grep -q 'itest-image=ready'; then IMG_READY=1; echo "statuses: $ST"; break; fi
  done
  [ "$IMG_READY" = 1 ] || { echo "FAIL: image grain never reached ready"; tail -40 "$LOG"; exit 1; }
  # Reaching ready means stage_image_rootfs copied the local archive, the
  # staged manifest digest matched the pin (verify passed), umoci unpacked it,
  # and runsc launched the result.
  echo "PASS: image staged from local archive + digest-verified, grain ready under gVisor"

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
  for _ in $(seq 1 15); do
    BODY=$(curl -s --unix-socket "$HTTP_SOCK" http://itest/ 2>/dev/null || true)
    echo "$BODY" | grep -q "$IMG_MARKER" && break
    sleep 1
  done
  echo "$BODY" | grep -q "$IMG_MARKER" \
    || { echo "FAIL: ingress through http.sock didn't reach busybox (got: $BODY)"; tail -40 "$LOG"; exit 1; }
  echo "PASS: live HTTP ingress — http.sock → bridge → busybox httpd in the image"
fi

# ---- The upload path with a freshly packed scratch image (the OCI packer) ---
# Pack llm-fake static-musl into a `FROM scratch` OCI image with
# scripts/pack-oci.sh (daemonless: umoci + skopeo, no Docker) and install it by
# *upload* rather than from the workspace. Proves the packer's output is a real,
# launchable grain — a capnp grain (provides llm.chat.v1), not just an HTTP app
# — digest-pinned, staged + verified, and handshaking across the gVisor
# boundary from a package the workspace never held.
LF_MUSL=platformd-rs/target/x86_64-unknown-linux-musl/release/llm-fake
if [ "$IMG_TOOLS" != 1 ]; then
  echo "SKIP: need skopeo + umoci → packed-image scenario"
  [ "$REQUIRE" = "1" ] && { echo "FAIL: DARUDE_E2E_REQUIRE_GVISOR=1 — packed-image scenario must run"; exit 1; }
else
  # Always rebuild (incremental = cheap): a stale musl binary from
  # before a runtime/wire change fails the handshake in confusing ways.
  (cd platformd-rs && cargo build --release -p darude-llm-fake --target x86_64-unknown-linux-musl)
  LF_APP="apps/itest-llmfake"
  rm -rf "$LF_APP"; mkdir -p "$LF_APP"
  LF_DIGEST=$(bash scripts/pack-oci.sh --bin "$LF_MUSL" --out "$LF_APP/img.tar" --at /llm-fake --name darude.local/llm-fake --strip)
  cat > "$LF_APP/darude.app.yaml" <<YAML
id: itest-llmfake
name: itest-llmfake
version: 0.0.1
rights: [complete]
runtime:
  type: image
  image: "darude.local/llm-fake@$LF_DIGEST"
  archive: "img.tar"
  command: ["/llm-fake"]
routes: []
api: llm.chat.v1
YAML
  [ -n "$RUN_AS" ] && chmod -R a+rX "$LF_APP"
  LF_TGZ=$(mktemp --suffix=.tgz); tar -czf "$LF_TGZ" -C "$LF_APP" .
  LF_RESP=$(curl -s -b "$COOKIES" -H 'content-type: application/octet-stream' \
    --data-binary @"$LF_TGZ" -w '\n[http %{http_code}]' "http://localhost:$PORT/api/apps/upload")
  rm -f "$LF_TGZ"
  echo "$LF_RESP" | grep -q '\[http 2' || { echo "FAIL: llm-fake image upload: $LF_RESP"; tail -30 "$LOG"; exit 1; }
  echo "PASS: packed llm-fake scratch image uploaded ($(du -h "$LF_APP/img.tar" | cut -f1) archive)"
  rm -rf "$LF_APP"
  LF_READY=0
  for _ in $(seq 1 60); do
    sleep 1
    ST=$(curl -s -b "$COOKIES" "http://localhost:$PORT/api/instances" \
      | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
    if echo "$ST" | grep -q 'itest-llmfake=ready'; then LF_READY=1; break; fi
  done
  [ "$LF_READY" = 1 ] || { echo "FAIL: packed llm-fake image never reached ready"; tail -40 "$LOG"; exit 1; }
  echo "PASS: packed first-party grain (llm-fake) ready as a scratch image under runsc"
  # The registration announce completed for the *image* instance: a
  # second llm.chat.v1 surface beyond the catalog llm-fake at the top.
  # (The mixed-fleet leg died with graveyard stage 3 — the v1 session
  # ABI is retired, so the uploaded fixture registers v2 like the
  # catalog grain.)
  N=$(sed -r 's/\x1b\[[0-9;]*m//g' "$LOG" \
    | grep -cE '(session opened|platform channel opened|grain v2: announced).*llm\.chat\.v1' || true)
  [ "${N:-0}" -ge 2 ] \
    || { echo "FAIL: image llm-fake didn't complete its handshake (llm.chat.v1 surfaces=$N)"; tail -20 "$LOG"; exit 1; }
  echo "PASS: uploaded llm-fake image handshakes llm.chat.v1 across the gVisor boundary"
fi

# ---- A seeded catalog grain, now image-packaged ----------------------------
# cap-echo is a real first-party manifest converted to runtime: image. Build +
# pack its archive (as the build/dev-setup would), launch it from the *seeded
# catalog* (not an ad-hoc upload), and assert it boots as an image under runsc
# with its capnp handshake — proving the catalog conversion end to end.
if [ "$IMG_TOOLS" != 1 ]; then
  echo "SKIP: need skopeo + umoci → seeded-catalog-image scenario"
  [ "$REQUIRE" = "1" ] && { echo "FAIL: DARUDE_E2E_REQUIRE_GVISOR=1 — seeded-catalog-image scenario must run"; exit 1; }
else
  [ -x platformd-rs/target/x86_64-unknown-linux-musl/release/cap-echo ] \
    || (cd platformd-rs && cargo build --release -p darude-cap-echo --target x86_64-unknown-linux-musl)
  bash scripts/pack-oci.sh --bin platformd-rs/target/x86_64-unknown-linux-musl/release/cap-echo \
    --out platformd-rs/crates/apps/cap-echo/img.tar --at /cap-echo --name darude.local/cap-echo --strip >/dev/null
  CE=$(launch_app "$COOKIES" "$PORT" cap-echo)
  CE_READY=0
  for _ in $(seq 1 60); do
    sleep 1
    ST=$(curl -s -b "$COOKIES" "http://localhost:$PORT/api/instances" \
      | python3 -c "import sys,json;a=json.load(sys.stdin);print(','.join(f\"{i['name']}={i['status']}\" for i in a))")
    if echo "$ST" | grep -q 'cap-echo=ready'; then CE_READY=1; break; fi
  done
  [ "$CE_READY" = 1 ] || { echo "FAIL: seeded image cap-echo never reached ready"; tail -40 "$LOG"; exit 1; }
  CE_BUNDLE="$DATA_DIR/instances/$CE/run/oci-bundle/config.json"
  python3 - "$CE_BUNDLE" <<'PY' || { echo "FAIL: cap-echo not launched as an image"; exit 1; }
import json, sys
c = json.load(open(sys.argv[1]))
assert "runsc/images/sha256-" in c["root"]["path"], f"cap-echo root not an image rootfs: {c['root']['path']}"
assert "/usr" not in {m["destination"] for m in c["mounts"]}, "image grain must not bind host /usr"
PY
  echo "PASS: seeded first-party manifest (cap-echo) boots as an image under runsc — catalog conversion works"
fi

kill -TERM $PLATFORMD_PID 2>/dev/null || true
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — supervisor launches a real grain under gVisor and completes the session handshake."
exit 0
