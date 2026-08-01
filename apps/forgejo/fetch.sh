#!/usr/bin/env bash
# Fetch + patch + build Forgejo from source.
#
# We build from source (not a release binary) for two darude patches:
#   - patches/0001-darude-grain-authz.patch teaches Forgejo's reverse-proxy
#     auth to reconcile each accessor's repo collaborator role from the
#     trusted X-Darude-Permissions header — turning a darude grain-share into
#     a real repo grant (read→read collaborator, write→write).
#   - patches/0002-darude-avatar-url.patch serves every user's avatar from the
#     platform, addressed by handle (/_darude/avatar/by-handle/<handle>.webp),
#     so the grain never handles avatar bytes — platformd intercepts that
#     reserved path and serves the image (upload, else generated initials).
# AUTHENTICATION itself needs no patch: Forgejo natively trusts a
# configurable forward-auth header on the web UI AND the API (start.sh
# wires REVERSE_PROXY_AUTHENTICATION_USER=X-Darude-Username +
# ENABLE_REVERSE_PROXY_AUTHENTICATION_API + auto-registration).
#
# Source: Forgejo's home is https://codeberg.org/forgejo/forgejo. Override
# FORGEJO_REPO to a mirror in environments that can't reach Codeberg
# (e.g. the actively-maintained GitHub mirror
# https://github.com/qundao/mirror-forgejo, branch `forgejo`).
#
# Requires on the host: git, go (>= go.mod), node + npm (web assets),
# make, and a C compiler (the sqlite build tag is cgo).
#
# Idempotent: skips if dist/forgejo exists. Re-run with FORGEJO_CLEAN=1 to
# wipe and rebuild (after bumping FORGEJO_REF or editing the patch).

set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

REPO="${FORGEJO_REPO:-https://codeberg.org/forgejo/forgejo.git}"
# Pinned to a release tag for reproducible builds (the rolling
# `forgejo` branch churns under us — Makefile and Go API changes have
# both broken this script before). When bumping: re-check the authz
# patch still applies (`git apply --check`) and that the APIs it calls
# (GetRepositoryByOwnerAndName, AddCollaborator,
# ChangeCollaborationAccessMode) still exist, then rebuild with
# FORGEJO_CLEAN=1.
REF="${FORGEJO_REF:-v15.0.3}"
SRC="dist/forgejo-src"
PATCH="$(pwd)/patches/0001-darude-grain-authz.patch"
# Serve every user's avatar from the platform (by handle) instead of
# Gravatar/uploads; see patches/0002-darude-avatar-url.patch.
PATCH2="$(pwd)/patches/0002-darude-avatar-url.patch"
# sqlite: single-file DB, no separate server (grain-per-repo is small).
# bindata: embed web assets so the binary is self-contained.
TAGS="${FORGEJO_TAGS:-sqlite sqlite_unlock_notify bindata timetzdata}"

# Build the binary only if it's missing (or FORGEJO_CLEAN); the image pack at
# the end always runs, so fetch.sh leaves a current img.tar either way.
if [ -x dist/forgejo ] && [ -z "${FORGEJO_CLEAN:-}" ]; then
  echo "forgejo: dist/forgejo already built (re-run with FORGEJO_CLEAN=1 to rebuild)."
else
if [ -n "${FORGEJO_CLEAN:-}" ]; then
  echo "forgejo: FORGEJO_CLEAN=1 — wiping $SRC + dist/forgejo."
  rm -rf "$SRC" dist/forgejo
fi

mkdir -p dist
if [ ! -d "$SRC/.git" ]; then
  echo "forgejo: cloning $REPO @ $REF ..."
  git clone --depth 1 --branch "$REF" "$REPO" "$SRC"
fi

cd "$SRC"

# Apply our patches (idempotent — git apply --check first, then a marker
# grep so a re-run over an already-patched tree is a no-op).
apply_patch() { # <patch-file> <marker-grep-file> <marker-symbol>
  local patch="$1" marker_file="$2" marker="$3"
  if git apply --check "$patch" 2>/dev/null; then
    echo "forgejo: applying $(basename "$patch")..."
    git apply "$patch"
  elif grep -q "$marker" "$marker_file" 2>/dev/null; then
    echo "forgejo: $(basename "$patch") already applied; continuing."
  else
    echo "forgejo: $(basename "$patch") did not apply cleanly. Probably needs" >&2
    echo "forgejo: a re-roll against the current Forgejo ref ($REF)." >&2
    exit 1
  fi
}
apply_patch "$PATCH" services/auth/method/reverseproxy.go reconcileDarudeGrainAccess
apply_patch "$PATCH2" models/user/avatar.go darudeAvatarLink

