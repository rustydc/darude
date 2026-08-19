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
   agent / other grain ──capnp──> platformd ──platform.sock──> miniflux-bridge
                                                      │  X-Darude-Username: <handle>
                                                      └──http──> miniflux:8080
                                                                    │
                                                                    └──libpq──> postgres (bundled, UDS)

   miniflux ──feed fetch──> HTTPS_PROXY=127.0.0.1:3128 ──> darude forward proxy ──> the open web
                            (Go http.ProxyFromEnvironment)    (allowlist · SSRF block · audit)
```

* **miniflux** — upstream Go binary, listens on `127.0.0.1:8080`. One
  account per grain (the constant app-local `miniflux` account); this
  grain *is* one feed list.
* **postgres** — bundled in the grain (Miniflux is Postgres-only), on a
  Unix socket under `/darude/state`. initdb on first launch; the data
  dir persists across hibernation.
* **miniflux-bridge** — capnp ↔ REST. Registers `miniflux.v1` over the grain's `platform.sock`
  (dial-out; registration = readiness). Stamps the pinned `miniflux` account on `X-Darude-Username`
  for every call (cap-holders act on the grain's one feed list) and
  enforces read-vs-write from the grant's rights.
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

## Grain-per-feed-list

Each grain is **one feed list** — one Miniflux account, a constant
app-local name (grains are owner-agnostic; who owns the grain lives at
the darude layer) — the direct analog of
[grist's grain-per-doc](../grist/README.md).
Miniflux has no "one subscription set, many readers" primitive (feeds
belong to an account), so rather than fake multi-tenancy inside one
instance, the grain *is* the account. Sharing happens at the darude
layer, two ways:

* **Share the grain** (a route + access) → the recipient opens the web
  UI and **co-views + co-edits** the same feed list. Every UI session is
  pinned to the one account (see Auth model), so collaborators work on
  the same subscriptions and the same read/star state.
* **Offer the `miniflux.v1` cap** → an agent/other grain operates on the
  list programmatically, with authority from the grant's rights:
  * `read` cap → list/get feeds, entries, categories; discover.
  * `write` cap → also subscribe/unsubscribe, refresh, mark read/unread,
    star.

  The bridge enforces that split. Sever the cap from the shell's
  capabilities tab and the next call fails — same broker machinery as any
  app-to-app cap.

`start.sh` pre-creates the one account under a constant app-local name
(`miniflux`) at boot — grains are owner-agnostic; who owns and who may
reach the grain is entirely the darude layer's business. Read/star
state is shared across everyone (it's one account); a read-only
*browser* view isn't possible (the read/write split is a cap-layer
concept, not a UI one).

## Auth model

Miniflux natively supports forward-proxy auth on its **web UI** via
`AUTH_PROXY_HEADER`. A one-file patch
(`patches/0001-darude-trust-header.patch`) extends the *same* trust to
the **`/v1` API** the bridge calls — a `darudeProxyAuth` middleware that
reuses Miniflux's own config knobs. So both faces honor
`X-Darude-Username`. **No API keys, no admin token, no password, no
cookies.**

* The **bridge** (capnp side) stamps the pinned `miniflux` account.
* The **platformd proxy** (HTTP UI side) injects the *accessor's* handle,
  scrubbing any client-supplied `X-Darude-*` first.

`DARUDE_PROXY_USER` then **pins every authenticated session — UI and
`/v1` alike — to the single pinned account**, regardless of which
principal it is. That's what makes co-viewing + co-editing real: anyone
the grain is shared with opens the web UI and lands on the *same* feed
list, editing it together. The platformd proxy still controls *who* may
reach the grain (grain-sharing); the pin only fixes the identity inside
it. `AUTH_PROXY_USER_CREATION=0` is then moot — there's never a second
account to create. `DISABLE_LOCAL_AUTH=1` locks the password login form
out entirely — the shell owns auth, the grain never sees a credential.

Because it's one account, read/star state is **shared** (one reader
marking an item read marks it read for everyone) — inherent to a single
Miniflux account, and the natural behavior for a shared reader. Anyone
with *UI* access can edit; a read-only *browser* view isn't possible
(Miniflux's UI is full-account). Read-only is enforced only on the
`miniflux.v1` **cap** (see below), for agents/other grains.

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
* `changesSince(req)` — idempotent drain: entries whose `changedAt` is
  after the cursor (unix millis), oldest-first — new entries from feed
  polls plus read/star transitions. Maps onto
  `/v1/entries?changed_after=…`.
* `watch(req)` — durable change notification
  (`docs/durable-held-caps.md`): pass a persistable Trigger; the bridge
  `save()`s it and fires it (with a cursor) on each coalesced change,
  waking a hibernated Sink per its wakeup policy. `Watch.stop()` ends
  it. Caveat: Miniflux polls feeds only while the grain is awake, so a
  hibernated reader detects new entries on its next wake — pair a watch
  with a `schedule.v1` wake (or UI traffic) for freshness.

## What's not in v1

* **No live `subscribe` tier.** The durable `watch`/`changesSince` pair
  covers new-entry events hibernation-correctly; a transient
  ChangeListener stream isn't worth its lifetime pitfalls here.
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
* **Postgres** runs unprivileged inside the grain. A process grain runs
  as uid 0 (the sandbox maps the caller to 0 so `ip link set lo up`
  works on kernel 6.8), but Postgres' server binaries (`initdb`,
  `postgres`, `pg_ctl`) refuse euid 0 — and we can't plain `setuid()`
  off it, since bwrap's userns maps only uid 0. So `start.sh` runs those
  binaries inside a **nested user namespace** that maps 0 → a non-root
  uid (`MINIFLUX_PG_UID`, default 999); the clients (`createdb`,
  `pg_isready`) don't refuse root and keep talking to the socket as-is.
  On disk the data dir stays owned by the grain's real uid, consistent
  across launches. On clean shutdown it stops Postgres in fast mode so
  the next launch skips WAL recovery; hibernation SIGKILL is survivable
  via normal crash recovery.
