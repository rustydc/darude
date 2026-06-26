# Mealie grain image: the upstream Mealie image + three darude drop-ins
#   - mealie-bridge : the capnp mealie.v1 sidecar (static-musl)
#   - mealie-sso    : the UI reverse-proxy that auto-authenticates the web
#                     UI from the shell (no Mealie login page) (static-musl)
#   - start.sh      : the in-grain launcher (sets data dir + account env,
#                     runs Mealie's /app/run.sh, then the sso + bridge)
#
# Built + staged to img.tar daemonlessly by ./build.sh (skopeo + umoci) —
# this Dockerfile is the equivalent recipe for documentation / a docker-based
# build. The upstream rootfs is kept intact (Mealie's own Caddy + gunicorn
# launch the app via /app/run.sh).

ARG MEALIE_VERSION=v2.8.0
ARG BASE=ghcr.io/mealie-recipes/mealie:${MEALIE_VERSION}
FROM ${BASE}

# Built static-musl by ./build.sh and dropped in next to this Dockerfile just
# before the build. Both speak only loopback HTTP to Mealie, so no TLS backend.
COPY mealie-bridge /darude/bin/mealie-bridge
COPY mealie-sso /darude/bin/mealie-sso
COPY start.sh /darude/start.sh

# No ENTRYPOINT/CMD: the platform runs the manifest `command`
# (/bin/bash /darude/start.sh) as the grain entrypoint — the image's own
# CMD/Entrypoint isn't read yet (see docs/isolation-tiers.md). start.sh in turn
# launches the upstream /app/run.sh.
