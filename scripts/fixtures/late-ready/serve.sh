#!/bin/sh
# e2e fixture: a healthy grain that boots SLOWER than its readiness
# gate (darude.app.yaml pins ready_secs below this sleep). The
# supervisor must keep watching the live child past the gate and mark
# it ready late — the old behavior abandoned the watch at the deadline
# and wedged the instance at `starting` forever.
#
# sh + socat, not python: the sandbox ro-binds /usr, and a host whose
# /usr/bin/python3 is an /etc/alternatives symlink dangles inside it.
set -eu
sleep 8
exec socat "UNIX-LISTEN:$DARUDE_HTTP_SOCKET,fork" SYSTEM:'sh respond.sh'
