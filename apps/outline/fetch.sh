#!/usr/bin/env bash
# Build the Outline grain image: fetch upstream, graft in the proxy-auth plugin
# + the auto-login redirect, build, and pack a self-contained OCI image that
# bundles a whole PostgreSQL server (the miniflux pattern), node, Outline's built
# tree, and an ephemeral redis.
#
# SPIKE NOTE: Outline is a large yarn/TypeScript app. The build steps (4) are
# heavy and were not run end-to-end in the constrained spike environment (the
# yarn install repeatedly got connections reset by the egress proxy); the
# datastore + auth design is what the spike validated. Run this where npm/yarn
# egress is reliable.

set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$ROOT/../.." && pwd)"
cd "$ROOT"

VERSION="${OUTLINE_VERSION:-v1.8.1}"
SRC="dist/outline-src"
# OUTLINE_REPACK=1: re-pack the image around an already-built $SRC (a start.sh
# or bridge change) — skips the fetch, graft and the heavy yarn build, and the
# state template (existing instances keep their own state).
REPACK="${OUTLINE_REPACK:-}"
if [ -n "$REPACK" ] && { [ ! -d "$SRC/build" ] || [ ! -d "$SRC/node_modules" ]; }; then
  echo "outline: OUTLINE_REPACK needs a built $SRC (run without it first)." >&2
  exit 1
fi
UPSTREAM_REPO="outline/outline"

# --- 1. fetch upstream -------------------------------------------------------
# The git smart-protocol is policy-denied in the locked-down build env (403),
# but the codeload release tarball is allowed — fetch a pinned release tarball.
if [ -n "$REPACK" ] || { [ -d "$SRC" ] && [ -z "${OUTLINE_CLEAN:-}" ]; }; then
  echo "outline: $SRC present (re-run with OUTLINE_CLEAN=1 to refetch)."
else
  rm -rf "$SRC"; mkdir -p "$SRC"
  echo "outline: fetching $UPSTREAM_REPO $VERSION tarball..."
  curl -fsSL "https://codeload.github.com/$UPSTREAM_REPO/tar.gz/refs/tags/$VERSION" \
    | tar xz -C "$SRC" --strip-components=1
fi

# --- 2. graft the proxy-auth plugin + auto-login -----------------------------
if [ -z "$REPACK" ]; then
echo "outline: installing proxy-auth plugin..."
rm -rf "$SRC/plugins/proxy"
cp -r plugin/proxy "$SRC/plugins/proxy"
echo "outline: injecting auto-login redirect..."
node patches/0001-proxy-autologin.mjs "$SRC/server/routes/index.ts"

# --- 3. build [heavy; see SPIKE NOTE] ----------------------------------------
export COREPACK_NPM_REGISTRY="${COREPACK_NPM_REGISTRY:-https://registry.npmjs.org}"
# Throttle network concurrency — the default storm gets connections reset behind
# an egress proxy. Fail-fast per socket + many retries beats a long per-hang stall.
export YARN_NETWORK_CONCURRENCY="${YARN_NETWORK_CONCURRENCY:-4}"
export YARN_HTTP_RETRY="${YARN_HTTP_RETRY:-20}"
export YARN_HTTP_TIMEOUT="${YARN_HTTP_TIMEOUT:-60000}"
( cd "$SRC"
  corepack enable 2>/dev/null || true
  corepack prepare yarn@4.11.0 --activate
  yarn install
  yarn build
)
fi
# .sequelizerc loads @dotenvx/dotenvx from .env; the image rootfs is read-only at
# runtime, and all config arrives via start.sh's env, so ship an empty .env to
# keep dotenvx quiet (it warns on a missing file). Real config never lives here.
: > "$SRC/.env"

# --- 3b. build the outline-bridge sidecar (outline.v1) -----------------------
echo "outline: building outline-bridge..."
( cd "$REPO_ROOT/platformd-rs" && cargo build --release -p darude-outline-bridge )
OUTLINE_BRIDGE="$REPO_ROOT/platformd-rs/target/release/outline-bridge"
[ -x "$OUTLINE_BRIDGE" ] || { echo "outline: outline-bridge not built at $OUTLINE_BRIDGE." >&2; exit 1; }

# --- 4. resolve the bundled PostgreSQL artifacts -----------------------------
# Bundle the five server binaries (each with its glibc closure), the pkglibdir
# modules (incl. the contrib .so's Outline's migrations load: uuid-ossp, pg_trgm,
# unaccent), the share dir (postgres.bki + extension .control/.sql + unaccent's
# tsearch_data dictionary that initdb/CREATE EXTENSION read), and the system
# zoneinfo Postgres was built --with-system-tzdata against.
PGBIN="$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -1)"
[ -x "$PGBIN/initdb" ] || { echo "outline: PostgreSQL not installed on host (need /usr/lib/postgresql/*/bin)." >&2; exit 1; }
PGVER="$(basename "$(dirname "$PGBIN")")"
PGLIB="/usr/lib/postgresql/$PGVER/lib"
PGSHARE="/usr/share/postgresql/$PGVER"
for ext in uuid-ossp pg_trgm unaccent; do
  [ -f "$PGSHARE/extension/$ext.control" ] || { echo "outline: missing extension $ext (install postgresql-contrib-$PGVER)." >&2; exit 1; }
