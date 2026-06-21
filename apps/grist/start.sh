#!/bin/bash
# Grist launcher inside the darude sandbox.
#
#   1. bring up loopback in the per-instance netns.
#   2. wire forward-auth so grist trusts X-Darude-User on every
#      request (bridge sets it on REST; platformd's proxy sets it
#      on UI traffic — see the manifest).
#   3. on first launch, create the one doc this grain owns and
#      stash its id; subsequent launches read it back.
#   4. spawn grist-bridge with DARUDE_GRIST_DOC_ID.
#   5. socat UDS↔TCP for the HTTP UI.
#
# Authority: no secrets, no egress. The grain's netns has only
# `lo` up; grist + bridge + socat all live on 127.0.0.1.

set -e

# Runs inside a self-contained OCI image (runtime: image; see darude.app.yaml)
# that bundles node, python3 (+ stdlib + the formula-sandbox venv), the built
# grist-core tree, the bridge, socat, bash and busybox — nothing is bound from
# the host but the run + state dirs. So /app, not /darude/workspace.
#
# In-image PATH: bundled node/python3/socat at /usr/bin, busybox coreutils at
# /bin. (The formula-sandbox venv's bin is prepended further down.) grist keeps
# binding $DARUDE_HTTP_SOCKET itself via socat — no manifest `port`/ingress
# bridge — so the template-build readiness deferral below still holds.
export PATH="/usr/bin:/bin:${PATH:-}"

APP=/app
GRIST_DIR="$APP/dist/grist-core"
GRIST_BRIDGE="$APP/bin/grist-bridge"
PORT=8484

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "grist: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -d "$GRIST_DIR" ]; then
  echo "grist: grist-core checkout missing at $GRIST_DIR." >&2
  echo "grist: run apps/grist/fetch.sh on the host first." >&2
  exit 1
fi

# --- 1. lo up ---
/sbin/ip link set lo up 2>/dev/null || true

# --- 2. environment ---
#
# Grist reads a bunch of GRIST_* env vars to wire up auth, paths,
# and sandboxing. The set below pins this instance to a single
# user / single org / single doc, with the trust boundary at the
# bridge rather than at Grist's session machinery.
export GRIST_DATA_DIR=/darude/state
export GRIST_INST_DIR=/darude/state
export GRIST_DOCS_PATH=/darude/state/docs
mkdir -p "$GRIST_DOCS_PATH"

# Home DB (users/orgs/workspaces/docs metadata) location. Grist's
# dbUtils defaults TYPEORM_DATABASE to the bare relative path
# "landing.db", resolved against the process cwd — which is $GRIST_DIR,
# inside the read-only workspace bind mount. SQLite then can't create
# the file (SQLITE_CANTOPEN). Point it at the writable per-instance
# state dir so the home DB persists alongside the docs.
export TYPEORM_DATABASE=/darude/state/landing.db

# Forward-auth: trust the X-Darude-Username header platformd's
# proxy already stamps on every UI request, and grist-bridge sets
# the same one on every REST call. Grist resolves unknown values
# to fresh user rows automatically — the canonical proxy-auth
# pattern, just with the existing darude header rather than a
# parallel one.
export GRIST_FORWARD_AUTH_HEADER=X-Darude-Username
export GRIST_FORWARD_AUTH_LOGIN_PATH=/auth/login
export GRIST_FORWARD_AUTH_LOGOUT_PATH=/auth/logout
# Stateless forward-auth. Without this, Grist only treats a request as
# logged-in if it carries a session cookie established by a prior round
# trip through /auth/login -- so a fresh hit on "/" bounces to
# /auth/login, which sets the cookie and redirects back to "/", and if
# the cookie doesn't stick we get an endless 302 loop. The darude proxy
# injects the trusted X-Darude-Username header on every request, so
# Grist needs no session of its own: GRIST_IGNORE_SESSION makes
# forward-auth read the header on each request (overrideProfile),
# authenticating "/" directly with no login redirect or cookie.
export GRIST_IGNORE_SESSION=true

