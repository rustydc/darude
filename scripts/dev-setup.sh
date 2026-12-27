#!/usr/bin/env bash
# Local dev setup flow.
#
# One command to get a working platform up for local testing:
#   1. wipe the data dir (fresh control plane + grain state)
#   2. build the workspace (skippable)
#   3. boot platformd and mint the first admin via /setup
#   4. launch and wire the agent cluster as INDIVIDUAL single-grain
#      packages — the recipe pattern (no multi-grain package):
#        providers (openai + anthropic + openrouter) → offered into the router's
#        `providers` slot; chat bound to the router at launch; the
#        tool grains (search, fetch, code) offered into the chat via
#        the powerbox — same wiring the platform's own dynamic sharing
#        uses, nothing install-time
#   5. populate the OpenAI / Anthropic / OpenRouter / Brave API keys into the
#      grains that hold them (grain-private state files, then a
#      restart so each grain reloads its key)
#   6. leave platformd RUNNING and print where to point your browser
#
# Keys come from the environment (a gitignored ./.env is sourced if
# present). Any key you don't set is simply skipped — its grain stays
# key-less until you set it from the grain's own UI/state.
#
#   OPENAI_API_KEY       -> the OpenAI provider grain (+ optional OPENAI_MODEL)
#   ANTHROPIC_API_KEY    -> the Anthropic provider grain (+ ANTHROPIC_MODEL)
#   OPENROUTER_API_KEY   -> the OpenRouter provider grain (+ OPENROUTER_MODEL)
#   BRAVE_SEARCH_API_KEY -> the web-search grain
#
# Usage:
#   scripts/dev-setup.sh [-y|--yes] [--skip-build]
#
#   -y, --yes      don't prompt before wiping the data dir
#   --skip-build   reuse the existing binaries
#
# Override DARUDE_DATA_DIR / DARUDE_PORT / DARUDE_BIND_HOST / admin
# creds (ADMIN_HANDLE, ADMIN_PASSWORD, ADMIN_DISPLAY) via the env too.
#
# platformd builds debug by default (fast rebuilds while you iterate on it);
# set DARUDE_PLATFORMD_PROFILE=release for a production-like build. The host
# grains it launches always build release.

set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$(pwd)"

# --- config ---------------------------------------------------------
# Source a local .env if present (gitignored). set -a so its
# assignments export into the environment platformd/grains inherit.
if [ -f .env ]; then
  set -a
  # shellcheck disable=SC1091
  . ./.env
  set +a
  echo "dev-setup: sourced .env"
fi

DATA_DIR=${DARUDE_DATA_DIR:-$ROOT/data}
PORT=${DARUDE_PORT:-7777}
BIND_HOST=${DARUDE_BIND_HOST:-127.0.0.1}
# platformd is the control plane you actually iterate on, and it doesn't need
# to share a build profile with the grains it launches — those resolve via
# absolute {{workspace}}/platformd-rs/target/release/<grain> manifest paths,
# not relative to platformd — so we build it debug by default. Rebuilding
# platformd after a source edit is ~4s on debug vs ~37s on release, and the
# control plane runs fine unoptimized for local dev. Override with
# DARUDE_PLATFORMD_PROFILE=release for a production-like build.
PLATFORMD_PROFILE=${DARUDE_PLATFORMD_PROFILE:-debug}
case "$PLATFORMD_PROFILE" in
  debug)   PLATFORMD_CARGO_FLAG=""          ; PLATFORMD_DIR=debug   ;;
  release) PLATFORMD_CARGO_FLAG="--release" ; PLATFORMD_DIR=release ;;
  *) echo "dev-setup: DARUDE_PLATFORMD_PROFILE must be 'debug' or 'release', got '$PLATFORMD_PROFILE'" >&2; exit 2 ;;
esac
BIN=${BIN:-$ROOT/platformd-rs/target/$PLATFORMD_DIR/platformd}
LOG=${DEV_SETUP_LOG:-$ROOT/.dev-setup.log}
COOKIES=${DEV_SETUP_COOKIES:-$ROOT/.dev-setup.cookies}

ADMIN_HANDLE=${ADMIN_HANDLE:-dev}
ADMIN_PASSWORD=${ADMIN_PASSWORD:-dev-password-1234}
ADMIN_DISPLAY=${ADMIN_DISPLAY:-Dev User}

