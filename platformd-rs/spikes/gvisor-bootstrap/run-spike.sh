#!/usr/bin/env bash
# gVisor bootstrap spike — end-to-end harness.
#
# Proves the one thing that de-risks a bwrap -> gVisor isolation tier for
# untrusted grains: a runsc-sandboxed grain can CREATE a UDS listener that
# the HOST can dial (the hard direction — Darude grains listen, platformd
# connects), and the exact RPC stack Darude uses (the vendored capnp-rpc
# fork, twoparty over a Unix socket) completes a bootstrap handshake +
# method call across the gVisor boundary, with --network=none.
#
# Mirrors Darude's grain shape: readonly rootfs + a writable, host-visible
# run dir bind-mounted in (where the session socket lands), no network, the
# socket as the single platform channel.
#
# Requires: runsc on PATH or at $RUNSC; a Rust toolchain + the `capnp`
# compiler to build the spike. Run as a user that can sudo runsc.
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUNSC="${RUNSC:-$(command -v runsc || echo /tmp/runsc)}"
WORK="${WORK:-/tmp/gvisor-spike}"
ROOTFS="$WORK/rootfs"
RUNDIR="$WORK/run"           # host side of the bind-mounted /darude/run
BUNDLE="$WORK/bundle"
STATE="$WORK/runsc-state"
SOCK="$RUNDIR/session.sock"
CID="gvisor-spike-$$"

# gVisor flags that matter (see README.md):
#   --host-uds=all     let the sandbox CREATE a host-visible UDS the host dials
#   --network=none     empty-netns analogue: the socket is the only channel
#   --platform=systrap unprivileged platform (no /dev/kvm needed)
#   --ignore-cgroups   tolerate hosts without a full cgroup-v2 hierarchy
RUNSC_FLAGS=(--root="$STATE" --platform=systrap --ignore-cgroups
             --network=none --host-uds=all --overlay2=none)

log(){ printf '\n=== %s ===\n' "$*"; }

[ -x "$RUNSC" ] || { echo "runsc not found (set \$RUNSC or put it on PATH)"; exit 1; }

log "build spike (cargo)"
( cd "$DIR" && cargo build --release )
GRAIN="$DIR/target/release/spike-grain"
HOST="$DIR/target/release/spike-host"

log "assemble readonly rootfs from the grain binary + its libs"
rm -rf "$WORK"; mkdir -p "$ROOTFS" "$RUNDIR"
cp "$GRAIN" "$ROOTFS/spike-grain"
for lib in $(ldd "$GRAIN" | grep -oP '/[^ ]+\.so[^ ]*'); do
  mkdir -p "$ROOTFS$(dirname "$lib")"; cp "$lib" "$ROOTFS$lib"
done

log "generate + patch the OCI bundle (Darude-shape)"
mkdir -p "$BUNDLE"; ( cd "$BUNDLE" && "$RUNSC" spec )
python3 - "$BUNDLE/config.json" "$ROOTFS" "$RUNDIR" <<'PY'
import json,sys
cfg,rootfs,rundir=sys.argv[1],sys.argv[2],sys.argv[3]
c=json.load(open(cfg))
c['process']['args']=['/spike-grain','/darude/run/session.sock']
c['process']['terminal']=False
c['root']={'path':rootfs,'readonly':True}
c['mounts']=[m for m in c.get('mounts',[]) if m.get('destination')!='/darude/run']
c['mounts'].append({'destination':'/darude/run','type':'bind','source':rundir,'options':['rw','bind']})
json.dump(c,open(cfg,'w'),indent=2)
PY

cleanup(){ sudo "$RUNSC" --root="$STATE" --ignore-cgroups kill "$CID" KILL 2>/dev/null || true
           sudo "$RUNSC" --root="$STATE" --ignore-cgroups delete --force "$CID" 2>/dev/null || true; }
trap cleanup EXIT

log "launch grain under runsc"
rm -f "$SOCK"
# shellcheck disable=SC2024  # log owned by the invoking user, on purpose
sudo "$RUNSC" "${RUNSC_FLAGS[@]}" run --bundle="$BUNDLE" "$CID" >"$WORK/grain.log" 2>&1 &

for _ in $(seq 1 80); do [ -S "$SOCK" ] && break; sleep 0.25; done
[ -S "$SOCK" ] || { echo "FAIL: sandbox-created socket never appeared on host"; cat "$WORK/grain.log"; exit 1; }
log "socket the SANDBOX created is visible on the host"; ls -l "$SOCK"

log "dial it from the host (outside the sandbox) and call hello()"
OUT="$(sudo "$HOST" "$SOCK")"; echo "$OUT"

log "grain log (executed inside gVisor)"; cat "$WORK/grain.log"

echo
if echo "$OUT" | grep -q SPIKE_OK && echo "$OUT" | grep -q 'uts="runsc"'; then
  echo "SPIKE PASS: capnp-rpc bootstrap completed across the gVisor boundary"
  echo "            (grain reported uts=runsc => gVisor kernel, not the host)"
else
  echo "SPIKE FAIL"; exit 1
fi
