# Mealie — shared recipe manager + grocery list (darude grain)

[Mealie](https://mealie.io) packaged as a darude grain: the upstream OCI
image (Python/FastAPI backend + Vue SPA behind Caddy, SQLite) plus a small
static Rust **bridge** (`mealie-bridge`) that exposes a `mealie.v1` capnp
interface over the grain's session socket.

## Why it's here — the "shared grocery list" grain

The headline use case is replacing a shared Google-Keep grocery list. The
grain is **one Mealie household**; you, your partner, and any bound agent
all act on the same shopping list. Sharing is a darude capability, not a
Mealie ACL — two ways:

- **share the grain** (route + access): the recipient opens the Mealie web
  UI as their own auto-provisioned user in the household (their darude
  display name, admin iff their grant says so, read-only grants enforced —
  see Auth model) and co-edits the same lists;
- **offer the `mealie.v1` cap**: an agent adds items, checks things off, or
  expands *"everything for Thursday's chicken parm"* onto the list with read
  vs write taken from the grant's rights.

Per-call attribution still lives in the darude audit log (every call crosses
a caretaker), even though Mealie sees one household-admin account on the cap
surface.

## What the bridge exposes (`mealie-v1.capnp`)

Centered on the shopping-list surface, plus the recipe→list bridge that
makes it more than a checklist:

| Method | Right | What it does |
| --- | --- | --- |
| `listLists` / `getList` | read | the household's shopping lists; one list with its items |
| `createList` / `deleteList` | write | make / remove a list |
| `addItem` | write | add an item (free text in `note`: "milk", "2 lbs apples") |
| `updateItem` | write | masked update (`note`/`quantity`/`checked`/`position`/`label`) |
| `setItemChecked` | write | check / uncheck one item — the grocery-aisle action |
| `deleteItem` | write | remove an item |
| `addRecipeToList` | write | expand a recipe's ingredients onto a list (`scale` ×) |
| `searchRecipes` / `getRecipe` | read | find / fetch recipes |
| `importRecipeUrl` | write | scrape a recipe from a URL (**egress**) |
| `changesSince` | read | idempotent drain: shopping-list items whose `updateAt` is after the cursor (millis), oldest-first, optional `listId` scope |
| `watch` | read | durable change notification (`docs/durable-held-caps.md`): the bridge `save()`s your persistable Trigger and fires it (with a cursor) on each coalesced item change — "wake my agent when someone adds to the list". `Watch.stop()` ends it |
| `subscribe` | read | live tier — not implemented (slot kept for interface stability); use `watch` + `changesSince` |

## Auth model — one household, per-accessor users, no login page

Mealie has no proxy-trust hook like the patched memos/miniflux (which honor
`X-Darude-Username`), and its Python image isn't rebuilt from source here.
So instead of patching Mealie, the `mealie-sso` shim does **over Mealie's
own REST API what the trust patches do in-process**: every accessor is
mapped onto their own Mealie user inside the **one household**, so lists
and recipes stay shared while attribution, roles, and read-only grants
become real. Two surfaces:

- **`mealie-bridge`** (the capnp/agent surface) logs in against
  `/api/auth/token` as the household admin (`MEALIE_USERNAME` /
  `MEALIE_PASSWORD`, seeded by `start.sh`), caches the token, re-mints on
  401, and calls Mealie's REST API. Read/write is the cap's, enforced here.
- **`mealie-sso`** (the human web UI) is a tiny reverse proxy that binds the
  grain's `http.sock` in front of Mealie's Caddy. Per request it reads the
  identity the platform proxy injects (`X-Darude-Username`,
  `X-Darude-Display-Name`, `X-Darude-Permissions` — scrubbed from anything
  client-supplied) and:
  1. **auto-provisions a Mealie user** for the handle on first sight (admin
     API), in the default household, with the darude display name as its
     Mealie full name; **admin** iff the grant carries `owner`/`admin` (the
     same mapping as the memos trust patch), re-synced when either drifts —
     so a revoked owner share demotes on the next request. Passwords are
     derived from a per-instance secret in `run/` (never shown to anyone,
     never template-sealed); a user who changes their own password in the
     UI is healed via Mealie's admin reset-token flow.
  2. injects `Authorization: Bearer <that user's token>` on every `/api/*`
     request (overriding the browser) — so the API is authenticated as the
     accessor regardless of what the SPA holds; **this half is independent
     of Mealie's frontend**. A grant without `write` gets mutating `/api`
     methods refused with 403 — read-only shares hold.
  3. stamps the cookie the Nuxt SPA reads its token from —
     `mealie.access_token` (the `AUTH_TOKEN` constant in Mealie's
     `nuxt.config.ts`) — so the browser boots straight into the app as the
     right user, with **no login page**. WebSocket upgrades pass through
     transparently.
  4. at boot, **retires the default-admin email** (`changeme@example.com`):
     Mealie reports `isFirstLogin: true` for as long as any user carries
     that sentinel, and its SPA bounces every admin into the `/admin/setup`
     first-time wizard on the strength of it. One admin PUT at boot (plus a
     belt-and-suspenders `startup-info` response rewrite) removes the
     wizard and the login-page banner for good.

Every cap-holder still lands on the household via the bridge, and every web
visitor lands on their own user in it — the shared-grocery-list goal with
names on the edits. WHO may reach the grain is still the shell's job (the
platform proxy gates access and injects identity upstream of `mealie-sso`);
the shim only maps that identity *inside* the grain. A request with no
identity headers at all falls back to the household admin account.

Both the bridge and the shim talk **only loopback** (`no_proxy`) to Mealie
on `127.0.0.1:9000`; they carry no TLS backend because they never leave the
box. Per-call attribution still lives in the darude audit log (every capnp
call crosses a caretaker).