OPENAI_MODEL=${OPENAI_MODEL:-}
ANTHROPIC_MODEL=${ANTHROPIC_MODEL:-}

ASSUME_YES=0
SKIP_BUILD=0
for arg in "$@"; do
  case "$arg" in
    -y|--yes) ASSUME_YES=1 ;;
    --skip-build) SKIP_BUILD=1 ;;
    -h|--help) sed -n '2,40p' "$0"; exit 0 ;;
    *) echo "unknown arg: $arg" >&2; exit 2 ;;
  esac
done

BASE="http://$BIND_HOST:$PORT"
PLATFORMD_PID=""
SUCCESS=0

# On failure, tear down the half-built server so we don't leak an
# orphan. On success we deliberately leave it running.
cleanup() {
  if [ "$SUCCESS" -ne 1 ] && [ -n "$PLATFORMD_PID" ]; then
    echo "dev-setup: setup failed — stopping platformd (pid $PLATFORMD_PID)" >&2
    kill "$PLATFORMD_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT

# --- helpers --------------------------------------------------------
api() { curl -sf -b "$COOKIES" "$@"; }

# JSON field pluck via python3 (already a dependency of the e2e scripts).
jq_py() { python3 -c "import sys,json;$1"; }

die() { echo "FAIL: $*" >&2; [ -f "$LOG" ] && tail -40 "$LOG" >&2; exit 1; }

# Echo the package id for a manifest app_id, or empty.
pkg_for() {
  api "$BASE/api/apps" | jq_py "
a=json.load(sys.stdin)
m=[p['id'] for p in a if p.get('app_id')=='$1']
print(m[0] if m else '')
"
}

# Status of an instance id, or 'gone'.
inst_status() {
  api "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
m=[i['status'] for i in a if i['id']=='$1']
print(m[0] if m else 'gone')
"
}

wait_status() { # id target_status timeout_s
  local id="$1" want="$2" timeout="${3:-30}" i
  for ((i=0; i<timeout; i++)); do
    [ "$(inst_status "$id")" = "$want" ] && return 0
    sleep 1
  done
  return 1
}

# Write a key into a grain's private state dir. The state dir is
# created at install (data/instances/<id>/state), so this is safe to
# call once the instance exists.
write_key() { # instance_id filename value
  local dir="$DATA_DIR/instances/$1/state"
  mkdir -p "$dir"
  printf '%s' "$3" > "$dir/$2"
}

# Restart a grain so it reloads a freshly-written key file. A plain
# restart no-ops on a running grain (StartInstance early-returns when
# Ready), so we stop, wait, then start.
reload_grain() { # instance_id label
  local id="$1" label="$2"
  api -X POST "$BASE/api/instances/$id/stop" >/dev/null || true
  wait_status "$id" stopped 15 || true
  api -X POST "$BASE/api/instances/$id/restart" >/dev/null || true
  if wait_status "$id" ready 30; then
    echo "  reloaded $label ($id)"
  else
    echo "  WARN: $label ($id) did not return to ready after reload" >&2
  fi
}

# --- 1. wipe ---------------------------------------------------------
if [ "$ASSUME_YES" -ne 1 ]; then
  echo "About to DELETE the data dir: $DATA_DIR"
  read -r -p "Proceed? [y/N] " ans
  case "$ans" in y|Y|yes|YES) ;; *) echo "aborted."; exit 1 ;; esac
fi

echo "dev-setup: stopping any running platformd + grains"
pkill -9 -f "$BIN" 2>/dev/null || true
pkill -9 -f /darude/bin/ 2>/dev/null || true
sleep 1
# runsc leaves its null-netns bind-mounted under the data dir; rm can't
# unlink a mountpoint.
NULL_NETNS="$DATA_DIR/runsc/null-netns"
if grep -qF " $(realpath -m "$NULL_NETNS") " /proc/self/mountinfo; then
  umount "$NULL_NETNS"
fi
rm -rf "$DATA_DIR" "$COOKIES"
echo "dev-setup: wiped $DATA_DIR"

