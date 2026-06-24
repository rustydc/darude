# Outline grain (spike)

[Outline](https://github.com/outline/outline) — team knowledge base / wiki —
packaged as a **single multi-user workspace grain**.

> **Status: spike.** Datastore + auth design are settled and implemented; the
> heavy `fetch.sh` build (a full yarn build of Outline) has not been run
> end-to-end. **Postgres = bundled PostgreSQL** (the miniflux pattern). The
> originally-planned PGlite-over-`pglite-socket` approach was empirically **ruled
> out** — PGlite holds Outline's schema fine, but the `pglite-socket` wire bridge
> can't serve Sequelize's pooled, transactional workload (see
> [Spike results](#spike-results); minimal repro in `pglite-socket-repro.mjs`).

## Grain scope: per-workspace, multi-user

Unlike the personal-notes ports (`hedgedoc`, `memos`), Outline's own data model
is inherently multi-user — collections → nested documents → backlinks →
corpus-wide search → team roles. A per-user grain would throw away the entire
product. So the grain is scoped **per workspace**: one Outline instance, one
team, many users. Each darude principal is auto-provisioned as its own Outline
user on first sight. This is the grist/forgejo forward-auth pattern lifted from
per-doc/per-repo to workspace granularity.

## Datastore: the point of the spike

Outline normally requires **PostgreSQL + Redis + S3**. Here:

| Dependency | Approach | Why |
|---|---|---|
| Postgres | **bundled PostgreSQL** (miniflux pattern): in-grain `initdb`, loopback unix socket under `state/`, `setpriv` drop to uid 999, contrib extensions (uuid-ossp, pg_trgm, unaccent) | Outline's `pg`/Sequelize driver needs a real multi-connection backend; the PGlite-over-socket alternative was ruled out (see results) |
| Redis | **ephemeral** redis on a unix socket in `run/`, persistence off (`--save ''`) | Outline uses Redis only for the Bull queue + websocket/collab pub-sub — never a source of truth (Postgres is). Wiping it costs only in-flight background jobs. `REDIS_URL` is the bare socket path (ioredis 5 treats it as a unix socket; verified incl. pub/sub). |
| S3 | local filesystem (`FILE_STORAGE=local`) rooted in `state/` | same as hedgedoc uploads |

### `state/` vs `run/`
- **`state/`** (persistent): `pgdata/` (the Postgres cluster — schema +
  migrations + content), `uploads/`.
- **`run/`** (per-instance): `SECRET_KEY` / `UTILS_SECRET`.

No state template yet — see [follow-ups](#known-follow-ups).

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

## Spike results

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

## Known follow-ups (out of spike scope)

1. **No grain API.** Intentionally no `outline.v1` capnp bridge / `provides:`
   yet — HTTP UI only.
2. **No state template** → every instance cold-boots `initdb` + the 291-migration
   chain (correct, but slow). A `template:` seal needs readiness to mean
   "provisioned", which for the other bundled-PG ports comes from their capnp
   bridge binding `session.sock` *last*. So the template lands naturally with the
   `outline.v1` bridge (follow-up 1); until then, no template.
3. **Image build** (`fetch.sh` step 3) not yet run end-to-end (large yarn build;
   in the spike env the yarn install kept getting connections reset by the egress
   proxy — unrelated to the design).
4. **Role reconcile is login-time only.** A permission change on an existing
   share takes effect on the user's next login, not live.
