# Apache Wave on Darude

Real Apache Wave 0.4.0 (incubating, last release; the project retired
2018). Same code, same look and feel, packaged as a darude app.

## What's vendored

Just the darude glue:

| file              | purpose                                                       |
| ----------------- | ------------------------------------------------------------- |
| `darude.app.yaml`| manifest — `runtime: command`, `binds: [/etc/java-8-openjdk]` |
| `start.sh`        | sandbox launcher: lo-up, socat bridge, exec java              |
| `server.config`   | Wave config, `resource_bases` absolute-ified for our sandbox  |
| `jaas.config`     | unchanged from upstream                                       |
| `wiab-logging.conf`| unchanged from upstream                                      |
| `fetch.sh`        | downloads the upstream binary tarball on first build          |

The upstream bundle (`dist/wave-in-a-box-server-0.4.0-incubating.jar`
and `war/`) is fetched by `pnpm --filter @darude/wave build` and
gitignored.

## Modernization notes

Two changes were needed to get the unmodified 2016 release to run
end-to-end. **No Wave source code was changed.**

1. **Run on OpenJDK 8.** Wave's Atmosphere 2.1.0 (the WebSocket layer)
   calls `((URLClassLoader) classLoader).getURLs()` and constructs a
   fresh `URLClassLoader` from the result. On JDK 9+ the returned array
   contains nulls and the `URLClassPath` constructor throws NPE inside
   `ArrayDeque.add`. JDK 8's `URLClassLoader.getURLs()` returns non-null
   URLs, so the classpath scan completes. We install
   `openjdk-8-jre-headless` from apt and point `start.sh` at it
   directly. (JDK 21 is used for everything else.)

2. **Bridge TCP localhost to a Unix socket.** Wave's Jetty 9.1 binds
   `localhost:9898` with a TCP `ServerConnector` (Jetty's UDS connector
   class doesn't exist in that version). The darude sandbox gives
   each app an empty netns. `start.sh` brings `lo` up inside the
   namespace (we have CAP_NET_ADMIN in our user namespace) and runs
   `socat UNIX-LISTEN:$DARUDE_HTTP_SOCKET TCP:127.0.0.1:9898` so the
   platform's reverse proxy sees a normal Unix socket. The sandbox
   still has no external network — `egress: false` holds.

## Open follow-ups

- **WebSocket upgrade in the proxy.** Wave's real-time collaboration
  runs over WebSocket (Atmosphere). The darude proxy
  (`packages/platformd/src/server.ts`) currently only forwards HTTP
  requests; `server.on("upgrade", …)` + a corresponding UDS upgrade
  dance is needed for live collab to work. Static pages, signup, and
  login all work over plain HTTP today.
- **Identity-header bridge.** Wave runs its own JAAS-based auth, so a
  user logs in twice today: once at darude's `/login`, then again
  at Wave's `/auth/signin`. A small `Filter` that creates / auto-logs
  in a Wave account from `X-Darude-Username` would close the gap.
  Wave's `RegistrationServlet` is reusable for the create path.
- **GWT modernization is out of scope.** The web client is the
  GWT-compiled JavaScript from the 2016 release. We're explicitly
  preserving its look and feel; no client-side modernization done.