# Single-org mode: all docs in this grain live in one org, provisioned
# at boot by a constant app-local user (grains are owner-agnostic — no
# platform identity reaches the grain). GRIST_DEFAULT_EMAIL keys that
# boot user; the doc-create curls below authenticate as it via the same
# forward-auth header. Accessors get in via the everyone@ org grant
# after doc creation (section 4) — reachability is gated by the darude
# cap layer, so "everyone grist-side" means "everyone the grain was
# shared with". The dot is load-bearing: darude handles are [a-z0-9_-]
# (users.rs), so no platform user can register this name and be
# forward-auth'd into the org-owning grist user.
BOOT_USER="grist.grain"
export GRIST_DEFAULT_EMAIL="$BOOT_USER"

# The single org's *domain* is likewise a constant. On first boot
# setUpSingleOrg() creates the org via addOrg(), which runs the value
# through checkSubdomainValidity(): ^[a-z0-9][-a-z0-9]*$ (no
# underscores), length 3-63, no reserved prefix (o-, v1-, docs-, _,
# doc-worker-), and a blacklist of reserved words (admin, dev, test,
# api, mail, git, www, ...). This grain is single-org/single-doc with
# its own isolated home DB and GRIST_ORG_IN_PATH=false, so the domain
# is an internal, non-user-facing key (addOrg is called with
# setUserAsOwner: false; ownership is established by
# GRIST_DEFAULT_EMAIL + forward auth). Pin it to a constant that's
# guaranteed to satisfy the rules above.
export GRIST_SINGLE_ORG="${DARUDE_GRIST_SINGLE_ORG:-darude}"
# Keep subdomain org routing OFF (the single org is resolved from
# GRIST_SINGLE_ORG, so the bare grain host serves it). We must NOT set
# GRIST_ORG_IN_PATH=true: that makes Grist REQUIRE `/o/<org>/` in every URL,
# and our single-org bare-host URLs have no such prefix, so the client dies
# with "Cannot figure out what organization the URL is for". The grain is
# served on one host and the proxy routes by its first label, so the thing
# that has to stay same-host is our home redirect — handled in
# 01-darude-single-document.patch by redirecting RELATIVELY to /doc/<urlId>
# instead of via getMergedOrgUrl() (which built an org-prefixed host the
# proxy couldn't route -> "no such grain").
export GRIST_ORG_IN_PATH=false

# Disable Grist's first-run "setup gate". On first boot Grist's
# ActivationsManager writes GRIST_IN_SERVICE="false" (plus a random
# GRIST_BOOT_KEY) into the activation record in the home DB; with the
# install "out of service", FlexServer.addSetupGate redirects every
# non-admin browser request to /boot to demand that boot key + an admin
# email. That gate exists to lock a fresh self-hosted install until an
# operator with server-log access claims it — but here *we* are the
# operator, provisioning Grist programmatically behind forward-auth, so
# the gate is redundant and just blocks the grain.
#
# AppSettings reads process.env before the DB-persisted prefs (first
# match wins), so a process-env value here overrides the persisted
# "false" and keeps the install in service.
export GRIST_IN_SERVICE=true

# Single-document grain. Our 01-darude-single-document patch makes the
# Grist home page redirect to this one doc. We pin the doc to a stable,
# human-readable urlId so the redirect targets a constant (/doc/default)
# instead of the random docId. The patch uses the marker file's
# existence as the "doc is provisioned" signal and DARUDE_GRIST_DOC_URLID
# as the redirect target; both are exported before launch so the server
# process inherits them.
export DARUDE_GRIST_DOC_ID_FILE=/darude/state/.doc-id
export DARUDE_GRIST_DOC_URLID=default

