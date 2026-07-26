#!/usr/bin/env bash
# Fetch + patch + build Miniflux from source.
#
# We build from source (not the upstream release binary) because we
# need a tiny patch that teaches Miniflux to trust X-Darude-Username as
# a forward-auth header on the /v1 API too — Miniflux already honors it
# on the web UI (AUTH_PROXY_HEADER), the patch just extends the same
# trust to the API the bridge calls. That collapses the whole sign-in /
# token / cookie flow into "the supervisor already authenticated this
# request, use that identity." (Same trick apps/memos does.)
#
# Miniflux's web assets are committed + go:embed'd, so there's NO Node
# build step — unlike memos, this is a single `go build`.
#
# Requires on the host: git, go (>= the version in upstream's go.mod).
# setup-ubuntu.sh installs them.
#
# Idempotent: skips if dist/miniflux already exists. Re-run with
# MINIFLUX_CLEAN=1 to wipe and rebuild from scratch (use after bumping
# MINIFLUX_VERSION or editing the patch).

set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

VERSION="${MINIFLUX_VERSION:-2.2.7}"
REPO="https://github.com/miniflux/v2.git"
SRC="dist/miniflux-src"
PATCH="$(pwd)/patches/0001-darude-trust-header.patch"

# Build the binary only if it's missing (or MINIFLUX_CLEAN); the image pack +
# template build at the end always run, so fetch.sh leaves a current img.tar
# (and template/) either way.
if [ -x dist/miniflux ] && [ -z "${MINIFLUX_CLEAN:-}" ]; then
  echo "miniflux: dist/miniflux already built (re-run with MINIFLUX_CLEAN=1 to rebuild)."
else
  if [ -n "${MINIFLUX_CLEAN:-}" ]; then
    echo "miniflux: MINIFLUX_CLEAN=1 — wiping $SRC + dist/miniflux."
    rm -rf "$SRC" dist/miniflux
  fi

  mkdir -p dist
  if [ ! -d "$SRC/.git" ]; then
    echo "miniflux: cloning $REPO @ $VERSION..."
    git clone --depth 1 --branch "$VERSION" "$REPO" "$SRC"
  fi

  cd "$SRC"

  # Apply our patch (idempotent — git apply --check first).
  if git apply --check "$PATCH" 2>/dev/null; then
    echo "miniflux: applying darude-trust-header patch..."
    git apply "$PATCH"
  else
    # Already applied (or conflicts). Verify by checking for a marker the
    # patch introduces; if present we're done, otherwise bail clearly.
    if grep -q 'darudeProxyAuth' internal/api/middleware.go 2>/dev/null; then
      echo "miniflux: patch already applied; continuing."
    else
      echo "miniflux: patch did not apply cleanly. Probably needs a re-roll" >&2
      echo "miniflux: against the current Miniflux tag ($VERSION)." >&2
      exit 1
    fi
  fi

  # Build the Go binary. Web assets are embedded via go:embed (already in
  # the tree), so no frontend build is needed.
  echo "miniflux: building Go binary..."
  mkdir -p .gocache .gomodcache
  GOFLAGS=-mod=mod GOCACHE="$(pwd)/.gocache" GOMODCACHE="$(pwd)/.gomodcache" \
    go build -o "$ROOT/dist/miniflux" .

  cd "$ROOT"
  echo "miniflux: dist/miniflux ready ($(file -b dist/miniflux | cut -d, -f1))"
fi  # end build guard — the pack + template build below always run

# The capnp sidecar (miniflux.v1). A darude workspace crate; folding its build
# into fetch.sh makes one script produce everything the grain needs.
REPO_ROOT="$(cd "$ROOT/../.." && pwd)"
( cd "$REPO_ROOT/platformd-rs" && cargo build --release -p darude-miniflux-bridge )

