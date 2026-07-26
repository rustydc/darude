#!/bin/bash
# Wave launcher inside the darude sandbox.
#
#   1. stage Wave's config as ./reference.conf in cwd, since Wave's
#      ServerMain loads reference.conf via Typesafe Config from the cwd,
#      not via -Dwave.server.config (decompiled and verified).
#   2. launch the JVM via DarudeServerMain (alternative entry that
#      registers the auto-login filter before Jetty starts). Wait for
#      Wave's TCP :9898 to be accepting connections.
#   3. launch the wave-bridge sibling (Rust, capnp <-> Wave HTTP) so
#      the grain provides wave.v1 to other apps via the broker.
#
# HTTP ingress is the platform's job: the manifest declares `port: 9898`, so
# the static ingress bridge binds $DARUDE_HTTP_SOCKET and forwards to
# 127.0.0.1:9898 (ws upgrades included) — no socat, no /sbin/ip.

set -e

# Runs inside a self-contained OCI image (runtime: image; see darude.app.yaml)
# that bundles the JDK 8 JRE, the Wave + bridge JARs, the wave-bridge, the war/
# tree, the configs, bash and busybox — nothing is bound from the host but the
# run + state dirs. So /app, not /darude/workspace.
#
# In-image PATH: the JRE's bin plus busybox coreutils at /bin.
export PATH="/usr/lib/jvm/java-8-openjdk-amd64/jre/bin:/usr/bin:/bin:${PATH:-}"

# fontconfig (AWT font lookup for the /iniavatars initials renderer) wants a
# cache dir; the image's /var/cache isn't writable and $HOME may not exist,
# so point the xdg cachedir at grain state. Missing cache is non-fatal —
# fontconfig rescans — but the rescan-every-lookup path is slow and noisy.
export XDG_CACHE_HOME=/darude/state/.cache

APP=/app
JAVA=/usr/lib/jvm/java-8-openjdk-amd64/jre/bin/java
WAVE_JAR="$APP/dist/wave-in-a-box-server-0.4.0-incubating.jar"
BRIDGE_JAR="$APP/bridge-java/dist/wave-darude-bridge.jar"
WAVE_BRIDGE="$APP/bin/wave-bridge"
PORT=9898

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "wave: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -f "$WAVE_JAR" ]; then
  echo "wave: Apache Wave bundle missing at $WAVE_JAR." >&2
  echo "wave: run apps/wave/fetch.sh on the host to (re)build img.tar." >&2
  exit 1
fi
if [ ! -f "$BRIDGE_JAR" ]; then
  echo "wave: bridge JAR missing at $BRIDGE_JAR." >&2
  echo "wave: run apps/wave/fetch.sh on the host to (re)build img.tar." >&2
  exit 1
fi

# --- 1. cwd = writable state; stage config + state dirs ---
cd /darude/state
mkdir -p _sessions _deltas _accounts _attachments _indexes _certificates _thumbnail_patterns
cp "$APP/server.config" reference.conf

# Tell Wave its public hostname so the GWT client's self-URLs match
# what the browser actually reached us on. Without this, Wave's
# fallback path is http_frontend_addresses[0] = "localhost:9898" —
# its internal Jetty bind — which the browser obviously can't reach,
# and you see `:9898` showing up in the rendered HTML / WS URLs.
#
# DARUDE_GRAIN_HOST is injected by the platformd supervisor; it's
# "<grain-slug>.<shellHost>:<port>" matching the URL the browser
# used (so e.g. "wave-b22ea49c.localhost:7777" in dev,
# "wave-b22ea49c.darude.example.com" behind TLS in prod).
if [ -n "${DARUDE_GRAIN_HOST:-}" ]; then
  # Set all three. The comments in server.config claim
  # http_websocket_public_address cascades from
  # http_frontend_public_address when empty, but in practice the
  # JVM falls back to http_frontend_addresses[0] (= localhost:9898),
  # which the browser obviously can't reach from the grain
  # subdomain. Same for http_websocket_presented_address. Set
  # them explicitly so the GWT client's WebSocket URL points at
  # the same origin the page was served from.
  sed -i \
    -e "s|http_frontend_public_address : \"\"|http_frontend_public_address : \"$DARUDE_GRAIN_HOST\"|" \
    -e "s|http_websocket_public_address : \"\"|http_websocket_public_address : \"$DARUDE_GRAIN_HOST\"|" \
    -e "s|http_websocket_presented_address : \"\"|http_websocket_presented_address : \"$DARUDE_GRAIN_HOST\"|" \
    reference.conf
  echo "wave: public address = $DARUDE_GRAIN_HOST"
