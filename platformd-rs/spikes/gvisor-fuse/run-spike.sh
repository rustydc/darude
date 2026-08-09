#!/usr/bin/env bash
# gVisor FUSE consumer spike — end-to-end harness (docs/fs-caps.md v2).
#
# Answers the make-or-break unknown for the v2 mount plane: can a grain
# be a FUSE *consumer* under our two isolation tiers? A userspace FUSE
# server runs INSIDE the sandbox, mounts a filesystem via mount(2), and a
# consumer in the same sandbox does readdir + a full 4 MiB sequential
# read + an mmap sweep through the mount, verifying every byte. mmap over
# FUSE is the historically shaky path and the one media/sqlite consumers
# need.
#
# Runs the SAME OCI bundle under BOTH runtimes so the result is a direct
# comparison:
#   * runsc (gVisor)  — the default untrusted tier
#   * crun            — the host-kernel tier (real Linux FUSE)
#
# Findings baked into the assertions below (see README.md): crun serves
# all ops; gVisor mounts + completes INIT + the root getattr but does NOT
# forward VFS ops to the server (they ENOSYS at the sentry), so a FUSE
# consumer is not viable on the gVisor tier today.
#
# Requires: runsc and crun on PATH (or $RUNSC/$CRUN); a Rust toolchain.
# Run as (or via sudo to) a user that can run the runtimes.
set -uo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUNSC="${RUNSC:-$(command -v runsc || echo /usr/local/bin/runsc)}"
CRUN="${CRUN:-$(command -v crun || echo /usr/bin/crun)}"
WORK="${WORK:-/tmp/gvisor-fuse-spike}"
ROOTFS="$WORK/rootfs"
BUNDLE="$WORK/bundle"
SUDO="${SUDO:-sudo}"; [ "$(id -u)" = 0 ] && SUDO=""

log(){ printf '\n=== %s ===\n' "$*"; }

log "build spike (cargo)"
( cd "$DIR" && cargo build --release ) || exit 1
BIN="$DIR/target/release/fuse-spike"

log "assemble readonly rootfs from the spike binary + its libs"
rm -rf "$WORK"; mkdir -p "$ROOTFS/mnt/fuse"
cp "$BIN" "$ROOTFS/fuse-spike"
for lib in $(ldd "$BIN" | grep -oP '/[^ ]+\.so[^ ]*'); do
  mkdir -p "$ROOTFS$(dirname "$lib")"; cp "$lib" "$ROOTFS$lib"
done

log "generate + patch the OCI bundle (runtime-agnostic)"
mkdir -p "$BUNDLE"; ( cd "$BUNDLE" && "$RUNSC" spec )
FUSE_TRACE="${FUSE_TRACE:-}" python3 - "$BUNDLE/config.json" "$ROOTFS" <<'PY'
import json, os, sys
cfg, rootfs = sys.argv[1], sys.argv[2]
c = json.load(open(cfg))
c['process']['args'] = ['/fuse-spike', '/mnt/fuse']
c['process']['terminal'] = False
env = c['process'].setdefault('env', [])
if os.environ.get('FUSE_TRACE'):
    env.append('FUSE_TRACE=1')
# The FUSE consumer calls mount(2), gated on CAP_SYS_ADMIN (sandbox-
# scoped, not host root). In the real design the fs-bridge grain's
# manifest declares this cap (as workspace grains declare CAP_SETUID),
# or the supervisor sets the mount up around the grain.
caps = c['process'].setdefault('capabilities', {})
for k in ('bounding', 'effective', 'permitted', 'inheritable', 'ambient'):
    lst = caps.setdefault(k, [])
    if 'CAP_SYS_ADMIN' not in lst:
        lst.append('CAP_SYS_ADMIN')
c['root'] = {'path': rootfs, 'readonly': True}
# /dev/fuse: the guest needs the node to open(). Declare it + allow it
# through any device cgroup filter.
lx = c.setdefault('linux', {})
devs = lx.setdefault('devices', [])
if not any(d.get('path') == '/dev/fuse' for d in devs):
    devs.append({'path': '/dev/fuse', 'type': 'c', 'major': 10, 'minor': 229,
                 'fileMode': 0o666, 'uid': 0, 'gid': 0})
res = lx.setdefault('resources', {})
res.setdefault('devices', []).insert(
    0, {'allow': True, 'type': 'c', 'major': 10, 'minor': 229, 'access': 'rwm'})
