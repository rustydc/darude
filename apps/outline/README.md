# Outline grain (spike)

[Outline](https://github.com/outline/outline) — team knowledge base / wiki —
packaged as a **single multi-user workspace grain**.

> **Status: de-risking spike.** The datastore strategy (PGlite for Postgres,
> ephemeral Redis) and the trusted-header auth plugin are implemented. The
> highest-risk unknown — whether Outline's migrations survive PGlite — has been
> validated (see [Spike results](#spike-results)). The image build (`fetch.sh`
> steps 4–6) is scaffolded but not yet run end-to-end.

## Grain scope: per-workspace, multi-user

Unlike the personal-notes ports (`hedgedoc`, `memos`), Outline's own data model
is inherently multi-user — collections → nested documents → backlinks →
corpus-wide search → team roles. A per-user grain would throw away the entire
product. So the grain is scoped **per workspace**: one Outline instance, one
team, many users. Each darude principal is auto-provisioned as its own Outline
user on first sight. This is the grist/forgejo forward-auth pattern lifted from
per-doc/per-repo to workspace granularity.

## Datastore: the point of the spike

Outline normally requires **PostgreSQL + Redis + S3**. None of that is bundled
per-grain here:

| Dependency | Approach | Why |
|---|---|---|
| Postgres | embedded **PGlite** (WASM) over loopback via `pglite-socket` | no bundled PG server; gVisor-friendly (no fork-per-conn / shared mem); near-instant wake; data sealed into the template |
| Redis | **ephemeral** redis, persistence off, in `run/` | Outline uses Redis only for the Bull queue + websocket/collab pub-sub — never a source of truth (Postgres is). Wiping it costs only in-flight background jobs. Not templated. |
| S3 | local filesystem (`FILE_STORAGE=local`) rooted in `state/` | same as hedgedoc uploads |

`pglite-socket` multiplexes Outline's connection pool over PGlite's single
backend through a serialized query queue, so the pool connects normally; the only
ceiling is serialized throughput, never a connection count.

### `state/` vs `run/`
- **`state/`** (sealed into template): `pgdata/` (PGlite data — schema +
  migrations), `uploads/`.
- **`run/`** (never sealed): per-instance `SECRET_KEY` / `UTILS_SECRET`, the
  redis socket.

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

- **PGlite ✕ Outline migrations — PASSED.** PGlite ships the exact contrib
  extensions Outline's migrations need — `uuid_ossp`, `pg_trgm`, **`unaccent`**
  — loaded at instantiation in `pglite-server.mjs`. A direct probe confirmed
  `CREATE EXTENSION` for all three, a GIN trigram index, the plpgsql `tsvector`
  search trigger (unaccent applied correctly: `Café résumé` → `'cafe' 'resum'`),
  and `CREATE INDEX CONCURRENTLY` (accepted, no-op under the single backend) all
  succeed. This clears the #1 risk that earlier desk research flagged as a
  blocker.
- Outline **v1.8.1**, Node 22, Yarn 4.11. `db:migrate` resolves the no-SSL
  config block via `NODE_ENV=production-ssl-disabled`. 291 migrations.

## Known follow-ups (out of spike scope)

1. **No grain API.** Intentionally no `outline.v1` capnp bridge / `provides:`
   yet — HTTP UI only.
2. **Image build** (`fetch.sh` 4–6) not yet run end-to-end (large Node tree).
3. **Role reconcile is login-time only.** A permission change on an existing
   share takes effect on the user's next login, not live.