# --- 2. build --------------------------------------------------------
if [ "$SKIP_BUILD" -ne 1 ] || [ ! -x "$BIN" ]; then
  echo "dev-setup: building platformd ($PLATFORMD_PROFILE)..."
  # platformd builds on its own profile (debug by default — see above). It's
  # the binary you edit and restart most, so a fast rebuild here is the whole
  # point.
  (cd platformd-rs && cargo build $PLATFORMD_CARGO_FLAG --bin platformd) \
    || die "cargo build (platformd)"
  echo "dev-setup: building host-side app bridges (release)..."
  # Every grain is an image now, so nothing here is a grain entrypoint. What
  # IS still built on the host target: the capnp sidecars that get *packed
  # into* third-party app images by their apps/<x>/fetch.sh
  # (scripts/pack-app-image.sh copies them in with their glibc closure). We
  # deliberately do NOT `--bins`: first-party grains are rebuilt for musl and
  # packed by pack-first-party.sh (below), and the grain bridge by
  # build-egress-bridge-static.sh — a host-target build of those ~20 bins here
  # is pure waste.
  (cd platformd-rs && cargo build --release \
      --bin photoprism-bridge) \
    || die "cargo build (app bridges)"
  # The static grain bridge (egress + image ingress). Now a single artifact
  # used by *every* egress grain — the agent's providers/search/fetch
  # included — so build it as part of the normal build. The script adds the
  # musl target if needed. A failure here isn't fatal (the supervisor errors
  # loudly per-grain if the bridge is missing), but warn clearly.
  echo "dev-setup: building static grain bridge (egress + image ingress)..."
  bash "$ROOT/scripts/build-egress-bridge-static.sh" >/dev/null 2>&1 \
    && echo "dev-setup: built static grain bridge" \
    || echo "dev-setup: WARNING: static grain bridge build failed — egress grains will fail to launch until 'scripts/build-egress-bridge-static.sh' succeeds"
  # First-party grains are image-packaged (runtime: image); build their OCI
  # archives so the seeded catalog can launch.
  echo "dev-setup: packing first-party grain images..."
  bash "$ROOT/scripts/pack-first-party.sh" >/dev/null 2>&1 \
    && echo "dev-setup: packed first-party grain images" \
    || echo "dev-setup: WARNING: pack-first-party failed (need musl-tools); imaged grains won't launch until 'scripts/pack-first-party.sh' succeeds"
fi
[ -x "$BIN" ] || die "platformd binary missing at $BIN"

# --- 3. boot + admin -------------------------------------------------
echo "dev-setup: starting platformd on $BASE"
# Every grain is image-packaged and runs under runsc or crun. Default to the
# gVisor tier (runs everywhere runsc works, incl. hybrid-cgroup hosts where
# crun can't); override to exercise host-kernel crun.
export DARUDE_DEFAULT_ISOLATION="${DARUDE_DEFAULT_ISOLATION:-gvisor}"
# Dev/demo reach grains via the /app/<id>/ path proxy (the printed URLs
# below); it's off by default in production because it serves grain content
# on the shell origin. Opt in here.
export DARUDE_PATH_PROXY="${DARUDE_PATH_PROXY:-1}"
DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" DARUDE_BIND_HOST="$BIND_HOST" \
DARUDE_WORKSPACE="$ROOT" \
  "$BIN" > "$LOG" 2>&1 &
PLATFORMD_PID=$!

for i in $(seq 1 30); do
  curl -sf "$BASE/healthz" >/dev/null 2>&1 && break
  sleep 1
done
curl -sf "$BASE/healthz" >/dev/null 2>&1 || die "platformd did not come up"

SETUP_TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
[ -n "$SETUP_TOKEN" ] || die "no setup token in $LOG"

curl -sf -c "$COOKIES" -H 'content-type: application/json' \
  --data "$(jq_py "import json;print(json.dumps({'token':'$SETUP_TOKEN','handle':'$ADMIN_HANDLE','displayName':'$ADMIN_DISPLAY','password':'$ADMIN_PASSWORD'}))" </dev/null)" \
  "$BASE/setup" >/dev/null || die "/setup"
echo "dev-setup: admin '$ADMIN_HANDLE' created (password: $ADMIN_PASSWORD)"

# --- 4. launch + wire the cluster (the recipe pattern) ---------------
# Individual single-grain packages, wired explicitly: requires bind at
# — everything flows through the powerbox post-launch (launch wiring
# is gone) — the same dynamic-sharing paths a user or agent would
# drive by hand.