json.dump(c, open(cfg, 'w'), indent=2)
PY

# marker <logfile> → SPIKE_OK | SPIKE_PARTIAL | NONE
marker(){ grep -oE 'SPIKE_OK|SPIKE_PARTIAL' "$1" 2>/dev/null | head -1 || true; }

# run_under <label> <runtime-bin> <global-flags...> — run the bundle.
run_under(){
  local label="$1" bin="$2"; shift 2
  local state="$WORK/state-$label" cid="fuse-spike-$label-$$" out="$WORK/$label.log"
  [ -x "$bin" ] || { echo "(no $bin — skipping $label)"; return; }
  log "run under $label ($bin)"
  $SUDO "$bin" "$@" --root="$state" run --bundle="$BUNDLE" "$cid" >"$out" 2>&1
  local rc=$?
  $SUDO "$bin" --root="$state" delete --force "$cid" >/dev/null 2>&1 || true
  sed 's/^/  '"$label"'| /' "$out"
  echo "  $label rc=$rc marker=$(marker "$out")"
}

# The host-kernel control: run the binary natively. crun (the host-kernel
# ISOLATION tier) doesn't intercept FUSE — it's the same kernel path — so
# a native run faithfully stands in for what crun serves, and unlike crun
# it isn't defeated by this host's hybrid-cgroup layout (which the repo's
# own e2e-crun self-skips on).
run_native(){
  local out="$WORK/native.log" mnt="$WORK/native-mnt"
  mkdir -p "$mnt"
  log "run natively (host kernel — the crun tier's FUSE path)"
  FUSE_TRACE="${FUSE_TRACE:-}" "$BIN" "$mnt" >"$out" 2>&1
  local rc=$?
  fusermount -u "$mnt" 2>/dev/null || $SUDO umount "$mnt" 2>/dev/null || true
  sed 's/^/  native| /' "$out"
  echo "  native rc=$rc marker=$(marker "$out")"
}

# gVisor: tolerate a nested/no-kvm/no-cgroup host, no network.
run_under gvisor "$RUNSC" --platform=systrap --ignore-cgroups --network=none --overlay2=none
run_native
# crun best-effort: extra confirmation of the sandboxed host-kernel tier
# where the host can actually containerize (pure cgroup-v2). Expected to
# SKIP on hybrid-cgroup hosts, exactly like scripts/e2e-crun-rs.sh.
run_under crun "$CRUN" --cgroup-manager=disabled

gv="$(marker "$WORK/gvisor.log")"; na="$(marker "$WORK/native.log")"; cr="$(marker "$WORK/crun.log")"

log "verdict"
printf '  %-8s %s\n' "gvisor:" "${gv:-N/A}" "native:" "${na:-N/A}" "crun:" "${cr:-N/A (skip)}"
echo
# Expected outcome (see README "What is NOT settled"): the host kernel
# serves a full FUSE consumer; a naive `fuser` in-sandbox mount under
# gVisor does not. The gVisor half is a RED FLAG, not a verdict — mmap is
# genuinely unimplemented upstream (#3234), but the readdir/read/getattr
# failures may be a fuser<->gVisor protocol mismatch, and gVisor's
# socketpair FUSE mode is untested. Follow-ups in the README settle it.
if [ "$na" = "SPIKE_OK" ] && [ "$gv" = "SPIKE_PARTIAL" ] \
   && { [ -z "$cr" ] || [ "$cr" = "SPIKE_OK" ]; }; then
  echo "SPIKE PASS (expected): host-kernel path serves a full FUSE consumer"
  echo "  (native$([ "$cr" = SPIKE_OK ] && echo ' + crun'), mmap incl.); the fuser in-sandbox mount FAILS under"
  echo "  gVisor. NOTE: gVisor half is inconclusive on its own — see README"
  echo "  'What is NOT settled' (fuser mismatch? socketpair mode? mmap #3234)."
  exit 0
elif [ "$na" = "SPIKE_OK" ] && [ "$gv" = "SPIKE_OK" ]; then
  echo "SPIKE NOTE: gVisor served a full FUSE consumer via fuser too —"
  echo "  the earlier in-sandbox failure was environment/version-specific."
  echo "  Revisit docs/fs-caps.md; mmap may still be gVisor-gapped (#3234)."
  exit 0
else
  echo "SPIKE INCONCLUSIVE — see the per-runtime logs above."
  exit 1
fi
