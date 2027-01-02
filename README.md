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
as wiring chat → router → provider.

The design rationale lives in [`docs/plan.md`](docs/plan.md). For a
hosted deployment recipe (EC2 + Docker Compose + wildcard TLS), see
[`deploy/README.md`](deploy/README.md). Adding an app to the catalog?
Start at [`docs/grain-authoring.md`](docs/grain-authoring.md) — the
grain contract, the five boots, and the ship checklist.

```text
chat ──llm.chat.v1──> router ──llm.chat.v1──> provider ──HTTPS──> OpenAI
```

Every internal arrow is a broker-minted **caretaker**: holding the
reference *is* holding the capability. The broker mints caretakers,
severs them (revocation cascades transitively down the delegation
chain), and each caretaker logs its own invocations. Apps run under
**gVisor/runsc** by default (the host-kernel tier, via `crun`, is an
admin-granted opt-in for trusted first-party code — see
[`docs/isolation-tiers.md`](docs/isolation-tiers.md)); an app with
`egress: false` gets an **empty network
namespace** (`ENETUNREACH` — strong, free, impossible to misconfigure).
An app with egress runs in *the same* empty namespace; its only way out
is a bind-mounted socket served by a platform **forward proxy** that
enforces a host allowlist, blocks SSRF/metadata targets, audits
every connection, and keeps a per-grain ledger of every domain
contacted — auto-approved on first use, or in **prompt mode** held
for the grain owner's per-domain consent, and blockable per host from
the shell either way (`docs/egress-ledger.md`) — so egress is,
literally, a held capability. And egress can itself be *provided by a
grain*: an owner can route one grain's egress through another that
serves a `egress-out.sock` forward proxy, so the platform proxy becomes
just the default provider and a filter/tailnet/VPN grain is a drop-in
alternative (`docs/egress-providers.md`). The
OpenAI key lives only in the provider grain's private state.

> **Implementation note.** This is a Rust codebase (`platformd-rs/`)
> built on **capnp-rpc** over Unix sockets, using a vendored fork of
> `capnp-rpc-rust` that carries a runtime `SchemaLoader` (the
> introspection primitive the OpaqueCap protocol needs). An earlier
> TypeScript/"Cap'n Web" prototype has been fully superseded.

## What's here

A control plane, a membrane, a sandbox, a multi-user shell, and a
working app catalog including a real LLM agent and several bridged
third-party apps.

| Layer | Where |
| --- | --- |
| Control-plane store (SQLite: objects, packages, instances, capabilities, audit, sturdy refs, triggers) | `platformd-rs/crates/broker` |
| The membrane (durable grant rows + transitive sever + audit) | `crates/broker/src/lib.rs` |
| Caretakers (interface-blind `GenericCaretaker`, typed `llm.chat.v1` override, `Persistent.save`, `Taggable.withTag`) | `crates/platformd/src/rpc/generic_caretaker.rs` |
| Supervisor (spawns grains under gVisor/runsc or crun, the capnp-rpc bootstrap handshake, readiness gating, hibernation) | `crates/platformd/src/supervisor/` |
| Sandbox (the OCI bundle spec builder both launchers consume; the `trust class → runtime` resolver) | `crates/sandbox/src/lib.rs` |
| HTTP server, shell UI, per-grain reverse proxy | `crates/platformd-http/src/http.rs`, `crates/platformd-http/src/shell/` |
| Powerbox offer, spawn, scheduled triggers | `crates/platformd/src/rpc/{offer,spawner,schedule}.rs` |
| Runtime schema reflection (OpaqueCap ↔ dynamic capnp ↔ LLM tools / Python) | `crates/runtime/src/introspect.rs` |
| Filesystem caps (`fs.v1` over platform volumes, the FUSE bridge for grain-served mounts) | `crates/fs`, `crates/platformd/src/rpc/volume.rs`, `crates/platformd/src/supervisor/fs_bridge.rs` |

