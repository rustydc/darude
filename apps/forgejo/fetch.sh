#!/usr/bin/env bash
# Fetch + patch + build Forgejo from source.
#
# We build from source (not a release binary) for one darude patch
# (patches/0001-darude-grain-authz.patch) that teaches Forgejo's
# reverse-proxy auth to reconcile each accessor's repo collaborator role
# from the trusted X-Darude-Permissions header — turning a darude
# grain-share into a real repo grant (read→read collaborator, write→write).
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
# A release tag (e.g. v11.0.3) is preferred for production; the rolling
# stable branch `forgejo` is the portable default both Codeberg and the
# mirror carry.
REF="${FORGEJO_REF:-forgejo}"
SRC="dist/forgejo-src"
PATCH="$(pwd)/patches/0001-darude-grain-authz.patch"
# sqlite: single-file DB, no separate server (grain-per-repo is small).
# bindata: embed web assets so the binary is self-contained.
TAGS="${FORGEJO_TAGS:-sqlite sqlite_unlock_notify bindata timetzdata}"

if [ -x dist/forgejo ] && [ -z "${FORGEJO_CLEAN:-}" ]; then
  echo "forgejo: dist/forgejo already built; re-run with FORGEJO_CLEAN=1 to rebuild."
  exit 0
fi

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

# Apply our patch (idempotent — git apply --check first).
if git apply --check "$PATCH" 2>/dev/null; then
  echo "forgejo: applying darude-grain-authz patch..."
  git apply "$PATCH"
else
  if grep -q 'reconcileDarudeGrainAccess' services/auth/method/reverseproxy.go 2>/dev/null; then
    echo "forgejo: patch already applied; continuing."
  else
    echo "forgejo: patch did not apply cleanly. Probably needs a re-roll" >&2
    echo "forgejo: against the current Forgejo ref ($REF)." >&2
    exit 1
  fi
fi

echo "forgejo: building (TAGS=\"$TAGS\") — frontend + backend, this is slow..."
mkdir -p .gocache .gomodcache
export GOFLAGS=-mod=mod
export GOCACHE="$(pwd)/.gocache" GOMODCACHE="$(pwd)/.gomodcache"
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
# Build with the Makefile's default executable name. Do NOT pass
# EXECUTABLE=forgejo: on current refs the Makefile already defines a
# `forgejo` output, so forcing the gitea binary to that name collapses into
# a circular `ln -f forgejo forgejo` rule ("Circular forgejo <- forgejo
# dependency dropped" / "ln: failed to access 'forgejo'"). Only override the
# version vars (both branding prefixes) so the clean semver above is what
# gets compiled in.
TAGS="$TAGS" make build FORGEJO_VERSION="$FJ_VER" GITEA_VERSION="$FJ_VER"

# The build leaves the binary under `forgejo` and/or `gitea` depending on the
# ref. Copy whichever it produced into dist/forgejo.
if [ -x forgejo ]; then
  cp -f forgejo "$ROOT/dist/forgejo"
elif [ -x gitea ]; then
  cp -f gitea "$ROOT/dist/forgejo"
else
  echo "forgejo: build produced no forgejo/gitea binary in $SRC" >&2
  exit 1
fi
cd "$ROOT"
echo "forgejo: dist/forgejo ready ($(file -b dist/forgejo | cut -d, -f1))"
