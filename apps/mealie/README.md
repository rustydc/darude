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

## Auth model — single account, held Bearer token

Mealie has no proxy-trust hook like the patched memos/miniflux (which honor
`X-Darude-Username`), and its Python image isn't rebuilt from source here.
So the bridge authenticates as **one household account** via a Bearer token
it mints at boot: `start.sh` seeds `MEALIE_USERNAME` / `MEALIE_PASSWORD`, the
bridge logs in against `/api/auth/token`, caches the token, and re-mints it
on a 401. Every cap-holder operates on that one household's lists — exactly
the single-account shape `miniflux` already uses. The read/write split is
the cap's, enforced in the bridge from the grant's rights.

The bridge talks **only loopback** (`no_proxy`) to Mealie on
`127.0.0.1:9000`; it carries no TLS backend because it never leaves the box.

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

It builds the bridge static-musl (so it runs in the upstream glibc image),
pulls `ghcr.io/mealie-recipes/mealie`, keeps the upstream rootfs intact, and
drops in `/darude/bin/mealie-bridge` + `/darude/start.sh`. The grain's
`command` runs `start.sh`, which launches Mealie's own `/app/run.sh` (Caddy +
gunicorn), waits for `:9000`, then launches the bridge.

`apps/mealie/test.sh` is the CI check: it just builds the bridge crate (no
upstream patch to validate — there's nothing patched).

## Status: target artifact

The **bridge** (the `mealie.v1` capnp surface) is complete and compiles
(`cargo build -p darude-mealie-bridge`). Like `apps/workspace` and
`apps/immich`, a **live run** awaits the runsc + skopeo image-tier rollout
[`docs/isolation-tiers.md`](../../docs/isolation-tiers.md) tracks, plus the
image staged by `./build.sh`.

Two things to **verify on first live boot**, both isolated and documented:

1. **Data-dir / SQLite persistence.** `start.sh` points Mealie's data dir at
   `/darude/state` (symlinks `/app/data` → `/darude/state/mealie` and sets
   `DATA_DIR`). Confirm the SQLite DB lands there and survives hibernation.
   Confirm Mealie's upstream `/app/run.sh` user-drop (uid 911 `abc`) works
   under gVisor as uid 0 with the granted `CAP_SETUID/SETGID/CHOWN` (same
   class as `miniflux`'s Postgres drop).

2. **No-login-page SSO for the *human* UI.** The capnp/agent surface is done.
   The human web UI currently logs in **once** with the household account
   (`MEALIE_USERNAME`/`MEALIE_PASSWORD`); the token then persists for
   `TOKEN_TIME` hours. Making the UI auto-authenticate from the
   shell-injected `X-Darude-*` identity (so there's no login page at all, the
   way memos/miniflux do) is the remaining integration step. Because Mealie's
   SPA holds its JWT client-side, the likely shape is a tiny in-grain
   auth-injecting reverse proxy in front of Caddy that seeds the token from
   the household account — to be designed against a running instance.

> **Note on the default account.** Mealie creates `changeme@example.com` /
> `MyPassword` on first boot. Change the password in the UI and set
> `MEALIE_PASSWORD` to match (or mint a long-lived API token via
> `/api/users/api-tokens` and have the bridge use that instead of password
> login — a small future hardening).
