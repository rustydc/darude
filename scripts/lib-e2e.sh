# shellcheck shell=bash
# ---------------------------------------------------------------------
# Common boot/teardown harness for the platformd e2e scripts.
#
# Callers set DATA_DIR, PORT, LOG, BIN (and usually COOKIES) before
# using these. A script with extra stray processes to reap lists their
# `pkill -f` patterns in E2E_KILL_EXTRA (space-separated).

# Every curl in an e2e talks to the local platformd, including the
# per-grain SUBDOMAIN hops (<slug>.localhost:<port>) of the handoff
# dance. Whether `*.localhost` resolves is a property of the host's
# resolver (systemd-resolved does it, plain glibc/musl and some hosted
# runners don't), so take the resolver out of the picture: a private
# curlrc that pins every connection to 127.0.0.1 on the URL's own port
# (`--connect-to ::127.0.0.1:` — the Host header and the URL are left
# alone, so routing-by-Host is exercised exactly as in production).
# CURL_HOME makes curl read this file instead of ~/.curlrc.
# Set DARUDE_E2E_NO_CURLRC=1 to opt out (e.g. to test a real resolver).
if [ "${DARUDE_E2E_NO_CURLRC:-0}" != "1" ]; then
  _e2e_curl_home="${TMPDIR:-/tmp}/darude-e2e-curl"
  mkdir -p "$_e2e_curl_home"
  printf 'connect-to = "::127.0.0.1:"\n' > "$_e2e_curl_home/.curlrc"
  export CURL_HOME="$_e2e_curl_home"
fi

# Build the release platformd. Always invoke cargo — its own freshness
# check makes the no-op case sub-second, and gating on `[ -x "$BIN" ]`
# meant an edited source tree silently tested last build's binary.
# DARUDE_E2E_PREBUILT=1 is for a CI job handed another job's build: it has
# no build toolchain, and must test the build it was given.
e2e_build_bin() {
  if [ "${DARUDE_E2E_PREBUILT:-0}" = "1" ]; then
    [ -x platformd-rs/target/release/platformd ] || {
      echo "FAIL: DARUDE_E2E_PREBUILT=1 but no built platformd"; exit 1; }
    return 0
  fi
  (cd platformd-rs && cargo build --release --bin platformd --bins) || {
    echo "FAIL: cargo build"; exit 1; }
}

# Kill any leftover platformd + grain processes (plus E2E_KILL_EXTRA).
e2e_kill_stale() {
  pkill -9 -f "$BIN" 2>/dev/null || true
  pkill -9 -f /darude/bin/ 2>/dev/null || true
  for p in ${E2E_KILL_EXTRA:-}; do
    pkill -9 -f "$p" 2>/dev/null || true
  done
}

# Remove a data dir from an earlier run. runsc bind-mounts a
# `null-netns` under its state root and leaves it behind, and rm can't
# unlink a mountpoint (EBUSY), so detach that first.
# Usage: e2e_rm_data_dir <dir>
e2e_rm_data_dir() {
  local ns="$1/runsc/null-netns"
  if grep -qF " $(realpath -m "$ns") " /proc/self/mountinfo; then
    umount "$ns"
  fi
  rm -rf "$1"
}

# Fresh-run reset: build if needed, wipe DATA_DIR + the given cookie
# jars, reap stale processes, truncate LOG.
# Usage: e2e_reset [cookie-jar...]
e2e_reset() {
  e2e_build_bin
  e2e_kill_stale
  e2e_rm_data_dir "$DATA_DIR"
  rm -f "$@"
  sleep 1
  : > "$LOG"
}

