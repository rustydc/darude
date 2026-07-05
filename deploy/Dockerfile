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
# JDK 21 (collab-notes javac) isn't in bookworm's main repo, and the
# bookworm-backports build was culled when trixie went stable (the apt
# install started exiting 100 and broke this image on every branch).
# Copy Temurin's JDK instead — pinned upstream, immune to Debian archive
# churn. jammy's glibc (2.35) is older than bookworm's (2.36), so the
# copied binaries run in the build stage as-is.
FROM eclipse-temurin:21-jdk-jammy AS jdk21

FROM rust:1.83-slim-bookworm AS build

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl xz-utils git python3 build-essential pkg-config \
      capnproto libcapnp-dev \
    && rm -rf /var/lib/apt/lists/*
COPY --from=jdk21 /opt/java/openjdk /opt/java/openjdk
ENV JAVA_HOME=/opt/java/openjdk
ENV PATH=$JAVA_HOME/bin:$PATH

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