# Tool socket (Phase 1 of docs/grist-tool-surface.md): the path the Node
# doc-worker connects to and the grist-bridge binds. A `=CALL(...)`
# formula's request travels engine -> Node -> this socket -> bridge ->
# broker -> tool cap. Exported before both launches so each inherits it;
# both processes share this mount namespace, so the UDS path resolves in
# both. If the bridge is absent the socket never appears and CALL() just
# returns an error, like REQUEST() with the feature off.
export DARUDE_GRIST_TOOL_SOCK=/darude/state/grist-tool.sock

# Formula sandbox: the grain's bwrap is the isolation. Setting
# `unsandboxed` here tells Grist's python invoker to spawn the
# formula process directly, no nested gvisor/pynbox required.
export GRIST_SANDBOX_FLAVOR=unsandboxed

# UI-side niceties: don't show telemetry prompts; pin the host
# matched by the platform's reverse proxy so generated links
# don't leak the internal :8484.
export GRIST_TELEMETRY_LEVEL=off
if [ -n "${DARUDE_GRAIN_HOST:-}" ]; then
  PROTO="${DARUDE_PUBLIC_SCHEME:-http}"
  export APP_HOME_URL="${PROTO}://${DARUDE_GRAIN_HOST}"
fi

export PORT
export GRIST_HOST=127.0.0.1
export GRIST_PORT=$PORT
export NODE_ENV=production

# No RestartShell. Since grist-core 1.7.13 the server defaults (on
# Linux) to running under app/server/lib/RestartShell.ts: a tiny shell
# that owns :$PORT from instant zero and answers 503
# {"error":"starting"|"restarting"} itself until its forked worker is
# up. That breaks the load-bearing assumption behind socat's
# retry/interval below — "early requests block until Grist accepts on
# :$PORT" — because the shell accepts immediately, so the first browser
# load after a launch (or a wake-on-call) gets the shell's raw 503 JSON
# instead of waiting out the boot. The shell exists to serve
# admin-panel-triggered restarts without dropping the socket; this
# grain pins all config via env and platformd is the supervisor, so it
# buys nothing here. Disabling it also keeps the process model the
# template build's clean-SIGTERM-stop logic was written for: one node
# process, no forked worker.
export GRIST_RESTART_SHELL=false

# --- 3. launch grist ---
cd "$GRIST_DIR"
# fetch.sh stages a python venv under .venv/ with grist's
# sandbox/requirements.txt installed. PATH-prepend its bin so
# Grist's formula sandbox resolves `python3` to the interpreter
# that has those deps available, no GRIST_-specific env needed.
if [ -d "$GRIST_DIR/.venv/bin" ]; then
  export PATH="$GRIST_DIR/.venv/bin:$PATH"
fi
# Grist's tsc output lives under _build/{core,ext,stubs}/...
# and internal imports use namespace paths like `app/common/...`
# without a `./` prefix. Those resolve via NODE_PATH; without it
# the entry point dies on the first require. Match the path list
# their own package.json start script uses.
export NODE_PATH="_build:_build/stubs:_build/ext:_build/core"
node ./_build/stubs/app/server/server.js &
GRIST_PID=$!