echo "forgejo: building (TAGS=\"$TAGS\") — frontend + backend, this is slow..."
mkdir -p .gocache .gomodcache
export GOFLAGS=-mod=mod
GOCACHE="$(pwd)/.gocache"
GOMODCACHE="$(pwd)/.gomodcache"
export GOCACHE GOMODCACHE
# Derive a CLEAN semver for the build. A `--depth 1 --branch <branch>` clone
# carries no tags, so the Makefile's `git describe --tags` falls back to a
# bare commit SHA and produces a version like "bb5919e+gitea-1.22.0". The
# main component there isn't semver, and Forgejo's migration version parser
# rejects it at first boot ("migrate: SetVersionStringWithEngine: Malformed
# version"). Fetch tags (deepening enough for `describe` to find the nearest
# one) and use it; fall back to a literal if none is reachable. The grain DB
# is always provisioned fresh, so the exact value only needs to parse — it
# doesn't gate which migrations run.
git fetch --tags --depth 200 origin "$REF" >/dev/null 2>&1 || git fetch --tags origin >/dev/null 2>&1 || true
# `|| true` INSIDE the substitution: under `set -euo pipefail`, a failing
# `git describe` (no reachable tag on a shallow clone) makes the pipe fail,
# which would otherwise abort the whole script here — before the fallback
# below — leaving no binary built.
FJ_VER="$(git describe --tags --abbrev=0 2>/dev/null | sed 's/^v//' || true)"
[ -n "$FJ_VER" ] || FJ_VER="11.0.0"
echo "forgejo: building version $FJ_VER"
# Forgejo's Makefile builds web assets then the cgo backend into the
# binary named by EXECUTABLE (still `gitea` upstream). Do NOT override
# EXECUTABLE=forgejo: newer Makefiles ship a `forgejo` alias target
# (`forgejo: $(EXECUTABLE)` + `ln -f $(EXECUTABLE) forgejo`), and with
# EXECUTABLE=forgejo that alias goes circular — make drops the
# dependency, the alias's ln recipe shadows the real build recipe, and
# the build dies with "ln: failed to access 'forgejo'". Build under the
# default name and copy whichever binary the ref produced into dist/.
# Override the version vars (both branding prefixes) so the clean
# semver above is what gets compiled into the binary.
TAGS="$TAGS" make build \
  FORGEJO_VERSION="$FJ_VER" GITEA_VERSION="$FJ_VER"

if [ -f forgejo ]; then
  cp -f forgejo "$ROOT/dist/forgejo"
else
  cp -f gitea "$ROOT/dist/forgejo"
fi
cd "$ROOT"
echo "forgejo: dist/forgejo ready ($(file -b dist/forgejo | cut -d, -f1))"
fi  # end build guard — the image pack below always runs

# The capnp sidecar (forgejo.v1). A darude workspace crate; folding its build
# into fetch.sh (it used to be a separate `cargo build`) makes one script
# produce everything the grain needs.
REPO_ROOT="$(cd "$ROOT/../.." && pwd)"
( cd "$REPO_ROOT/platformd-rs" && cargo build --release -p darude-forgejo-bridge )

# Pack the self-contained OCI image the manifest points at (runtime: image,
# archive: img.tar). Daemonless, from host artifacts. Unlike rustpad/memos,
# Forgejo shells out to git and curls its own API at first boot, so the image
# bundles git (+ the git-core helpers and the git init templates), curl, and
# bash (start.sh uses `wait -n`) alongside the forgejo + bridge binaries — each
# with its glibc closure, plus busybox coreutils. No host /usr is bound.
# git is required; git-core/templates are best-effort (skipped if absent).
GIT_CORE="$(git --exec-path 2>/dev/null || echo /usr/lib/git-core)"
GIT_TEMPLATES="/usr/share/git-core/templates"
PACK_ADD=( --add "start.sh:/app/start.sh" )
[ -d "$GIT_CORE" ]      && PACK_ADD+=( --add "$GIT_CORE:$GIT_CORE" )
[ -d "$GIT_TEMPLATES" ] && PACK_ADD+=( --add "$GIT_TEMPLATES:$GIT_TEMPLATES" )
bash "$REPO_ROOT/scripts/pack-app-image.sh" \
  --bin "dist/forgejo:/app/bin/forgejo" \
  --bin "$REPO_ROOT/platformd-rs/target/release/forgejo-bridge:/app/bin/forgejo-bridge" \
  --bin "$(command -v git):/usr/bin/git" \
  --bin "$(command -v curl):/usr/bin/curl" \
  --bin "$(command -v bash):/bin/bash" \
  "${PACK_ADD[@]}" \
  --busybox \
  --name "darude.local/forgejo" \
  --out "img.tar" >/dev/null
echo "forgejo: packed img.tar (runtime: image)"

# Build the sealed state template at PACKAGE TIME (docs/grain-templates.md): boot
# the grain once, run its first-boot init (migrate + namespace admin + the grain
# repo), seal the forge as ./template/. Ships with the package and is cloned into
# every instance at create — the runtime never builds it. Needs the platformd
# binary + runsc.
PLATFORMD="$REPO_ROOT/platformd-rs/target/release/platformd"
if [ -x "$PLATFORMD" ]; then
  echo "forgejo: building state template (boots the grain once under gVisor)..."
  DARUDE_WORKSPACE="$REPO_ROOT" \
  DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}" \
  DARUDE_RUNSC_IGNORE_CGROUPS="${DARUDE_RUNSC_IGNORE_CGROUPS:-1}" \
    "$PLATFORMD" build-state-template "$ROOT"
  echo "forgejo: sealed template/ ($(du -sh "$ROOT/template" 2>/dev/null | cut -f1))"
else
  echo "forgejo: WARNING: $PLATFORMD missing — build it (cargo build --release -p darude-platformd)," >&2
  echo "forgejo: then re-run this script to produce template/. The grain won't launch without it." >&2
fi
