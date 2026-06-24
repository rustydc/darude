# Darude

**Darude** is a single-node, object-capability application platform: a
membrane that grants, audits, and revokes capabilities; a two-tier
sandbox that makes network egress a held capability rather than ambient
authority; and a Sandstorm-style multi-user shell where every app is a
per-user *grain* and sharing is just delegating a capability.

**Noisestorm** is the agentic layer that lives inside it. Today that's
the `agent` package — a real OpenAI/Anthropic-backed chat whose tools
(web search, web fetch, a Python code sandbox) are ordinary capabilities:
sandboxed, audited, severable, and attenuable. An agent spawning a
subagent with a *subset* of its authority is the same membrane machinery
as wiring chat → enforcer → router → provider.

The design rationale lives in [`docs/plan.md`](docs/plan.md). For a
hosted deployment recipe (EC2 + Docker Compose + wildcard TLS), see
[`deploy/README.md`](deploy/README.md).

```text
chat ──llm.chat.v1──> enforcer ──llm.chat.v1──> provider ──HTTPS──> OpenAI
```

Every internal arrow is a broker-minted **caretaker**: holding the
reference *is* holding the capability. The broker mints caretakers,
severs them (revocation cascades transitively down the delegation
chain), and each caretaker logs its own invocations. Apps run under
`bubblewrap`; an app with `egress: false` gets an **empty network
namespace** (`ENETUNREACH` — strong, free, impossible to misconfigure).
An app with egress runs in *the same* empty namespace; its only way out
is a bind-mounted socket served by a platform **forward proxy** that
enforces a host allowlist, blocks SSRF/metadata targets, and audits
every connection — so egress is, literally, a held capability. The
OpenAI key lives only in the provider grain's private state.

> **Implementation note.** This is a Rust codebase (`platformd-rs/`)
> built on **capnp-rpc** over Unix sockets, using a vendored fork of
> `capnp-rpc-rust` that carries a runtime `SchemaLoader` (the
> introspection primitive the OpaqueCap protocol needs). An earlier
> TypeScript/"Cap'n Web" prototype has been fully superseded; only two
> Java apps (`apps/collab-notes`, `apps/wave`) remain as pnpm packages.

## What's here

A control plane, a membrane, a sandbox, a multi-user shell, and a
working app catalog including a real LLM agent and several bridged
third-party apps.

| Layer | Where |
| --- | --- |
| Control-plane store (SQLite: objects, packages, instances, capabilities, audit, sturdy refs, triggers) | `platformd-rs/crates/broker` |
| The membrane (durable grant rows + transitive sever + audit) | `crates/broker/src/lib.rs` |
| Caretakers (interface-blind `GenericCaretaker`, typed `llm.chat.v1` override, `Persistent.save`, `Taggable.withTag`) | `crates/platformd/src/rpc/generic_caretaker.rs` |
| Supervisor (spawns grains under bwrap or gVisor/runsc, the capnp-rpc bootstrap handshake, readiness gating, hibernation) | `crates/platformd/src/supervisor.rs` |
| Sandbox (the bwrap argv builder + the OCI/runsc spec builder; the `(trust class × packaging) → runtime` resolver) | `crates/sandbox/src/lib.rs` |
| HTTP server, shell UI, per-grain reverse proxy | `crates/platformd/src/http.rs`, `crates/platformd/src/shell/` |
| Powerbox offer, spawn, scheduled triggers | `crates/platformd/src/rpc/{offer,spawner,schedule}.rs` |
| Runtime schema reflection (OpaqueCap ↔ dynamic capnp ↔ LLM tools / Python) | `crates/runtime/src/introspect.rs` |

### App catalog

First-party grains (`platformd-rs/crates/apps/`):

- **agent** — the user-facing chat, shipped as one multi-grain package:
  OpenAI + Anthropic providers behind a model router, a budget enforcer,
  a chat UI, and three tool grains (web search, web fetch, code exec)
  auto-wired (chat → enforcer → router → providers) and auto-offered into
  the chat on launch.
- **basic-chat** — pure `llm.chat.v1` consumer; HTTP UI; SQLite-durable
  history with auto-compaction; no egress, no LLM SDK.
- **llm-openai-provider** / **llm-anthropic-provider** — hold the API
  key (entered via the grain's own web UI; it lives only in the grain's
  private state, never seeded from the platform environment), have
  egress, make the outbound call. The trust terminus: key + egress live
  here and nowhere else.
