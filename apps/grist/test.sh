#!/usr/bin/env bash
# Verify the darude grist patches against a real grist-core checkout.
#
# Applies apps/grist/patches/*.patch to a pinned grist-core and runs the
# data-engine tests for CALL() — the Python half of the Grist-as-tool-
# surface work (docs/grist-tool-surface.md). The Grist formula engine
# runs standalone in Python, so this needs NO Node/yarn build: it
# exercises the real deferral/RespondToRequests machinery the CALL()
# formula rides on, and asserts read dedup, write per-cell keying, and
# error surfacing.
#
# Uses a dedicated checkout at dist/grist-core-test (separate from the
# build checkout dist/grist-core, which it never touches). CI clones
# fresh; locally the checkout + venv persist for fast reruns.
#
#   apps/grist/test.sh            # run the engine tests
#   GRIST_TEST_KEEP=1 ...         # keep going even if the checkout is dirty
#
# Requires on PATH: git, python3 (3.9+).
set -euo pipefail
cd "$(dirname "$0")"

VERSION="${GRIST_VERSION:-v1.7.14}"
REPO="${GRIST_REPO:-https://github.com/gristlabs/grist-core.git}"
SRC="${GRIST_TEST_SRC:-dist/grist-core-test}"

mkdir -p "$(dirname "$SRC")"

# 1. checkout (shallow, pinned). Reused across runs.
if [ ! -d "$SRC/.git" ]; then
  echo "grist-test: cloning $REPO @ $VERSION ..."
  git clone --depth 1 --branch "$VERSION" "$REPO" "$SRC"
fi

# 2. apply patches, idempotently. `git apply --reverse --check` first so a
#    re-run over an already-patched tree is a no-op, not a hard failure.
for p in "$PWD"/patches/*.patch; do
  if git -C "$SRC" apply --reverse --check "$p" 2>/dev/null; then
    echo "grist-test: already applied: $(basename "$p")"
  else
    git -C "$SRC" apply "$p"
    echo "grist-test: applied: $(basename "$p")"
  fi
done

# 3. python env for the data engine (grist's sandbox requirements).
#    PY is an ABSOLUTE path: step 4 runs the interpreter after `cd`-ing into
#    grist's sandbox dir, and SRC/VENV are relative (to apps/grist), so a
#    relative interpreter path resolves against the wrong cwd there and fails
#    with "No such file or directory" (exit 127). That — not a missing
#    interpreter — was the engine-tests break; pip above worked only because
#    it runs before the cd. $PWD is apps/grist here (set by the cd on line 21).
VENV="$SRC/.venv-test"
PY="$PWD/$VENV/bin/python3"
if [ ! -x "$PY" ]; then
  echo "grist-test: creating venv + installing sandbox deps (slow first time)..."
  python3 -m venv "$VENV"
  "$PY" -m pip install --quiet --upgrade pip
  "$PY" -m pip install --quiet -r "$SRC/sandbox/requirements.txt"
fi

# 4. run the CALL data-engine tests.
echo "grist-test: running CALL() data-engine tests..."
( cd "$SRC/sandbox/grist" && "$PY" -m unittest test_tool_calls -v )

echo "grist-test: OK"
