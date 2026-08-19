#!/bin/bash
# In-image launcher for the forgejo grain (runtime: image; see darude.app.yaml).
#
# Architecture:
#
#   1. Forgejo runs on 127.0.0.1:3000 backed by SQLite (one file under
#      /darude/state) — grain-per-repo is small, so no separate DB
#      process is needed (contrast miniflux's bundled Postgres). The DB,
#      repositories, and app.ini all live in the grain's persistent state.
#   2. grain-per-repo: the grain is ONE repository, pre-created at boot
#      under a constant namespace account (grains are owner-agnostic —
#      who owns the grain is the darude layer's business, not the
#      app's). PER-ACCESSOR real users: Forgejo's native
#      reverse-proxy auth trusts X-Darude-Username on BOTH the web UI and
#      the API (REVERSE_PROXY_AUTHENTICATION_USER +
#      ENABLE_REVERSE_PROXY_AUTHENTICATION_API + auto-registration), so
#      every accessor is their own real Forgejo user. Our authz patch then
#      reconciles their repo collaborator role from the trusted
#      X-Darude-Permissions header (read grant → read collaborator, write
#      → write), so a darude grain-share becomes a real repo grant.
#   3. forgejo-bridge registers the capnp forgejo.v1 surface over
#      $DARUDE_PLATFORM_SOCKET (Bootstrap.registerGrain), stamping
#      the CALLING session's handle + rights on every API call (real
#      authorship; read/write from the grant, enforced by Forgejo's ACL +
#      a read-only guard in the bridge).
#   4. The HTTP UI is exposed via the static ingress bridge: the manifest
#      declares `port: 3000`, so the platform binds $DARUDE_HTTP_SOCKET and
#      forwards it to 127.0.0.1:3000 — no socat, no /sbin/ip. platformd's
#      reverse proxy injects X-Darude-Username + X-Darude-Permissions on UI
#      traffic, which Forgejo sees directly.
#
# Packaging: this runs inside a self-contained OCI image (fetch.sh ->
# scripts/pack-app-image.sh) that bundles the forgejo binary, the bridge, git
# (+ git-core + templates), curl, bash and busybox coreutils — nothing is bound
# from the host but the run + state dirs. So /app, not /darude/workspace.
#
# Authority: no secrets, no password login (the registration form is
# disabled and sign-in requires the proxy identity). egress:false — a
# forge holds code, not outbound fetches; everything here is loopback.

set -e

# In-image PATH: bundled git/curl/bash at /usr/bin + busybox coreutils at /bin.
# GIT_EXEC_PATH points git at the bundled helpers; HOME is unset for non-compose
# image grains, but git's config/home discovery needs one — pin it at state.
export PATH="/usr/bin:/bin:${PATH:-}"
export GIT_EXEC_PATH=/usr/lib/git-core
export HOME="${HOME:-/darude/state}"

APP=/app
FORGEJO_BIN="$APP/bin/forgejo"
FORGEJO_BRIDGE="$APP/bin/forgejo-bridge"
PORT=3000

# The repo's namespace account. The dot is load-bearing: darude handles
# are [a-z0-9_-] (users.rs), so no platform user can ever register this
# name — without it, a user whose handle happened to equal the namespace
# would be auto-logged-in as this in-grain admin by the reverse-proxy
# auth below. Forgejo usernames allow dots, darude handles don't.
NS_USER="forgejo.grain"
REPO="${DARUDE_GRAIN_REPO:-repo}"
export FORGEJO_NS_USER="$NS_USER" DARUDE_GRAIN_REPO="$REPO"

STATE=/darude/state
WORK_DIR="$STATE/forgejo"
APPINI="$WORK_DIR/app.ini"

# The grain's public base URL. Forgejo bakes ROOT_URL into every
# API-returned html_url, clone URL and webhook payload, so it must be the
# address a browser actually uses. DARUDE_GRAIN_URL carries scheme+host
# from the platform (DARUDE_GRAIN_HOST is the older host-only form; the
# loopback default is only for a bare dev run).
desired_root_url() {
  if [ -n "${DARUDE_GRAIN_URL:-}" ]; then
    echo "${DARUDE_GRAIN_URL%/}/"
  elif [ -n "${DARUDE_GRAIN_HOST:-}" ]; then
    echo "https://$DARUDE_GRAIN_HOST/"
  else
    echo "http://localhost:$PORT/"
  fi
}

