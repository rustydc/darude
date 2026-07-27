#!/usr/bin/env bash
# Build every app grain's artifacts (bridge binaries, OCI images, sealed state
# templates) with one command — replacing the error-prone dance of running each
# apps/<x>/fetch.sh by hand and the fragile per-app *_CLEAN env vars.
#
# Each app's fetch.sh is the source of truth for HOW that app builds (its
# upstream repo, patches, packaging). This script just drives them uniformly and
# gives a reliable reset:
#
#   scripts/build-apps.sh [--clean] [-y] [app ...]
#
#   (no app args)  build every app under apps/ that has a fetch.sh or build.sh
#   app ...        build only the named apps (e.g. `miniflux wave`)
#   --clean        hard-reset each target app dir FIRST, then rebuild from
#                  scratch: `git restore` reverts tracked edits and
#                  `git clean -ffdx` removes ALL build artifacts — dist/,
#                  img.tar, template/, upstream/, and the nested upstream git
#                  clones (which need clean's double -f). This sidesteps the
#                  per-app CLEAN vars and the permission snag on root-owned
#                  build artifacts (run as the same user/root that built them).
#   -y             don't prompt before a --clean reset (which discards
#                  uncommitted edits in the targeted app dirs).
#
# Without --clean it's incremental: each fetch.sh skips work already done and
# just re-packs the image / re-seals the template.
#
# State-template builds boot the grain once under gVisor, so this needs the
# platformd binary (built up front) + runsc on PATH.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$(pwd)"

CLEAN=0
ASSUME_YES=0
APPS=()
for a in "$@"; do
  case "$a" in
    --clean) CLEAN=1 ;;
    -y|--yes) ASSUME_YES=1 ;;
    -h|--help) awk 'NR>1 { if (!/^#/) exit; sub(/^# ?/,""); print }' "$0"; exit 0 ;;
    -*) echo "build-apps: unknown flag $a" >&2; exit 2 ;;
    *) APPS+=("$a") ;;
  esac
done

# An app's build entrypoint: fetch.sh (fetch+patch+build upstream) or
# build.sh (stage a prebuilt image daemonlessly — mealie, workspace).
# Same contract either way: idempotent, leaves img.tar (+ template/)
# current.
build_script() { # <app>
  if [ -f "apps/$1/fetch.sh" ]; then echo "apps/$1/fetch.sh";
  elif [ -f "apps/$1/build.sh" ]; then echo "apps/$1/build.sh";
  else return 1; fi
}

# Default target set: every app dir with a build entrypoint.
if [ ${#APPS[@]} -eq 0 ]; then
  for d in apps/*/; do
    build_script "$(basename "$d")" >/dev/null && APPS+=("$(basename "$d")")
  done
fi

# Validate the named apps up front so a typo fails fast, not mid-build.
for app in "${APPS[@]}"; do
  build_script "$app" >/dev/null || { echo "build-apps: no apps/$app/fetch.sh or build.sh" >&2; exit 2; }
done

echo "build-apps: targets: ${APPS[*]}"

if [ "$CLEAN" = 1 ] && [ "$ASSUME_YES" != 1 ]; then
  echo "build-apps: --clean will 'git restore' + 'git clean -ffdx' these app dirs," >&2
  echo "build-apps: discarding uncommitted edits AND all build artifacts in them." >&2
  printf "build-apps: proceed? [y/N] " >&2
  read -r reply || reply=""
  case "$reply" in y|Y|yes|YES) ;; *) echo "build-apps: aborted."; exit 1 ;; esac
fi

# fetch.sh scripts run `platformd build-state-template` and build their bridge
# crate; build platformd once up front so each app inherits a current binary and
# they don't each rebuild it.
echo "build-apps: building platformd (needed by state-template builds)…"
( cd platformd-rs && cargo build --release --bin platformd )

# The supervisor mounts the static musl darude-egress-bridge into every
# bridged grain (all tiers — it's the in-sandbox entrypoint), so template
# builds die on spawn without it. Build it up front too; incremental, so
# effectively free when already built. (musl target + musl-tools come from
# scripts/setup-ubuntu.sh.)
if [ -z "${DARUDE_EGRESS_BRIDGE_STATIC:-}" ]; then
  echo "build-apps: building static grain bridge (needed at grain spawn)…"
  scripts/build-egress-bridge-static.sh
fi

# Image grains boot their state-template under gVisor; default to the gVisor
# tier and tolerate this host's hybrid cgroups (crun can't run here). fetch.sh
# already defaults these, but exporting keeps every app consistent.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"
export DARUDE_RUNSC_IGNORE_CGROUPS="${DARUDE_RUNSC_IGNORE_CGROUPS:-1}"

reset_app() { # <app-dir>
  local dir="$1"
  echo "build-apps: resetting $dir (git restore + clean -ffdx)…"
  # Revert tracked edits, then remove every untracked/ignored artifact —
  # including nested upstream clones (clean's double -f recurses into them) and
  # gitignored trees (-x): dist/, img.tar, template/, upstream/, war/, …
  git restore --source=HEAD --worktree -- "$dir" 2>/dev/null \
    || git checkout -- "$dir" 2>/dev/null || true
  # Best-effort make the tree owner-writable so clean can unlink it; if the
  # artifacts are owned by another uid this no-ops and the clean below reports
  # the permission error loudly (re-run as that uid / root).
  chmod -R u+rwX "$dir" 2>/dev/null || true
  git clean -ffdx -- "$dir"
}

OK=()
FAILED=()
for app in "${APPS[@]}"; do
  dir="apps/$app"
  echo
  echo "==================== $app ===================="
  if [ "$CLEAN" = 1 ]; then
    reset_app "$dir" || { echo "build-apps: reset of $app failed" >&2; FAILED+=("$app"); continue; }
  fi
  # Don't let one app's failure abort the rest; collect and report at the end.
  script="$(build_script "$app")"
  if bash "$script"; then
    OK+=("$app")
  else
    echo "build-apps: $app $(basename "$script") FAILED (exit $?)" >&2
    FAILED+=("$app")
  fi
done

echo
echo "build-apps: built OK: ${OK[*]:-none}"
if [ ${#FAILED[@]} -ne 0 ]; then
  echo "build-apps: FAILED: ${FAILED[*]}" >&2
  exit 1
fi
echo "build-apps: all targets built."
