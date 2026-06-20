#!/bin/bash
# Reproduce a grain's gVisor state-template stop/seal cycle under runsc, OUTSIDE
# platformd — to verify a grain exits cleanly (0) on a graceful stop, which is
# what a state-template seal requires (see state_templates.rs::drive_build).
#
# Why this exists: the supervisor delivers a graceful stop to a runsc grain via
# the OCI `kill` subcommand (RunscStop), NOT a raw SIGTERM to the `runsc run`
# monitor pid — a raw signal never reaches pid 1 inside the sandbox, so the
# entrypoint's trap/flush never runs and the grain exits uncleanly (143/255),
# failing the seal. This harness lets you confirm both halves without a full
# platformd: STOP_MODE=kill (the fix, expect exit 0 + clean cleanup) vs
# STOP_MODE=raw (the old bug, expect a non-zero exit with no cleanup).
#
# Preconditions: runsc on $PATH (or $DARUDE_RUNSC); the app's artifacts built
# (e.g. `apps/grist/fetch.sh` + `cargo build --release -p darude-grist-bridge`).
# Defaults target the grist grain; override APP_DIR/HTTP env for another.
#
# Usage:  scripts/repro-gvisor-seal.sh            # graceful stop via `runsc kill`
#         STOP_MODE=raw scripts/repro-gvisor-seal.sh   # reproduce the old bug
set -u

REPO="$(cd "$(dirname "$0")/.." && pwd)"
APP_DIR="${APP_DIR:-apps/grist}"            # repo-relative app dir (cwd inside)
RUNSC_BIN="${DARUDE_RUNSC:-runsc}"
NODE_DIR="$(dirname "$(dirname "$(command -v node)")")"   # bind so node resolves
W="${TMPDIR:-/tmp}/gvisor-seal-repro.$$"
RUNSC="$RUNSC_BIN --root=$W/runsc-state --platform=${DARUDE_RUNSC_PLATFORM:-systrap} --network=none --host-uds=all --overlay2=none --ignore-cgroups --rootless"
ID="sealrepro$$"

rm -rf "$W"; mkdir -p "$W/rootfs/"{tmp,proc,dev,darude/workspace,darude/run,darude/state,darude/bin}
RUN="$W/rootfs/darude/run"

cat > "$W/config.json" <<JSON
{
  "ociVersion": "1.0.0",
  "process": {
    "terminal": false, "user": {"uid": 0, "gid": 0},
    "args": ["/darude/bin/bash", "./start.sh"],
    "cwd": "/darude/workspace/$APP_DIR",
    "env": [
      "PATH=/darude/bin:$NODE_DIR/bin:/usr/bin:/bin",
      "HOME=/darude/state",
      "NODE_PATH=/darude/workspace/node_modules:/darude/workspace/$APP_DIR/node_modules",
      "DARUDE_HTTP_SOCKET=/darude/run/http.sock",
      "DARUDE_SESSION_SOCKET=/darude/run/session.sock",
      "DARUDE_TEMPLATE_BUILD=1",
      "DARUDE_GRAIN_NAME=main", "DARUDE_GRAIN_HOST=grain.local", "DARUDE_PUBLIC_SCHEME=http"
    ]
  },
  "root": {"path": "rootfs", "readonly": false},
  "hostname": "seal-repro",
  "mounts": [
    {"destination": "/darude/bin/bash", "source": "/bin/bash", "type": "bind", "options": ["bind","ro"]},
    {"destination": "$NODE_DIR", "source": "$NODE_DIR", "type": "bind", "options": ["rbind","ro"]},
    {"destination": "/usr", "source": "/usr", "type": "bind", "options": ["rbind","ro"]},
    {"destination": "/bin", "source": "/bin", "type": "bind", "options": ["rbind","ro"]},
    {"destination": "/lib", "source": "/lib", "type": "bind", "options": ["rbind","ro"]},
    {"destination": "/lib64", "source": "/lib64", "type": "bind", "options": ["rbind","ro"]},
    {"destination": "/etc/ssl/certs", "source": "/etc/ssl/certs", "type": "bind", "options": ["rbind","ro"]},
    {"destination": "/etc/resolv.conf", "source": "/etc/resolv.conf", "type": "bind", "options": ["rbind","ro"]},
    {"destination": "/darude/workspace", "source": "$REPO", "type": "bind", "options": ["rbind","ro"]},
    {"destination": "/darude/run", "source": "$RUN", "type": "bind", "options": ["rbind","rw"]},
    {"destination": "/darude/state", "source": "$W/rootfs/darude/state", "type": "bind", "options": ["rbind","rw"]},
    {"destination": "/proc", "source": "proc", "type": "proc"},
    {"destination": "/tmp", "source": "tmp", "type": "tmpfs", "options": ["nosuid"]},
    {"destination": "/dev", "source": "tmpfs", "type": "tmpfs", "options": ["nosuid"]}
  ],
  "linux": {
    "uidMappings": [{"containerID":0,"hostID":$(id -u),"size":1}],
    "gidMappings": [{"containerID":0,"hostID":$(id -g),"size":1}],
    "namespaces": [
      {"type":"pid"},{"type":"ipc"},{"type":"uts"},{"type":"mount"},{"type":"network"},{"type":"user"}
    ]
  }
}
JSON

echo "=== launching $APP_DIR under runsc (id=$ID, STOP_MODE=${STOP_MODE:-kill}) ==="
setsid $RUNSC run --bundle="$W" "$ID" >"$W/grain.out" 2>&1 </dev/null &
RUNPID=$!

ready=""; selfexit=""
for i in $(seq 1 240); do
  if [ -S "$RUN/http.sock" ] && [ -z "$ready" ]; then ready=$i; echo ">>> READY after $((i/2))s"; fi
  if ! kill -0 $RUNPID 2>/dev/null; then
    wait $RUNPID; selfexit=$?
    echo ">>> GRAIN SELF-EXITED before stop, runsc exit=$selfexit (ready=$ready)"; break
  fi
  [ -n "$ready" ] && [ "$i" -gt $((ready + 16)) ] && break
  sleep 0.5
done

if [ -z "$selfexit" ]; then
  case "${STOP_MODE:-kill}" in
    raw) echo ">>> OLD BUG: raw SIGTERM to runsc-run pid $RUNPID"; kill -TERM $RUNPID
         wait $RUNPID; echo ">>> runsc exit after RAW SIGTERM = $? (expect non-zero, no cleanup)";;
    *)   echo ">>> FIX: runsc kill $ID SIGTERM"; $RUNSC kill "$ID" SIGTERM 2>/dev/null
         wait $RUNPID; echo ">>> runsc exit after 'runsc kill' = $? (expect 0, clean cleanup)";;
  esac
fi

echo "===================== GRAIN OUTPUT (tail) ====================="
tail -25 "$W/grain.out"
echo "==============================================================="
$RUNSC delete --force "$ID" 2>/dev/null || true
rm -rf "$W"
