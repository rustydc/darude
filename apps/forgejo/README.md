# Forgejo grain

[Forgejo](https://forgejo.org) (the community hard-fork of Gitea)
packaged as a darude grain: a self-hosted Git forge — repos, issues, pull
requests, the web UI, and Git-over-HTTP. Where miniflux is the catalog's
*egress* demo, Forgejo is its **per-accessor identity** demo: the grain is
one repository, but everyone who touches it does so as their own real
user, with read-vs-write decided by the darude grant.

## Architecture

```
   browser / git ──http──> http.sock ──socat──> forgejo:3000
                                                    ▲
                                                    │ X-Darude-Username: <handle>
                                                    │ X-Darude-Permissions: read | read,write | owner
                                                    │ (platformd's proxy injects on every UI/API request)
                                                    │
   agent / other grain ──capnp──> platformd ──platform.sock──> forgejo-bridge
                                                      │  X-Darude-Username: <principal>
                                                      │  X-Darude-Permissions: <grant rights>
                                                      └──http──> forgejo:3000
                                                                    │
                                                                    └──> SQLite + repo (under /darude/state)
```

* **forgejo** — upstream Go binary (with two darude patches: authz +
  avatars), listens on
  `127.0.0.1:3000`, backed by **SQLite** (no separate DB process —
  grain-per-repo is small). One repository per grain; this
  grain *is* one repo.
* **forgejo-bridge** — capnp ↔ REST. Registers `forgejo.v1` over the grain's `platform.sock`
  (dial-out; registration = readiness). Stamps the **calling session's** handle + grant rights
  on every API call (real per-accessor authorship) and rejects mutations
  through a read-only cap up front.
* **socat** — UDS↔TCP bridge for the HTTP UI route. Same trick `miniflux`,
  `memos`, `wave`, `rustpad`, and `hedgedoc` use.

## Grain-per-repo

Each grain is **one repository**, pre-created at boot under the constant
`forgejo.grain` namespace account
— the direct analog of [grist's grain-per-doc](../grist/README.md) and
[miniflux's grain-per-feed-list](../miniflux/README.md). A forge has no
"one repo, many independent identities" knob worth faking inside one
instance, so the grain *is* the repo and everything else is darude.

But a forge is not a feed reader: it wants **real authorship**. So unlike
miniflux — which pins every session to one shared account — Forgejo here
runs with **per-accessor real users**. Every principal the grain reaches
is their own Forgejo user (auto-registered on first sight), so commits,
issues, and comments are attributed to whoever actually made them.

## Auth model — authentication vs authorization

Two halves, and darude only had to patch the second.

**Authentication (no patch).** Forgejo *natively* supports forward-proxy
auth. `start.sh`'s `app.ini` sets:

```ini
[security]
REVERSE_PROXY_AUTHENTICATION_USER = X-Darude-Username
REVERSE_PROXY_TRUSTED_PROXIES     = 127.0.0.0/8,::1/128
[service]
ENABLE_REVERSE_PROXY_AUTHENTICATION     = true   ; web UI + git-over-HTTP
ENABLE_REVERSE_PROXY_AUTHENTICATION_API = true   ; the /api/v1 the bridge calls
ENABLE_REVERSE_PROXY_AUTO_REGISTRATION  = true   ; create the user on first sight
DISABLE_REGISTRATION = true                       ; no self-service signup
REQUIRE_SIGNIN_VIEW  = true                        ; the proxy identity is the only way in
```

So Forgejo trusts `X-Darude-Username` on the UI, the API, and git HTTP —
no sign-in page, no API tokens, no passwords. Two trust entry points, same
as every bridge:

* the **bridge** (capnp side) stamps the calling session's handle;
* the **platformd proxy** (HTTP UI side) injects the accessor's handle,
  scrubbing any client-supplied `X-Darude-*` first.

**Authorization (one patch).** Authentication alone isn't enough: a
freshly auto-registered accessor is *not* a collaborator on the grain
private repo, so they'd 404. The platform already hands the app each
accessor's grant rights in a trusted `X-Darude-Permissions` header
(`owner`, `read`, or `read,write` — see `crates/platformd/src/http.rs`).
Our one patch — [`patches/0001-darude-grain-authz.patch`](patches/) — reads
that header in Forgejo's reverse-proxy auth path
(`services/auth/method/reverseproxy.go`) and **reconciles the accessor's
repo collaborator role** to match:

| grant | repo role | can do |
|-------|-----------|--------|
| `read`  | read collaborator  | clone, browse, read issues/PRs — **no push** |
| `write` | write collaborator | also push, open/merge PRs, edit issues |
| `owner` | write collaborator | also push, open/merge PRs, edit issues |

That turns a darude **grain-share into a real repo grant**, and gives a
genuine **read-only** view — the thing miniflux structurally couldn't do.
The repo lives under a constant namespace account (`forgejo.grain` —
dotted, so it can never collide with a platform handle; grains are
owner-agnostic and no platform identity reaches them at spawn). The
patch is gated entirely on `FORGEJO_NS_USER` + `DARUDE_GRAIN_REPO`:
unset (a normal Forgejo deployment) and it's a no-op, so upstream behavior
is preserved exactly.

**Avatars (one patch).** Forgejo renders many users' avatars per page —
commit authors, issue participants, the collaborator list. It only knows
each user by the **handle** it auto-provisioned from `X-Darude-Username`;
it has no platform user-id for them (the per-instance `X-Darude-User-Id`
arrives only for the *current* requester, and is a salted one-way hash the
app can't reverse). So [`patches/0002-darude-avatar-url.patch`](patches/)
points Forgejo's avatar link (`models/user/avatar.go`) at the platform,
addressed by handle: `/_darude/avatar/by-handle/<handle>.webp`. platformd
intercepts that reserved path and serves the image (the user's upload, else
generated initials), so **the grain never handles avatar bytes** — the
browser fetches them straight from the platform. A handle-addressed URL is
consistent with Forgejo already keying every user on the global handle.
Unlike the authz patch this isn't gated — the grain always serves platform
avatars (it replaces Forgejo's Gravatar/upload path outright).

## Sharing — two paths

* **Share the grain** (route + access) → the recipient opens the web UI or
  clones over HTTP **as themselves**, with the collaborator role the grant
  implies. Real per-user authorship; read-only means read-only.
* **Offer the `forgejo.v1` cap** → an agent / other grain drives the repo
  programmatically as its own user. `read` → metadata, branches, file
  contents, commits, issues, PRs. `write` → also commit/delete files,
  create issues + comments, set issue state, open + merge PRs. Forgejo's
  ACL enforces the split (via the same collaborator role); the bridge
  additionally rejects a mutating call through a read-only cap up front,
  for a clean error instead of a downstream 403. Sever the cap from the
  shell's capabilities tab and the next call fails — the same broker
  machinery as any app-to-app cap. `read` also covers the durable change
  pair (`docs/durable-held-caps.md`): `changesSince(sinceMillis)` drains
  the repo's activity feed (pushes, issues, comments, PRs — one cursor
  over `/activities/feeds`), and `watch(notifyMe)` fires a persistable
  Trigger on each coalesced change, waking a hibernated agent per its
  wakeup policy — "wake me when someone opens an issue or pushes."

## No egress

A forge holds code, not arbitrary outbound fetches, so this grain runs
`egress: false` (the manifest declares no `requires.net`). SQLite, git,
and the bridge are all loopback; the bridge's client is built with
`.no_proxy()`. Contrast miniflux, whose entire reason to exist *is*
egress.

## Build & run

```sh
# 1. fetch + patch + build the Forgejo binary (Go backend + web assets).
apps/forgejo/fetch.sh

# 2. build the bridge.
cd platformd-rs && cargo build --release -p darude-forgejo-bridge

# 3. install the app.
darude install ./apps/forgejo
```

`fetch.sh` needs `git`, `go`, `node`+`npm` (web assets), `make`, and a C
compiler (the `sqlite` build tag is cgo).

### Source note

Forgejo's home is [Codeberg](https://codeberg.org/forgejo/forgejo), which
`fetch.sh` / `test.sh` clone by default, pinned to a release tag
(`FORGEJO_REF`, see `source.sh`) for reproducible builds. In environments
that can't reach Codeberg, point them at a mirror:

```sh
FORGEJO_REPO=https://github.com/qundao/mirror-forgejo.git apps/forgejo/test.sh
```

## Tests

`apps/forgejo/test.sh` clones Forgejo, applies the patch, and builds +
`go vet`s the patched package (`services/auth/method`) — proving the patch
applies and compiles against upstream without the full `make` build. Same
spirit as `apps/miniflux/test.sh`.

## Caveats

* **Git-over-HTTP** clone/push relies on Forgejo honoring the reverse-proxy
  header on its git smart-HTTP routes (the same auth middleware runs there)
  — verify against your pinned Forgejo before depending on push-through-
  proxy in production.
* **Revocation** of a *reduced* grant converges on the accessor's next
  request (the patch downgrades write→read in place); a *fully* revoked
  grain-share is enforced at the platform proxy (they can no longer reach
  the grain), so a stale collaborator row is harmless.
* The `forgejo.v1` cap is scoped to the one grain repo; cross-repo
  operations aren't exposed (there's only one repo per grain by design).
