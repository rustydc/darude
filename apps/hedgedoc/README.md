# HedgeDoc on Darude

Real HedgeDoc 1.10.8 (the actively maintained successor to CodiMD)
packaged as a darude grain. Same approach as `apps/rustpad` and
`apps/wave`: vendor an unmodified upstream release and wrap it in a small
`start.sh`. The only source changes are a few small patches.

## What's vendored

Just the darude glue — upstream is fetched, not committed (`.gitignore`
lists `upstream/`):

| file                              | purpose                                                                 |
| --------------------------------- | ----------------------------------------------------------------------- |
| `darude.app.yaml`                 | manifest — `runtime: command`, HTTP route, share permissions            |
| `fetch.sh`                        | host-side: clone HedgeDoc @ pinned 1.10.8, patch, `yarn install && build`|
| `start.sh`                        | sandbox launcher: lo-up, generate config, run, socat bridge             |
| `patches/00-darude-display-name.patch`   | use the proxy's `X-Darude-Display-Name` as the anonymous editor name |
| `patches/01-darude-single-document.patch` | redirect the grain root to one fixed note (no welcome page)        |
| `patches/02-darude-no-new-note.patch`     | hide "+ New" / 403 `/new` but still auto-create the fixed note     |
| `patches/03-darude-mathjax-webfonts.patch`| force MathJax's bundled TeX web fonts (no tofu boxes in the frame) |
| `patches/04-darude-note-create-race.patch`| reopen the fixed note instead of 409 when first-visit creates race |
| `patches/05-darude-readonly-share.patch`  | enforce `X-Darude-Permissions` read-only shares on socket.io + `/uploadimage` |

Build it with `apps/hedgedoc/fetch.sh` on the host before launching the
grain.

## Why HedgeDoc (not CodiMD)

HedgeDoc is the maintained community continuation of CodiMD (HackMD CE →
CodiMD → renamed HedgeDoc in 2020). The `hackmdio/codimd` 2.x line is
comparatively inactive. HedgeDoc 1.x shares CodiMD's architecture (Node +
Sequelize + socket.io + EJS), so this port is the same shape — but on the
maintained branch, and a little simpler: the `sqlite3` driver is a
bundled dependency and schema migrations run automatically at boot
(umzug), so neither needs wiring here.

## Design: anonymous single-user grain

HedgeDoc ships its own account system (email, OAuth, LDAP, SAML…).
Darude's rule is the opposite — **the shell owns all auth; apps see no
passwords** — so we run HedgeDoc the Sandstorm way:

- HedgeDoc's own login surface is **off** (`CMD_EMAIL=false`,
  `CMD_ALLOW_EMAIL_REGISTER=false`); anonymous editing is **on**
  (`CMD_ALLOW_ANONYMOUS`, `CMD_ALLOW_ANONYMOUS_EDITS`,
  `CMD_DEFAULT_PERMISSION=freely`). HedgeDoc 1.x still honours the
  `CMD_*` env prefix.
- Each per-user grain is one user's private space. Isolation comes from
  the **grain boundary**, not HedgeDoc logins — same as the rustpad port.
- **Single document, no welcome page.** `patches/01-darude-single-document.patch`
  redirects the grain root to one fixed note (`/note`), so every visit
  reopens the same document instead of HedgeDoc's landing/history page —
  the rustpad model. `allowFreeURL` auto-creates the note on first visit
  and reopens it after.
- **No "+ New" note.** Since the grain *is* one document, note creation
  is off (`CMD_DISABLE_NOTE_CREATION=true`): HedgeDoc hides the "+ New"
  button in the editor navbar and its `/new` routes return 403
  (`controller.createFromPOST` → `errorForbidden`). That flag also makes
  upstream 404 the free-URL auto-create of the fixed note, so
  `patches/02-darude-no-new-note.patch` carves out the one
  `createIfNotFound` path (`showNote` → `findNote`) to still create
  `/note` on first visit.
- For attribution, `patches/00-darude-display-name.patch` reads the
  `X-Darude-Display-Name` header the reverse proxy injects on the
  socket.io handshake and uses it as the editor's name, instead of
  HedgeDoc's random "Guest \<name\>". No other upstream code changes.

