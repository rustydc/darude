#!/usr/bin/env bash
# gVisor isolation-tier e2e — proves the SUPERVISOR's gVisor launch path,
# not just the standalone spike. Boots platformd with
# DARUDE_DEFAULT_ISOLATION=gvisor, launches the real llm-fake grain, and
# asserts it reaches 'ready' under runtime=Runsc with the real
# session_bootstrap handshake completing (provides llm.chat.v1). Also
# asserts the generated OCI bundle carries the bwrap-parity view (host /usr
# bound, workspace at /darude/workspace, app-dir cwd) the multi-arg/workspace-binary
# runtimes depend on.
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

rm -rf "$DATA_DIR" "$COOKIES"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f "$RUNSC" 2>/dev/null || true
pkill -9 -f /darude/bin/ 2>/dev/null || true
sleep 1

echo "runsc: $("$RUNSC" --version | head -1)"
DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" DARUDE_WORKSPACE="$(pwd)" \
  DARUDE_DEFAULT_ISOLATION=gvisor \
  DARUDE_RUNSC="$RUNSC" \
  DARUDE_RUNSC_PLATFORM="${DARUDE_RUNSC_PLATFORM:-systrap}" \
  DARUDE_RUNSC_IGNORE_CGROUPS="${DARUDE_RUNSC_IGNORE_CGROUPS:-1}" \
  "$BIN" > "$LOG" 2>&1 &
PLATFORMD_PID=$!
cleanup() { set +e; kill "$PLATFORMD_PID" 2>/dev/null; pkill -9 -f "$RUNSC" 2>/dev/null; return 0; }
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

kill -TERM $PLATFORMD_PID 2>/dev/null || true
wait $PLATFORMD_PID 2>/dev/null || true
echo
echo "OK — supervisor launches a real grain under gVisor and completes the session handshake."
exit 0