# Start platformd against DATA_DIR/PORT, appending to LOG; sets
# PLATFORMD_PID, arms the kill trap, and waits for /healthz. Safe to
# call again after killing the first instance (restart tests) — the
# trap re-arms on the new pid.
start_platformd() {
  # The e2e scripts drive grains through the /app/<id>/ path proxy (curl
  # can't do the subdomain cookie handoff), which is off by default in
  # production. Enable it for the test server.
  DARUDE_DATA_DIR="$DATA_DIR" DARUDE_PORT="$PORT" \
  DARUDE_PATH_PROXY="${DARUDE_PATH_PROXY:-1}" \
  DARUDE_WORKSPACE="$(pwd)" \
    "$BIN" >> "$LOG" 2>&1 &
  PLATFORMD_PID=$!
  trap 'kill $PLATFORMD_PID 2>/dev/null || true; e2e_kill_stale' EXIT
  for _ in $(seq 1 30); do
    sleep 1
    curl -sf "http://localhost:$PORT/healthz" >/dev/null 2>&1 && break
  done
}

# Create the admin from the boot log's setup token; session cookie
# lands in the given jar.
# Usage: e2e_setup_admin <cookie-jar> [handle] [displayName]
e2e_setup_admin() {
  local jar="$1" handle="${2:-alice}" display="${3:-Alice}"
  local token
  token=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' "$LOG" | head -1 | sed 's/^setup?token=//')
  [ -n "$token" ] || { echo "FAIL: no setup token in log"; cat "$LOG"; exit 1; }
  curl -sf -c "$jar" -H 'content-type: application/json' \
    --data "{\"token\":\"$token\",\"handle\":\"$handle\",\"displayName\":\"$display\",\"password\":\"hunter2hunter2\"}" \
    "http://localhost:$PORT/setup" > /dev/null
  echo "PASS: admin created via /setup"
}

# Authenticated request with the default jar ($COOKIES).
api() { curl -sf -b "$COOKIES" "$@"; }

# Poll /api/instances until at least $1 are ready (jar $2, default
# $COOKIES). Fails the script if they don't come up.
e2e_wait_ready() {
  local want="$1" jar="${2:-$COOKIES}" ready=0
  for _ in $(seq 1 45); do
    sleep 1
    ready=$(curl -sf -b "$jar" "http://localhost:$PORT/api/instances" \
      | python3 -c "import sys,json;a=json.load(sys.stdin);print(sum(1 for i in a if i['status']=='ready'))" \
      2>/dev/null || echo 0)
    [ "$ready" -ge "$want" ] && return 0
  done
  echo "FAIL: only $ready/$want instances ready"; tail -60 "$LOG"; exit 1
}

# One chat turn against $CHAT_ID's conversation c1. The first line
# dodges the multi-user "Name: " prefix (it only decorates line one);
# `!tool` directives on later lines reach llm-fake verbatim. Optional
# attachments ride as JSON in $2.
# Usage: send_turn <content> [attachments-json]
send_turn() {
  local content="$1" attachments="${2:-[]}"
  python3 - "$content" "$attachments" <<'EOF' > /tmp/darude-e2e-send-body.json
import json, sys
print(json.dumps({"content": sys.argv[1], "attachments": json.loads(sys.argv[2])}))
EOF
  api -X POST -H 'content-type: application/json' \
    --data @/tmp/darude-e2e-send-body.json \
    "http://localhost:$PORT/app/$CHAT_ID/api/conversations/c1/send"
}

# The chat's current tool handles (space-separated), for stash asserts.
tool_handles() {
  api "http://localhost:$PORT/app/$CHAT_ID/api/tools" \
    | python3 -c "import sys,json;print(' '.join(c['handle'] for c in json.load(sys.stdin)['caps']))"
}

# Find an installed package by its manifest app_id; echoes the
# package id.
find_package() {
  local cookies="$1" port="$2" app_id="$3"
  curl -sf -b "$cookies" "http://localhost:$port/api/apps" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print([p['id'] for p in a if p['app_id']=='$app_id'][0])"
}

# Find a running instance by app_id (matches manifest id). Echoes
# the instance id.
find_instance_by_app() {
  local cookies="$1" port="$2" app_id="$3"
  curl -sf -b "$cookies" "http://localhost:$port/api/instances" \
    | python3 -c "import sys,json;a=json.load(sys.stdin);print([i['id'] for i in a if i.get('app_id')=='$app_id'][0])"
}