# Pack the self-contained OCI image the manifest points at (runtime: image,
# archive: img.tar). Daemonless, from host artifacts; no host /usr is bound.
#
# Bundle a whole PostgreSQL server: the five binaries it uses (each with its
# glibc closure), the pkglibdir modules (incl. hstore, which miniflux's
# migrations CREATE EXTENSION), the share dir (postgres.bki + the *.sql/sample
# files initdb reads), and the system zoneinfo Postgres was built
# --with-system-tzdata against. Plus the miniflux + bridge binaries, setpriv
# (for the uid-0 -> 999 privilege drop Postgres requires), unshare (the
# host-kernel userns tier; unused under gVisor but kept for portability), bash,
# and busybox coreutils.
PGBIN="$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -1)"
PGVER="$(basename "$(dirname "$PGBIN")")"
PGLIB="/usr/lib/postgresql/$PGVER/lib"
PGSHARE="/usr/share/postgresql/$PGVER"
[ -x "$PGBIN/initdb" ] || { echo "miniflux: PostgreSQL not installed on the host (need /usr/lib/postgresql/*/bin)." >&2; exit 1; }

# Bake an /etc/passwd + /etc/group so Postgres' getpwuid(999) (after setpriv)
# resolves — a from-scratch image has neither. Include root and nobody too.
PWTMP="$(mktemp -d)"
trap 'rm -rf "$PWTMP"' EXIT
cat > "$PWTMP/passwd" <<'EOF'
root:x:0:0:root:/root:/bin/sh
postgres:x:999:999:postgres:/tmp:/bin/sh
nobody:x:65534:65534:nobody:/nonexistent:/bin/sh
EOF
cat > "$PWTMP/group" <<'EOF'
root:x:0:
postgres:x:999:
nogroup:x:65534:
EOF

PG_BINS=()
for b in initdb postgres pg_ctl createdb pg_isready; do
  PG_BINS+=( --bin "$PGBIN/$b:$PGBIN/$b" )
done

# CA roots: the egress proxy is a blind CONNECT tunnel (it never
# terminates TLS), so miniflux verifies origin certs itself — and Go
# reads system roots from /etc/ssl/certs, absent in a from-scratch
# rootfs. Without the bundle every feed fetch dies with "certificate
# signed by unknown authority".
bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  "${PG_BINS[@]}" \
  --add "$PGLIB:$PGLIB" \
  --add "$PGSHARE:$PGSHARE" \
  --add "/usr/share/zoneinfo:/usr/share/zoneinfo" \
  --add "$PWTMP/passwd:/etc/passwd" \
  --add "$PWTMP/group:/etc/group" \
  --add "/etc/ssl/certs/ca-certificates.crt:/etc/ssl/certs/ca-certificates.crt" \
  --bin "dist/miniflux:/app/bin/miniflux" \
  --bin "$REPO_ROOT/platformd-rs/target/release/miniflux-bridge:/app/bin/miniflux-bridge" \
  --bin "$(command -v setpriv):/usr/bin/setpriv" \
  --bin "$(command -v unshare):/usr/bin/unshare" \
  --bin "$(command -v bash):/bin/bash" \
  --add "start.sh:/app/start.sh" \
  --busybox \
  --name "darude.local/miniflux" \
  --out "img.tar" >/dev/null
echo "miniflux: packed img.tar (runtime: image)"

# Build the sealed state template at PACKAGE TIME (docs/grain-templates.md): boot
# the grain once under gVisor, let initdb + migrations + the pinned account run,
# seal the cleanly-stopped Postgres cluster as ./template/. Ships with the
# package and is cloned into every instance at create — the runtime never builds
# it. Needs the platformd binary + runsc.
PLATFORMD="$REPO_ROOT/platformd-rs/target/release/platformd"
if [ -x "$PLATFORMD" ]; then
  echo "miniflux: building state template (boots the grain once under gVisor)..."
  DARUDE_WORKSPACE="$REPO_ROOT" \
  DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}" \
  DARUDE_RUNSC_IGNORE_CGROUPS="${DARUDE_RUNSC_IGNORE_CGROUPS:-1}" \
    "$PLATFORMD" build-state-template "$ROOT"
  echo "miniflux: sealed template/ ($(du -sh "$ROOT/template" 2>/dev/null | cut -f1))"
else
  echo "miniflux: WARNING: $PLATFORMD missing — build it (cargo build --release -p darude-platformd)," >&2
  echo "miniflux: then re-run this script to produce template/. The grain won't launch without it." >&2
fi