# Launch a package by app_id; echoes the new instance id. Wiring
# happens afterwards with wire_slot / offer.
launch_pkg() { # app_id name
  local pkg
  pkg=$(pkg_for "$1")
  [ -n "$pkg" ] || die "$1 package not in catalog"
  api -X POST -H 'content-type: application/json' \
    --data "{\"name\":\"$2\"}" \
    "$BASE/api/apps/$pkg/launch" | jq_py "print(json.load(sys.stdin)['instanceId'])"
}

# Wire source into target's named slot post-launch (powerbox offer).
wire_slot() { # target source slot
  api -X POST -H 'content-type: application/json' \
    --data "{\"target\":\"$1\",\"source\":\"$2\",\"slot\":\"$3\"}" \
    "$BASE/api/powerbox/offer" >/dev/null || die "wire $3 <- $2"
}

# Offer source's api cap into target (powerbox). Tool offers land in
# the chat's stash; llm.chat.v1 offers at the router auto-route into
# its `providers` slot (the only channel).
offer() { # target source label
  api -X POST -H 'content-type: application/json' \
    --data "{\"target\":\"$1\",\"source\":\"$2\",\"label\":\"$3\"}" \
    "$BASE/api/powerbox/offer" >/dev/null || die "offer $3 -> $1"
}