# Per-instance secrets live in the RUN dir, NOT state — so they are never
# sealed into the state template and never shared across clones. app.ini
# (which IS in state, and IS templated) references them via *_URI; each
# instance regenerates its own on first boot. RUN dir = the per-instance,
# never-sealed bind mount for sockets and derived secrets.
RUN_DIR="${DARUDE_RUN_DIR:-/darude/run}"
SECRET_KEY_FILE="$RUN_DIR/forgejo-secret-key"
INTERNAL_TOKEN_FILE="$RUN_DIR/forgejo-internal-token"

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "forgejo: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -x "$FORGEJO_BIN" ]; then
  echo "forgejo: binary missing at $FORGEJO_BIN (rebuild the image: apps/forgejo/fetch.sh)." >&2
  exit 1
fi
if [ ! -x "$FORGEJO_BRIDGE" ]; then
  echo "forgejo: bridge binary missing at $FORGEJO_BRIDGE (rebuild the image)." >&2
  exit 1
fi

mkdir -p "$WORK_DIR/data" "$WORK_DIR/repositories" "$WORK_DIR/log"

# The grain runs as a uid with no /etc/passwd entry, so `id -un` fails
# ("cannot find name for user ID 0"). Forgejo's RUN_USER check doesn't use
# getpwuid — it compares RUN_USER (app.ini) to $USER / $USERNAME / $LOGNAME
# (gitea's user.CurrentUsername). Pick a stable name and export it so both
# sides agree without any passwd entry; fall back to a literal if the
# environment ever does have a name.
# Resolve a clean run-user name. `id -un` fails here (no passwd entry yet)
# and on this libc emits a blank line to stdout before failing, so the old
# `$(id -un || echo git)` produced "\ngit" — a leading newline that turned
# the app.ini line into `RUN_USER = ` + a bare `git` line, which Forgejo's
# INI parser rejected ("key-value delimiter not found: git"). Strip all
# whitespace and fall back to a literal so the value is always a clean token.
RUN_USER_NAME="$(id -un 2>/dev/null | tr -d '[:space:]')"
[ -n "$RUN_USER_NAME" ] || RUN_USER_NAME="git"
export USER="$RUN_USER_NAME" USERNAME="$RUN_USER_NAME" LOGNAME="$RUN_USER_NAME"

# The grain runs as uid 0 (the sandbox maps the caller to 0), and Forgejo
# hard-refuses to run as root ("not supposed to be run as root") unless this
# opt-out is set. gVisor's intercepting kernel + the empty netns IS the
# isolation boundary here, and we bind a high port (not a privileged one), so
# running as root inside the grain is fine. Use the env form (read fresh each
# boot, independent of the already-written app.ini) and set both upstream
# branding prefixes to be build-agnostic.
export GITEA_I_AM_BEING_UNSAFE_RUNNING_AS_ROOT=true
export FORGEJO_I_AM_BEING_UNSAFE_RUNNING_AS_ROOT=true

# Beyond the env-based RUN_USER check, Forgejo/git internals resolve the
# current user via getpwuid() (e.g. git's config/home discovery), which the
# $USER env does NOT satisfy. The image ships a writable /etc with no passwd
# entry for our uid, so those lookups fail and abort first boot. Synthesize a
# passwd (and group) entry. /etc is writable behind the runsc overlay; tolerate
# failure in case it isn't.
if ! id -un >/dev/null 2>&1; then
  printf '%s:x:%s:%s::%s:/bin/sh\n' \
    "$RUN_USER_NAME" "$(id -u)" "$(id -g)" "${HOME:-/darude/state}" >> /etc/passwd 2>/dev/null || true
  getent group "$(id -g)" >/dev/null 2>&1 || \
    printf '%s:x:%s:\n' "$RUN_USER_NAME" "$(id -g)" >> /etc/group 2>/dev/null || true
fi

FORGEJO() { "$FORGEJO_BIN" --config "$APPINI" --work-path "$WORK_DIR" "$@"; }