# --- 3b. socat UDS<->TCP, bound IMMEDIATELY (before Grist is even up) ---
#
# The platform marks the grain Ready when http.sock appears, under a hard
# deadline (~30s). On a COLD first boot Grist runs home-db migrations +
# ActivationManager + API warmup BEFORE it binds :$PORT, which can itself
# exceed that deadline — so if we wait for the port before bringing socat
# up, the supervisor kills the grain mid-migration, it restarts, and we
# crash-loop ("restarting" -> "no such grain") with no Grist error, because
# Grist never finished starting, it was just slow.
#
# socat's UNIX-LISTEN binds instantly and is independent of the TCP target:
# the connect to 127.0.0.1:$PORT happens per-connection, at accept time. So
# bind http.sock NOW to satisfy readiness. Because the socket exists before
# Grist is accepting on :$PORT, an early request (the first browser load, or
# the proxy's wake-on-call after hibernation) would otherwise hit socat,
# fail to connect upstream, and surface as a BAD_GATEWAY "upstream". So have
# socat RETRY the connect to Grist (retry/interval) instead of failing: an
# early request just waits the ~second or two until Grist is listening, then
# proceeds — no spurious "upstream" during startup/wake. After the window it
# degrades to the old connection-refused (a genuinely dead Grist).
#
# EXCEPT in template-build mode: there, "ready" is the platform's
# "first-boot init is done" signal — sealing a template mid-bootstrap
# would clone a half-provisioned home DB. So the build defers http.sock
# until after section 4 (the platform gives template builds a 180s
# readiness budget for exactly this).
start_http_sock() {
  rm -f "$DARUDE_HTTP_SOCKET"
  /usr/bin/socat -T 86400 \
    UNIX-LISTEN:"$DARUDE_HTTP_SOCKET",fork,reuseaddr,unlink-early \
    TCP:127.0.0.1:$PORT,retry=120,interval=0.25 &
  SOCAT_PID=$!
}
SOCAT_PID=
if [ -z "${DARUDE_TEMPLATE_BUILD:-}" ]; then
  start_http_sock
fi

# Now wait for Grist to actually bind :$PORT before the doc bootstrap below
# needs the REST API. The grain is already Ready (socat is up), so this no
# longer races the readiness deadline — only the bootstrap does, and that's
# gated on the API poll in section 4. Allow a generous window for cold-boot
# migrations; if Grist dies outright, bail so the grain restarts cleanly.
for i in $(seq 1 240); do
  if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then
    break
  fi
  if ! kill -0 $GRIST_PID 2>/dev/null; then
    echo "grist: server died before binding :$PORT" >&2
    exit 1
  fi
  sleep 0.5
done

# --- 4. ensure the doc exists, resolve its id ---
# Same path the home-page redirect patch reads (exported above), so the
# writer here and the reader there can't drift apart.
DOC_ID_FILE="$DARUDE_GRIST_DOC_ID_FILE"
DOC_NAME="${DARUDE_GRAIN_NAME:-Default}"

# Binding :$PORT only means the listener is up; on first boot Grist is
# still running its home-db migrations and the REST API can 404/503 or
# redirect to login for a beat. Poll an authenticated API endpoint until
# it answers 200 before we try to create anything, so the workspace POST
# below isn't racing startup. (curl -w writes the HTTP status; -o the
# body, which we keep for diagnostics.)
ORG_WS_URL="http://127.0.0.1:$PORT/api/orgs/current/workspaces"
api_ready=
# Generous window: the grain is already Ready (socat is up), so a slow
# cold-boot API warmup here doesn't risk the readiness deadline — only this
# bootstrap waits, and timing out would needlessly restart a Ready grain.
for i in $(seq 1 240); do
  code=$(curl -sS -o /tmp/grist-ws.json -w '%{http_code}' \
    -H "X-Darude-Username: $BOOT_USER" "$ORG_WS_URL" 2>/dev/null || echo 000)
  if [ "$code" = "200" ]; then
    api_ready=1
    break
  fi
  if ! kill -0 $GRIST_PID 2>/dev/null; then
    echo "grist: server died before the API came up" >&2
    exit 1
  fi
  sleep 0.5
done
if [ -z "$api_ready" ]; then
  echo "grist: API not ready after 120s (last status $code):" >&2
  cat /tmp/grist-ws.json >&2 2>/dev/null || true
  exit 1
fi

