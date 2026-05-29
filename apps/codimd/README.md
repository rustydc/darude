# CodiMD on Darude

Real CodiMD 2.6.1 (the FOSS HackMD fork) packaged as a darude grain.
Same approach as `apps/rustpad` and `apps/wave`: vendor an unmodified
upstream release and wrap it in a small `start.sh`. The only source
change is a one-line identity patch.

## What's vendored

Just the darude glue — upstream is fetched, not committed (`.gitignore`
lists `upstream/`):

| file                              | purpose                                                                 |
| --------------------------------- | ----------------------------------------------------------------------- |
| `darude.app.yaml`                 | manifest — `runtime: command`, HTTP route, share permissions            |
| `fetch.sh`                        | host-side: clone CodiMD @ pinned 2.6.1, patch, `npm install && build`   |
| `start.sh`                        | sandbox launcher: lo-up, generate config, migrate, run, socat bridge    |
| `patches/00-darude-display-name.patch` | use the proxy's `X-Darude-Display-Name` as the anonymous editor name |

Build it with `apps/codimd/fetch.sh` on the host before launching the
grain.

## Design: anonymous single-user grain

CodiMD ships its own account system (email, OAuth, LDAP, SAML…). Darude's
rule is the opposite — **the shell owns all auth; apps see no
passwords** — so we run CodiMD the Sandstorm way:

- CodiMD's own login surface is **off** (`CMD_EMAIL=false`,
  `CMD_ALLOW_EMAIL_REGISTER=false`); anonymous editing is **on**
  (`CMD_ALLOW_ANONYMOUS`, `CMD_ALLOW_ANONYMOUS_EDITS`,
  `CMD_DEFAULT_PERMISSION=freely`).
- Each per-user grain is one user's private space. Isolation comes from
  the **grain boundary**, not CodiMD logins — same as the rustpad port.
- **Single document, no welcome page.** `patches/01-darude-single-document.patch`
  redirects the grain root to one fixed note (`/note`), so every visit
  reopens the same document instead of CodiMD's landing/history page —
  the rustpad model. `allowFreeURL` auto-creates the note on first
  visit and reopens it after.
- For attribution, `patches/00-darude-display-name.patch` reads the
  `X-Darude-Display-Name` header the reverse proxy injects on the
  socket.io handshake and uses it as the editor's name, instead of
  CodiMD's random "Guest \<animal\>". No other upstream code changes.

A 401 on `GET /me` is **expected, not an error**: it's CodiMD's
anonymous response (`{status:'forbidden'}`), and the client handles it
by falling back to guest mode (`checkIfAuth`'s `noCallback`). Anonymous
editing is unaffected.

Sharing/permissions ride darude's `http.route.v1` capability (the
`owner`/`edit`/`view` strings in the manifest), not CodiMD's ACLs.

## Persistence & networking

- **SQLite, single process.** `start.sh` generates a `config.json`
  pointing CodiMD's Sequelize store at `DARUDE_STATE_DIR/codimd.sqlite`,
  so the whole grain is one process — no separate database service.
  Notes survive stop/restart; only `delete` purges the state dir.
  Upstream ships only the pg/mysql drivers, so `fetch.sh` additionally
  installs `sqlite3` (Sequelize errors "Please install sqlite3 package
  manually" without it).
- **All writes go to the state dir.** The workspace bind is read-only,
  so the SQLite db, `uploads/` (filesystem image backend), `tmp/`
  (`TMPDIR`), and the persisted session secret all live under
  `DARUDE_STATE_DIR`.
- **WebSocket bridge.** CodiMD binds TCP `127.0.0.1:3000` and uses
  socket.io. `start.sh` brings loopback up in the per-instance netns and
  runs `socat -T 86400` as a UDS↔TCP bridge — the long idle timeout
  keeps editing sessions alive (same fix as rustpad/wave).
- **No egress.** Anonymous auth + filesystem uploads + `CMD_USECDN=false`
  need no outbound network, so the grain runs in an empty netns
  (`egress: false`). `npm install` happens host-side in `fetch.sh`.

## Integration notes (the wave/immich-style caveats)

This grain is wired end-to-end from existing, proven machinery (the
`runtime: command` + socat pattern), but two things are worth a first
launch on a real host to confirm — written down honestly rather than
hidden:

1. **Node 16, not the platform default.** CodiMD 2.6.1 pins
   `engines.node >=14 <17` and builds with webpack 4, which breaks on
   OpenSSL 3 (Node 17+). The rest of darude runs a modern Node; CodiMD
   is the exception (cf. wave pinning JDK 8). Point `fetch.sh` and
   `start.sh` at a Node 16 with `CODIMD_NODE_BIN=/path/to/node16`.
   `fetch.sh` falls back to `--openssl-legacy-provider` on newer Node so
   the build at least attempts to run, but a real Node 16 is the
   supported path.
2. **First-run SQLite migration.** `start.sh` runs `sequelize db:migrate`
   (via the `.sequelizerc` that `fetch.sh` activates from upstream's
   `.example`) before starting the app. This is the step to watch on the
   first launch against an empty state dir.

One deploy knob to be aware of: CodiMD derives absolute URLs from the
request `Host` header by default (no `CMD_DOMAIN` set), which suits
darude's per-grain subdomain routing. If you front it with a fixed
domain, set `CMD_DOMAIN`/`CMD_PROTOCOL_USESSL` in `start.sh` to match.

## Deferred

A `codimd.v1` capability bridge — a Rust sidecar like
`crates/apps/rustpad-bridge` / `wave-bridge` that registers on
`cap.sock` so agent grains can read/append note content through the
broker — is not included. Add it (plus a `provides:` block in the
manifest) when agents need to operate on notes; the editor grain works
without it.