A 401 on `GET /me` is **expected, not an error**: it's HedgeDoc's
anonymous response (`{status:'forbidden'}`), and the client handles it by
falling back to guest mode (`checkIfAuth`'s `noCallback`). Anonymous
editing is unaffected.

**Sharing/permissions.** The manifest declares `rights: [read, write]`
(owner sessions additionally carry the `owner` marker). Who can reach the
grain at all still rides darude's routing/grants, not HedgeDoc's ACLs —
but the *level* of access is now enforced inside the grain on both
surfaces:

- **HTTP/socket.io:** the platform proxy stamps the accessor's grant
  rights on every request as `X-Darude-Permissions` (including the
  socket.io handshake). `patches/05-darude-readonly-share.patch` captures
  that header at handshake and gates HedgeDoc's `ifMayEdit` check: a
  share whose rights carry none of `write`/`edit`/`owner` is read-only —
  its operations are silently dropped server-side (exactly like
  upstream's locked notes) while it keeps receiving remote updates, and
  `POST /uploadimage` returns 403. An absent header (direct dev access,
  no proxy) keeps full access, and the anonymous-editing config
  (`CMD_DEFAULT_PERMISSION=freely`) is unchanged for writable shares.
- **hedgedoc.v1 (capnp):** the bridge freezes `can_write` from the
  session grant's rights at handshake; see below.

## Persistence & networking

- **SQLite, single process.** `start.sh` generates a `config.json`
  pointing HedgeDoc's Sequelize store at `DARUDE_STATE_DIR/hedgedoc.sqlite`,
  so the whole grain is one process — no separate database service. The
  `sqlite3` driver is bundled upstream; migrations run at boot. Notes
  survive stop/restart; only `delete` purges the state dir.
- **All writes go to the state dir.** The workspace bind is read-only,
  so the SQLite db, `uploads/` (filesystem image backend), `tmp/`
  (`TMPDIR`), and the persisted session secret all live under
  `DARUDE_STATE_DIR`.
- **WebSocket bridge.** HedgeDoc binds TCP `127.0.0.1:3000` and uses
  socket.io. `start.sh` brings loopback up in the per-instance netns and
  runs `socat -T 86400` as a UDS↔TCP bridge — the long idle timeout
  keeps editing sessions alive (same fix as rustpad/wave).
- **Cross-site session cookie (iframe).** The shell frames each grain
  cross-site, so HedgeDoc's own `connect.sid` session cookie is a
  third-party cookie inside the frame. HedgeDoc's socket.io gatekeeper
  (`lib/realtime.js` `secure()`) *rejects any handshake with no
  `connect.sid`* (`AUTH failed: No cookie transmitted.`), and HedgeDoc
  sets that cookie `SameSite=Lax` with no `Secure`/`Partitioned` (and
  can't emit `Partitioned` at all), so the browser withholds it in the
  frame — the editor loads fine in a new tab but sits OFFLINE when
  embedded. The darude reverse proxy now re-stamps every upstream
  `Set-Cookie` with the same cross-site-iframe attributes it gives its
  own grain cookie (`SameSite=None; Secure; Partitioned` in a secure
  context — see `rewrite_grain_set_cookies` in `platformd/src/http.rs`),
  so no app-side cookie config is needed here.
- **No egress.** Anonymous auth + filesystem uploads + `CMD_USECDN=false`
  need no outbound network, so the grain runs in an empty netns
  (`egress: false`). `yarn install` happens host-side in `fetch.sh`.

## Integration notes

- **Yarn 4, not npm.** HedgeDoc 1.10.8 ships as a Yarn 4 project
  (`package.json` `packageManager: yarn@4.x`) and pulls `patch:`-protocol
  dependencies that npm cannot install (`EUNSUPPORTEDPROTOCOL`). `fetch.sh`
  therefore drives the repo's own vendored yarn release
  (`.yarn/releases/yarn-*.cjs`, run via `node`), so no global yarn or
  corepack is needed on the host. `.yarnrc.yml` sets
  `nodeLinker: node-modules`, so the result is an ordinary `node_modules`
  tree that `node app.js` requires at runtime.
- **webpack 4 + OpenSSL 3.** The frontend still builds with webpack 4,
  which breaks on OpenSSL 3 (Node 17+). `fetch.sh` sets
  `--openssl-legacy-provider` on newer Node so the build succeeds. Upstream
  declares `engines.node >=18`; set `HEDGEDOC_NODE_BIN` to choose the
  interpreter. Verified end-to-end (`yarn install` + `sqlite3` load +
  `yarn build`, 130 bundle artifacts) on Node 22.
- **CSP disabled (`CMD_CSP_ENABLE=false`).** HedgeDoc builds its
  `style-src`/`script-src` as `config.serverURL + '/build/'`. With no
  `CMD_DOMAIN`, `serverURL` is empty, so those collapse to the bare path
  `/build/` — not a valid CSP source — and the browser blocks the
  grain's own CSS/JS. The grain host is a dynamic per-instance subdomain
  (and http/https varies local vs deployed), so `CMD_DOMAIN` can't be
  pinned to repair the directives. darude already supplies the isolation
  boundary, so HedgeDoc's CSP (aimed at multi-tenant instances) is
  turned off. Re-enable it if you front the grain with a fixed domain.
- **Deploy knob.** HedgeDoc derives absolute URLs from the request
  `Host` header by default (no `CMD_DOMAIN` set), which suits darude's
  per-grain subdomain routing. If you front it with a fixed domain, set
  `CMD_DOMAIN`/`CMD_PROTOCOL_USESSL` in `start.sh` to match. (The
  "Neither 'domain' nor 'CMD_DOMAIN' is configured" startup line is a
  benign warning under subdomain routing.)
- **MathJax web fonts forced (`patches/03-darude-mathjax-webfonts.patch`).**
  MathJax (HTML-CSS output) decides between locally-installed fonts and its
  bundled web fonts by *measuring* test glyphs. Inside the shell iframe that
  measurement misfires — MathJax concludes the TeX fonts are installed
  locally, never loads a single `.woff`, and sets `font-family: MathJax_*`.
  The browser then substitutes: ordinary letters limp by on a serif
  fallback while glyphs with no system equivalent (`\mathcal`, `\mathfrak`,
  large operators) render as tofu boxes. The patch sets HTML-CSS
  `availableFonts: []` + `webFont: 'TeX'` in `mathjax-config-extra.js`,
  forcing the bundled web fonts unconditionally. They load fine from
  `/build/fonts/HTML-CSS/TeX/woff` — webpack copies the unpacked MathJax to
  `/build/MathJax/` and the font binaries to the sibling `/build/fonts/`,
  which is exactly where unpacked MathJax looks (`[MathJax]/../fonts`).

## hedgedoc.v1 capability bridge

`crates/apps/hedgedoc-bridge` exposes the note to agent / script grains
through the broker as the `hedgedoc.v1` capnp interface (declared in the
manifest's `provides:` block, served on `DARUDE_SESSION_SOCKET`).
`start.sh` launches it as a sidecar after HedgeDoc's port is up; if the
binary is absent the editor grain still serves HTTP fine — only the capnp
surface is missing. Build it with
`cd platformd-rs && cargo build --release -p darude-hedgedoc-bridge`.

The surface (see `schemas/hedgedoc-v1.capnp`): `getText` / `getLength` /
`getRange` reads, `insertText` / `deleteRange` / `appendText` /
`replaceAll` edits, plus the shared `TextWriter` (`openWriter`) and
`ChangeListener` (`listen`) interfaces. Offsets and lengths are in UTF-16
code units, matching HedgeDoc's OT counting (== characters for BMP text).

**Rights enforcement** (same split the miniflux bridge makes): the
session factory freezes `can_write` from the grant's rights — `write` or
`owner` (an `edit` spelling is tolerated too) grants writes. Reads,
`listen` and `watch` need only `read`; `insertText` / `deleteRange` /
`appendText` / `replaceAll` / `openWriter` (a `TextWriter` is a write
surface) fail on a read-only cap with a "read-only cap" error.

How it works (and why it's heavier than the rustpad bridge):

- **Transport.** HedgeDoc speaks socket.io v4 (Engine.IO v4), not
  rustpad's bare JSON-over-WebSocket. The bridge hand-rolls the framing
  subset it needs (`mod sio`) over `tokio-tungstenite`.
- **Auth.** `io.use(realtime.secure)` rejects a cookieless socket, so the
  bridge first does `GET /note` over HTTP to mint a signed `connect.sid`
  (which also auto-creates the note), then replays that cookie on the
  socket.io handshake. It connects with `?noteId=note` and an
  `X-Darude-Display-Name` header so the agent shows up as a named editor
  (via `patches/00-darude-display-name.patch`).
- **OT in UTF-16.** `mod ot` is a faithful port of HedgeDoc's
  `lib/ot/{text-operation,client}.js` — TextOperation (apply / compose /
  transform) plus the Client synchronization state machine — working in
  UTF-16 units, so the bridge and a human editing concurrently converge.
  Unit-tested for apply / transform-convergence / compose / the
  local-edit-vs-remote-op round trip and the socket.io frame codec.
