# Miniflux grain

[Miniflux](https://miniflux.app) ([miniflux/v2](https://github.com/miniflux/v2))
packaged as a darude grain: a minimalist, self-hosted RSS/Atom reader.
This is the catalog's **egress demo** — the first app whose reason to
exist is reaching the open web, so the per-grain forward proxy stops
being a footnote and becomes the whole point.

## Architecture

```
   browser ──http──> http.sock ──socat──> miniflux:8080
                                              ▲
                                              │ X-Darude-Username: <handle>
                                              │ (platformd's proxy injects on every UI request)
                                              │
   agent / other grain ──capnp──> session.sock <──── miniflux-bridge
                                                      │  X-Darude-Username: <handle>
                                                      └──http──> miniflux:8080
                                                                    │
                                                                    └──libpq──> postgres (bundled, UDS)

   miniflux ──feed fetch──> HTTPS_PROXY=127.0.0.1:3128 ──> darude forward proxy ──> the open web
                            (Go http.ProxyFromEnvironment)    (allowlist · SSRF block · audit)
```

* **miniflux** — upstream Go binary, listens on `127.0.0.1:8080`.
  Single-tenant per-user inside one shared DB.
* **postgres** — bundled in the grain (Miniflux is Postgres-only), on a
  Unix socket under `/darude/state`. initdb on first launch; the data
  dir persists across hibernation.
* **miniflux-bridge** — capnp ↔ REST. Serves `miniflux.v1` on
  `session.sock`. Per session it freezes the principal handle and sets
  `X-Darude-Username` on every outbound REST call.
* **socat** — UDS↔TCP bridge for the HTTP UI route. Same trick `memos`,
  `wave`, `rustpad`, and `hedgedoc` use.

## Egress as a held capability (the whole point)

Miniflux fetches arbitrary, user-supplied feed URLs. Its fetcher builds
its HTTP transport with `Proxy: http.ProxyFromEnvironment`
(`internal/reader/fetcher/request_builder.go`), so it honors the
`HTTPS_PROXY` the supervisor injects into every proxied-egress grain.

That means **every feed poll, every `discover` probe, and every favicon
fetch routes through the darude per-grain forward proxy** — with *zero*
Miniflux configuration. The manifest's

```yaml
requires:
  net:
    egress: true
```

is the entire wiring. The grain itself sits in an empty network
namespace (only `lo`); the proxy UDS is its only way out. The proxy:

* enforces a host allowlist (here `true` = any host, since feed URLs
  can't be known in advance — but still mediated),
* blocks SSRF / cloud-metadata targets (`169.254.169.254` and friends),
* writes a `net.egress` audit row per connection.

A blocked or unreachable host surfaces to the caller as a feed error
(Miniflux stores it in `parsing_error_message`, which `miniflux.v1`
exposes on `Feed`) and as a denied audit row — never as a silent
connection. Subscribe to an internal address and watch it get refused.

## Auth model

Miniflux natively supports forward-proxy auth on its **web UI** via
`AUTH_PROXY_HEADER` + `AUTH_PROXY_USER_CREATION`. A one-file patch
(`patches/0001-darude-trust-header.patch`) extends the *same* trust to
the **`/v1` API** the bridge calls — adding a `darudeProxyAuth`
middleware that reuses Miniflux's own config knobs and user-provisioning
helper. So both faces honor `X-Darude-Username` and auto-create the
matching user on first sight. **No API keys, no admin token, no
password, no cookies** — cleaner than `memos`, which needed a deeper
patch and a seed token.

The two trust entry points are the same as every darude bridge:

* The **bridge** (capnp side) sets the header from the session principal.
* The **platformd proxy** (HTTP UI side) already injects it on every
  request, scrubbing any client-supplied `X-Darude-*` first.

`DISABLE_LOCAL_AUTH=1` locks the password login form out entirely — the
shell owns auth, the grain never sees a credential.

## Multi-user model

This is a **shared** grain — one bundled Postgres hosts every principal
that touches it. Miniflux scopes every read and write to the
authenticated user, so principals never see each other's feeds;
isolation is Miniflux's own per-user model, not a darude overlay.
Sharing the grain's cap (read / write) hands a recipient their *own*
feed list inside it, attributed to them.

## Setup

```sh
# clone + patch + build miniflux (needs git + go on the host)
./fetch.sh

# build the bridge
cd ../../platformd-rs && cargo build --release -p darude-miniflux-bridge

# the bundled datastore needs Postgres server binaries on the host
# (scripts/setup-ubuntu.sh installs the `postgresql` package)

# install in your darude (from the shell or CLI):
darude install ./apps/miniflux
```

Launch it from the shell, then **Add a feed** — that subscribe is the
first outbound request, and it goes through the forward proxy. Offer the
grain's `miniflux.v1` cap into a chat and the agent can subscribe, mark
read, and summarize your unread queue.

## `miniflux.v1` surface

See `platformd-rs/schemas/miniflux-v1.capnp`. Methods:

* `listFeeds()` — the principal's subscriptions.
* `createFeed(req)` — subscribe (fetches `feedUrl` through the proxy).
* `refreshFeed(id)` / `refreshAllFeeds()` — re-poll now (more proxied
  fetches).
* `removeFeed(id)` — unsubscribe.
* `discover(url)` — probe a page for feeds without subscribing (also
  proxied).
* `listCategories()` — the principal's categories.
* `listEntries(req)` — paged entries with feed/category/status/starred
  filters; returns `total` for pagination.
* `getEntry(id)` — one entry with full `content`.
* `updateEntryStatus(ids, status)` — bulk read/unread.
* `toggleBookmark(id)` — star / unstar.

## What's not in v1

* **No `subscribe` / push.** Miniflux has no native push surface; agents
  that need new-entry events poll `listEntries` for now (mirrors the
  `memos.v1` deferral).
* **No feed editing.** Title / category / scraper-rule mutation is
  deferred — `createFeed` + `removeFeed` + refresh cover the demo.
* **No OPML import/export, no integrations.** Out of scope for v1.
* **`BASE_URL` defaults.** Absolute links in notification payloads use
  Miniflux's default base URL; the UI itself is path-relative and works
  under the grain's subdomain unchanged.

## Notes

* **Time fields** cross the wire as unix millis. The bridge parses
  Miniflux's RFC3339 timestamps as civil-UTC (ignoring the zone offset),
  the same approximation `memos-bridge` makes — fine for ordering and
  display.
* **Postgres** runs unprivileged inside the grain. The grain's non-root
  uid mapping is required (initdb refuses to run as root); `start.sh`
  fails loudly if it ever finds itself uid 0. On clean shutdown it stops
  Postgres in fast mode so the next launch skips WAL recovery;
  hibernation SIGKILL is survivable via normal crash recovery.
