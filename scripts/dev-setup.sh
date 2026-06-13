#!/usr/bin/env bash
# Local dev setup flow.
#
# One command to get a working platform up for local testing:
#   1. wipe the data dir (fresh control plane + grain state)
#   2. build the workspace (skippable)
#   3. boot platformd and mint the first admin via /setup
#   4. launch a few grains:
#        - the agent cluster (provider + enforcer + chat + tools)
#        - a key-free fake chat (instant gratification, no keys)
#        - the standalone Anthropic provider (only if a key is set)
#   5. populate the OpenAI / Anthropic / Brave API keys into the
#      grains that hold them (grain-private state files, then a
#      restart so each grain reloads its key)
#   6. demo the powerbox: offer the Anthropic provider's llm.chat.v1
#      into the agent chat (the agent's own tool caps are already
#      auto-offered into the chat at launch)
#   7. leave platformd RUNNING and print where to point your browser
#
# Keys come from the environment (a gitignored ./.env is sourced if
# present). Any key you don't set is simply skipped — its grain stays
# key-less until you set it from the grain's own UI/state.
#
#   OPENAI_API_KEY       -> agent's provider grain  (+ optional OPENAI_MODEL)
#   ANTHROPIC_API_KEY    -> standalone Anthropic provider (+ ANTHROPIC_MODEL)
#   BRAVE_SEARCH_API_KEY -> agent's web-search grain
#
# Usage:
#   scripts/dev-setup.sh [-y|--yes] [--skip-build] [--no-fake]
#
#   -y, --yes      don't prompt before wiping the data dir
#   --skip-build   reuse the existing release binaries
#   --no-fake      skip the key-free fake chat grain
#
# Override DARUDE_DATA_DIR / DARUDE_PORT / DARUDE_BIND_HOST / admin
# creds (ADMIN_HANDLE, ADMIN_PASSWORD, ADMIN_DISPLAY) via the env too.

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
BIN=${BIN:-$ROOT/platformd-rs/target/release/platformd}
LOG=${DEV_SETUP_LOG:-$ROOT/.dev-setup.log}
COOKIES=${DEV_SETUP_COOKIES:-$ROOT/.dev-setup.cookies}

ADMIN_HANDLE=${ADMIN_HANDLE:-dev}
ADMIN_PASSWORD=${ADMIN_PASSWORD:-dev-password-1234}
ADMIN_DISPLAY=${ADMIN_DISPLAY:-Dev User}

OPENAI_MODEL=${OPENAI_MODEL:-}
ANTHROPIC_MODEL=${ANTHROPIC_MODEL:-}

ASSUME_YES=0
SKIP_BUILD=0
WANT_FAKE=1
for arg in "$@"; do
  case "$arg" in
    -y|--yes) ASSUME_YES=1 ;;
    --skip-build) SKIP_BUILD=1 ;;
    --no-fake) WANT_FAKE=0 ;;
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

# Echo the instance id of an agent sub-grain by its grain_id
# (provider/chat/search/fetch/code/enforcer), or empty.
agent_grain() {
  api "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
m=[i['id'] for i in a if i.get('app_id')=='agent' and i.get('grain_id')=='$1']
print(m[0] if m else '')
"
}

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
rm -rf "$DATA_DIR" "$COOKIES"
echo "dev-setup: wiped $DATA_DIR"

# --- 2. build --------------------------------------------------------
if [ "$SKIP_BUILD" -ne 1 ] || [ ! -x "$BIN" ]; then
  echo "dev-setup: building workspace (release)..."
  (cd platformd-rs && cargo build --release --bin platformd --bins) \
    || die "cargo build"
fi
[ -x "$BIN" ] || die "platformd binary missing at $BIN"

# --- 3. boot + admin -------------------------------------------------
echo "dev-setup: starting platformd on $BASE"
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

# --- 4. launch grains ------------------------------------------------
AGENT_PKG=$(pkg_for agent)
[ -n "$AGENT_PKG" ] || die "agent package not in catalog"
api -X POST -H 'content-type: application/json' --data '{"name":"agent"}' \
  "$BASE/api/apps/$AGENT_PKG/launch" >/dev/null || die "launch agent"
echo "dev-setup: launched agent cluster"

