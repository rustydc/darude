#!/usr/bin/env bash
# Run a REAL Darude grain (llm-fake) under gVisor/runsc and drive the REAL
# session_bootstrap handshake + an llm.chat.v1 call across the boundary.
#
# Closes the gvisor-bootstrap spike's main open item. Uses the production
# darude_sandbox::build_oci_config (via the `gen-bundle` bin) to make the
# bundle, and darude-wire's real schema (via `session-host`) to dial.
#
# Requires: runsc on PATH or at $RUNSC; a Rust toolchain + `capnp`; sudo.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PD="$(cd "$HERE/../.." && pwd)"            # platformd-rs
RUNSC="${RUNSC:-$(command -v runsc || echo /tmp/runsc)}"
WORK="${WORK:-/tmp/gvisor-session}"
ROOTFS="$WORK/rootfs"; RUNDIR="$WORK/run"; BUNDLE="$WORK/bundle"
STATE="$WORK/runsc-state"; SOCK="$RUNDIR/session.sock"; CID="gvisor-session-$$"

log(){ printf '\n=== %s ===\n' "$*"; }
[ -x "$RUNSC" ] || { echo "runsc not found (set \$RUNSC)"; exit 1; }

log "build llm-fake (real grain) + the harness bins"
( cd "$PD" && cargo build --release \
    -p darude-llm-fake -p darude-gvisor-session-spike )
FAKE="$PD/target/release/llm-fake"
GEN="$PD/target/release/gen-bundle"
HOST="$PD/target/release/session-host"

log "stage readonly rootfs: /darude/bin/llm-fake + its libs"
rm -rf "$WORK"; mkdir -p "$ROOTFS/darude/bin" "$RUNDIR" "$BUNDLE"
cp "$FAKE" "$ROOTFS/darude/bin/llm-fake"
for lib in $(ldd "$FAKE" | grep -oP '/[^ ]+\.so[^ ]*'); do
  mkdir -p "$ROOTFS$(dirname "$lib")"; cp "$lib" "$ROOTFS$lib"
done

log "generate config.json via darude_sandbox::build_oci_config (gen-bundle)"
"$GEN" "$ROOTFS" "$RUNDIR" "$BUNDLE/config.json"

cleanup(){ sudo "$RUNSC" --root="$STATE" --ignore-cgroups kill "$CID" KILL 2>/dev/null || true
           sudo "$RUNSC" --root="$STATE" --ignore-cgroups delete --force "$CID" 2>/dev/null || true; }
trap cleanup EXIT

log "launch llm-fake under runsc"
rm -f "$SOCK"
# Global flags from darude_sandbox::runsc_global_flags (kept in sync here).
# shellcheck disable=SC2024  # log owned by the invoking user, on purpose
sudo "$RUNSC" --root="$STATE" --platform=systrap --ignore-cgroups \
     --network=none --host-uds=all --overlay2=none \
     run --bundle="$BUNDLE" "$CID" >"$WORK/grain.log" 2>&1 &

for _ in $(seq 1 80); do [ -S "$SOCK" ] && break; sleep 0.25; done
[ -S "$SOCK" ] || { echo "FAIL: grain never bound session.sock"; cat "$WORK/grain.log"; exit 1; }
log "grain bound session.sock (host-visible)"; ls -l "$SOCK"

log "dial it from the host and run the real handshake + chat()"
OUT="$(sudo "$HOST" "$SOCK")"; echo "$OUT"

log "grain log (executed inside gVisor)"; cat "$WORK/grain.log"

echo
if echo "$OUT" | grep -q SESSION_SPIKE_OK; then
  echo "SESSION SPIKE PASS: real session_bootstrap + llm.chat.v1 across the gVisor boundary"
else
  echo "SESSION SPIKE FAIL"; exit 1
fi