fi

# --- 2. launch Wave in background via DarudeServerMain ---
# We use -cp instead of -jar because -jar pins Main-Class to Wave's
# upstream ServerMain. The Wave server JAR is a shaded fat JAR (all
# deps inlined: Guice, Jetty, Atmosphere, Typesafe Config), so a
# straight -cp pickup of wave.jar plus our bridge JAR gives us the
# whole transitive set with no extra lib dir.
"$JAVA" \
  -Djava.util.logging.config.file="$APP/wiab-logging.conf" \
  -Djava.security.auth.login.config="$APP/jaas.config" \
  -cp "$WAVE_JAR:$BRIDGE_JAR" \
  com.darude.wave.DarudeServerMain &
JAVA_PID=$!

# Wait up to ~30s for Wave's HTTP to accept connections. /dev/tcp is a
# bash builtin so we don't add a binary dependency.
for i in $(seq 1 60); do
  if (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null; then
    break
  fi
  # If java died before we got there, bail.
  if ! kill -0 $JAVA_PID 2>/dev/null; then
    echo "wave: java exited before binding :$PORT" >&2
    exit 1
  fi
  sleep 0.5
done

# --- 3. launch wave-bridge (provides wave.v1 on cap.sock) ---
# Wave is up; the bridge can register safely. We launch it AFTER
# Wave's TCP listener is healthy so the first wave.v1 method call
# doesn't race the JVM startup.
if [ -x "$WAVE_BRIDGE" ]; then
  "$WAVE_BRIDGE" &
  BRIDGE_PID=$!
else
  echo "wave: wave-bridge binary missing at $WAVE_BRIDGE; wave.v1 will not be provided." >&2
  echo "wave: (run apps/wave/fetch.sh to rebuild the image)" >&2
  BRIDGE_PID=
fi

# The platform's ingress bridge owns http.sock; we run Wave + the bridge.
echo "wave: up and serving (java=$JAVA_PID bridge=${BRIDGE_PID:-none}) on :$PORT" >&2

cleanup() {
  kill $JAVA_PID $BRIDGE_PID 2>/dev/null || true
}
# A platform-delivered SIGTERM (hibernation) must end in exit 0 — the
# platform reads a signal death as an unclean stop. Wait for the JVM so its
# on-disk stores are flushed before we exit.
on_term() {
  cleanup
  wait $JAVA_PID 2>/dev/null || true
  trap - EXIT
  exit 0
}
trap on_term TERM INT
trap cleanup EXIT

# If any one dies, take the others with us so the supervisor sees the
# instance go down. `|| rc=$?` keeps `set -e` from killing this script before
# the diagnostics + `exit $rc` run.
rc=0
if [ -n "$BRIDGE_PID" ]; then
  wait -n $JAVA_PID $BRIDGE_PID || rc=$?
  kill -0 $JAVA_PID  2>/dev/null || echo "wave: JVM exited (status $rc) — grain will restart" >&2
  kill -0 $BRIDGE_PID 2>/dev/null || echo "wave: wave-bridge exited (status $rc)" >&2
  kill $JAVA_PID $BRIDGE_PID 2>/dev/null || true
else
  wait $JAVA_PID || rc=$?
  echo "wave: JVM exited (status $rc) — grain will restart" >&2
fi
exit $rc
