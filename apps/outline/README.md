# Outline grain

[Outline](https://github.com/outline/outline) — team knowledge base / wiki —
packaged as a **single multi-user workspace grain**.

> **Status: shipped.** `fetch.sh` builds the image (Outline's yarn build, the
> `outline-bridge` sidecar, a bundled PostgreSQL) and seals the migrated
> cluster as a state template; CI builds the image on every PR
> (`grain-images`) and drives the grain end to end under gVisor
> (`scripts/e2e-outline-rs.sh` in `e2e-apps`: install, trusted-header
> auto-login, `outline.v1` create/get/search/changes through the console, the
> view-only rights gate). `apps/outline/test.sh` (the `app-patches` matrix)
> guards the auto-login injector, the proxy plugin and the bridge's unit tests
> against upstream drift. **Postgres = bundled PostgreSQL** (the miniflux
> pattern). The originally-planned PGlite-over-`pglite-socket` approach was
> empirically **ruled out** — PGlite holds Outline's schema fine, but the
> `pglite-socket` wire bridge can't serve Sequelize's pooled, transactional
> workload (see [Why bundled Postgres](#why-bundled-postgres-spike-results);
> minimal repro in `pglite-socket-repro.mjs`).

## Grain scope: per-workspace, multi-user

Unlike the personal-notes ports (`hedgedoc`, `memos`), Outline's own data model
is inherently multi-user — collections → nested documents → backlinks →
corpus-wide search → team roles. A per-user grain would throw away the entire
product. So the grain is scoped **per workspace**: one Outline instance, one
team, many users. Each darude principal is auto-provisioned as its own Outline
user on first sight. This is the grist/forgejo forward-auth pattern lifted from
per-doc/per-repo to workspace granularity.

## Datastore

Outline normally requires **PostgreSQL + Redis + S3**. Here:

| Dependency | Approach | Why |
|---|---|---|
| Postgres | **bundled PostgreSQL** (miniflux pattern): in-grain `initdb`, loopback unix socket under `state/`, `setpriv` drop to uid 999, contrib extensions (uuid-ossp, pg_trgm, unaccent) | Outline's `pg`/Sequelize driver needs a real multi-connection backend; the PGlite-over-socket alternative was ruled out (see results) |
| Redis | **ephemeral** redis on a unix socket in `run/`, persistence off (`--save ''`) | Outline uses Redis only for the Bull queue + websocket/collab pub-sub — never a source of truth (Postgres is). Wiping it costs only in-flight background jobs. `REDIS_URL` is the bare socket path (ioredis 5 treats it as a unix socket; verified incl. pub/sub). |
| S3 | local filesystem (`FILE_STORAGE=local`) rooted in `state/` | same as hedgedoc uploads |

### `state/` vs `run/`
- **`state/`** (persistent): `pgdata/` (the Postgres cluster — schema +
  migrations + content), `uploads/`.
- **`run/`** (per-instance): `SECRET_KEY` / `UTILS_SECRET`, the redis socket.

The migrated Postgres cluster is sealed as a **state template** at
package-build time (`fetch.sh` → `platformd build-state-template`; readiness
is the bridge's `registerGrain`, made last, so the seal captures a fully
migrated cluster). Instances clone it and skip the 291-migration chain; the
`run/` secrets are minted per instance and never sealed
(`docs/grain-templates.md`). Without a template an instance cold-boots the
migrations, which is what the e2e budgets for.

## Auth: trusted-header, no SSO

Outline's SSO is replaced by the bundled **`proxy` auth plugin**
(`plugin/proxy/`, a first-class `Hook.AuthProvider` — copied into
`plugins/proxy`, not a core patch). It reads the `X-Darude-*` identity headers
that platformd's reverse proxy injects (and scrubs from clients), then
`accountProvisioner` find-or-creates the matching Outline user in the single
team and `signIn` mints the session cookie. No SSO env is set, so no real
provider loads. Multi-user falls out for free: every distinct
`X-Darude-Username` becomes its own Outline user.

`X-Darude-Username` → user handle · `X-Darude-Display-Name` → name ·
`X-Darude-User-Id` → external auth id · email synthesized as
`<username>@grain.darude.local`.

**Roles** are reconciled from `X-Darude-Permissions` on every login —
`owner`→Admin, `edit`/`write`→Member, `view`/`read`→Viewer. Outline's `User`
model self-guards the last admin (`BeforeUpdate checkRoleChange` throws if a
demotion would orphan the team), so an orphaning change is rejected there and
swallowed.

**Auto-login**: a marker-guarded injector (`patches/0001-proxy-autologin.mjs`,
run by `fetch.sh`) adds a redirect at the application catch-all — a request with
`X-Darude-Username` and no `accessToken` cookie is bounced through `/auth/proxy`,
which mints the cookie and returns. Top-level HTML navigations only, so the user
never sees a login page and asset/XHR requests don't loop.

## `outline.v1` (the capnp surface)

A Rust sidecar — `platformd-rs/crates/apps/outline-bridge`, launched last by
`start.sh` — registers `outline.v1` over the grain's `platform.sock`. Methods:

- **read** (`read` right): `listCollections`, `listDocuments`, `getDocument`,
  `search`, `changesSince` (a cursor-paged view of Outline's event log, in
  unix millis), and `watch` — a durable change subscription that fires a
  platform Trigger and survives hibernation on both ends
  (`notify-design.md`).
- **write** (`write` right; rejected on a read-only cap before any REST call):
  `createDocument`, `updateDocument` (`append=true` to add to a body).

Document bodies are Markdown; timestamps are unix millis. The bridge maps onto
Outline's REST 1:1 (`collections.list`, `documents.{list,info,search,create,update}`,
`events.list`).

**Auth — reuses the proxy plugin.** Per session the bridge `GET`s the grain's own
`/auth/proxy` with the principal's `X-Darude-*` headers (it's on loopback, so a
trusted caller), captures the `accessToken` cookie, and sends `Authorization:
Bearer <token>` on every `/api/*` call (re-minting once on a 401). So the bridge
and the browser provision + authenticate the **same** Outline user through one
path — no admin token, no API-key bookkeeping (cf. the memos pattern).