wait_ready_n() { # want [timeout]
  local want="$1" timeout="${2:-60}" ready=0 i
  for ((i=0; i<timeout; i++)); do
    ready=$(api "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
print(sum(1 for i in a if i['status']=='ready'))")
    [ "${ready:-0}" -ge "$want" ] && return 0
    sleep 1
  done
  echo "dev-setup: WARN — only $ready/$want instances ready" >&2
  return 1
}

PROVIDER_ID=$(launch_pkg llm-openai-provider "OpenAI Provider")
ANTHROPIC_ID=$(launch_pkg llm-anthropic-provider "Anthropic Provider")
OPENROUTER_ID=$(launch_pkg llm-openrouter-provider "OpenRouter Provider")
ROUTER_ID=$(launch_pkg llm-router "Model Router")
CHAT_ID=$(launch_pkg basic-chat "Agent Chat")
SEARCH_ID=$(launch_pkg web-search "Web Search")
FETCH_ID=$(launch_pkg web-fetch "Web Fetch")
CODE_ID=$(launch_pkg code-exec "Code Exec")
wire_slot "$CHAT_ID" "$ROUTER_ID" llm
wire_slot "$CODE_ID" "$FETCH_ID" web
echo "dev-setup: launched providers + router + chat + tools (8 grains); wired chat→router, code→fetch"
wait_ready_n 8 60 || true

# Wire it: providers into the router's `providers` slot; tools into
# the chat's stash. Labels are the tool handles the model sees.
offer "$ROUTER_ID" "$PROVIDER_ID"  openai
offer "$ROUTER_ID" "$ANTHROPIC_ID" anthropic
offer "$ROUTER_ID" "$OPENROUTER_ID" openrouter
offer "$CHAT_ID"   "$SEARCH_ID"    search
offer "$CHAT_ID"   "$FETCH_ID"     fetch
offer "$CHAT_ID"   "$CODE_ID"      code
echo "dev-setup: wired chat → router → {openai, anthropic, openrouter}; tools offered into the chat"

# --- 5. populate keys ------------------------------------------------
echo "dev-setup: populating API keys"
OK_OPENAI=no; OK_BRAVE=no; OK_ANTHROPIC=no; OK_OPENROUTER=no
if [ -n "${OPENAI_API_KEY:-}" ] && [ -n "$PROVIDER_ID" ]; then
  write_key "$PROVIDER_ID" openai_key "$OPENAI_API_KEY"
  [ -n "$OPENAI_MODEL" ] && write_key "$PROVIDER_ID" openai_model "$OPENAI_MODEL"
  reload_grain "$PROVIDER_ID" "OpenAI provider"
  OK_OPENAI=yes
else
  echo "  OpenAI: skipped (set OPENAI_API_KEY to enable)"
fi

if [ -n "${BRAVE_SEARCH_API_KEY:-}" ] && [ -n "$SEARCH_ID" ]; then
  write_key "$SEARCH_ID" brave_key "$BRAVE_SEARCH_API_KEY"
  reload_grain "$SEARCH_ID" "web-search"
  OK_BRAVE=yes
else
  echo "  Brave: skipped (set BRAVE_SEARCH_API_KEY to enable)"
fi

if [ -n "${ANTHROPIC_API_KEY:-}" ] && [ -n "$ANTHROPIC_ID" ]; then
  write_key "$ANTHROPIC_ID" anthropic_key "$ANTHROPIC_API_KEY"
  [ -n "$ANTHROPIC_MODEL" ] && write_key "$ANTHROPIC_ID" anthropic_model "$ANTHROPIC_MODEL"
  reload_grain "$ANTHROPIC_ID" "Anthropic provider"
  OK_ANTHROPIC=yes
else
  echo "  Anthropic: skipped (set ANTHROPIC_API_KEY to enable)"
fi

if [ -n "${OPENROUTER_API_KEY:-}" ] && [ -n "$OPENROUTER_ID" ]; then
  write_key "$OPENROUTER_ID" openrouter_key "$OPENROUTER_API_KEY"
  [ -n "${OPENROUTER_MODEL:-}" ] && write_key "$OPENROUTER_ID" openrouter_model "$OPENROUTER_MODEL"
  reload_grain "$OPENROUTER_ID" "OpenRouter provider"
  OK_OPENROUTER=yes
else
  echo "  OpenRouter: skipped (set OPENROUTER_API_KEY to enable)"
fi

# The providers serve chat turns behind the model router (chat →
# router → { openai, anthropic, openrouter }) — they are NOT tools in the chat's
# stash. More providers can be added the same way this script wired
# these: powerbox-offer any llm.chat.v1 grain at the router and it
# auto-routes into the `providers` slot.

# --- 6.5 service account: TARS ---------------------------------------
# Bind a service account to the chat grain so that chat ACTS AS
# @tars. The chat is already wired (chat → router → providers) and
# already has its tool caps in hand, so there's no second chat grain
# to launch — we just rename it to "TARS" and bind the principal to
# it. Beyond that
# wiring @tars starts with no authority: share grains with @tars
# (instances tab → share → to user or agent) and they're delivered to
# the chat as caps, chained under the share and attributed to tars.
# Sever from the agents tab.
TARS_ID=""
TARS_ID=$(api -X POST -H 'content-type: application/json' \
  --data '{"handle":"tars","displayName":"TARS"}' \
  "$BASE/api/service-accounts" 2>/dev/null | jq_py "
try: print(json.load(sys.stdin)['serviceAccount']['id'])
except Exception: print('')" || true)
if [ -n "$TARS_ID" ] && [ -n "$CHAT_ID" ]; then
  api -X POST -H 'content-type: application/json' --data '{"name":"TARS"}' \
    "$BASE/api/instances/$CHAT_ID/rename" >/dev/null || true
  if api -X POST -H 'content-type: application/json' \
      --data "{\"instanceId\":\"$CHAT_ID\"}" \
      "$BASE/api/service-accounts/$TARS_ID/bind" >/dev/null; then
    echo "dev-setup: created @tars; the agent chat acts as it"
  else
    echo "dev-setup: WARN — could not bind the agent chat to @tars" >&2
  fi
else
  echo "dev-setup: WARN — could not create @tars" >&2
fi

# --- 7. summary ------------------------------------------------------
SUCCESS=1
cat <<EOF

────────────────────────────────────────────────────────────────────
  Darude dev environment is UP and platformd is still running.

  Shell:   $BASE/shell/
  Login:   $BASE/login   ($ADMIN_HANDLE / $ADMIN_PASSWORD)

  Grains:
    TARS chat         $BASE/app/$CHAT_ID/
EOF
[ -n "$PROVIDER_ID" ]  && echo "    OpenAI key UI      $BASE/app/$PROVIDER_ID/"
cat <<EOF

  Keys set: OpenAI=$OK_OPENAI  Anthropic=$OK_ANTHROPIC  OpenRouter=$OK_OPENROUTER  Brave=$OK_BRAVE
EOF
[ -n "$TARS_ID" ] && cat <<EOF

  Agent:   @tars — embodied by the agent chat (shell -> agents tab).
           Share any grain with @tars and it's delivered to the chat
           as a cap, attributed to tars; sever the share (or
           unbind/suspend) and it dies.
EOF
cat <<EOF

  Logs:    $LOG   (tail -f to watch)
  Stop:    kill $PLATFORMD_PID    (or: pkill -f '$BIN')
  Data:    $DATA_DIR
────────────────────────────────────────────────────────────────────
EOF

# Detach so platformd keeps running after this script exits.
disown "$PLATFORMD_PID" 2>/dev/null || true
