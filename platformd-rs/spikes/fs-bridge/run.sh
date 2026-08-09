#!/usr/bin/env bash
# Prove the host-side fs-bridge end to end with REAL fs.v1 wire calls:
#
#   fs-serve (a dir, served as fs.v1 over a UDS)
#      ▲  fs.v1 capnp RPC
#   fs-bridge (FUSE mount on the host, translating FUSE ops -> fs.v1)
#      ▲  gofer
#   gVisor sandbox: reads + mmaps /data/big.bin
#
# The consumer is the proven gofer-mmap verifier from ../gvisor-fuse
# (deterministic 4 MiB, MAP_PRIVATE + MAP_SHARED, byte-exact). If it
# passes, a real fs.v1 provider is mountable by a gVisor consumer via a
# host-side bridge — the docs/fs-caps.md v2 architecture, working.
set -uo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUNSC="${RUNSC:-$(command -v runsc || echo /usr/local/bin/runsc)}"
GVFUSE="$DIR/../gvisor-fuse"
WORK="${WORK:-/tmp/fs-bridge-spike}"
DATA="$WORK/data"; MNT="$WORK/mnt"; ROOTFS="$WORK/rootfs"; BUNDLE="$WORK/bundle"
SOCK="$WORK/fs.sock"
SUDO="${SUDO:-sudo}"; [ "$(id -u)" = 0 ] && SUDO=""
log(){ printf '\n=== %s ===\n' "$*"; }

log "build fs-serve + fs-bridge, and the gofer-mmap verifier"
( cd "$DIR" && cargo build --release ) || exit 1
( cd "$GVFUSE" && cargo build --release --bin gofer-mmap ) || exit 1
SERVE="$DIR/target/release/fs-serve"
BRIDGE="$DIR/target/release/fs-bridge"
VERIFY="$GVFUSE/target/release/gofer-mmap"

rm -rf "$WORK"; mkdir -p "$DATA/sub" "$MNT" "$ROOTFS/data"
log "populate the provider's directory"
"$VERIFY" --write "$DATA/big.bin"          # deterministic 4 MiB
echo "hello from fs.v1" > "$DATA/sub/hello.txt"

SRVPID=""; BRPID=""
cleanup(){
  $SUDO "$RUNSC" --root="$WORK/state" delete --force "$CID" >/dev/null 2>&1 || true
  fusermount -u "$MNT" 2>/dev/null || $SUDO umount "$MNT" 2>/dev/null || true
  [ -n "$BRPID" ] && kill "$BRPID" 2>/dev/null || true
  [ -n "$SRVPID" ] && kill "$SRVPID" 2>/dev/null || true
}
trap cleanup EXIT

log "start fs.v1 server (serves $DATA)"
"$SERVE" "$SOCK" "$DATA" >"$WORK/serve.log" 2>&1 &
SRVPID=$!
for _ in $(seq 1 40); do [ -S "$SOCK" ] && break; sleep 0.25; done
[ -S "$SOCK" ] || { echo "FAIL: fs.v1 socket never appeared"; cat "$WORK/serve.log"; exit 1; }

log "start fs-bridge (host FUSE mount at $MNT, translating to fs.v1)"
"$BRIDGE" "$SOCK" "$MNT" >"$WORK/bridge.log" 2>&1 &
BRPID=$!
for _ in $(seq 1 40); do mountpoint -q "$MNT" && break; sleep 0.25; done
mountpoint -q "$MNT" || { echo "FAIL: bridge mount never came up"; cat "$WORK/bridge.log"; exit 1; }

log "native sanity: readdir + read through the bridge (real fs.v1 calls)"
echo "  ls $MNT: $(ls "$MNT" | tr '\n' ' ')"
echo "  cat sub/hello.txt: $(cat "$MNT/sub/hello.txt")"
if cmp -s "$MNT/big.bin" "$DATA/big.bin"; then echo "  cmp big.bin: identical"; else echo "  cmp big.bin: DIFFERS"; fi
"$VERIFY" "$MNT/big.bin" 2>&1 | sed 's/^/  native| /'

log "assemble rootfs + bundle (bind-mount the bridge mount -> /data)"
cp "$VERIFY" "$ROOTFS/gofer-mmap"
for lib in $(ldd "$VERIFY" | grep -oP '/[^ ]+\.so[^ ]*'); do
  mkdir -p "$ROOTFS$(dirname "$lib")"; cp "$lib" "$ROOTFS$lib"
done
mkdir -p "$BUNDLE"; ( cd "$BUNDLE" && "$RUNSC" spec )
python3 - "$BUNDLE/config.json" "$ROOTFS" "$MNT" <<'PY'
import json, sys
cfg, rootfs, mnt = sys.argv[1:4]
c = json.load(open(cfg))
c['process']['args'] = ['/gofer-mmap', '/data/big.bin']
c['process']['terminal'] = False
c['root'] = {'path': rootfs, 'readonly': True}
c['mounts'] = [m for m in c.get('mounts', []) if m.get('destination') != '/data']
c['mounts'].append({'destination': '/data', 'type': 'bind', 'source': mnt,
                    'options': ['rw', 'bind']})
json.dump(c, open(cfg, 'w'), indent=2)
PY

log "run the consumer under gVisor (mmap of an fs.v1-backed file via bridge+gofer)"
CID="fs-bridge-$$"
$SUDO "$RUNSC" --root="$WORK/state" --platform=systrap --ignore-cgroups \
      --network=none --overlay2=none run --bundle="$BUNDLE" "$CID" >"$WORK/consumer.log" 2>&1
$SUDO "$RUNSC" --root="$WORK/state" delete --force "$CID" >/dev/null 2>&1 || true
sed 's/^/  gvisor| /' "$WORK/consumer.log"
gv="$(grep -oE 'GOFER_MMAP_OK|GOFER_MMAP_FAIL' "$WORK/consumer.log" | head -1 || true)"

echo
echo "gVisor verdict: ${gv:-NO-MARKER}"
if [ "$gv" = "GOFER_MMAP_OK" ]; then
  echo "SPIKE PASS: a gVisor consumer read+mmap'd a file served over fs.v1"
  echo "            through a host-side fs-bridge — v2 architecture validated."
  exit 0
else
  echo "SPIKE FAIL — see logs in $WORK"
  exit 1
fi