- **llm-enforcer** — no secret, no egress; *provides and consumes*
  `llm.chat.v1`; tracks tokens / enforces budget in its own private
  state. A transparent proxy the chat can't tell from a raw provider.
- **llm-router** — fans `llm.chat.v1` across providers with a model
  catalog and a UI picker.
- **llm-fake** — deterministic, network-free `llm.chat.v1` stand-in for
  the e2e scripts.
- **web-fetch** / **web-search** — egress tool grains (`web.fetch.v1`,
  `web.search.v1`).
- **code-exec** — runs LLM-authored Python in a Monty sandbox with the
  grain's capabilities injected as awaitable callables (`await
  web.fetch(url=...)`), dispatched dynamically via runtime schema
  introspection.
- **cap-echo** — hidden test grain exercising cap-param delegation.
- **immich** — self-hosted photos as a single `runtime: compose` grain
  (Postgres + Redis + ML + server behind one boundary). Unseeded spike:
  it exercises the compose runtime but the rootless-under-bwrap
  execution was never finished; the catalog's photos app is the
  PhotoPrism process grain (`apps/photoprism`) instead.

Bridged third-party apps (`apps/`, fetched/patched on the host, fronted
by a small Rust `*-bridge`):

- **wave** — real Apache Wave 0.4.0-incubating on OpenJDK 8.
- **rustpad** — real-time collaborative code editor.
- **hedgedoc** — collaborative markdown (the maintained CodiMD successor).
- **grist** — spreadsheet grain.
- **forgejo** — self-hosted Git forge (the Gitea community fork), one
  grain *per repository*. Unlike the co-edit bridges it runs
  per-accessor: every principal is their own Forgejo user, so commits,
  issues, and comments carry real authorship. `forgejo.v1` lets agents
  read/write the repo through the broker; sharing the grain reconciles
  the recipient's collaborator role from the grant (read → clone, write →
  push). No login page — Forgejo natively trusts the proxy-injected
  `X-Darude-*` identity.
- **nodered** — flow-based low-code automation, one grain per flow
  workspace. `nodered.v1` lets an agent manage and invoke flows; an
  `accept_cap.v1` inlet lets the owner powerbox-offer a tool cap (e.g.
  `web.fetch`) that becomes callable from a "darude call" flow node.
  Another egress consumer: HTTP Request nodes honor the injected
  `HTTPS_PROXY`, so flow egress rides the per-grain forward proxy.
- **memos** — markdown notes / micro-blog.
- **photoprism** — self-hosted photo library (SQLite index, bundled CPU
  tensorflow; upstream's prebuilt package, unpatched — the shell's
  grain boundary is the auth model). `photoprism.v1` lets agents
  search, fetch, upload, and curate albums through the broker.
- **miniflux** — self-hosted RSS reader; the catalog's **egress demo**.
  Its Go feed fetcher honors the injected `HTTPS_PROXY`, so every feed
  poll, discovery, and favicon fetch rides the per-grain forward proxy
  (host allowlist, SSRF block, `net.egress` audit) — `egress: true` is
  the whole wiring. Bundles its own Postgres inside the grain.
- **collab-notes** — a small Java app demonstrating the bare
  `runtime: command` shape and per-user attribution.

Workspace grains (`apps/`, single `runtime: image` grains that run under
the gVisor tier and receive their authority as bound caps):

- **workspace** — a stock devcontainer image (ttyd terminal + a git
  connection baked in). Bind any number of `forgejo.v1` caps to its
  `repos` slot (read → clone, write → push); the `workspace-init`
  entrypoint serves them as credential-free localhost git remotes,
  pre-clones each into `~/repos/<name>`, and persists `$HOME` across
  hibernation — the cap is the only git authority, no tokens in the
  container.

> A **target artifact**: live execution awaits the runsc/skopeo
> image-tier rollout that [`docs/isolation-tiers.md`](docs/isolation-tiers.md)
> tracks.

## Grain ports (bridging third-party apps)

A "grain port" wraps an unmodified-as-possible upstream app so it runs as
a darude grain: the shell owns auth, the network is a held capability,
and — where it's worth it — the app's data model is re-exposed to agents
as an ordinary capability. Each lives in `apps/<name>/` and follows the
same anatomy:

- **`fetch.sh`** pins and downloads the upstream release (binary, JAR,
  source tarball, or OCI image) and applies the patch series.
- **`patches/*.patch`** are the *only* edits to upstream — kept minimal,
  numbered, and almost always limited to (a) accepting the platform's
  trusted identity header instead of a login page, and (b) repointing
  avatars at the platform avatar service. Several apps need **no source
  patch at all**.
- **`start.sh`** is the launcher (the grain's PID 1): it materialises
  per-instance config and secrets, boots the upstream process bound to
  `127.0.0.1`, waits for it to be healthy, then execs the Rust
  `*-bridge` sidecar. A static **ingress bridge** (declared via `port:`
  in the manifest) forwards the grain's `$DARUDE_HTTP_SOCKET` UDS to that
  loopback port — no `socat` except where a long-lived WebSocket needs a
  custom idle timeout (photoprism).
- **`darude.app.yaml`** is the manifest: runtime tier, `port`, egress
  requirement, the `provides:`/`accept_cap.v1` capabilities, and the
  share roles (`owner`/`read`/`write`, or `view`/`edit`).
- **`platformd-rs/crates/apps/<name>-bridge/`** is the sidecar: it serves
  the `*.v1` Cap'n Proto interface over the grain's `session.sock`,
  translating each capability call into a loopback HTTP/WebSocket call
  against the upstream app.

### What the patches do

The patch series is deliberately small and falls into a few recurring
shapes:

- **Trust the proxy-injected identity.** Replace the app's own login with
  acceptance of `X-Darude-Username` / `X-Darude-Permissions`,
  auto-provisioning the app-local user on first sight and mapping darude
  rights onto the app's own roles. `memos` (`AuthenticateByDarudeUsername`,
  role sync), `miniflux` (`darudeProxyAuth` middleware + `DARUDE_PROXY_USER`
  pin), `forgejo` (reconciles the accessor's repo-collaborator role on
  every request), `wave`, `grist`, and `hedgedoc`/`rustpad` (inject the
  display name into the OT session) all do a variant of this.
- **Repoint avatars** at `/_darude/avatar/by-handle/<handle>.webp` so the
  grain never touches avatar bytes (`memos`, `forgejo`, `grist`).
- **Collapse to a single document/workspace per grain.** `hedgedoc`
  redirects `/` to one fixed note and hides note-creation; `rustpad` pins
  the pad id to a constant; `grist` redirects `/` to one doc.
- **Surface the data model to agents.** `grist`'s tool-call patch adds a
  `CALL()` formula function and a `TOOLS.<handle>.<method>()` namespace so
  spreadsheet formulas can invoke powerbox-offered caps through the
  bridge's tool socket.
- **None at all.** `nodered` is pure `settings.cjs` config (its auth is
  pluggable enough); `photoprism` runs the upstream binary unpatched in
  `AUTH_MODE=public` (the grain boundary *is* the auth model); `wave`'s
  only "patches" rebrand compiled artifacts, not behaviour; `collab-notes`
  is a from-scratch demo.

### Extra logic the bridge implements

Beyond mechanically forwarding calls, the sidecars add:

- **Identity stamping.** Every outbound call carries the *calling
  session's* principal on `X-Darude-Username` (plus comma-joined rights on
  `X-Darude-Permissions`), so the upstream app attributes the action to
  the real accessor. Bridges build their HTTP client with `.no_proxy()` —
  loopback traffic to the app must never ride `HTTPS_PROXY`.
- **Read/write enforcement up front.** The grant's `can_write` flag is
  frozen at the session handshake; mutating methods `deny_if_readonly()`
  for a clean capability error instead of a downstream 403.
- **Live document mirrors.** The collab-editor bridges (`hedgedoc`,
  `rustpad`, `wave`) hold a persistent WebSocket and an in-memory
  operational-transform mirror in lockstep with the server, so reads are
  local and edits are real OT ops — `hedgedoc` hand-rolls socket.io v4 +
  a UTF-16 `ot.js` port; `rustpad` keeps per-cap cursor/selection anchored
  against remote edits.
- **Generic tool dispatch.** `grist` and `nodered` accept powerbox-offered
  caps via `accept_cap.v1`, introspect them through
  `darude_runtime::introspect` (no per-method marshalling), and let
  formulas / "darude call" flow nodes invoke them — the same reflection
  machinery the agent's code-exec grain uses.
- **Git smart-HTTP proxying.** `forgejo`'s `gitInfoRefs`/`gitRpc` tunnel
  git's stateless protocol so an unmodified `git clone`/`push` works
  through the capability (`forgejo-git-shim`), with `git-receive-pack`
  gated on the write right.
- **Direct-path shortcuts.** `photoprism` writes upload bytes straight to
  the import dir and triggers an import (no multipart); `wave`'s Java side
  runs robot operations in-process at `/_darude/wave/*` (no OAuth/WebSocket
  dance) and the Rust side drops cookies per call so each request is
  re-attributed.

### Auth & multi-user

Three shapes show up, all driven by the same proxy-injected headers:

- **Per-accessor real users** — `forgejo`, `memos`, `grist`, `wave`,
  `nodered`: each principal auto-provisions as a distinct app-local user,
  so commits/notes/edits carry real authorship. `forgejo` additionally
  reconciles collaborator role from the grant (read → clone, write → push).
- **Single shared account** — `miniflux`: `DARUDE_PROXY_USER` pins every
  session to one app-local account, so the feed list and read/star state
  are shared by all co-editors (state is the point, not identity).
- **No app identity** — `photoprism` (public mode) and `collab-notes`
  (reads the headers per request and attributes edits itself) — authority
  comes entirely from the cap/grant, not an app login.

No app has a login page; the shell session cookie never reaches a grain;
and read/write is always enforced from the grant. See [Multi-user
model](#multi-user-model-sandstorm-style) for the platform side.

### Notable config choices

- **One resource per grain.** forgejo = one repo, grist = one doc, nodered
  = one flow workspace, hedgedoc/rustpad = one document. Sharing the grain
  is sharing that resource.
- **Runtime tiers.** Most ship as self-contained `runtime: image` grains
  (no host `/usr`); `photoprism` and `collab-notes` are ordinary
  `runtime: command` bwrap processes.
- **Bundled state.** SQLite in-process for most; `miniflux` bundles its
  own PostgreSQL inside the grain (privilege-dropped to uid 999 via
  `setpriv` in a nested userns, requiring `CAP_SETUID/SETGID/CHOWN`).
- **Egress is opt-in and narrow.** Only `miniflux` (feed fetcher) and
  `nodered` (HTTP Request nodes) set `egress: true`; both honor the
  injected `HTTPS_PROXY`, so all outbound traffic rides the per-grain
  forward proxy (host allowlist, SSRF block, `net.egress` audit). Forges
  and editors run `egress: false`.
- **Per-instance secrets** (session keys, Forgejo's `SECRET_KEY` /
  `INTERNAL_TOKEN`, Node-RED's credential secret) are minted in the
  RUN dir on each boot and never sealed into the state template.
- **Build-time templates.** Apps with expensive first-boot provisioning
  (forgejo's repo bootstrap, grist's doc, miniflux's migrated Postgres
  cluster) seal a `template/` at package-build time that instances clone.
- **Auth shortcuts in the manifest env.** e.g. grist's
  `GRIST_FORWARD_AUTH_HEADER`, `GRIST_IGNORE_SESSION`,
  `GRIST_SANDBOX_FLAVOR=unsandboxed` (the bwrap + empty-netns boundary is
  the sandbox); photoprism's `PHOTOPRISM_AUTH_MODE=public` — and, because
  unpatched public mode ignores `X-Darude-Permissions`, photoprism offers
  only `owner`/`edit`, never a read-only `view`.

### Grain APIs

Where re-exposing the data model is worth it, the bridge serves a
`*.v1` interface so agents read and write the app through the broker
(audited, severable, attenuable). Proxy-only ports (`collab-notes`) expose
no app API.

| Grain | Interface | Surface |
| --- | --- | --- |
| forgejo | `forgejo.v1` | `getRepo`, `listBranches`, `getFile`, `listContents`, `listCommits`, `listIssues`/`getIssue`, `listPullRequests`/`getPullRequest`; writes `putFile`, `deleteFile`, `createIssue`, `commentIssue`, `setIssueState`, `createPullRequest`, `mergePullRequest`; git smart-HTTP via `gitInfoRefs`/`gitRpc` |
| nodered | `nodered.v1` + `accept_cap.v1` | `getFlows`/`getFlow`, `listNodes`, `getSettings`, `getContext`; writes `deployFlows`, `createFlow`/`updateFlow`/`deleteFlow`, `deleteContext`, `callEndpoint`; `accept_cap.v1.accept` feeds "darude call" nodes |
| grist | `grist.v1` + `accept_cap.v1` | `listTables`/`getTable`; `listRecords`/`addRecords`/`updateRecords`/`removeRecords`; read-only `sql`; `addColumn`/`modifyColumn`/`removeColumn`; raw `applyActions` escape hatch; caps reachable from formulas via `CALL()`/`TOOLS.<handle>` |
| memos | `memos.v1` | `list`/`get`, `tagList`, `create`, `update`, `delete`, `subscribe` (per-principal visibility filtering) |
| miniflux | `miniflux.v1` | `listFeeds`, `createFeed`, `refreshFeed`/`refreshAllFeeds`, `removeFeed`, `discover`, `listCategories`, `listEntries`/`getEntry`, `updateEntryStatus`, `toggleBookmark` (each fetch rides the egress proxy) |
| photoprism | `photoprism.v1` | `searchPhotos`/`getPhoto`, `getThumbnail`, `download`, `searchAlbums`, `uploadPhoto`, `updatePhoto`, `addLabel`/`removeLabel`, `createAlbum`, `addToAlbum`/`removeFromAlbum` |
| hedgedoc | `hedgedoc.v1` | `getText`/`getLength`/`getRange`; `insertText`/`deleteRange`/`appendText`/`replaceAll`; `openWriter` (streaming), `listen` (change events) — all over a live OT mirror |
| rustpad | `rustpad.v1` | text reads; cursor/selection ops (`getCursor`/`setCursor`/`moveCursor`/`jumpToLine`/`getSelection`/`selectLine`/`selectAll`); `insertAtCursor`/`replaceSelection`/`deleteSelection`/`appendText`; `search`/`findNext`/`searchReplace`; `openWriter`, `listen` |
| wave | `wave.v1` | `search`, `getWave`, `getBlip`, `createWave`, `appendBlip`, `openBlipWriter` (streaming), `annotate`/`clearAnnotation`, `appendMarkup`, `subscribe`/`listen` (SSE-backed change events) |
| collab-notes | — | proxy-only HTTP demo; no capability API |

## Multi-user model (Sandstorm-style)

- **The shell owns all auth.** Apps have no login pages and see no
  passwords. The shell session cookie never reaches a grain.
- **Grains are per-user.** Each user gets their own chat grain at signup;
  providers/enforcers are platform-shared.
- **Per-request identity reaches grains as HTTP headers** injected by the
  `/app/<id>/*` proxy and stripped from any inbound request:
  - `X-Darude-User-Id` — the stable platform user id. (An earlier
    per-instance opaque derivation aimed at Sandstorm-style cross-grain
    unlinkability was dropped: grains receive the linkable global
    username anyway, so the indirection bought nothing.)
  - `X-Darude-Username`, `X-Darude-Display-Name`,
    `X-Darude-Permissions`, `X-Darude-Tab-Id`.
  - **Avatars** need no header: a grain embeds
    `<img src="/_darude/avatar/{X-Darude-User-Id}.webp">`. The proxy
    intercepts that reserved path and serves the image itself (uploaded
    bytes, else generated initials), so the grain process never receives
    the request. Users manage their avatar from the shell; storage is in
    the control plane, never an external URL (which would leak the
    viewer's IP and the grain's existence to a third party).
- **Per-grain subdomain isolation.** Each grain with HTTP routes gets a
  hostname slug; a separate HMAC-signed `darude_grain` cookie is handed
  off via a brief shell→grain dance, so a compromised grain server can't
  impersonate the user against the shell.
- **Users are principals in the lattice.** Every user has a root
  capability minted at signup; owning a grain is an ordinary cap row
  (`logical: owner`) parented to that root, not a side-table ACL.
  Suspending a user is one sever — everything they own, and everything
  they ever delegated, dies transitively.
- **Sharing is a capability.** A share grants a user a capability over an
  instance, **chained under the sharer's own cap** — so revoking the
  sharer's access severs everything they passed on, at any depth. Sever
  it from the shell's capabilities tab and the next request fails — the
  same broker machinery as app-to-app caps.
- **Agent service accounts.** An agent is a principal in the same users
  table (`kind: agent`), shareable by handle through the *same* share
  endpoint as a human. The structural difference is the rooting rule:
  a human's root cap is parentless; an agent's root cap is parented to
  its owning user's root. Only humans are roots of authority — an
  agent's entire authority is, by construction, a visible, severable
  subtree of its owner's. Agents have no credentials and can never log
  in.
- **Embodiment.** Binding a grain to an agent ("acts as" — itself a
  severable cap under the agent's root) is what makes share-to-agent
  *do* something: every cap shared with the agent is delivered to its
  bound grains through the powerbox machinery, chained under the
  agent's share (sever the share, the delivery dies) and attributed to
  the agent's handle — actor and authority are finally distinct in the
  audit trail. Unbinding sweeps everything delivered through the
  binding; the grain keeps only its own bindings.
- **Sharing by URL (powerbox + share links).** `/shared/<token>` *is* the
  capability; each redemption creates a child cap parented to the token,
  so revoking one recipient and revoking the whole link are both single
  severs. Links can allow anonymous redemption or signup-via-link.
- **Delegation tags.** A grant carries an optional `display_tag`
  ("agent", "automation"); the audit log shows it inline, and tagged
  children are severable independently of the parent.
- **Powerbox introduction.** A grain advertising `accept_cap.v1` can
  receive a cap the user offers it from another grain — wrapped in a
  caretaker first, so audit/sever/save all apply.

## Quickstart

Requires a recent Rust toolchain and `bubblewrap` (Linux only). On
Ubuntu, `scripts/setup-ubuntu.sh` installs the prerequisites.

```sh
# Build the workspace (cargo, wrapped by pnpm for convenience).
cargo build --release --manifest-path platformd-rs/Cargo.toml
#   or: pnpm build

# Unit + integration tests, then the end-to-end scenarios (MVP chain,
# multi-user share, delegation tags, share links, wave, and the gVisor +
# crun image-isolation tiers; each self-skips if its runtime is absent).
cargo test --manifest-path platformd-rs/Cargo.toml
pnpm e2e

# Run platformd. Binds 127.0.0.1:7777 by default. First boot has no
# admin and prints a one-time setup URL on stdout — visit it to create
# the first user; after that, sessions are cookies.
./platformd-rs/target/release/platformd
#   → platformd: no admin yet. Visit: http://127.0.0.1:7777/setup?token=...
#   → http://127.0.0.1:7777/login    (subsequent logins)
#   → http://127.0.0.1:7777/shell/   (the shell, after login)
```

Launch the **Agent** from the shell, open its OpenAI provider grain
("Agent (OpenAI)"), paste an OpenAI key, and chat — the bundled model
router fans the chat across the OpenAI and Anthropic provider grains by
model id, and more providers can be powerbox-offered into the router's
`providers` slot at runtime. For a key-free demo, launch a grain wired
to **llm-fake**.

For a one-command local dev loop — wipe `data/`, build, boot, mint an
admin, launch the agent cluster (plus a key-free fake chat), populate
the OpenAI/Anthropic/Brave keys into the grains that hold them — use
`scripts/dev-setup.sh`. Keys come from the
environment or a gitignored `.env` (`cp .env.example .env`); any key
you omit is skipped. It leaves the server running and prints the shell
URL:

```sh
cp .env.example .env && $EDITOR .env   # optional: add your API keys
scripts/dev-setup.sh                   # -y to skip the wipe prompt
```

The shell lists your grains, the membrane's live capabilities (with a
sever button) grouped into an app forest, and the audit log. A grain's
own UI is at `/app/<instance-id>/`.

### Configuration

All optional; sensible defaults shown.

| Env var | Default | Meaning |
| --- | --- | --- |
| `DARUDE_DATA_DIR` | `./data` | SQLite control plane + per-grain state |
| `DARUDE_PORT` | `7777` | HTTP listen port |
| `DARUDE_BIND_HOST` | `127.0.0.1` | Listen address |
| `DARUDE_SHELL_HOST` | `localhost:<port>` | Public host for cookies/links |
| `DARUDE_PUBLIC_SCHEME` | `http` | `https` behind a TLS terminator |
| `DARUDE_TRUST_PROXY` | `0` | Honor `X-Forwarded-*` from a front proxy |
| `DARUDE_WORKSPACE` | cwd | Repo root used to resolve app dirs + binaries |

## How the membrane works

The broker does **not** check permissions on every call. It is a
membrane of platform-owned **caretaker** objects through which every
capability is vended. A caretaker is a forwarding `ClientHook` that, on
each call, checks a local *severed?* flag, appends one audit row, and
forwards to the wrapped reference — no per-call database join, no ACL.

The durable `capabilities` table is the persistent record of each
grant's place in the delegation tree (`parent_id` chains). Severing a
grant marks it *and every descendant* revoked, so revoking a bootstrap
cap collapses the whole subtree beneath it, at any depth. capnp-rpc
references are session-scoped — they die on grain restart/hibernate — so
the table is also what lets the platform re-mint the same caretakers
when a grain wakes.

Caps that cross a caretaker call are re-wrapped in both directions (see
the caveats below); two argument-crossing cases are worth calling out
because they make a subagent's authority membraned by construction:

- **`spawn`** (`spawn.v1`) — a holder instantiates an allowlisted
  package; caps it passes in become arguments on the spawn caretaker, so
  the subagent's bootstrap set is membraned automatically. Severing the
  spawner cascades to every grain it spawned.
- **powerbox offers** — the offered cap is wrapped before it reaches the
  receiver.

### The export tripwire (defense in depth)

The re-wrapping above is enforced *per site* in `generic_caretaker.rs`.
That is the membrane's one brittle spot: a single wrapping site that ever
forwarded a cap raw would leak it *silently* — unrevocable, unauditable,
no error. So there is a structural backstop underneath it. platformd is
the capnp client on **every** grain connection, so every cap it hands a
grain is serialized through one function in the vendored capnp-rpc fork
(`write_descriptor`). There, the cap's *brand* settles the question with
no schema knowledge: a platform-local object — a broker caretaker, or a
platform service handed out raw by design (`spawn`/`schedule`/…) — has
brand `0`; a cap hosted by *another* grain connection, being forwarded
raw, has a non-zero brand. The latter is exactly a cap that crossed the
membrane without a caretaker beneath it. When one is about to be exported,
the tripwire **fails closed**: a process-global auditor (installed only by
platformd, never by grains) is notified — it logs at `error` level so the
leak is loud and located — and the export is *refused*. The raw cap is
replaced with a broken capability, so the grain receives a clean error on
use instead of a live, unrevocable, unaudited reference. The point is to
turn "the membrane is only as good as its most careless wrapping site"
from a property you *audit for* into one a missed site cannot produce: a
forgotten wrapping site now yields a dead cap and a logged error, never a
silent leak.

### Honest caveats

This proves the **grant / audit / revoke** control plane and a real
**network-isolation** boundary. Isolation is **two-tier**: bubblewrap
(namespaces + seccomp, *shared host kernel*) for cooperative first-party
code, and **gVisor/runsc** (an intercepting userspace kernel) as the
**fail-safe default** for untrusted grains — the admin grants a package
the privileged host-kernel tier per content digest, never the reverse,
and nothing an app author writes can pick its own tier (see
[`docs/isolation-tiers.md`](docs/isolation-tiers.md)). The gVisor tier is
rollout-gated behind `DARUDE_DEFAULT_ISOLATION=gvisor` until runsc is
provisioned everywhere; with the gate off, every grain runs host-kernel
bwrap/compose exactly as before. Even gVisor is *not* VM-grade isolation,
and:

- **The membrane is transitive in both directions, by schema-driven
  reflection.** Every caretaker call re-wraps the caps it carries —
  passed *in* (spawn, offer) and *returned from* a forwarded method —
  walking the called interface's capnp schema to find caps nested in
  structs and lists-of-structs (`generic_caretaker.rs`). A cap that is
  already a caretaker is recognized and left untouched (no
  double-wrapping); an interface the platform can't introspect is
  *refused*, not forwarded raw (fail closed). Three honest residuals
  remain: a cap hidden inside a `List(AnyPointer)` can't be re-wrapped
  (`AnyPointer` is untyped, so the dynamic API can't tell a cap pointer
  from a struct or list — such a call is refused, not leaked; no current
  schema uses one, and typed `List(Capability)` *is* re-wrapped element
  by element); crossings are deduped by cap identity (the same handle
  recrossing a caretaker reuses one child row), but a cap that is
  genuinely new on every call still mints a fresh row, so a hot path
  returning a distinct cap each time would grow the table; and a
  returned ("captured") cap is valid only for the provider session that
  produced it unless it implements `Persistent`.
- **Egress is mediated by a per-grain forward proxy.** A process grain
  with egress runs in an empty netns and reaches the network *only*
  through a platform-owned HTTP forward proxy on a bind-mounted UDS (the
  grain's `HTTPS_PROXY`). The proxy enforces the manifest's host
  allowlist (`egress: [api.openai.com]`; `egress: true` still means "any
  host" but stays proxied), refuses SSRF/metadata targets (loopback,
  RFC1918, `169.254.0.0/16`, CGNAT, ULA, …) on the *resolved* address,
  rejects bare IP-literal targets unless explicitly allowlisted, and
  audits every connection next to capability calls. It does **not**
  terminate TLS — a `CONNECT` is a blind tunnel, so the platform sees the
  host but never plaintext prompts or keys. Residuals: host-level
  allowlisting only (no per-path/content DLP); and **compose grains**
  (immich) still keep host networking — rootless podman owns their netns
  — so the proxy doesn't yet cover them.
- **Secrets are plaintext at rest** in the grain that holds them. An API
  key lives only in its provider grain's private state dir (a plaintext
  `openai_key` file), bind-mounted into that grain's sandbox and reachable
  by nothing else — not the chat grain, not the enforcer, not the control
  plane (the `secrets` table is gone; keys are never seeded from the
  platform environment). What's deferred is *encryption* of that state:
  at-rest sealing (TPM/KMS or an operator passphrase) is not yet wired, so
  the protection today is sandbox mount isolation, not crypto. The threat
  this leaves open is a stolen disk / leaked backup, not a live grain.
- **Linux only.** bubblewrap and gVisor/runsc are the sandboxes; macOS
  needs a Linux VM.
- **Single node.** Cross-node capability handoff is deferred;
  single-node delegation and attenuated subagents are core.

See `docs/plan.md` for the full deferred-work list and threat model.

## Topology

```
                 (HTTP) :7777
                     │
                     ▼
              ┌─────────────┐      control.sqlite       ┌────────────────────┐
              │  platformd  │◄───── objects, packages,  │ shell UI  /shell/  │
              │  (axum +    │       instances, caps,    │ proxy  /app/<id>/  │
              │   LocalSet) │       audit, sturdy refs, └────────────────────┘
              └──────┬──────┘       triggers
                     │
                     ▼
   ┌───────────────────────────────────────────┐   ┌──────────────┐
   │      supervisor + broker (membrane)        │   │  basic-chat  │
   │  · spawns grains: bwrap / runsc (UDS per   │   │  egress:false│
   │    instance), bootstrap handshake          │   └──────┬───────┘
   │  · caretaker per cap — logs, severable,    │          │ llm.chat.v1
   │    transitive sever down the parent chain  │          ▼
   │  · readiness gating, hibernation,          │   ┌──────────────┐
   │    scheduled triggers                      │   │ llm-enforcer │  egress:false
   └───────────────────────────────────────────┘   └──────┬───────┘
                                                           │ llm.chat.v1
                                                           ▼
                                                    ┌──────────────┐
                                                    │   provider   │  egress:true
                                                    │  holds key   │  ──HTTPS──► OpenAI
                                                    └──────────────┘
```

## Repository layout

```
platformd-rs/
  crates/
    broker/        durable membrane: grants, transitive sever, audit, migrations
    platformd/     supervisor, http + shell, per-grain proxy, rpc/ (caretaker,
                   offer, spawn, schedule, sessions, lazy provider)
    sandbox/       bubblewrap argv builder + OCI/runsc spec + isolation-tier resolver
    wire/          capnp schemas → generated code + the schema registry
    runtime/       sessions, OpaqueCap introspection, tool-schema lowering
    agent-core/    provider-agnostic agent loop (OpenAI + Anthropic)
    apps/          first-party grains (agent, providers, enforcer, tools,
                   the *-bridge fronts, workspace-init / forgejo-git-shim, …)
    egress-bridge/ static helper bridging the per-grain forward-proxy UDS
    compose-runner shim that runs podman-compose grains under the sandbox
  schemas/         *.capnp interface + platform-primitive definitions
  vendor/capnp-rpc forked capnp-rpc-rust with a runtime SchemaLoader
apps/              bridged third-party apps + the workspace grain (wave,
                   rustpad, hedgedoc, grist, forgejo, nodered, workspace, …)
deploy/            EC2 + Docker Compose + Caddy/nginx wildcard-TLS recipe
docs/              plan.md (design), isolation-tiers.md (bwrap/gVisor tiers),
                   multi-node.md (distributed-membrane proposal),
                   tool-calling / agent-flow notes
scripts/           e2e-*.sh end-to-end scenarios, setup-ubuntu.sh
```
