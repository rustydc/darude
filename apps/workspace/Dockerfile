# Workspace devcontainer image: a normal devcontainer base + two drop-ins
#   - ttyd        : the browser terminal served as the grain UI
#   - workspace-init : the static-musl sidecar that receives the forgejo.v1
#                   cap, serves localhost git, and launches ttyd
# Built + staged to img.tar by ./build.sh.

ARG BASE=mcr.microsoft.com/devcontainers/base:ubuntu
FROM ${BASE}

# ttyd: download the upstream static binary (not reliably in apt). The
# devcontainer base ships curl.
ARG TTYD_VERSION=1.7.7
RUN curl -fsSL -o /usr/local/bin/ttyd \
      "https://github.com/tsl0922/ttyd/releases/download/${TTYD_VERSION}/ttyd.x86_64" \
 && chmod +x /usr/local/bin/ttyd

# workspace-init: built static-musl by ./build.sh and dropped in next to
# this Dockerfile just before the build.
COPY workspace-init /usr/local/bin/workspace-init
RUN ln -sf workspace-init /usr/local/bin/darude-publish

# No ENTRYPOINT/CMD: the platform runs the manifest `command`
# (/usr/local/bin/workspace-init) as the grain entrypoint — the image's
# own CMD/Entrypoint isn't read yet (see docs/isolation-tiers.md).