Deferred from v1: `createCollection`, `deleteDocument`.

## Testing

Three layers, cheapest first:

- **`apps/outline/test.sh`** (CI: the `app-patches` matrix) — applies the
  auto-login injector to upstream's *real* `server/routes/index.ts` at the
  pinned version (anchor still present, inserted once, idempotent, fails
  loudly on a foreign file), parses the proxy plugin as TypeScript, and runs
  the bridge's unit tests. No yarn build.
- **`outline-bridge` unit tests** (`cargo test -p darude-outline-bridge`) —
  the auth path against a scripted loopback Outline (cookie extraction, the
  identity headers, the one-shot 401 re-mint, no re-mint on a 500), the write
  gate, paging defaults/clamps/next-token, document mapping, the change-feed
  filter/cursor, watch-scope persistence.
- **`scripts/e2e-outline-rs.sh`** (CI: `e2e-apps`, after `grain-images`
  builds the image and the job seals the template) — the real grain under
  gVisor: install by appDir, readiness from the bridge, alice's first
  navigation auto-logged in with no login page, `outline.v1` through the
  console as alice (`listCollections`, `createDocument`, `getDocument`,
  `search`, `changesSince`), then bob on a view-only share reading but refused
  on `createDocument`. Self-skips without `img.tar`;
  `DARUDE_E2E_REQUIRE_OUTLINE=1` makes a skip a failure.

## Why bundled Postgres (spike results)

Outline **v1.8.1**, Node 22, Yarn 4.11, 291 migrations (`NODE_ENV=production-ssl-disabled`).

**1. PGlite itself — PASSES everything Outline needs.**
- Ships the exact contrib extensions (`uuid_ossp`, `pg_trgm`, **`unaccent`** —
  earlier desk research wrongly called `unaccent` a blocker), loaded at
  instantiation in `pglite-server.mjs`.
- Direct probe: `CREATE EXTENSION` ×3, GIN trigram index, the plpgsql `tsvector`
  trigger (unaccent applied: `Café résumé` → `'cafe' 'resum'`), and
  `CREATE INDEX CONCURRENTLY` all succeed.
- The specific migration that later wedged over the wire (`user-authentication-
  expires-at`) runs in **14 ms against the real persisted schema via PGlite's JS
  API**. PGlite is not the problem.

**2. `pglite-socket` 0.2.5 — the wire bridge FAILS under Sequelize.**
- Running the real chain through `sequelize db:migrate` over the socket
  deterministically dies at **migration 129** with `Connection terminated
  unexpectedly` (every run, same point).
- Not the SQL, not pool tuning, not a version mismatch (socket 0.2.5
  peer-depends on pglite exactly 0.5.3, which is installed), not cumulative
  session state (a fresh server resumed from `SequelizeMeta` re-dies immediately).
- **Root cause, observed at the wire level:** Sequelize runs migrations through
  a connection **pool**. A managed transaction pins one pooled connection
  (`START TRANSACTION`, held open); Sequelize then opens a **second** pooled
  connection during the same migration (for pg's per-connection type-OID
  introspection). With only one PGlite backend, `pglite-socket` cannot bring up
  that second connection while the first is mid-transaction — it **kills conn 2
  during its startup handshake, before it sends any query** — and Sequelize
  rolls back with `Connection terminated unexpectedly`. On real Postgres two
  coexisting connections (one in a transaction) is the normal case, which is
  why the migration works on real PG and dies here. There is **no pool size
  that works**: `pool.max=1` deadlocks (the managed transaction needs a second
  connection it can never get), `pool.max≥2` hits the kill. This is routine at
  runtime too, not just migrations.

Minimal repro (`pglite-socket-repro.mjs`, in this dir): open two `pg` clients to
a `PGLiteSocketServer`; `A: START TRANSACTION` then `A: ALTER …` (uncommitted);
`B: SELECT …` → `Connection terminated unexpectedly`.

**Verdict (and what was done):** PGlite holds Outline's schema perfectly, but
`pglite-socket` cannot serve a pooled, transactional client like Sequelize — so
it can't carry Outline's migrations *or* its runtime. The port therefore uses a
**bundled Postgres** (miniflux's pattern: in-grain `initdb` + loopback unix
socket, `setpriv` privilege drop under gVisor). Heavier per grain than the PGlite
dream, but proven. Reconsider PGlite-over-socket only if `pglite-socket` ships
transaction-aware multiplexing upstream.

## Known follow-ups

1. **`outline.v1` scope** is the core read+write set plus the change feed;
   `createCollection` and `deleteDocument` are deferred.
2. **Role reconcile is login-time only.** A permission change on an existing
   share takes effect on the user's next login, not live.
3. **Redis is ephemeral by design**, so a hibernation wake drops in-flight
   background jobs (never content). If a queued job class ever matters,
   persist `run/redis` or move that job to Postgres.