# Wait for the cluster to settle (6 auto_start grains).
for i in $(seq 1 40); do
  READY=$(api "$BASE/api/instances" | jq_py "
a=json.load(sys.stdin)
print(sum(1 for i in a if i.get('app_id')=='agent' and i['status']=='ready'))")
  [ "${READY:-0}" -ge 6 ] && break
  sleep 1
done
echo "dev-setup: agent grains ready ($READY/6)"

PROVIDER_ID=$(agent_grain provider)
CHAT_ID=$(agent_grain chat)
SEARCH_ID=$(agent_grain search)

# Optional key-free fake chat for instant testing.
FAKE_ID=""
FAKE_CHAT_ID=""
if [ "$WANT_FAKE" -eq 1 ]; then
  FAKE_PKG=$(pkg_for llm-fake)
  CHAT_PKG=$(pkg_for basic-chat)
  if [ -n "$FAKE_PKG" ] && [ -n "$CHAT_PKG" ]; then
    FAKE_ID=$(api -X POST -H 'content-type: application/json' --data '{"name":"llm-fake"}' \
      "$BASE/api/apps/$FAKE_PKG/launch" | jq_py "
try: print(json.load(sys.stdin).get('instanceId',''))
except Exception: print('')")
    if [ -n "$FAKE_ID" ]; then
      FAKE_CHAT_ID=$(api -X POST -H 'content-type: application/json' \
        --data "{\"name\":\"fake-chat\",\"requiresBindings\":{\"llm\":\"$FAKE_ID\"}}" \
        "$BASE/api/apps/$CHAT_PKG/launch" | jq_py "
try: print(json.load(sys.stdin).get('instanceId',''))
except Exception: print('')")
      echo "dev-setup: launched key-free fake chat ($FAKE_CHAT_ID)"
    fi
  fi
fi

# Standalone Anthropic provider (only when a key is present — it's not
# in the default catalog, so install + launch it here).
ANTHROPIC_ID=""
if [ -n "${ANTHROPIC_API_KEY:-}" ]; then
  ANTHROPIC_RESP=$(api -X POST -H 'content-type: application/json' \
    --data '{"appDir":"platformd-rs/crates/apps/llm-anthropic-provider"}' \
    "$BASE/api/apps" || true)
  ANTHROPIC_ID=$(printf '%s' "$ANTHROPIC_RESP" | jq_py "
try:
    r=json.load(sys.stdin); ins=r.get('instances') or []
    print(r.get('instanceId') or (ins[0].get('instanceId') if ins else '') or '')
except Exception:
    print('')")
  if [ -n "$ANTHROPIC_ID" ]; then
    echo "dev-setup: installed + launched Anthropic provider ($ANTHROPIC_ID)"
  else
    echo "dev-setup: WARN — could not launch Anthropic provider" >&2
  fi
fi

# --- 5. populate keys ------------------------------------------------
echo "dev-setup: populating API keys"
OK_OPENAI=no; OK_BRAVE=no; OK_ANTHROPIC=no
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

# --- 6. powerbox demo ------------------------------------------------
# The agent's own tool grains (search/fetch/code) are already
# auto-offered into the chat at launch — those are powerbox caps. As
# an explicit manual offer, introduce the Anthropic provider's
# llm.chat.v1 into the agent chat.
if [ -n "$ANTHROPIC_ID" ] && [ -n "$CHAT_ID" ]; then
  if api -X POST -H 'content-type: application/json' \
      --data "{\"target\":\"$CHAT_ID\",\"source\":\"$ANTHROPIC_ID\",\"interface\":\"llm.chat.v1\",\"label\":\"anthropic (powerbox)\"}" \
      "$BASE/api/powerbox/offer" >/dev/null; then
    echo "dev-setup: powerbox-offered Anthropic provider -> agent chat"
  else
    echo "dev-setup: WARN — powerbox offer failed" >&2
  fi
fi

# --- 6.5 demo service account: Jarvis --------------------------------
# Create an agent principal, bind the agent chat grain to it (the chat
# now ACTS AS @jarvis), and share the key-free fake LLM with @jarvis —
# the share is delivered into the chat as a tool cap chained under
# jarvis's share and attributed to jarvis. Sever it from the agents
# tab and watch the tool die.
JARVIS_ID=""
if [ -n "$CHAT_ID" ]; then
  JARVIS_ID=$(api -X POST -H 'content-type: application/json' \
    --data '{"handle":"jarvis","displayName":"Jarvis"}' \
    "$BASE/api/service-accounts" | jq_py "
try: print(json.load(sys.stdin)['serviceAccount']['id'])
except Exception: print('')")
  if [ -n "$JARVIS_ID" ]; then
    if api -X POST -H 'content-type: application/json' \
        --data "{\"instanceId\":\"$CHAT_ID\"}" \
        "$BASE/api/service-accounts/$JARVIS_ID/bind" >/dev/null; then
      echo "dev-setup: created @jarvis; agent chat now acts as it"
    else
      echo "dev-setup: WARN — could not bind agent chat to @jarvis" >&2
    fi
    if [ -n "${FAKE_ID:-}" ]; then
      DELIVERED=$(api -X POST -H 'content-type: application/json' \
        --data '{"handle":"jarvis","permissions":["view"],"tag":"demo"}' \
        "$BASE/api/instances/$FAKE_ID/share" | jq_py "
try: print(json.load(sys.stdin).get('delivered', 0))
except Exception: print(0)")
      echo "dev-setup: shared fake LLM with @jarvis (delivered to $DELIVERED bound grain(s))"
    fi
  else
    echo "dev-setup: WARN — could not create @jarvis" >&2
  fi
fi

# --- 7. summary ------------------------------------------------------
SUCCESS=1
cat <<EOF

────────────────────────────────────────────────────────────────────
  Darude dev environment is UP and platformd is still running.

  Shell:   $BASE/shell/
  Login:   $BASE/login   ($ADMIN_HANDLE / $ADMIN_PASSWORD)

  Grains:
    agent chat        $BASE/app/$CHAT_ID/
EOF
[ -n "$FAKE_CHAT_ID" ] && echo "    fake chat (no key) $BASE/app/$FAKE_CHAT_ID/"
[ -n "$PROVIDER_ID" ]  && echo "    OpenAI key UI      $BASE/app/$PROVIDER_ID/"
cat <<EOF

  Keys set: OpenAI=$OK_OPENAI  Anthropic=$OK_ANTHROPIC  Brave=$OK_BRAVE
EOF
[ -n "$JARVIS_ID" ] && cat <<EOF

  Agent:   @jarvis — the agent chat acts as it (shell -> agents tab).
           The fake LLM is shared with @jarvis and delivered into the
           chat as a tool; sever jarvis's share (or unbind/suspend)
           and the chat loses it.
EOF
cat <<EOF

  Logs:    $LOG   (tail -f to watch)
  Stop:    kill $PLATFORMD_PID    (or: pkill -f '$BIN')
  Data:    $DATA_DIR
────────────────────────────────────────────────────────────────────
EOF

# Detach so platformd keeps running after this script exits.
disown "$PLATFORMD_PID" 2>/dev/null || true
