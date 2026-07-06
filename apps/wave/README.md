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
| `fetch.sh`        | downloads the upstream binary tarball on first build, then re-skins it (see Branding) |
| `branding/`       | Google Wave assets (`favicon.ico`, `logo.gif`) + `patch_class.py`, applied by `fetch.sh` |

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

## Branding (Google Wave nostalgia)

`fetch.sh` re-skins the fetched bundle for a more nostalgic Google Wave
look. Like the keyIdentifier polyfill, this touches only the downloaded
artifacts at build time — **no Wave source is changed** — and is fully
idempotent.

- **Assets** (`branding/` → `war/static/`): `favicon.ico` becomes the
  browser-tab icon (the host pages link `/static/favicon.ico`), and
  `logo.gif` — the animated "Google wave" wordmark — is installed as
  `logo.gif`, which the topbar `<img>` is repointed to.
- **Host page** (`branding/patch_class.py`): the browser-tab `<title>`,
  the topbar logo path/size, and the topbar caption are baked into GXP
  templates compiled to `.class` files in the shaded server jar
  (`org/waveprotocol/box/server/gxp/{WaveClientPage,TopBar}.class`), so
  the script rewrites those `CONSTANT_Utf8` entries in place (fixing the
  2-byte length field — `.class` references constants by index, not byte
  offset, so this is safe). It changes the title `Wave in a Box` →
  `Google Wave`, repoints the topbar logo to `/static/logo.gif` with a
  height bound to the 32px bar, and drops the now-redundant
  `Wave in a box` caption (the wordmark already reads "Google wave").

## Identity bridge (`bridge-java/`)

A tiny Java module that compiles against the upstream Wave server jar
and runs on the same classpath. Two pieces:

| class                | purpose                                                          |
| -------------------- | ---------------------------------------------------------------- |
| `DarudeAuthFilter`   | Servlet filter on `/*`. Reads `X-Darude-Username` and (creating  |
|                      | the account if missing via `AccountStore.putAccount`) stamps the |
|                      | session principal — exactly what `AuthenticationServlet` does on |
|                      | a successful `/auth/signin` POST. Wave never sees a password.    |
| `DarudeWaveServlet`  | Internal mutation endpoint mounted at `/_darude/wave/*`. Guice-  |
|                      | injects `WaveletProvider`, `OperationServiceRegistry`,           |
|                      | `ConversationUtil`, `EventDataConverterManager`. Takes flat JSON |
|                      | (e.g. `{"initialBlipText":"hi"}`) and runs Wave's robot          |
|                      | operations in-process — no OAuth, no Atmosphere WebSocket dance. |
|                      | Reachable only from loopback (proxy blocks external `/_darude/`, |
|                      | servlet additionally enforces `RemoteAddr` is `127.0.0.1`/`::1`).|
| `DarudeServerMain`   | Alternative `main(String[])`. Builds the same Guice graph as     |
|                      | upstream `ServerMain`, but installs a `TypeListener` that fires  |
|                      | when `ServerRpcProvider` is provisioned and registers both the   |
|                      | filter and the admin servlet before `initializeServlets` runs.   |
|                      | Filter order in Wave is insertion order, so ours runs ahead of   |
|                      | `RequestScopeFilter` / `TimingFilter` / `GuiceFilter`.           |

