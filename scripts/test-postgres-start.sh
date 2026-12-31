#!/usr/bin/env bash
# Run a grain's real start.sh against a stand-in Postgres that is slow to come
# up, then against one that dies. The first must be waited for, the second
# reported. start.sh gets the capabilities the grain has (see `caps:` in its
# darude.app.yaml), because the bug this guards against only shows without
# CAP_KILL.
#
#   sudo bash scripts/test-postgres-start.sh [outline] [miniflux]
#
# Requires root, util-linux, and /usr/lib/postgresql to mount the stand-in on.
# All mounts are in a private namespace; nothing on the host changes.
set -euo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
[ -d /usr/lib/postgresql ] || { echo "install postgresql first" >&2; exit 1; }

# One case, inside its own mount namespace: a root that is the host's, except
# for /app, /darude and Postgres.
if [ "${1:-}" = --case ]; then
  app="$2" mode="$3" T="$4"
  mount -t tmpfs tmpfs "$T"
  mkdir -p "$T"/{usr,etc,proc,dev,tmp,darude/state,app/bin,app/upstream/node_modules,app/upstream/build}
  for d in usr etc proc dev; do mount --rbind "/$d" "$T/$d"; done
  for d in bin sbin lib lib64; do ln -s "usr/$d" "$T/$d"; done
  chmod 1777 "$T/tmp"
  mount -t tmpfs tmpfs "$T/usr/lib/postgresql"
  B="$T/usr/lib/postgresql/99/bin"
  mkdir -p "$B"
  printf '#!/bin/sh\necho 99 > "$2/PG_VERSION"\n' > "$B/initdb"
  if [ "$mode" = slow ]; then
    printf '#!/bin/sh\nsleep 5\ntouch /tmp/ready\nexec sleep 30\n' > "$B/postgres"
  else
    printf '#!/bin/sh\nexit 1\n' > "$B/postgres"
  fi
  printf '#!/bin/sh\n[ -e /tmp/ready ]\n' > "$B/pg_isready"
  # start.sh calls createdb once Postgres is ready. That is as far as we go.
  printf '#!/bin/sh\necho TEST-READY\nkill -9 $PPID\n' > "$B/createdb"
  printf '#!/bin/sh\nexit 1\n' > "$T/app/bin/miniflux"
  cp "$T/app/bin/miniflux" "$T/app/bin/miniflux-bridge"
  cp "$REPO/apps/$app/start.sh" "$T/app/start.sh"
  chmod 755 "$B"/* "$T"/app/bin/*
  exec chroot "$T" env DARUDE_HTTP_SOCKET=/tmp/http.sock DARUDE_STATE_DIR=/darude/state \
    timeout 60 setpriv --bounding-set=-all,+setuid,+setgid,+chown --inh-caps=-all \
    bash /app/start.sh
fi

T="$(mktemp -d)"
trap 'rmdir "$T"' EXIT
[ $# -gt 0 ] || set -- outline miniflux
fail=0
for app in "$@"; do
  for mode in slow dead; do
    want=TEST-READY
    [ "$mode" = dead ] && want="Postgres exited before"
    # The pid namespace takes the stand-in down with the case.
    out="$(unshare --mount --pid --fork --mount-proc bash "$0" --case "$app" "$mode" "$T" 2>&1)" || true
    if grep -q "$want" <<<"$out"; then
      echo "ok: $app, $mode database"
    else
      echo "FAIL: $app, $mode database; expected \"$want\", got:"; echo "$out"; fail=1
    fi
  done
done
exit $fail
