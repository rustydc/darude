# Rust rewrite — slice plan

Targeting parity with the existing TypeScript platformd. End state: this
crate replaces `packages/platformd/`, all apps under `apps/` speak
capnp-rpc-ts to it, and the full e2e suite in `scripts/` passes
unchanged.

## Constraints

- Same semantics as today's platformd (cap broker shape, share-link
  model, tagged delegation, subdomain routing, anonymous/signup links).
- Same SQLite schema where reasonable — we'll reuse `packages/platformd/
  src/migrations/` verbatim, just compiled into this binary.
- One coexistence period: both implementations live in-tree until Rust
  is at parity. Delete TS platformd after the e2e suite is green here.

## Crates

- `wire` — generated capnp types (build script invokes capnpc).
- `broker` — cap broker port. Sync, SQLite-backed.
- `sandbox` — bwrap argv builder. Lifted line-for-line from the TS.
- `platformd` — the binary. HTTP, RPC, supervisor, shell, all the
  routing. Calls into broker + sandbox.

## Slices, in build order

1. **Scaffold** — workspace builds, `wire` codegen runs, capnp types
   reachable from `platformd` binary. Capnp schemas for the four
   interfaces we know we need (bootstrap, llm-chat-v1, introspectable,
   shelf). One trivial unit test in `sandbox`. **(this commit)**

2. **SQLite + migrations** — port `packages/platformd/src/migrations/`
   into `platformd/migrations/`, embed via `include_str!`. Migration
   runner on startup. `users`, `sessions`, `capabilities`, `secrets`
   tables, etc. Schema-only — no business logic yet.

3. **Cap broker** — port `broker.ts` row-for-row. Same column names,
   same parent_id chain, same subtree-revoke. Drop-in for the TS broker
   with a behavior-equivalent rust API. Unit tests cribbed from the TS
   side.

4. **HTTP shell + auth + sessions** — port the shell HTML + login /
   signup / logout routes from `server.ts` and `users.ts`. SQLite-
   backed session cookies. No grain hosting yet, just enough to log a
   user in.

5. **Bootstrap RPC over capnp-rpc** — open `cap.sock`, accept connections,
   speak capnp-rpc, dispatch the `BootstrapApi.handshake` exchange.
   Wire the broker against this so caps minted at install time get
   surfaced to apps in their `requires`. **First app contact.**

6. **Supervisor + install** — port `supervisor.ts` + `install.ts`. App
   manifest parsing (`darude.app.yaml`), bwrap spawn, lifecycle. At
   the end of this slice we can install an app from a workspace
   directory and start it.

7. **Subdomain HTTP routing** — port the per-grain HTTP proxy that
   forwards `wave-abc123.localhost` → that instance's `http.sock`.
   The grain's identity headers (`X-Darude-User`, `X-Darude-Share-Tag`)
   get injected here. **Now apps can serve HTML.**

8. **First e2e green** — port the TS apps (basic-chat, llm-openai-
   provider, llm-enforcer) to capnp-rpc-ts in `packages/runtime/`.
   Get `scripts/e2e-mvp.sh` passing against the Rust binary.

9. **Multi-user + share-links** — port `share-links.ts` and the
   tagged-delegation paths in `broker.ts`. Get `e2e-multiuser.sh`,
   `e2e-tags.sh`, `e2e-share-link.sh`, `e2e-share-link-open.sh`
   passing.

10. **Java apps** — port the HTTP-only path that handles
    `apps/collab-notes/` and `apps/wave/`. No protocol change needed
    on the Java side; we just need the supervisor + proxy to handle
    apps that don't speak capnp at all. Get `e2e-wave.sh` and
    `e2e-apache-wave.sh` passing.

11. **Tear down TS platformd** — delete `packages/platformd/`. The
    repo now has one platformd, in Rust.

## Beyond parity (post-rewrite, not gated on the e2e suite)

These are the things the rewrite is *for*. Tracked here so they don't
get forgotten when we're heads-down on parity work.

- **Shelf / Factory primitives.** Replace today's "auto-provisioned
  basic-chat at signup" with the shelf-grain model. User signup mints
  one shelf grain; an installed factory exists per app; the default
  catalog is a shelf owned by the platform pseudo-user, granted to
  every signup. (Designed; not built.)
- **SchemaRegistry.** Serve capnp schema bytes by interface ID, plus
  a tool-use-JSON projection. This is the bridge to agent tool-use.
- **User-installable packages.** Content-addressed package store
  (sha256 → unpacked dir under `data/packages/`). Upload UI lives in
  the shelf app, not platformd.
- **User-supplied LLM provider.** `llm-openai-provider` stops being a
  platform-seeded singleton and becomes a normal installable factory
  whose first-run takes the user's OpenAI key as `initialConfig`.
