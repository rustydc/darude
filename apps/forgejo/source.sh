# shellcheck shell=bash
# Where Forgejo's source comes from: the pinned ref, and how to check it
# out. Sourced by fetch.sh and test.sh from this directory, so both build
# the version we ship.
#
# The download is kept in dist/source, untouched by patches or builds. CI
# caches that directory (.github/workflows/ci.yml), so it needs Codeberg
# only when the pin moves or the cache has expired.

REPO="${FORGEJO_REPO:-https://codeberg.org/forgejo/forgejo.git}"
# Pinned to a release tag for reproducible builds (the rolling
# `forgejo` branch churns under us — Makefile and Go API changes have
# both broken fetch.sh before). When bumping: re-check the authz
# patch still applies (`git apply --check`) and that the APIs it calls
# (GetRepositoryByOwnerAndName, AddCollaborator,
# ChangeCollaborationAccessMode) still exist, then rebuild with
# FORGEJO_CLEAN=1.
REF="${FORGEJO_REF:-v15.0.3}"

# checkout_source <dir> — a fresh checkout of $REF, tag included.
checkout_source() {
  local dest="$1" kept wait
  # Named for both, so an overridden repo or ref never gets another's source.
  kept="$PWD/dist/source/$(printf '%s' "$REPO $REF" | sha256sum | cut -c1-16).git"
  if [ ! -d "$kept" ]; then
    mkdir -p dist/source
    for wait in 15 30 60 120 0; do
      echo "forgejo: downloading $REPO @ $REF ..."
      rm -rf "$kept.part"
      git clone --bare --depth 1 --branch "$REF" "$REPO" "$kept.part" && break
      if [ "$wait" = 0 ]; then
        rm -rf "$kept.part"
        echo "forgejo: giving up on $REPO" >&2
        return 1
      fi
      echo "forgejo: download failed; trying again in ${wait}s" >&2
      sleep "$wait"
    done
    # Renamed last, so a download that was cut short is never kept.
    mv "$kept.part" "$kept"
  fi
  git clone --branch "$REF" "$kept" "$dest"
}
