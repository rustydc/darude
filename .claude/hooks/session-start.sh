#!/bin/bash
# SessionStart hook for Claude Code on the web.
#
# Provisions the build prerequisites the workspace needs so that the cargo
# workspace builds/tests and `scripts/dev-setup.sh` (static egress bridge +
# first-party image packing) work in a fresh remote container. Without this,
# a web session comes up missing musl-tools / capnproto / skopeo / umoci and
# the musl Rust target, and grain builds fail.
#
# Delegates to the repo's canonical, idempotent installer (README points here
# too). Remote-only: local machines are expected to have run it already.
set -euo pipefail

# Only run in Claude Code on the web; a no-op everywhere else.
if [ "${CLAUDE_CODE_REMOTE:-}" != "true" ]; then
  exit 0
fi

exec "$CLAUDE_PROJECT_DIR/scripts/setup-ubuntu.sh"
