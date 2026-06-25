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
  UI and co-edits the same lists;
- **offer the `mealie.v1` cap**: an agent adds items, checks things off, or
  expands *"everything for Thursday's chicken parm"* onto the list with read
  vs write taken from the grant's rights.

Per-call attribution still lives in the darude audit log (every call crosses
a caretaker), even though Mealie itself sees one account.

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
| `subscribe` | read | change stream — reserved, not yet implemented (Mealie has no native push; will poll like the memos bridge) |

## Auth model — single account, no login page

Mealie has no proxy-trust hook like the patched memos/miniflux (which honor
`X-Darude-Username`), and its Python image isn't rebuilt from source here.
So instead of patching Mealie, **one household account** is used for
everything, reached two ways — both authenticating with a Bearer token
minted from `MEALIE_USERNAME` / `MEALIE_PASSWORD` (seeded by `start.sh`):

- **`mealie-bridge`** (the capnp/agent surface) logs in against
  `/api/auth/token`, caches the token, re-mints on 401, and calls Mealie's
  REST API as the household account. Read/write is the cap's, enforced here.
- **`mealie-sso`** (the human web UI) is a tiny reverse proxy that binds the
  grain's `http.sock` in front of Mealie's Caddy. It:
  1. injects `Authorization: Bearer <token>` on every `/api/*` request
     (overriding the browser) — so the API is authenticated regardless of
     what the SPA holds; **this half is independent of Mealie's frontend**;
  2. stamps the cookie the Nuxt SPA reads its token from —
     `mealie.access_token` (the `AUTH_TOKEN` constant in Mealie's
     `nuxt.config.ts`) — so the browser boots straight into the app with
     **no login page**. It passes WebSocket upgrades through transparently.

Every cap-holder and every web visitor lands on the one household and
co-edits the same shopping lists — the single-account shape `miniflux`
already uses, and exactly the shared-grocery-list goal. WHO may reach the
grain is still the shell's job (the platform proxy gates access and injects
identity upstream of `mealie-sso`); the shim only fixes identity *inside*
the grain, the role `DARUDE_PROXY_USER` plays for miniflux.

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

## Status: target artifact

The **bridge** (`mealie.v1`) and the **`mealie-sso`** UI shim are complete
and compile (`cargo build -p darude-mealie-bridge -p darude-mealie-sso`).
Like `apps/workspace` and `apps/immich`, a **live run** awaits the runsc +
skopeo image-tier rollout
[`docs/isolation-tiers.md`](../../docs/isolation-tiers.md) tracks, plus the
image staged by `./build.sh`.

Things to **verify on first live boot**, both isolated and documented:

1. **Data-dir / SQLite persistence.** `start.sh` points Mealie's data dir at
   `/darude/state` (symlinks `/app/data` → `/darude/state/mealie` and sets
   `DATA_DIR`). Confirm the SQLite DB lands there and survives hibernation.
   Confirm Mealie's upstream `/app/run.sh` user-drop (uid 911 `abc`) works
   under gVisor as uid 0 with the granted `CAP_SETUID/SETGID/CHOWN` (same
   class as `miniflux`'s Postgres drop).

2. **SSO cookie name.** `mealie-sso`'s `/api` Bearer injection is
   frontend-independent and will authenticate the API regardless. The one
   frontend-coupled assumption is that stamping the `mealie.access_token`
   cookie (read from Mealie's `nuxt.config.ts`) is what boots the Nuxt SPA
   logged-in. Confirm against a running instance; if the SPA still shows a
   login page, the cookie name/shape is the single knob to adjust (isolated
   in `AUTH_COOKIE` in `mealie-sso`), or add a small localStorage bootstrap.

> **Note on the default account.** Mealie creates `changeme@example.com` /
> `MyPassword` on first boot. Change the password in the UI and set
> `MEALIE_PASSWORD` to match (or mint a long-lived API token via
> `/api/users/api-tokens` and have the bridge use that instead of password
> login — a small future hardening).
