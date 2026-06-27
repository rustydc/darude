# Darude container — runs the Rust platformd + bwrap + JDK 21 (for
# collab-notes) + JDK 8 + socat (for Apache Wave). All apps live in
# the same image so we don't need a registry.
#
# Build context: the repo root.
#   docker build -f deploy/Dockerfile -t darude .
#
# Run requires --privileged (or seccomp=unconfined + apparmor=unconfined
# + cap-add SYS_ADMIN) because bwrap creates user namespaces inside the
# container. The docker-compose.yml does this for you.

# ---------------------------- build stage ----------------------------
FROM rust:1.83-slim-bookworm AS build

ENV DEBIAN_FRONTEND=noninteractive
# JDK 21 (collab-notes javac) isn't in bookworm's main repo — it lands in
# Debian trixie. Pull it from bookworm-backports; everything else is in main.
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl xz-utils git python3 build-essential pkg-config \
      capnproto libcapnp-dev \
    && echo 'deb http://deb.debian.org/debian bookworm-backports main' \
         > /etc/apt/sources.list.d/backports.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends -t bookworm-backports \
         openjdk-21-jdk-headless \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .

# 1. Compile the Rust workspace (platformd + apps + supporting crates).
RUN cd platformd-rs && cargo build --release --workspace

# 2. Build the Java apps (collab-notes + Apache Wave fetch).
RUN cd apps/collab-notes && mkdir -p dist && javac -d dist src/Main.java
RUN cd apps/wave && bash ./fetch.sh

# ---------------------------- runtime stage ----------------------------
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates \
      bubblewrap socat iproute2 \
      openjdk-21-jre-headless openjdk-8-jre-headless \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /opt/darude
# Bring the release binary + the workspace layout (apps/* and the
# Rust app crates' manifests, both of which the supervisor reads at
# install time).
COPY --from=build /src/platformd-rs/target/release/platformd \
                  /src/platformd-rs/target/release/llm-openai-provider \
                  /src/platformd-rs/target/release/llm-enforcer \
                  /src/platformd-rs/target/release/basic-chat \
                  /opt/darude/platformd-rs/target/release/
COPY --from=build /src/platformd-rs/crates/apps /opt/darude/platformd-rs/crates/apps
COPY --from=build /src/apps /opt/darude/apps

# Data lives here; mount a volume in compose so it survives container
# restarts. The platform writes to /opt/darude/data (control DB +
# per-instance state) by default.
ENV DARUDE_DATA_DIR=/opt/darude/data
ENV DARUDE_WORKSPACE=/opt/darude
ENV DARUDE_PORT=7777
ENV DARUDE_BIND_HOST=0.0.0.0
# Public-facing config; override in compose / .env.
#   DARUDE_SHELL_HOST=darude.example.com
#   DARUDE_PUBLIC_SCHEME=https
#   DARUDE_PUBLIC_PORT=0       (no port in URL, behind 443)
#   DARUDE_TRUST_PROXY=1       (honor X-Forwarded-Host/Proto from Caddy)
EXPOSE 7777
CMD ["/opt/darude/platformd-rs/target/release/platformd"]