# --- 2. generate app.ini on first boot ---
# INSTALL_LOCK skips the web installer. SECRET_KEY / INTERNAL_TOKEN are NOT
# inlined here — they live in the RUN dir, referenced via *_URI (section
# 2b), so app.ini can be sealed into the state template without carrying a
# shared key. The reverse-proxy auth block is the whole darude trust
# wiring; DISABLE_REGISTRATION + REQUIRE_SIGNIN_VIEW mean the only way in
# is the platform-injected identity header.
if [ ! -f "$APPINI" ]; then
  echo "forgejo: writing app.ini (first boot) ..."
  # Diagnostics: confirm the uid resolves (did the passwd synthesis take?)
  # and capture stderr from each forgejo invocation so a silent first-boot
  # exit names the failing command instead of vanishing.
  echo "forgejo: uid=$(id -u) gid=$(id -g) name=$(id -un 2>&1) etc_writable=$([ -w /etc ] && echo yes || echo no)" >&2
  ROOT_URL="$(desired_root_url)"
  # Write to a temp file and rename, so an interrupted/failed first boot
  # never leaves a half-written app.ini that the `[ -f ]` guard would then
  # treat as "already configured" on the next launch.
  cat > "$APPINI.tmp" <<EOF
APP_NAME = darude forge
RUN_USER = $RUN_USER_NAME
RUN_MODE = prod
WORK_PATH = $WORK_DIR
I_AM_BEING_UNSAFE_RUNNING_AS_ROOT = true

[server]
PROTOCOL = http
HTTP_ADDR = 127.0.0.1
HTTP_PORT = $PORT
ROOT_URL = $ROOT_URL
APP_DATA_PATH = $WORK_DIR/data
DISABLE_SSH = true
START_SSH_SERVER = false
OFFLINE_MODE = true
LFS_START_SERVER = false

[database]
DB_TYPE = sqlite3
PATH = $WORK_DIR/data/forgejo.db
SQLITE_JOURNAL_MODE = WAL

[repository]
ROOT = $WORK_DIR/repositories
DEFAULT_BRANCH = main

[security]
INSTALL_LOCK = true
SECRET_KEY_URI = file:$SECRET_KEY_FILE
INTERNAL_TOKEN_URI = file:$INTERNAL_TOKEN_FILE
REVERSE_PROXY_AUTHENTICATION_USER = X-Darude-Username
REVERSE_PROXY_TRUSTED_PROXIES = 127.0.0.0/8,::1/128

[service]
DISABLE_REGISTRATION = true
SHOW_REGISTRATION_BUTTON = false
REQUIRE_SIGNIN_VIEW = true
ENABLE_REVERSE_PROXY_AUTHENTICATION = true
ENABLE_REVERSE_PROXY_AUTHENTICATION_API = true
ENABLE_REVERSE_PROXY_AUTO_REGISTRATION = true
ENABLE_BASIC_AUTHENTICATION = false

[openid]
ENABLE_OPENID_SIGNIN = false
ENABLE_OPENID_SIGNUP = false

[oauth2]
# The built-in OAuth2 provider is unused (auth is reverse-proxy headers).
# Disabling it stops Forgejo from self-generating a [oauth2] JWT_SECRET
# into app.ini on first run — which, sealed into the template, would be a
# shared signing key across clones. LFS is also off (server section), so
# nothing else needs the JWT secret.
ENABLE = false

[session]
PROVIDER = file

[mailer]
ENABLED = false

[log]
MODE = console
LEVEL = ${FORGEJO_LOG_LEVEL:-info}
ROOT_PATH = $WORK_DIR/log
EOF
  mv "$APPINI.tmp" "$APPINI"
fi

# --- 2b. per-instance secrets (every boot, in the RUN dir) ---
# Generate-if-absent: a fresh instance (or a clone of the template, which
# starts with an empty run dir) mints its own SECRET_KEY / INTERNAL_TOKEN;
# a restart of the same instance reuses them (run dir persists per
# instance, but is never sealed into the template). In our locked config
# these protect nothing persistent — SECRET_KEY encrypts no at-rest rows
# (no 2FA, no login sources, no mirrors), and INTERNAL_TOKEN only
# authenticates the loopback git-hook callback — so a per-instance value
# is both safe and correct.
mkdir -p "$RUN_DIR"
if [ ! -s "$SECRET_KEY_FILE" ]; then
  if ! "$FORGEJO_BIN" generate secret SECRET_KEY > "$SECRET_KEY_FILE" 2>/tmp/fj-err; then
    echo "forgejo: 'generate secret SECRET_KEY' failed:" >&2; cat /tmp/fj-err >&2; exit 1
  fi
fi
if [ ! -s "$INTERNAL_TOKEN_FILE" ]; then
  if ! "$FORGEJO_BIN" generate secret INTERNAL_TOKEN > "$INTERNAL_TOKEN_FILE" 2>/tmp/fj-err; then
    echo "forgejo: 'generate secret INTERNAL_TOKEN' failed:" >&2; cat /tmp/fj-err >&2; exit 1
  fi