### App catalog

First-party grains (`platformd-rs/crates/apps/`):

- **the agent cluster** — the user-facing chat is not one package but a
  *recipe*: `scripts/dev-setup.sh` launches eight single-grain packages
  (the OpenAI, Anthropic and OpenRouter providers, the model router,
  basic-chat, and the web-search, web-fetch and code-exec tools), wires
  chat → router and code-exec → web-fetch into their `requires` slots,
  and powerbox-offers the tools into the chat — every edge an ordinary,
  severable grant made after launch. (Multi-grain packages and
  install-time wiring were retired; the recipe is the pattern.) The chat
  can also spawn **attenuated subagents**:
  a `subagent_spawn` tool spawns a sibling chat grain whose entire
  authority — the llm backend plus whichever tools the model selects —
  is delegated at spawn time as fresh, severable broker grants chained
  under the parent's own. Spawning with `keep: true` makes the child
  **long-lived**: it stays in the parent's stash as a `<name>_run`
  tool for follow-up tasks (with per-thread context, attachments, and
  a hold that survives hibernation on both ends) until its grant is
  severed (`docs/subagents.md`).
- [**Relay Chat**](platformd-rs/crates/apps/relay/) provides public and private
  channels, one-to-one and group DMs, threads, WebRTC calls with screen
  sharing, 100 MB attachments, offline sends and Web Push.
  Share `relay.v1` with an agent or another grain to read channels, exchange
  DMs and subscribe to messages under a delegated identity. Run one workspace
  per grain with Darude identities, or run the standalone server with
  `cargo run -p darude-relay` from `platformd-rs`.
- [**Shared Drive**](platformd-rs/crates/apps/drive/) lets a group browse
  multiple Darude volumes, search filenames, transfer files and read PDFs.
  Share a volume with the grain without a mount slot. All grain viewers can
  read it. Editors can change files on volumes shared with write access.
- [**Calendar**](platformd-rs/crates/apps/calendar/) shares timed, all-day and
  recurring events. Import or export ICS, sync with CalDAV, or delegate
  free/busy, view or edit access through `calendar.v1`.
- [**Projects**](platformd-rs/crates/apps/projects/) holds a shared project
  board with custom lists, checklists, comments and a due-date agenda.
  Share `projects.v1` with agents to plan work, update cards and watch for
  new assignments under their own Darude identity.
- [**Jot**](platformd-rs/crates/apps/jot/) keeps one shared note per grain.
  Paste a shopping list, arrange it in aisle order, and bring checked items
  back on the next trip. Share `jot.v1` with agents to read or edit the note.
- [**Skylight Bridge**](platformd-rs/crates/apps/skylight-bridge/) syncs one
  shopping or to-do list with Jot in both directions. Grant agents scoped
  access to lists, events, chores, meals and photo uploads on one frame.
- [**Whiteboard**](platformd-rs/crates/apps/whiteboard/) supports multiple
  shared canvases in one grain, with pressure-sensitive ink, notes, shapes,
  touch navigation and image export. Its `whiteboard.v1` capability lets other
  grains list tabs, read a layout, add notes and subscribe to changes.
- **basic-chat** — pure `llm.chat.v1` consumer; HTTP UI; SQLite-durable
  history with auto-compaction; no egress, no LLM SDK. Doubles as the
  subagent body: it provides `subagent.v1` (`run(task)` over capnp), so
  a spawned copy is an assignable worker with a browsable transcript.
- **llm-openai-provider** / **llm-anthropic-provider** /
  **llm-openrouter-provider** — hold the API key (entered via the
  grain's own web UI; it lives only in the grain's private state, never
  seeded from the platform environment), have egress, make the outbound
  call. The trust terminus: key + egress live here and nowhere else.
  The OpenRouter grain opens many vendors' models behind one key.
