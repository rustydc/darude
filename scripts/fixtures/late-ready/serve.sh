#!/bin/sh
# e2e fixture: a healthy grain that boots SLOWER than its readiness
# gate (darude.app.yaml pins ready_secs below this sleep). The
# supervisor must keep watching the live child past the gate and mark
# it ready late — the old behavior abandoned the watch at the deadline
# and wedged the instance at `starting` forever.
#
# sh + socat, not python: the fixture's image (packed by
# scripts/pack-first-party.sh) carries a static busybox and socat with its
# glibc closure — nothing of the host is bound, so an interpreter with an
# /etc/alternatives shape can't dangle inside the sandbox.
set -eu
sleep 8
exec socat "UNIX-LISTEN:$DARUDE_HTTP_SOCKET,fork" SYSTEM:'sh /app/respond.sh'
