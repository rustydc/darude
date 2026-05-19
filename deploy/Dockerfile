# Darude container — runs the platformd + bwrap + JDK 21 + JDK 8 (for
# Apache Wave) + socat (for the UDS↔TCP-loopback bridge inside the Wave
# sandbox). All apps live in the same image so we don't need a registry.
#
# Build context: the repo root.
#   docker build -f deploy/Dockerfile -t darude .
#
# Run requires --privileged (or seccomp=unconfined + apparmor=unconfined
# + cap-add SYS_ADMIN) because bwrap creates user namespaces inside the
# container. The docker-compose.yml does this for you.

# ---------------------------- build stage ----------------------------
FROM ubuntu:24.04 AS build

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl xz-utils git python3 build-essential \
      openjdk-21-jdk-headless \
    && rm -rf /var/lib/apt/lists/*

# Node 22 from the official binary tarball (matches the dev env).
RUN curl -fsSL https://nodejs.org/dist/v22.13.0/node-v22.13.0-linux-x64.tar.xz \
      | tar -xJ -C /opt && \
    ln -sf /opt/node-v22.13.0-linux-x64/bin/node /usr/local/bin/node && \
    ln -sf /opt/node-v22.13.0-linux-x64/bin/npm  /usr/local/bin/npm
RUN npm install -g pnpm@10

WORKDIR /src
COPY . .

# Install + build the workspace. apps/wave/build downloads Apache Wave's
# binary tarball from archive.apache.org (~33MB); apps/collab-notes/build
# javac-compiles the Java demo.
RUN pnpm install --frozen-lockfile && pnpm -r build

# ---------------------------- runtime stage ----------------------------
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl xz-utils \
      bubblewrap socat iproute2 \
      openjdk-21-jre-headless openjdk-8-jre-headless \
      python3 \
    && rm -rf /var/lib/apt/lists/*

# Node 22 (runtime only) from the same tarball.
RUN curl -fsSL https://nodejs.org/dist/v22.13.0/node-v22.13.0-linux-x64.tar.xz \
      | tar -xJ -C /opt && \
    ln -sf /opt/node-v22.13.0-linux-x64/bin/node /usr/local/bin/node

WORKDIR /opt/darude
COPY --from=build /src ./
# Don't bring along build-stage caches.
RUN rm -rf /root/.npm /root/.cache /root/.pnpm-store

# Data lives here; mount a volume in compose so it survives container
# restarts. The platform writes to /opt/darude/data (control DB +
# per-instance state) by default.
ENV DARUDE_DATA_DIR=/opt/darude/data
ENV DARUDE_PORT=7777
ENV DARUDE_BIND_HOST=0.0.0.0
# Public-facing config; override in compose / .env.
#   DARUDE_SHELL_HOST=darude.example.com
#   DARUDE_PUBLIC_SCHEME=https
#   DARUDE_PUBLIC_PORT=0       (no port in URL, behind 443)
#   DARUDE_TRUST_PROXY=1       (honor X-Forwarded-Host/Proto from Caddy)
EXPOSE 7777
CMD ["node", "packages/platformd/dist/index.js"]