## Egress, a second time over

`importRecipeUrl` scrapes an arbitrary user/agent-supplied page. Mealie's
Python `httpx` honors the `HTTPS_PROXY` the supervisor injects, so that
fetch — and recipe-image fetches — ride the per-grain forward proxy (host
allowlist, SSRF/metadata block, a `net.egress` audit row per connection).
`requires.net.egress: true` in the manifest is the whole wiring, exactly as
in `miniflux`.

## Build

Daemonless (skopeo + umoci), the same toolchain as `apps/workspace`:

```sh
apps/mealie/build.sh          # pull upstream image, drop in bridge + start.sh, → img.tar
# overridable: MEALIE_VERSION, BASE, TAG
```

It builds `mealie-bridge` + `mealie-sso` static-musl (so they run in the
upstream glibc image), pulls `ghcr.io/mealie-recipes/mealie`, keeps the
upstream rootfs intact, and drops in `/darude/bin/mealie-bridge`,
`/darude/bin/mealie-sso`, and `/darude/start.sh`. The grain's `command` runs
`start.sh`, which launches Mealie's own `/app/run.sh` (Caddy + gunicorn),
waits for `:9000`, then launches `mealie-sso` (the UI on `http.sock`) and the
bridge.

`apps/mealie/test.sh` is the CI check: it builds both crates (no upstream
patch to validate — there's nothing patched).

## Status: live-verified

Boots and runs end-to-end under the default gVisor image tier: install →
launch → ready, SPA + authenticated API through `mealie-sso`, SQLite
persisted across stop + wake-on-HTTP, bridge on `session.sock`. Both
first-boot questions this section used to track are answered **yes**:

1. **Data-dir / SQLite persistence — confirmed.** The DB lands at
   `/darude/state/mealie/mealie.db` and a shopping list created through the
   UI-auth path survives a stop and wake-on-HTTP. The uid-911 drop works
   with the granted caps, with two wrinkles found live and fixed in
   `start.sh` / the manifest: (a) upstream `run.sh`'s `chown -R /app` does
   not traverse the `/app/data` symlink, so `start.sh` chowns the state dir
   itself every boot; (b) the launcher's `kill -0` liveness probe targets a
   different-uid process, which needs `CAP_KILL` once the grain's cap set
   is non-empty — a full-caps docker root has it implicitly, so upstream
   never sees this. EPERM there made start.sh misread a healthy Mealie as
   dead. `CAP_KILL` is pid-ns-confined on both tiers and is now
   self-service (`manifest::SELF_SERVICE_CAPS`).

2. **SSO cookie name — confirmed.** Stamping `mealie.access_token` boots
   the Nuxt SPA logged-in (no login page), and the `/api` Bearer injection
   authenticates independently (`/api/users/self` answers through the
   shim — at the time of this verification, as the household account).

> The per-accessor layer has since had its own live pass (gVisor image
> tier, template built at package time, three shell users): owner
> auto-provisioned as a Mealie admin with their display name, a
> write-share as a plain member, a read-share refused mutating `/api`
> with 403 while browsing fine, all three in the one household seeing
> the same lists; `startup-info` answers `isFirstLogin: false` and the
> sealed template already carries the retired admin email (the SPA lands
> on `/g/home`, never `/admin/setup`); grant upgrade (read → read,write)
> takes effect on the next request; and the password self-heal was
> exercised live — a user changed their own password in Mealie, the
> grain was stopped and HTTP-woken, and the shim's next login walked
> 401 → create-conflict → admin reset-token → serving again.

Two more live findings, baked in:

- **Image ENV isn't ambient.** The image tier runs the manifest `command`
  with the platform's env only — the image's Dockerfile `ENV` is not
  applied (a tracked follow-up in `docs/isolation-tiers.md`). Mealie's
  pydantic settings hard-require `PRODUCTION`, so `start.sh` re-states the
  needed image env (`PRODUCTION`, `MEALIE_HOME`, venv `PATH`, …).
- **First boot outlives the 30s readiness window.** The Alembic migration
  chain runs ~35s before the bridge binds `session.sock`; the manifest
  declares `ready_secs: 120` as the template-less fallback.

## State template

`build.sh` seals the migrated first-boot state into `template/`
(`platformd build-state-template`, docs/grain-templates.md); instances
clone it and skip the whole Alembic chain + default-admin seed (verified:
a clone boots with zero migration steps — the remaining clone-boot time is
CPython import cost, not init). Two entropy residuals are never in the
seal, per the state/-vs-run/ rule: Mealie's generated `.secret` (JWT
signing) **and** `.session_secret` (session middleware — the first seal
surfaced it) both live behind symlinks pointing into `run/mealie-priv/`,
a uid-911-owned subdir. `run/` is never sealed and starts empty per
clone, so every instance mints its own keys — verified live: two clones,
distinct keys, both serving. (The subdir, not `run/` itself, is chowned
to 911: the bridge and `mealie-sso` run as uid 0 *without*
`CAP_DAC_OVERRIDE`, so a 911-owned `run/` would break their socket
binds — found live when the first seal attempt died exactly there.)

> **Note on the default account.** Mealie creates the `admin` /
> `MyPassword` household admin on first boot (upstream seeds it with the
> `changeme@example.com` sentinel email; `mealie-sso` retires that to
> `admin@darude.local` at boot — the sentinel is what arms Mealie's
> first-time-setup wizard). Change the password in the UI and set
> `MEALIE_PASSWORD` to match (or mint a long-lived API token via
> `/api/users/api-tokens` and have the bridge use that instead of password
> login — a small future hardening).
