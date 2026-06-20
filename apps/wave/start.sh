#!/bin/bash
# Wave launcher inside the darude sandbox.
#
#   1. bring up loopback in the per-instance netns (CAP_NET_ADMIN holds
#      in our user namespace; /sbin/ip is reachable via --ro-bind /usr).
#   2. stage Wave's config as ./reference.conf in cwd, since Wave's
#      ServerMain loads reference.conf via Typesafe Config from the cwd,
#      not via -Dwave.server.config (decompiled and verified).
#   3. launch the JVM via DarudeServerMain (alternative entry that
#      registers the auto-login filter before Jetty starts). Wait for
#      Wave's TCP :9898 to be accepting connections. Only THEN do we
#      open the UDS bridge — the platform's supervisor treats http.sock-
#      appearance as readiness, so we don't want it visible until Wave
#      can actually serve.
#   4. launch the wave-bridge sibling (Rust, capnp <-> Wave HTTP) so
#      the grain provides wave.v1 to other apps via the broker.
#   5. run socat as a UDS↔TCP forwarder; wait on any child.

set -e

APP=/darude/workspace/apps/wave
JAVA=/usr/lib/jvm/java-8-openjdk-amd64/jre/bin/java
WAVE_JAR="$APP/dist/wave-in-a-box-server-0.4.0-incubating.jar"
BRIDGE_JAR="$APP/bridge-java/dist/wave-darude-bridge.jar"
WAVE_BRIDGE=/darude/workspace/platformd-rs/target/release/wave-bridge
PORT=9898

if [ -z "${DARUDE_HTTP_SOCKET:-}" ]; then
  echo "wave: DARUDE_HTTP_SOCKET not set" >&2
  exit 1
fi
if [ ! -f "$WAVE_JAR" ]; then
  echo "wave: Apache Wave bundle not fetched. Run 'pnpm --filter @darude/wave build' on the host." >&2
  exit 1
fi
if [ ! -f "$BRIDGE_JAR" ]; then
  echo "wave: bridge JAR not built. Run 'pnpm --filter @darude/wave build' (chains fetch + bridge-java/build.sh)." >&2
  exit 1
fi

# --- 1. lo up ---
/sbin/ip link set lo up 2>/dev/null || true

# --- 2. cwd = writable state; stage config + state dirs ---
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

# --- 3. launch Wave in background via DarudeServerMain ---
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

# --- 4. launch wave-bridge (provides wave.v1 on cap.sock) ---
# Wave is up; the bridge can register safely. We launch it AFTER
# Wave's TCP listener is healthy so the first wave.v1 method call
# doesn't race the JVM startup.
if [ -x "$WAVE_BRIDGE" ]; then
  "$WAVE_BRIDGE" &
  BRIDGE_PID=$!
else
  echo "wave: wave-bridge binary missing at $WAVE_BRIDGE; wave.v1 will not be provided." >&2
  echo "wave: (run 'cd platformd-rs && cargo build --release -p darude-wave-bridge')" >&2
  BRIDGE_PID=
fi

# --- 5. bring the UDS bridge online; bwrap --die-with-parent + pid-ns
#        cleans both children when the supervisor kills the wrapper.
rm -f "$DARUDE_HTTP_SOCKET"
# `-T 86400` overrides socat's default 0.5s half-close timeout. The
# default kills the TCP connection to Jetty 500ms after either side
# half-closes, which Jetty interprets as the WebSocket being gone —
# subsequent broadcasts then log 'Websocket is not connected'. WS
# connections can be idle for minutes; one-day timeout is effectively
# infinite without ever wedging.
# `-d -d` logs WARNING+NOTICE so we can see exactly when sockets
# half-close in /darude/state/socat.log if anything's still wrong.
/usr/bin/socat -T 86400 -d -d -lf /darude/state/socat.log \
  UNIX-LISTEN:"$DARUDE_HTTP_SOCKET",fork,reuseaddr,unlink-early \
  TCP:127.0.0.1:$PORT &
SOCAT_PID=$!

# If any one dies, take the others with us so the supervisor sees the
# instance go down. A dead socat alone would leave http.sock answering
# but every proxy request would 502; a dead JVM with live socat is
# worse, every request gets a TCP RST after the UDS handshake.
if [ -n "$BRIDGE_PID" ]; then
  wait -n $JAVA_PID $SOCAT_PID $BRIDGE_PID
  kill $JAVA_PID $SOCAT_PID $BRIDGE_PID 2>/dev/null || true
else
  wait -n $JAVA_PID $SOCAT_PID
  kill $JAVA_PID $SOCAT_PID 2>/dev/null || true
fi
exit 0
