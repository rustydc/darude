#!/usr/bin/env bash
# Does gVisor mmap a gofer-backed host file? (docs/fs-caps.md)
#
# The companion to run-spike.sh. That one tested FUSE mounted *inside*
# the sandbox (hits gVisor's unimplemented FUSE-mmap, #3234). This one
# tests the OTHER path: the supervisor bind-mounts a plain host directory
# into the sandbox — exactly what a platform VOLUME is — and the app
# mmaps a file through gVisor's gofer/directfs, which has nothing to do
# with FUSE. Runs both MAP_PRIVATE and MAP_SHARED (sqlite uses shared),
# under runsc, with a native control.
set -uo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUNSC="${RUNSC:-$(command -v runsc || echo /usr/local/bin/runsc)}"
WORK="${WORK:-/tmp/gofer-mmap-spike}"
ROOTFS="$WORK/rootfs"; DATA="$WORK/data"; BUNDLE="$WORK/bundle"
SUDO="${SUDO:-sudo}"; [ "$(id -u)" = 0 ] && SUDO=""
log(){ printf '\n=== %s ===\n' "$*"; }

log "build"
( cd "$DIR" && cargo build --release --bin gofer-mmap ) || exit 1
BIN="$DIR/target/release/gofer-mmap"

log "host-side: write the deterministic 4 MiB file the sandbox will mmap"
rm -rf "$WORK"; mkdir -p "$ROOTFS/data" "$DATA"
"$BIN" --write "$DATA/big.bin"
cp "$BIN" "$ROOTFS/gofer-mmap"
for lib in $(ldd "$BIN" | grep -oP '/[^ ]+\.so[^ ]*'); do
  mkdir -p "$ROOTFS$(dirname "$lib")"; cp "$lib" "$ROOTFS$lib"
done

log "OCI bundle: bind-mount the host data dir at /data (ro) — the volume shape"
mkdir -p "$BUNDLE"; ( cd "$BUNDLE" && "$RUNSC" spec )
python3 - "$BUNDLE/config.json" "$ROOTFS" "$DATA" <<'PY'
import json, sys
cfg, rootfs, data = sys.argv[1:4]
c = json.load(open(cfg))
c['process']['args'] = ['/gofer-mmap', '/data/big.bin']
c['process']['terminal'] = False
c['root'] = {'path': rootfs, 'readonly': True}
c['mounts'] = [m for m in c.get('mounts', []) if m.get('destination') != '/data']
c['mounts'].append({'destination': '/data', 'type': 'bind', 'source': data,
                    'options': ['rw', 'bind']})
json.dump(c, open(cfg, 'w'), indent=2)
PY

log "run under gVisor (runsc)"
state="$WORK/state"; cid="gofer-mmap-$$"
$SUDO "$RUNSC" --root="$state" --platform=systrap --ignore-cgroups \
      --network=none --overlay2=none run --bundle="$BUNDLE" "$cid" 2>&1 | sed 's/^/  gvisor| /'
$SUDO "$RUNSC" --root="$state" delete --force "$cid" >/dev/null 2>&1 || true

log "native control (same binary, host kernel)"
"$BIN" "$DATA/big.bin" 2>&1 | sed 's/^/  native| /'

echo
gv="$($SUDO "$RUNSC" --root="$state" --platform=systrap --ignore-cgroups --network=none --overlay2=none \
      run --bundle="$BUNDLE" "gofer-mmap-v-$$" 2>&1 | grep -oE 'GOFER_MMAP_OK|GOFER_MMAP_FAIL' | head -1)"
$SUDO "$RUNSC" --root="$state" delete --force "gofer-mmap-v-$$" >/dev/null 2>&1 || true
echo "gVisor verdict: ${gv:-NO-MARKER}"
[ "$gv" = "GOFER_MMAP_OK" ] && echo "=> gVisor DOES mmap a gofer-backed host file (the volume/host-mount path)." \
                            || echo "=> gVisor does NOT mmap it — see output above."