if [ ! -s "$DOC_ID_FILE" ]; then
  # The readiness poll above already fetched the workspace list; an
  # existing workspace (idempotent restart) is reused. Otherwise create
  # one. Forward-auth resolves the call to BOOT_USER (set on the
  # X-Darude-Username header), so the workspace/doc is owned by them.
  WORKSPACE_ID=$(grep -o '"id":[0-9]*' /tmp/grist-ws.json | head -1 | sed 's/"id"://')
  if [ -z "$WORKSPACE_ID" ]; then
    WS_RESP=$(curl -sS -o /tmp/grist-ws-create.json -w '%{http_code}' -X POST \
      "$ORG_WS_URL" \
      -H "Content-Type: application/json" \
      -H "X-Darude-Username: $BOOT_USER" \
      -d "{\"name\":\"main\"}" || echo 000)
    WORKSPACE_ID=$(grep -o '"id":[0-9]*' /tmp/grist-ws-create.json | head -1 | sed 's/"id"://')
    if [ -z "$WORKSPACE_ID" ]; then
      echo "grist: failed to resolve workspace id (create status $WS_RESP):" >&2
      cat /tmp/grist-ws-create.json >&2 2>/dev/null || true
      exit 1
    fi
  fi
  DOC_RESP=$(curl -sS -X POST \
    "http://127.0.0.1:$PORT/api/workspaces/$WORKSPACE_ID/docs" \
    -H "Content-Type: application/json" \
    -H "X-Darude-Username: $BOOT_USER" \
    -d "{\"name\":\"$DOC_NAME\"}")
  # The docs endpoint returns the doc id as a bare quoted string.
  DOC_ID=$(echo "$DOC_RESP" | tr -d '"' | tr -d '[:space:]')
  if [ -z "$DOC_ID" ]; then
    echo "grist: doc create failed: $DOC_RESP" >&2
    exit 1
  fi
  # Pin a stable, human-readable urlId so the doc lives at /doc/default
  # and the home-page redirect can target a constant rather than the
  # random docId. Addressing the PATCH by docId works because a doc's
  # urlId initially equals (a prefix of) its docId. Done BEFORE the
  # marker file is written, so the marker's existence -- which the
  # redirect patch treats as "doc is ready" -- also implies the urlId is
  # live, leaving no window where /doc/default would 404.
  URLID_RESP=$(curl -sS -o /tmp/grist-urlid.json -w '%{http_code}' -X PATCH \
    "http://127.0.0.1:$PORT/api/docs/$DOC_ID" \
    -H "Content-Type: application/json" \
    -H "X-Darude-Username: $BOOT_USER" \
    -d "{\"urlId\":\"$DARUDE_GRIST_DOC_URLID\"}" || echo 000)
  if [ "$URLID_RESP" != "200" ]; then
    echo "grist: failed to set urlId=$DARUDE_GRIST_DOC_URLID (status $URLID_RESP):" >&2
    cat /tmp/grist-urlid.json >&2 2>/dev/null || true
    exit 1
  fi
  # Open this grain's docs to every authenticated grist user. The
  # workspace (and so the doc) is owned by the constant BOOT_USER;
  # accessors are distinct forward-auth users, so without this grant
  # nobody — the platform owner included — could see the doc.
  # everyone@getgrist.com is grist's built-in "all logged-in users"
  # principal; granting it editor on the WORKSPACE cascades to the doc
  # and makes accessors implicit guests of the org (enough to resolve
  # and open the doc).
  #
  # The grant MUST be at the workspace level, not the org: Grist's
  # UsersManager.verifyAndLookupDeltaEmails() forbids sharing with
  # everyone@ at the top (org) level for any non-support user —
  # `throw new ApiError("This user cannot share with everyone at top
  # level", 403)` — which is exactly the 403 the org-level PATCH used
  # to die on. Workspace/doc-level everyone@ sharing is permitted (it
  # is the standard "public workspace" pattern), so we scope the grant
  # to the one workspace this grain owns.
  #
  # This does NOT open the grain to the world: WHO can reach it at all
  # is the darude layer's call (caps + the shell proxy), so "everyone
  # grist-side" is exactly "every principal the grain was shared with".
  # Per-accessor attribution in the user-action log is preserved. Fail
  # loud: without the grant the grain is unusable.
  ACCESS_RESP=$(curl -sS -o /tmp/grist-access.json -w '%{http_code}' -X PATCH \
    "http://127.0.0.1:$PORT/api/workspaces/$WORKSPACE_ID/access" \
    -H "Content-Type: application/json" \
    -H "X-Darude-Username: $BOOT_USER" \
    -d '{"delta":{"users":{"everyone@getgrist.com":"editors"}}}' || echo 000)
  if [ "$ACCESS_RESP" != "200" ]; then
    echo "grist: failed to grant workspace access to everyone@ (status $ACCESS_RESP):" >&2
    cat /tmp/grist-access.json >&2 2>/dev/null || true
    exit 1
  fi
  echo -n "$DOC_ID" > "$DOC_ID_FILE"
  chmod 600 "$DOC_ID_FILE"