# Launch an installed package by its manifest app_id, with no requires
# bindings (for self-contained grains like web-fetch). Echoes the new
# instance id.
launch_app() {
  local cookies="$1" port="$2" app_id="$3" name="${4:-$3}"
  local pkg
  pkg=$(find_package "$cookies" "$port" "$app_id")
  if [ -z "$pkg" ]; then
    echo "launch_app: $app_id package not in /api/apps" >&2
    return 1
  fi
  curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data "{\"name\":\"$name\"}" \
    "http://localhost:$port/api/apps/$pkg/launch" \
    | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])"
}

# Launch the fake LLM grain. Wire-compatible with the real provider
# (provides llm.chat.v1) but hardcoded fake-echo responses. No
# secrets, no admin gate, no network — pure stand-in for tests.
# Echoes the new instance id.
launch_fake_llm() {
  local cookies="$1" port="$2"
  local pkg
  pkg=$(find_package "$cookies" "$port" llm-fake)
  if [ -z "$pkg" ]; then
    echo "launch_fake_llm: llm-fake package not in /api/apps" >&2
    return 1
  fi
  curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data '{"name":"llm-fake"}' \
    "http://localhost:$port/api/apps/$pkg/launch" \
    | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])"
}

# Wire `source` into `target`'s slot post-launch through the powerbox
# offer door — launch wiring is gone; this is the ONE wiring path.
wire_slot() {
  local cookies="$1" port="$2" target="$3" source="$4" slot="$5"
  curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data "{\"target\":\"$target\",\"source\":\"$source\",\"slot\":\"$slot\"}" \
    "http://localhost:$port/api/powerbox/offer" >/dev/null
}

# Launch a basic-chat instance and wire its `llm` slot to the given
# grain post-launch (the powerbox path — launch wiring is gone).
# Echoes the new instance id.
launch_basic_chat() {
  local cookies="$1" port="$2" llm_instance_id="$3"
  local pkg inst
  pkg=$(find_package "$cookies" "$port" basic-chat)
  if [ -z "$pkg" ]; then
    echo "launch_basic_chat: basic-chat package not in /api/apps" >&2
    return 1
  fi
  inst=$(curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data '{"name":"basic-chat"}' \
    "http://localhost:$port/api/apps/$pkg/launch" \
    | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])" 2>/dev/null \
    || true)
  if [ -z "$inst" ]; then
    echo "launch_basic_chat: launch failed" >&2
    return 1
  fi
  wire_slot "$cookies" "$port" "$inst" "$llm_instance_id" llm || {
    echo "launch_basic_chat: llm wiring offer failed" >&2
    return 1
  }
  echo "$inst"
}

# Launch an enforcer instance and wire its `llm` slot to the given
# upstream grain post-launch (typically the provider singleton).
# Echoes the new instance id.
launch_enforcer() {
  local cookies="$1" port="$2" upstream_llm_id="$3"
  local pkg inst
  pkg=$(find_package "$cookies" "$port" llm-enforcer)
  if [ -z "$pkg" ]; then
    echo "launch_enforcer: llm-enforcer package not in /api/apps" >&2
    return 1
  fi
  inst=$(curl -sf -b "$cookies" -X POST -H 'content-type: application/json' \
    --data '{"name":"llm-enforcer"}' \
    "http://localhost:$port/api/apps/$pkg/launch" \
    | python3 -c "import sys,json;print(json.load(sys.stdin)['instanceId'])")
  if [ -z "$inst" ]; then
    echo "launch_enforcer: launch failed" >&2
    return 1
  fi
  wire_slot "$cookies" "$port" "$inst" "$upstream_llm_id" llm || {
    echo "launch_enforcer: llm wiring offer failed" >&2
    return 1
  }
  echo "$inst"
}