No upstream Wave source changes. `start.sh` launches with
`-cp wave.jar:wave-darude-bridge.jar com.darude.wave.DarudeServerMain`
instead of `-jar wave.jar` (which would force-pin Main-Class to
upstream's `ServerMain`). Wave's server jar is a shaded fat jar — all
deps (Guice 3, Jetty 9.1, Atmosphere 2.1, Typesafe Config) are inside
it — so `-cp` of just two files is enough.

The header is trusted because Wave is only reachable from (a) the
darude reverse proxy, which strips inbound `X-Darude-*` and re-injects
its own per-shell-session values; and (b) the `wave-bridge` sibling
process inside the same grain netns. Either way the value originated
inside platformd.

`server.config` sets both `disable_registration : true` and
`disable_loginpage : true`. The `/auth/signin` page is dead code in
this configuration.

### Sharing and rights

The header carries identity, not permissions. The proxy also stamps
`X-Darude-Permissions`, but unpatched Wave ignores it: all document
operations ride the GWT/Atmosphere realtime channel inside the JVM,
so the web UI cannot be held to a read-only grant. The manifest
therefore gates the data plane at the proxy (`routes[0].require:
[mutate]`): a grant without `mutate` gets no HTTP at all — it keeps
the `wave.v1` cap, where the bridge enforces the grant's rights,
refusing the mutating methods (`createWave`, `appendBlip`,
`annotate`, `clearAnnotation`, `appendMarkup`, `openBlipWriter`)
unless the cap carries `mutate`. So every share level means what it
says: `read` = API-only read, `mutate` = full web + API. A
darude-trust patch gating the Atmosphere op channel on the
permissions header would let read grants have a genuinely read-only
web UI; that's deep upstream surgery in a retired codebase and is
left as a TODO.

## Cap RPC (`wave.v1`)

The wave grain provides `wave.v1` (schema:
`platformd-rs/schemas/wave-v1.capnp`). The provider is the
`wave-bridge` Rust crate
(`platformd-rs/crates/apps/wave-bridge/`), a small sibling process
launched from `start.sh` alongside the JVM and `socat`. It:

1. Connects to `/darude/run/cap.sock`, handshakes, registers a
   `WaveV1` impl into the bootstrap. The supervisor exposes it via
   the broker like any other cross-grain interface.
2. Translates each method call into HTTP against Wave's loopback
   `127.0.0.1:9898`. Identity: the cap is bound to a participant id
   at session-handshake time (the bridge's session factory reads it
   from the dialing principal); the bridge sets `X-Darude-Username`
   on outbound requests and `DarudeAuthFilter` auto-creates /
   auto-logs in.

Cap surface:

| method            | status                                                          |
| ----------------- | --------------------------------------------------------------- |
| `search`          | implemented (proxies to Wave's `/search/` JSON endpoint)        |
| `getWave`         | implemented (POSTs `/_darude/wave/fetchWave` — title, participants, blip refs) |
| `getBlip`         | implemented (same endpoint; returns text + rich-text annotations) |
| `createWave`      | implemented (POSTs `/_darude/wave/createWave` → `DarudeWaveServlet`) |
| `appendBlip`      | implemented (POSTs `/_darude/wave/appendBlip` → `DarudeWaveServlet`) |
| `annotate`        | implemented (POSTs `/_darude/wave/annotate` — set styling/link annotation over a range) |
| `clearAnnotation` | implemented (POSTs `/_darude/wave/clearAnnotation`)             |
| `appendMarkup`    | implemented (POSTs `/_darude/wave/appendMarkup` — XML-fragment append) |
| `subscribe`       | implemented (SSE stream from `/_darude/wave/events` → fans into `Subscriber.event`) |
| `openBlipWriter`  | implemented (returns a `BlipWriter` cap; `append` POSTs `/_darude/wave/appendText`) |

### Rich text

Wave's rich text is plain text plus annotation ranges — the same
model the GWT editor uses. Styling keys live under `style/*`
(`style/fontWeight=bold`, `style/fontStyle=italic`,
`style/textDecoration=underline`, `style/color=#ff0000`, ...) and
`link/manual=<url>` makes a range a hyperlink.

- **View** — `getBlip` returns the blip's text together with its
  annotation list (key, value, `[start, end)` offsets into that
  text). The view comes from running `robot.fetchWave`
  (`FetchWaveService`) in-process via `/_darude/wave/fetchWave`; the
  event-data converter emits per-blip text in API coordinates and
  the annotations in those same coordinates. `getWave` rides the
  same endpoint for the wave-level view (title, participants, blip
  refs).
- **Edit** — `annotate` / `clearAnnotation` set or remove one
  annotation over a range (`document.modify` with
  `ModifyHow.ANNOTATE` / `CLEAR_ANNOTATION` and an explicit
  `RANGE`). The browser renders the styling live, and concurrent
  user edits OT against the annotation ops like any other client
  edit. `appendMarkup` (`document.appendMarkup`) appends a
  pre-parsed XML fragment as a new line — note Wave-in-a-Box only
  accepts vocabulary valid in its conversation document schema, so
  styling tags like `<b>` are rejected; style with `annotate`
  instead.

Offsets: annotation ranges are in the same coordinates as the
returned blip text. A blip's first character is the implicit leading
newline of its first line, so visible text usually starts at
offset 1.

Mutation goes through the same robot-operation infrastructure the
OAuth-secured Data API uses, just without the OAuth step:
`OperationQueue.createWavelet` for `wavelet.create`, manual
`OperationRequest` construction for `wavelet.appendBlip` /
`blip.continueThread`. Both run through
`OperationUtil.executeOperation` + `submitDeltas` against the
injected `WaveletProvider`. The author for the resulting deltas is
the participant set on the session by `DarudeAuthFilter`, so every
mutation is attributed correctly in Wave's audit trail.

`subscribe` pushes events the other direction. The caller passes a
`Subscriber` capability; the bridge holds it and invokes
`subscriber.event(...)` for every matching delta. The Subscription
cap's lifetime IS the subscription's lifetime — drop it on the
caller side and the bridge tears the SSE stream down. Inside the
JVM, `DarudeWaveServlet implements WaveBus.Subscriber` and
registers once at injection time; `waveletUpdate` fans events into
per-connection `ArrayBlockingQueue`s. A slow consumer (queue full)
gets dropped rather than blocking Wave's delta committer.

`openBlipWriter` is the live-streaming path — the shape an agent
wants to use when pushing LLM tokens into a blip with the browser
seeing them in real time. The returned `BlipWriter` cap holds
(waveId, blipId, participant); each `append(text)` commits one
`document.modify` op (`ModifyHow.INSERT_AFTER` with no range/index,
which defaults to end-of-blip) through the same `OperationUtil`
path as `appendBlip`. Wave's WaveBus broadcasts the resulting delta
to every connected Atmosphere client, so the GWT UI animates the
text as it arrives — same machinery as a user typing.

Ordering: appends through one `BlipWriter` are serialised by a
tokio FIFO `Mutex` on the bridge side, so chunks land in send
order. Across multiple writer caps on the same blip there's no
cross-writer ordering — Wave OTs whichever delta arrives first.
Per-chunk cost is one real delta (disk flush + WaveBus fan-out);
for token-stream rates that's tractable, but batching adjacent
chunks for ~50ms in the caller would meaningfully cut the commit
count.

## Open follow-ups

- **WebSocket upgrade in the proxy.** Wave's real-time collaboration
  runs over WebSocket (Atmosphere). The darude proxy
  (`platformd-rs/crates/platformd/src/http.rs`) does forward
  WebSocket upgrades for the user-facing path now; verify it's the
  same UDS upgrade dance for the grain-subdomain path the GWT client
  actually uses.
- **End-to-end test for `wave.v1`.** The mutation path runs the same
  in-process operation machinery the OAuth Data API uses, but we
  haven't exercised it under a live grain yet. An `e2e-wave-mutation`
  script (provision wave grain → install a small consumer app that
  requires `wave.v1` → call `createWave` + `appendBlip` → assert via
  `search`) would close the loop.
- **GWT modernization is out of scope.** The web client is the
  GWT-compiled JavaScript from the 2016 release. We're explicitly
  preserving its look and feel; no client-side modernization done.