fi
DOC_ID="$(cat "$DOC_ID_FILE")"

# Template build: provisioning is complete — NOW signal readiness.
if [ -n "${DARUDE_TEMPLATE_BUILD:-}" ]; then
  start_http_sock
fi

# --- 5. launch grist-bridge ---
if [ -x "$GRIST_BRIDGE" ]; then
  DARUDE_GRIST_DOC_ID="$DOC_ID" \
    "$GRIST_BRIDGE" &
  BRIDGE_PID=$!
else
  echo "grist: bridge binary missing at $GRIST_BRIDGE; grist.v1 will not be served." >&2
  echo "grist: (run 'cd platformd-rs && cargo build --release -p darude-grist-bridge')" >&2
  BRIDGE_PID=
fi

# socat (section 3b) and the bridge are now both up.
echo "grist: up and serving (grist=$GRIST_PID socat=$SOCAT_PID bridge=${BRIDGE_PID:-none}) on :$PORT" >&2

cleanup() {
  kill $GRIST_PID $SOCAT_PID $BRIDGE_PID 2>/dev/null || true
}
# A platform-delivered SIGTERM (hibernation, template-build stop) must
# end in exit 0 — the platform reads a signal death as an unclean stop,
# and a state-template build refuses to seal one. Wait for the Grist
# server so its SQLite stores are flushed before we exit.
on_term() {
  cleanup
  wait $GRIST_PID 2>/dev/null || true
  trap - EXIT
  exit 0
}
trap on_term TERM INT
trap cleanup EXIT

# Take everyone down together if any child dies. Name which one exited and
# with what status first — a silent crash-loop here (the grain flips to
# "restarting" then "no such grain") otherwise gives no clue which of the
# three processes died. `wait -n` returns the exited child's status; we map
# the surviving set to figure out who it was.
#
# CRUCIAL: `|| rc=$?` is load-bearing under `set -e`. A bare `wait -n` that
# returns non-zero (a crashed child) trips errexit and kills this script
# BEFORE `rc=$?` and the diagnostics below ever run — defeating the whole
# point of this block (the crash exits silently, exactly what the comment
# above warns against). Capturing the status in the `||` keeps errexit from
# firing; we re-propagate it via `exit $rc` at the end so the grain still
# restarts on a child crash, now with a log line naming the culprit.
rc=0
if [ -n "$BRIDGE_PID" ]; then
  wait -n $GRIST_PID $SOCAT_PID $BRIDGE_PID || rc=$?
  kill -0 $GRIST_PID 2>/dev/null || echo "grist: GRIST server exited (status $rc) — grain will restart" >&2
  kill -0 $SOCAT_PID 2>/dev/null || echo "grist: socat (HTTP UDS bridge) exited (status $rc)" >&2
  kill -0 $BRIDGE_PID 2>/dev/null || echo "grist: grist-bridge exited (status $rc)" >&2
  kill $GRIST_PID $SOCAT_PID $BRIDGE_PID 2>/dev/null || true
else
  wait -n $GRIST_PID $SOCAT_PID || rc=$?
  kill -0 $GRIST_PID 2>/dev/null || echo "grist: GRIST server exited (status $rc) — grain will restart" >&2
  kill -0 $SOCAT_PID 2>/dev/null || echo "grist: socat (HTTP UDS bridge) exited (status $rc)" >&2
  kill $GRIST_PID $SOCAT_PID 2>/dev/null || true
fi
exit $rc