fi
chmod 600 "$SECRET_KEY_FILE" "$INTERNAL_TOKEN_FILE" 2>/dev/null || true

# --- 3. migrate DB (idempotent) ---
echo "forgejo: running migrate ..." >&2
if ! FORGEJO migrate >/tmp/fj-err 2>&1; then
  echo "forgejo: 'migrate' failed:" >&2; cat /tmp/fj-err >&2; exit 1
fi

# --- 3b. keep ROOT_URL current on EVERY boot -------------------------------
# app.ini is written once (the [ -f ] guard above), and for a templated
# grain that "first boot" happened at PACKAGE-BUILD time, where no
# DARUDE_GRAIN_* env exists — so every clone inherited
# ROOT_URL=http://localhost:3000/ and Forgejo stamped it into every
# API-returned html_url, clone URL, and webhook payload. The grain's
# public URL is also per-instance (the slug differs per grain) and can
# change across deploys, so this can't be a build-time constant: re-stamp
# it here whenever it differs from what the platform says today.
WANT_ROOT_URL="$(desired_root_url)"
if [ -f "$APPINI" ] && ! grep -qxF "ROOT_URL = $WANT_ROOT_URL" "$APPINI"; then
  echo "forgejo: updating ROOT_URL -> $WANT_ROOT_URL" >&2
  sed -i "s|^ROOT_URL *=.*|ROOT_URL = $WANT_ROOT_URL|" "$APPINI"
fi

# --- 4. pre-create the namespace admin (idempotent) ---
# Password is required by the command but never used (proxy-only auth);
# a throwaway random value satisfies the length check.
ADMIN_PW="$(head -c 18 /dev/urandom | base64 | tr -d '/+=')xQ9"
FORGEJO admin user create \
  --admin --username "$NS_USER" --password "$ADMIN_PW" \
  --email "$NS_USER@darude.local" --must-change-password=false \
  >/dev/null 2>&1 || true

# --- 5. launch forgejo web ---
FORGEJO web &
FORGEJO_PID=$!

for _ in $(seq 1 120); do
  if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then
    break
  fi
  if ! kill -0 $FORGEJO_PID 2>/dev/null; then
    echo "forgejo: process exited before binding :$PORT" >&2
    exit 1
  fi
  sleep 0.5
done

# --- 6. pre-create the grain repo (idempotent) ---
# Authenticated as the namespace account via the same trust header the
# API honors.
# auto_init gives it an initial commit + default branch so the bridge's
# read methods work immediately. A 201 creates; a 409 (already exists) is
# fine.
if ! curl -fsS -H "X-Darude-Username: $NS_USER" \
      "http://127.0.0.1:$PORT/api/v1/repos/$NS_USER/$REPO" >/dev/null 2>&1; then
  echo "forgejo: creating grain repo $NS_USER/$REPO ..."
  curl -fsS -X POST \
    -H "X-Darude-Username: $NS_USER" -H "Content-Type: application/json" \
    "http://127.0.0.1:$PORT/api/v1/user/repos" \
    -d "{\"name\":\"$REPO\",\"private\":true,\"auto_init\":true,\"default_branch\":\"main\"}" \
    >/dev/null 2>&1 || echo "forgejo: repo create returned non-2xx (may already exist)" >&2
fi

# --- 7. launch forgejo-bridge ---
# This dials $DARUDE_PLATFORM_SOCKET and registers (the capnp forgejo.v1
# surface) and is launched LAST, after migrate + the namespace admin + the
# grain repo are all in place. Its registerGrain call is therefore the
# platform's readiness signal AND the template build's seal trigger:
# "ready" means "fully provisioned." No separate marker file.
"$FORGEJO_BRIDGE" &
BRIDGE_PID=$!

cleanup() {
  kill $FORGEJO_PID $BRIDGE_PID 2>/dev/null || true
}
# A platform-delivered SIGTERM (hibernation, template-build stop) must
# end in exit 0 — the platform reads a signal death as an unclean stop,
# and a state-template build refuses to seal one. Wait for Forgejo so
# its SQLite store is flushed before we exit. No secret scrub is needed:
# the entropy secrets live in the RUN dir (section 2b), which is never
# sealed, so the template carries none.
on_term() {
  cleanup
  wait $FORGEJO_PID 2>/dev/null || true
  trap - EXIT
  exit 0
}
trap on_term TERM INT
trap cleanup EXIT

wait -n $FORGEJO_PID $BRIDGE_PID
