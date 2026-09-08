#!/usr/bin/env bash
# Can a gVisor sandbox mmap a file backed by a HOST FUSE fs, read through
# the gofer? (docs/fs-caps.md — the "mount the fs-bridge host-side"
# architecture for grain-served providers.)
#
# This is the residual left by gofer-mmap.sh (which used a plain host
# dir). Here the host path is itself a FUSE mount:
#
#   host:  fuse-spike --serve /tmp/hostfuse/mnt   (a FUSE server, mounted)
#   gVisor: bind-mount that host path -> /data; mmap /data/big.bin
#
# If mmap works, the sandbox's page faults travel gofer -> host mmap ->
# FUSE_READ back to our host server (visible with FUSE_TRACE=1), and the
# host-side-mount architecture is validated for gVisor incl. mmap.
set -uo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUNSC="${RUNSC:-$(command -v runsc || echo /usr/local/bin/runsc)}"
WORK="${WORK:-/tmp/hostfuse-gofer}"
ROOTFS="$WORK/rootfs"; HMNT="$WORK/hostfuse"; BUNDLE="$WORK/bundle"
SUDO="${SUDO:-sudo}"; [ "$(id -u)" = 0 ] && SUDO=""
log(){ printf '\n=== %s ===\n' "$*"; }

log "build"
( cd "$DIR" && cargo build --release --bin fuse-spike --bin gofer-mmap ) || exit 1
SRV="$DIR/target/release/fuse-spike"
CONS="$DIR/target/release/gofer-mmap"

rm -rf "$WORK"; mkdir -p "$ROOTFS/data" "$HMNT"

log "stand up a HOST FUSE mount (fuse-spike --serve)"
FUSE_TRACE=1 "$SRV" --serve "$HMNT" >"$WORK/server.log" 2>&1 &
SRVPID=$!
cleanup(){
  $SUDO "$RUNSC" --root="$WORK/state" delete --force "$CID" >/dev/null 2>&1 || true
  fusermount -u "$HMNT" 2>/dev/null || $SUDO umount "$HMNT" 2>/dev/null || true
  kill "$SRVPID" 2>/dev/null || true
}
trap cleanup EXIT
for _ in $(seq 1 40); do mountpoint -q "$HMNT" && break; sleep 0.25; done
if ! mountpoint -q "$HMNT"; then echo "FAIL: host FUSE mount never came up"; cat "$WORK/server.log"; exit 1; fi
n=0; for f in "$HMNT"/*big.bin*; do [ -e "$f" ] && n=$((n + 1)); done
echo "host FUSE mount up: $n big.bin present"

log "assemble rootfs + bundle (bind-mount the HOST FUSE path -> /data)"
cp "$CONS" "$ROOTFS/gofer-mmap"
for lib in $(ldd "$CONS" | grep -oP '/[^ ]+\.so[^ ]*'); do
  mkdir -p "$ROOTFS$(dirname "$lib")"; cp "$lib" "$ROOTFS$lib"
done
mkdir -p "$BUNDLE"; ( cd "$BUNDLE" && "$RUNSC" spec )
python3 - "$BUNDLE/config.json" "$ROOTFS" "$HMNT" <<'PY'
import json, sys
cfg, rootfs, hmnt = sys.argv[1:4]
c = json.load(open(cfg))
c['process']['args'] = ['/gofer-mmap', '/data/big.bin']
c['process']['terminal'] = False
c['root'] = {'path': rootfs, 'readonly': True}
c['mounts'] = [m for m in c.get('mounts', []) if m.get('destination') != '/data']
c['mounts'].append({'destination': '/data', 'type': 'bind', 'source': hmnt,
                    'options': ['rw', 'bind']})
json.dump(c, open(cfg, 'w'), indent=2)
PY

log "run the consumer under gVisor (mmap of a host-FUSE-backed file via gofer)"
CID="hostfuse-gofer-$$"
$SUDO "$RUNSC" --root="$WORK/state" --platform=systrap --ignore-cgroups \
      --network=none --overlay2=none run --bundle="$BUNDLE" "$CID" >"$WORK/consumer.log" 2>&1
$SUDO "$RUNSC" --root="$WORK/state" delete --force "$CID" >/dev/null 2>&1 || true
sed 's/^/  gvisor| /' "$WORK/consumer.log"
gv="$(grep -oE 'GOFER_MMAP_OK|GOFER_MMAP_FAIL' "$WORK/consumer.log" | head -1 || true)"

log "host FUSE server trace: did the sandbox's mmap faults reach the server?"
# FUSE_READ requests from the sandbox's mmap page faults land here; the
# host-side `ls` above accounts for the lookup/readdir/root-getattr.
reads="$(grep -c 'SRV: read ino=3' "$WORK/server.log" || true)"
echo "  FUSE_READ requests for the mmap'd file (ino=3): $reads"
grep -E 'SRV: read ino=3' "$WORK/server.log" | grep -oE 'offset=[0-9]+' \
  | sort -t= -k2 -n | uniq | head -3 | sed 's/^/  first offsets: /'

echo
echo "gVisor verdict: ${gv:-NO-MARKER}"
if [ "$gv" = "GOFER_MMAP_OK" ]; then
  echo "=> gVisor mmaps a HOST-FUSE-backed file through the gofer."
  echo "   'Mount the fs-bridge host-side' is validated for gVisor, mmap incl."
else
  echo "=> gVisor did NOT mmap the host-FUSE-backed file — see logs above."
  echo "   (Then host-side mounts serve read but not mmap of FUSE-backed files.)"
fi