- **llm-enforcer** — no secret, no egress; *provides and consumes*
  `llm.chat.v1`; tracks tokens / enforces a token budget (a hard
  ceiling, read per-instance from `init.dat` or `DARUDE_BUDGET_TOKENS`).
  A transparent proxy the chat can't tell from a raw provider — which
  is what lets a parent chat spawn a *fresh* enforcer per subagent so a
  runaway child is capped at its own allowance (`docs/subagents.md`).
  **Not in the agent package's default wiring**: the ledger is
  in-memory (resets on restart/hibernation), so until that design
  settles it ships only as a standalone building-block package —
  powerbox one between any chat and its llm to use it; the
  subagent-budget e2e fixture keeps the per-child mechanism covered.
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
- **home-assistant** — bridge to a *remote* Home Assistant instance
  (the user's existing HA-OS box; HA itself can't usefully run in a
  grain — its job is ambient LAN authority the sandbox exists to deny).
  The provider pattern pointed at the user's house: base URL +
  long-lived access token entered via the grain's web UI, held in
  private state, every call an audited egress hop. `homeassistant.v1`
  gives agents states/areas reads (with context-lean options —
  attribute-omitting surveys, template render for HA-side
  aggregation), per-service signatures for correct payloads, history
  for diagnostics, durable state-change watches (cursor-polled from
  `/api/states`), and — behind `write` — `callService` plus
  `writeConfig`/`deleteConfig`, so an agent can author its own HA
  automations/scripts/scenes (HA's config REST API), not just drive
  devices. A LAN instance needs a **LAN egress capability**
  (`docs/egress-caps.md`): manifests can never open private ranges —
  installing an app must not open the LAN — so an admin mints a
  `reach: lan` root and attenuates a cap scoped to the one IP literal,
  resolved live per connection (severing cuts the next connection), with
  loopback/metadata and private *resolutions* (the rebinding vector)
  still refused. Existing `private_egress` grants are carried over
  automatically at each grain's next launch.
- **github-repo** — bridge to *one* repository on github.com, the
  grain-per-repo attenuation applied to a hosted forge. The
  home-assistant trust posture (owner/repo + a fine-grained PAT scoped
  to that repo, entered via the grain's web UI, held in private state;
  egress pinned to `api.github.com` + `github.com`) serving the *same*
  `forgejo.v1` cap as the local Forgejo grain — so a private GitHub
  repo binds anywhere a forgejo grain does, including the workspace's
  `repos` slot (clone/push through the cap, no token in the
  container). Single-account posture: unlike forgejo's per-accessor
  users, everything attributes to the token's account; rights still
  gate read vs write at the bridge. Change watches ride
  ETag-revalidated Events API polling (a quiet repo costs no rate
  limit), with GitHub event names in `opType`.
- **rms** ("Music Server") — bridge to a *remote*
  [RMS](https://github.com/rustydc/rms) (Rusty Music Server): the
  whole-house audio the user already runs. The home-assistant shape
  again — the server stays next to the library and the players it finds
  on the LAN, the grain holds the server URL + optional HTTP credentials
  in private state, and all traffic to the server's native JSON API
  rides the audited egress proxy. `rms.v1` is built for an agent picking
  music: `read` lists players and what they play, and queries the
  library by tempo, musical key (Camelot), genre, year, rating and
  listening history, with similar-song lookup (the server's audio
  analysis) to grow a playlist around picks, and each track's analysis
  itself (bliss features and nearest tracks, tempo/key/energy per bar,
  Chromaprint duplicates, EffNet styles and moods) with the library's
  analysis progress; `write` plays a
  hand-picked track list, runs the server's mixes, controls playback and
  the queue, saves playlists, and uploads music files (a `Blob`) into the
  library when the server allows file changes; an owner-only raw-command escape hatch
  covers the rest. A separate `announce` right plays a clip (a `Blob`: a
  doorbell, a spoken message) on a player and then carries on where it
  was — so a doorbell automation can make itself heard without being
  able to change the music. Durable watches fire on track/mode/volume/power/
  queue/sync changes within about a second (the server's event stream
  triggers a fingerprint check, with a 60 s poll as the backstop;
  playback position never fires). A LAN server needs a `reach: lan`
  egress cap scoped to its IP, like a LAN Home Assistant.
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
- **silverbullet** — markdown personal knowledge base (a space = a
  folder of plain markdown files), upstream binary unpatched: it's
  single-user per space, which is exactly the per-user grain model.
  `silverbullet.v1` gives agents a page read/write notebook surface
  with tag/frontmatter/regex queries and durable change watches; a
  `read` grant is read-only at the cap.
- **photoprism** — self-hosted photo library (SQLite index, bundled CPU
  tensorflow; upstream's prebuilt package, unpatched — the shell's
  grain boundary is the auth model). `photoprism.v1` lets agents
  search, fetch, upload, and curate albums through the broker.
- **miniflux** — self-hosted RSS reader; the catalog's **egress demo**.
  Its Go feed fetcher honors the injected `HTTPS_PROXY`, so every feed
  poll, discovery, and favicon fetch rides the per-grain forward proxy
  (host allowlist, SSRF block, `net.egress` audit) — `egress: true` is
  the whole wiring. Bundles its own Postgres inside the grain.
- **mealie** — recipe manager + shared grocery list, one Mealie
  household per grain (upstream OCI image, unpatched, behind a small
  `mealie-bridge`). Sharing the grain is the household ACL; `mealie.v1`
  lets a bound agent read recipes and edit the shopping list, so "add
  milk" from chat lands on the same list everyone else sees
  (`apps/mealie/README.md`).
- **outline** — team wiki, one multi-user workspace per grain, with
  bundled PostgreSQL (the miniflux pattern) and an `outline.v1` surface.
  **Spike status**: the bridge compiles and the datastore/auth design is
  settled, but the heavy upstream build has not been run end to end
  (`apps/outline/README.md`).

Workspace grains (`apps/`, single `runtime: image` grains that run under
the gVisor tier and receive their authority as bound caps):

- **workspace** — a stock devcontainer image (ttyd terminal + a git
  connection baked in). Bind any number of `forgejo.v1` caps to its
  `repos` slot (read → clone, write → push); the `workspace-init`
  entrypoint serves them as credential-free localhost git remotes,
  pre-clones each into `~/repos/<name>`, and persists `$HOME` across
  hibernation — the cap is the only git authority, no tokens in the
  container.

- **remote-host** — the same `workspace.v1` surface, but backed by SSH
  to a machine darude doesn't run (a home server, a router, a VPS)
  instead of a local devcontainer. The credential is an ed25519 keypair
  minted *inside* the grain — its private half never leaves, enrollment
  hands out only the public key — and every byte rides the per-grain
  egress proxy's CONNECT tunnel (SSH on `:22` is protocol-blind to the
  proxy, so no new egress machinery). "SSH access as a capability":
  delegation is a severable, audited broker grant instead of a copied
  key, and an agent can be handed an `observe`-only cap to read files and
  page logs on the host without command execution
  ([`docs/remote-host.md`](docs/remote-host.md)).

- **egress-tailscale** — an egress *provider* grain that joins your own
  Tailscale/Headscale tailnet, so you can route another grain's egress
  onto it and reach your tailnet peers (a home NAS, a box behind NAT) with
  no port-forward and no platform admin — your key, your tailnet. Pure
  Rust (tailscale-rs in a userspace netstack, no tun), via a small
  vendored fork that tunnels tailscale's own control + DERP through the
  grain's CONNECT proxy — the only route a sandboxed grain has out.
  **Opt-in and clearly labeled: tailscale-rs's crypto is unaudited**, so
  it's for convenience against your own tailnet, not sensitive traffic
  ([`docs/tailnet-egress.md`](docs/tailnet-egress.md)).

Storage follows the same recipe as egress: a **platform volume** is a
broker object whose owner cap is chained under the user's root, served
as `fs.v1` by the platform, shareable to a grain or an agent, and bound
into a sandbox as a `mount:` slot with ro/rw taken from the grant's
rights. A slot bound to *another grain's* `fs.v1` is served through a
host-side FUSE bridge instead, so a grain can be a filesystem provider
the way one can be an egress provider
([`docs/fs-caps.md`](docs/fs-caps.md); shell UI and quota enforcement
are still REST-only / reporting-only).

## Multi-user model (Sandstorm-style)

- **The shell owns all auth.** Apps have no login pages and see no
  passwords. The shell session cookie never reaches a grain.
- **Grains are per-user.** Users land on an empty **shelf** — their
  home, projected live from the capability lattice (grains they hold
  caps over + factories the launch policy grants them) — and
  instantiate apps from the catalog's factories (`docs/shelf.md`);
  providers/enforcers are platform-shared. A grain can hold its
  owner's shelf as an ordinary cap (`requires: home: shelf.v1`) and
  walk or spawn from it — agent-instantiates-an-app is one method call.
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
    the request. Users manage their avatar from the shell; an agent's is
    set by its owner from **Agents** (agents can never log in), and
    flows through the same paths — the family agent gets a face on the
    board like everyone else. Storage is in the control plane, never an
    external URL (which would leak the viewer's IP and the grain's
    existence to a third party).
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
  it from **Access → Permissions** and the next request fails — the
  same broker machinery as app-to-app caps.
- **Asking is a capability, too** (`docs/powerbox.md`). A grain that
  wasn't wired with some interface can *request* it
  (`powerbox_request.v1`): it names an interface, never a source, and
  its owner approves in the shell. Approval runs the ordinary powerbox
  offer — a broker grant chained under the approver's own access,
  caretaker-wrapped, replayed on restart — so consent is asynchronous
  and the granted cap is as severable as any share. The launch dialog
  is the same idea before boot: pick a grain for each unbound slot.
- **Agent service accounts.** An agent is a principal in the same users
  table (`kind: agent`), shareable by handle through the *same* share
  endpoint as a human. The structural difference is the rooting rule:
  a human's root cap is parentless; an agent's root cap is parented to
  its owning user's root. Only humans are roots of authority — an
  agent's entire authority is, by construction, a visible, severable
  subtree of its owner's. Agents have no credentials and can never log
  in. In **Agents**, create an identity, bind a chat or automation,
  choose its tools and review recent calls. Owners can revoke their
  agent's direct grain shares. A chat's instructions and pinned notes
  stay with the grain when unbound. See the [shell guide](platformd-rs/crates/platformd-http/src/shell/README.md#working-with-agents).
- **Embodiment.** Binding a grain to an agent ("acts as" — itself a
  severable cap under the agent's root) is what makes share-to-agent
  *do* something: every cap shared with the agent is delivered to its
  bound grains through the powerbox machinery, chained under the
  agent's share (sever the share, the delivery dies) and attributed to
  the agent's handle — actor and authority are finally distinct in the
  audit trail. Unbinding sweeps everything delivered through the
  binding; the grain keeps only its own bindings. The grain also
  *knows* its persona: the proxy injects `X-Darude-Acts-As` /
  `X-Darude-Acts-As-Name` (re-resolved per request from the live
  acts-as cap, so unbind drops it immediately) — presentation only,
  which is how an embodied chat's assistant bubbles wear the agent's
  name and avatar; authority still rides the capability layer.
- **Sharing by URL.** Treat `/shared/<token>` as a credential. GET previews
  the invitation or sends the visitor to sign in. POST accepts it and
  redirects to the grain. Senders can independently allow guests and
  account creation. Each new recipient gets a child capability and uses
  one place. Expiry and use limits leave existing grants intact. Revoking
  the link also revokes the access it granted.
- **Notifications.** Register each device once from the Darude account
  menu and choose individual grains under **Notifications**. Owners,
  collaborators and guests each control their own alerts. A grain with
  [user-notify.v1](platformd-rs/schemas/user-notify-v1.capnp) can target
  a user or reach all subscribers. Darude rechecks consent and access
  before delivery. [Device setup and guest sessions](platformd-rs/crates/platformd-http/src/shell/README.md#notifications).
- **Delegation tags.** A grant carries an optional `display_tag`
  ("agent", "automation"); the audit log shows it inline, and tagged
  children are severable independently of the parent.
- **Powerbox introduction.** A grain can receive a capability from
  another grain through a matching slot or discover it through
  `Self.held()`. A caretaker wraps the capability for auditing,
  revocation and persistence.

## Quickstart

Requires a recent Rust toolchain, `runsc` (or `crun`), and
`skopeo`/`umoci` for image packing (Linux only). On
Ubuntu, `scripts/setup-ubuntu.sh` installs the prerequisites.

```sh
# Build the workspace (cargo; `npm run build` also packs the grain images).
cargo build --release --manifest-path platformd-rs/Cargo.toml
#   or: npm run build

# Unit + integration tests, then the end-to-end scenarios (MVP chain,
# multi-user share, delegation tags, share links, wave, and the gVisor +
# crun image-isolation tiers; each self-skips if its runtime is absent).
cargo test --manifest-path platformd-rs/Cargo.toml
npm run e2e

# Run platformd. Binds 127.0.0.1:7777 by default. First boot has no
# admin and prints a one-time setup URL on stdout — visit it to create
# the first user; after that, sessions are cookies.
./platformd-rs/target/release/platformd
#   → platformd: no admin yet. Visit: http://127.0.0.1:7777/setup?token=...
#   → http://127.0.0.1:7777/login    (subsequent logins)
#   → http://127.0.0.1:7777/shell/   (the shell, after login)
```

Open **App library** to launch an app. Each launch creates a grain with
its own state. **My grains** shows your workspace. Use the ••• button
on a grain to share, manage or back it up. **Access** collects requests
for services and network connections. **Activity** shows the audit log.
See the [shell guide](platformd-rs/crates/platformd-http/src/shell/README.md)
for keyboard shortcuts and page paths.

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

The dev setup creates **Agent Chat** and wires its providers and tools.
Open it from **My grains** or press **Ctrl+K** (⌘K on macOS) to find
it. Use **Access → Connect grains** for additional connections.

### Configuration

All optional; sensible defaults shown.

| Env var | Default | Meaning |
| --- | --- | --- |
| `DARUDE_DATA_DIR` | `./data` | SQLite control plane + per-grain state |
| `DARUDE_PORT` | `7777` | HTTP listen port |
| `DARUDE_BIND_HOST` | `127.0.0.1` | Listen address |
| `DARUDE_SHELL_HOST` | `localhost:<port>` | Public host for cookies/links |
| `DARUDE_PUBLIC_SCHEME` | `http` | `https` behind a TLS terminator |
| `DARUDE_WORKSPACE` | cwd | Repo root used to resolve app dirs + binaries |
| `DARUDE_HIBERNATE_IDLE_SECS` | `3600` | Default idle threshold before a grain hibernates (manifest `hibernate.idle_secs` overrides; `0` in either place means never) |
| `DARUDE_GRAIN_CPUS` | `2` | CPU cap per grain (fractional allowed; `0` = unlimited), alongside the built-in 2 GiB memory / 2048 pid caps. Binds only where cgroup v2 is delegated (see `DARUDE_RUNSC_IGNORE_CGROUPS`) |
| `DARUDE_RUNSC_IGNORE_CGROUPS` | auto | Unset: probe for a writable delegated cgroup-v2 subtree and enforce grain limits under it, else run limit-less **with a warning at boot and per launch**. `1` acknowledges limit-less; `0` refuses to launch without enforcement |
| `DARUDE_EGRESS_CONNECT_SECS` | `10` | Upper bound on one upstream TCP dial from a grain's egress proxy |
| `DARUDE_EGRESS_IDLE_SECS` | `1800` | A grain's proxied tunnel with no bytes either way for this long is closed (`0` = never) |
| `DARUDE_EGRESS_MAX_CONNS` | `256` | Concurrent connections one grain may hold through its egress proxy; extra ones get a `503` |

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
**network-isolation** boundary. Isolation is **two-tier**: the
**host-kernel tier** (namespaces + seccomp, shared host kernel, run via
`crun`) for cooperative first-party
code, and **gVisor/runsc** (an intercepting userspace kernel) as the
**fail-safe default** for untrusted grains — the admin grants a package
the privileged host-kernel tier per content digest, never the reverse,
and nothing an app author writes can pick its own tier (see
[`docs/isolation-tiers.md`](docs/isolation-tiers.md)). The gVisor tier is
the shipped default; setting `DARUDE_DEFAULT_ISOLATION=bwrap` opts the
platform back into the host kernel (crun) for every grain — the value name
is legacy, the bwrap launcher itself is gone. It's the dev fast path and the
escape hatch for hosts where runsc can't run. Even
gVisor is *not* VM-grade isolation, and:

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
  host but never plaintext prompts or keys. Residual: host-level
  allowlisting only (no per-path/content DLP).
- **Secrets are plaintext at rest** in the grain that holds them. An API
  key lives only in its provider grain's private state dir (a plaintext
  `openai_key` file), bind-mounted into that grain's sandbox and reachable
  by nothing else — not the chat grain, not the enforcer, not the control
  plane (the `secrets` table is gone; keys are never seeded from the
  platform environment). What's deferred is *encryption* of that state:
  at-rest sealing (TPM/KMS or an operator passphrase) is not yet wired, so
  the protection today is sandbox mount isolation, not crypto. The threat
  this leaves open is a stolen disk / leaked backup, not a live grain.
- **Linux only.** crun and gVisor/runsc are the sandboxes; macOS
  needs a Linux VM.
- **Single node.** Cross-node capability handoff is deferred;
  single-node delegation and attenuated subagents are core.

See `docs/plan.md` for the full deferred-work list and threat model.

## Documentation

Everything under `docs/` is either a description of shipped behavior or
a design proposal; each proposal says so in its first line.

**Shipped — how the platform works**

- [`plan.md`](docs/plan.md) — the engineering plan: thesis, authority
  model, threat model, deferred list.
- [`cap-lifecycle.md`](docs/cap-lifecycle.md) — life of a capability:
  mint → delivery → caretaker → replay → sever.
- [`membrane-completion.md`](docs/membrane-completion.md) — every wire
  cap is a durable row; sever-time subtree expansion; restore-and-retry.
- [`grain-abi-v2.md`](docs/grain-abi-v2.md) — the grain contract: two
  subjects, one delivery, five interfaces.
- [`grain-authoring.md`](docs/grain-authoring.md) — authoring a grain:
  the contract, the traps, the ship checklist.
- [`grain-templates.md`](docs/grain-templates.md) — state templates:
  skip first-boot init by cloning a sealed state dir.
- [`isolation-tiers.md`](docs/isolation-tiers.md) — gVisor by default,
  host kernel by admin grant.
- [`tool-calling-conventions.md`](docs/tool-calling-conventions.md) —
  one cap, lowered to every surface (LLM tools, Python, console).
- [`agent-call-flow.md`](docs/agent-call-flow.md) — an agent → rustpad
  call, end to end.
- [`agent-tool-stability.md`](docs/agent-tool-stability.md) — keeping
  the agent's prompt prefix byte-stable for caching.
- [`user-keys.md`](docs/user-keys.md) — user-supplied LLM keys as
  grain-owned config.

**Shipped — capabilities and sharing**

- [`shelf.md`](docs/shelf.md) — the user's home as a projection of the
  lattice; factories; spawn-through-a-cap.
- [`shelves.md`](docs/shelves.md) — named, shareable collections of grains.
- [Darude on Android](android/README.md) — install grains, sync home-screen widgets and receive incoming calls.
- [`spawn-policy.md`](docs/spawn-policy.md) — the owner's catalog,
  derived live.
- [`subagents.md`](docs/subagents.md) — attenuated subagents: spawn-time
  birth authority, budgets, long-lived children.
- [`powerbox.md`](docs/powerbox.md) — asking for a capability.
- [`audit.md`](docs/audit.md) — observation as a capability: authority-
  scoped audit reads, `observer.v1` fire / capture / gate.
- [`egress-caps.md`](docs/egress-caps.md),
  [`egress-ledger.md`](docs/egress-ledger.md),
  [`egress-providers.md`](docs/egress-providers.md),
  [`private-egress.md`](docs/private-egress.md),
  [`tailnet-egress.md`](docs/tailnet-egress.md) — egress as a held
  capability: the ledger, LAN caps, provider grains, tailnets.
- [`fs-caps.md`](docs/fs-caps.md) — filesystem capabilities: `fs.v1`,
  platform volumes, the FUSE mount plane.
- [`remote-host.md`](docs/remote-host.md) — a workspace-shaped grain
  over SSH; SSH access as a capability.
- [`self-discovery.md`](docs/self-discovery.md) — `self.v1`: a grain's
  view of its own authority (held caps, slots, sever, observe,
  announce); the handshake and replay paths unified behind it.
- [`capscript.md`](docs/capscript.md) — the script grain: persistent
  user-editable Python whose namespace is the stash, deployed
  functions served as synthesized interfaces, and scripted delegation
  (closure caps, durable across restarts).

**Shipped — specific apps**

- [`grist-tool-surface.md`](docs/grist-tool-surface.md) — Grist as a
  tool surface: capability-mediated formulas and automations.
- [`ha-dashboards.md`](docs/ha-dashboards.md) — agent-editable Home
  Assistant dashboards over WebSocket.
- [`demo-video.md`](docs/demo-video.md) — the "Mine, Ours, Everyone's"
  demo script.

**Design proposal — not implemented**

- [`multi-node.md`](docs/multi-node.md) — a distributed membrane over a
  trusted platformd mesh.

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
   │  · spawns grains: runsc / crun (UDS per    │   │  egress:false│
   │    instance), bootstrap handshake          │   └──────┬───────┘
   │  · caretaker per cap — logs, severable,    │          │ llm.chat.v1
   │    transitive sever down the parent chain  │          ▼
   │  · readiness gating, hibernation,          │   ┌──────────────┐
   │    scheduled triggers                      │   │  llm-router  │  egress:false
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
    sandbox/       OCI bundle spec builder (both launchers consume it) + isolation-tier resolver
    wire/          capnp schemas → generated code + the schema registry
    runtime/       sessions, OpaqueCap introspection, tool-schema lowering
    agent-core/    provider-agnostic agent loop (OpenAI + Anthropic)
    apps/          first-party grains (agent, providers, enforcer, tools,
                   the *-bridge fronts, workspace-init / forgejo-git-shim, …)
    egress-bridge/ static helper bridging the per-grain forward-proxy UDS
  schemas/         *.capnp interface + platform-primitive definitions
  vendor/capnp-rpc forked capnp-rpc-rust with a runtime SchemaLoader
apps/              bridged third-party apps + the workspace grain (wave,
                   rustpad, hedgedoc, grist, forgejo, nodered, workspace, …)
deploy/            EC2 + Docker Compose + Caddy/nginx wildcard-TLS recipe
docs/              design notes and proposals — indexed under
                   "Documentation" above
scripts/           e2e-*.sh end-to-end scenarios, setup-ubuntu.sh
```