# Shared helpers for e2e scripts that exercise the subdomain routing.
#
# Subdomain story: each grain with HTTP routes has a route_url like
# http://wave-c1eb8f9a.localhost:7787/. Reaching it requires the shell
# to mint a one-time handoff token, which the grain redeems to set a
# subdomain-scoped cookie. curl + libcurl's cookie engine handles all of
# that as long as we follow redirects with the cookie jar — but POST
# requests are downgraded to GETs across 302s, so the first interaction
# with a grain must be a GET ("warm up").

# Returns the route_url for an instance id (admin/owner POV).
# Usage: route_url=$(api_route_url $cookie $port $instance_id)
api_route_url() {
  local cookie="$1" port="$2" iid="$3"
  curl -s -b "$cookie" "http://localhost:$port/api/instances" | \
    python3 -c "
import sys, json
arr = json.load(sys.stdin)
m = [i for i in arr if i['id'] == '$iid']
print(m[0]['route_url'] if m and m[0].get('route_url') else '')
"
}

# Previewing a share is read-only. Submit the invitation before following
# the grain's cookie handoff (curl -L with -X POST would repeat the POST).
accept_share_link() {
  local jar="$1" url="$2" target
  curl -fsS -b "$jar" -c "$jar" "$url" | grep -q 'method="post"' || return 1
  target=$(curl -fsS -b "$jar" -c "$jar" -X POST -o /dev/null -w '%{redirect_url}' "$url") || return 1
  [ -n "$target" ] || return 1
  follow_handoff "$jar" "$target"
}

# Follow a redirect chain BY HAND (max 8 hops), echoing
# "<final_http_code> <final_url>". Replaces `curl -L` for any chain
# that crosses a grain subdomain: the platform sets darude_grain with
# `Secure` (CHIPS attributes for browser iframing in localhost dev —
# browsers treat *.localhost as a secure context), and curl's
# plain-http secure-context exception covers only the literal
# "localhost" host, so it refuses to STORE the cookie for
# <slug>.localhost and -L loops through /_handoff until
# CURLE_TOO_MANY_REDIRECTS. We harvest each hop's darude_grain
# Set-Cookie ourselves and inject it into the jar with the Secure
# flag cleared.
follow_handoff() {
  local jar="$1" url="$2"
  local code loc val host hdrs
  for _ in 1 2 3 4 5 6 7 8; do
    hdrs=$(curl -s -o /dev/null -D - -b "$jar" -c "$jar" "$url" | tr -d '\r')
    code=$(printf '%s\n' "$hdrs" | sed -nE '1s#^HTTP/[0-9.]+ ([0-9]+).*#\1#p')
    val=$(printf '%s\n' "$hdrs" \
      | sed -nE 's/^[Ss]et-[Cc]ookie: darude_grain=([^;]*).*/\1/p' | head -1)
    if [ -n "$val" ]; then
      host=$(printf '%s' "$url" | sed -E 's#^[a-z]+://##; s#[/:].*$##')
      awk -v h="#HttpOnly_$host" -F '\t' '!($1==h && $6=="darude_grain")' \
        "$jar" > "$jar.tmp" 2>/dev/null || true
      mv "$jar.tmp" "$jar"
      printf '#HttpOnly_%s\tFALSE\t/\tFALSE\t0\tdarude_grain\t%s\n' "$host" "$val" >> "$jar"
    fi
    case "$code" in 30?) ;; *) break ;; esac
    loc=$(printf '%s\n' "$hdrs" | sed -nE 's/^[Ll]ocation: (.*)/\1/p' | head -1)
    [ -n "$loc" ] || break
    case "$loc" in
      http*) url="$loc" ;;
      *) url="$(printf '%s' "$url" | sed -E 's#(^[a-z]+://[^/]+).*#\1#')$loc" ;;
    esac
  done
  printf '%s %s\n' "$code" "$url"
}

# GET the grain root with cookies, walking the handoff dance, so the
# cookie jar acquires the subdomain-scoped darude_grain cookie. After
# this, POSTs to the same grain go through directly.
warm_grain() {
  local cookie="$1" url="$2"
  follow_handoff "$cookie" "$url" > /dev/null
}