done

# Baked /etc/passwd + /etc/group so Postgres' getpwuid(999) resolves after the
# setpriv drop (a from-scratch image has neither).
PWTMP="$(mktemp -d)"; trap 'rm -rf "$PWTMP"' EXIT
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
for b in initdb postgres pg_ctl createdb pg_isready; do PG_BINS+=( --bin "$PGBIN/$b:$PGBIN/$b" ); done

# --- 5. pack the OCI image ---------------------------------------------------
# Bundle: Postgres (above), node, redis-server, Outline's built tree
# (build/ + node_modules + server sources + .sequelizerc that the boot-time
# sequelize migrate needs), start.sh, setpriv (uid-0 -> 999 drop), bash, busybox.
echo "outline: packing image..."
# glibc >= 2.34 merged librt/libdl/libpthread/libutil into libc, so no
# staged binary's ldd closure ever lists them — but Outline's node_modules
# carry PREBUILT native addons compiled against older glibc that still
# dlopen them by name (aws-crt wants librt.so.1; a migration script loads
# it and the whole template build dies with ERR_DLOPEN_FAILED). Ubuntu
# ships the compat stubs; stage whichever exist.
GLIBC_SAT_ADDS=()
for so in librt.so.1 libdl.so.2 libpthread.so.0 libutil.so.1; do
  p="/usr/lib/x86_64-linux-gnu/$so"
  [ -e "$p" ] && GLIBC_SAT_ADDS+=( --add "$(readlink -f "$p"):$p" )
done

# Same class, other direction: Postgres EXTENSIONS are dlopened .so's
# whose own deps appear in no staged binary's ldd closure — uuid-ossp
# wants libuuid.so.1, and the migration chain dies at the first
# CREATE EXTENSION. Walk ldd over every extension .so and stage the
# out-of-tree libs at their reported paths (the wave-JRE approach).
while read -r p; do
  [ -e "$p" ] || continue
  case "$p" in /usr/lib/postgresql/*) continue ;; esac
  GLIBC_SAT_ADDS+=( --add "$(readlink -f "$p"):$p" )
done < <(
  find "$PGLIB" -name '*.so*' -print0 | xargs -0 -r -n1 ldd 2>/dev/null \
    | grep -oE '/[A-Za-z0-9_./+-]+\.so[0-9.]*' | sort -u
)

bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  "${PG_BINS[@]}" \
  "${GLIBC_SAT_ADDS[@]}" \
  --add "$PGLIB:$PGLIB" \
  --add "$PGSHARE:$PGSHARE" \
  --add "/usr/share/zoneinfo:/usr/share/zoneinfo" \
  --add "$PWTMP/passwd:/etc/passwd" \
  --add "$PWTMP/group:/etc/group" \
  --bin "$(command -v node):/usr/bin/node" \
  --bin "$(command -v redis-server):/usr/bin/redis-server" \
  --bin "$OUTLINE_BRIDGE:/app/bin/outline-bridge" \
  --bin "$(command -v setpriv):/usr/bin/setpriv" \
  --bin "$(command -v bash):/bin/bash" \
  --add "$SRC:/app/upstream" \
  --add "start.sh:/app/start.sh" \
  --busybox \
  --name "darude.local/outline" \
  --out "img.tar" >/dev/null
echo "outline: packed img.tar"

# --- 6. build the state template (the migrated Postgres cluster) -------------
# Boots the grain capless+egressless, runs initdb + the 291-migration chain, and
# seals state/ once outline-bridge registers over platform.sock (readiness =
# provisioned).
# Deployment instances clone it and skip the migration chain. Per-instance
# secrets are minted into run/ at boot, never sealed.
PLATFORMD="$REPO_ROOT/platformd-rs/target/release/platformd"
if [ -n "$REPACK" ]; then
  echo "outline: repack only; state template left as is."
elif [ -x "$PLATFORMD" ]; then
  echo "outline: building state template..."
  DARUDE_WORKSPACE="$REPO_ROOT" \
  DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}" \
  DARUDE_RUNSC_IGNORE_CGROUPS="${DARUDE_RUNSC_IGNORE_CGROUPS:-1}" \
    "$PLATFORMD" build-state-template "$ROOT"
else
  echo "outline: platformd not built; skipping state template (instances cold-boot migrations)." >&2
fi
