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
   shelf). One trivial unit test in `sandbox`. ✅

2. **SQLite + migrations** — port `packages/platformd/src/migrations/`
   into the broker crate, embed via `include_str!`. Migration runner
   on startup. ✅

3. **Cap broker** — durable side of `broker.ts`, row-for-row. Same
   schema, same parent_id chain, same subtree-revoke, same tagged-
   child dedupe. 8 broker unit tests. ✅

4. **HTTP shell + auth + sessions** — port `auth.ts` + `users.ts` +
   the shell-side routes in `server.ts`. axum router, scrypt-
   compatible password hashing, cookie sessions, setup-token flow.
   12 platformd tests. ✅

5. **Bootstrap RPC over capnp-rpc** — `cap.sock` listener, capnp-rpc
   session per accepted connection, BootstrapApi.handshake server
   impl, ProvidersRegistry, first concrete caretaker
   (LlmChatV1Caretaker). 2 e2e-ish RPC tests including a real
   provider→consumer cap relay. ✅

6. **Supervisor + install** — bwrap spawn, manifest parsing,
   topological-order start, lifecycle reaping, readiness signaling.
   ✅ (no end-to-end test yet; needs a real app on disk)

7. **Subdomain HTTP routing primitives** — Host parsing + grain
   dispatch + UDS proxy with scrubbed-and-injected identity headers.
   ✅ (module-level; top-level Host-based router wire-up deferred
   to the main-glue task; see "Open work" below)

8. **First e2e green** — apps rewritten in Rust (not capnp-rpc-ts —
   simpler path with no TS-ecosystem risk). New darude-runtime crate
   for client-side bootstrap. New scripts/e2e-mvp-rs.sh drives the
   same MVP success criterion as the TS script, against the Rust
   platformd. ✅ **All assertions pass.**

9. **Multi-user + share-links** — durable substrate (`share_links.rs`)
   + HTTP-route hookup (/_handoff dance, /api/instances/:id/share +
   share-link, /shared/:token, /signup-via-token, anonymous user
   creation). ✅ — three Rust e2e scripts green (multi-user, URL
   share-link, anonymous+signup share-link).

10. **Java apps** — POST /api/apps endpoint lets admin install
    apps from a workspace dir (mirrors server.ts:/api/apps). The
    supervisor already handles command-type runtimes from slice 6,
    and http.sock readiness from slice 7. ✅ — collab-notes runs
    end-to-end against the Rust binary; `e2e-wave-rs.sh` green.

11. **Tear down TS platformd** — `packages/platformd/`,
    `packages/runtime/`, the three replaced TS apps, and the old TS
    e2e scripts deleted. `deploy/Dockerfile` builds the Rust binary
    only. ✅ — repo is single-implementation; `pnpm e2e` runs the
    Rust scripts against `platformd-rs/target/release/platformd`.

## Status — full e2e parity reached

All six TS e2e scripts now have a Rust-binary counterpart that
passes against `platformd-rs/target/release/platformd`:

| script                          | assertions |
|---------------------------------|:----------:|
| `e2e-mvp-rs.sh`                 |     6      |
| `e2e-multiuser-rs.sh`           |    13      |
| `e2e-share-link-rs.sh`          |     9      |
| `e2e-share-link-open-rs.sh`     |    12      |
| `e2e-tags-rs.sh`                |     8      |
| `e2e-wave-rs.sh`                |     5      |
| **total**                       |  **53**    |

Plus ~36 unit/integration tests in the workspace (broker,
sandbox, http, share_links, handoff, rpc, the three_hop apps
integration). Run `bash scripts/e2e-mvp-rs.sh` etc. or `cargo test
--workspace`.

## Open work (historical — kept for reference)

1. **Main glue.** Wire the supervisor + the Host-aware top-level
   HTTP dispatcher into `main.rs`. The tension to resolve is
   `Supervisor` holding `Rc<Broker>` (`!Send`, capnp-rpc requires
   LocalSet) while `axum::Router` wants `Send+Sync` state. Two
   reasonable shapes:
   - Run hyper directly on the LocalSet (bypass axum's spawn) and
     drop axum's multi-thread assumption. Cleanest, single runtime.
   - Keep axum, push !Send work behind a mpsc to a LocalSet actor.
     More moving parts.
   Either way it's a day of plumbing.

2. **TS apps on capnp-rpc-ts (slice 8).** The biggest single open
   item. Cap'n Web's app DX ("just export a class") doesn't carry
   over to capnp-rpc-ts (`capnp-es` is the closest fit today;
   `capnp-ts` is older). Realistic shape:
   - Author a new `packages/runtime` bootstrap helper that wraps
     capnp-rpc-ts the way the old one wrapped capnweb.
   - Generate TS types from `platformd-rs/schemas/*.capnp` via
     `capnp-es --out-dir`.
   - Port basic-chat → llm-enforcer → llm-openai-provider one at
     a time, smallest first. Each is a few hundred lines.
   This is 3–5 days of focused work, not a side quest.

3. **Caretaker coverage.** Slice 5 wires `llm.chat.v1` only. We
   need `stub.v1` (used by the membrane check) and the new
   `app.shelf.v1`/`app.factory.v1` interfaces from the schema port.
   Each is ~80 lines following the LlmChatV1Caretaker template.

4. **Wave / collab-notes (slice 10).** Once main glue is done,
   these should work without further code: the supervisor handles
   command-type runtimes, the http.sock readiness path is in
   place, and the grain proxy injects identity headers the same
   way the TS does.

5. **Tear-down (slice 11).** Trivial. `git rm -r
   packages/platformd/`. Update root scripts to point at the Rust
   binary. Update deploy/Dockerfile to build the Rust binary
   instead of the TS one.

Tests-per-slice as a rough quality signal:

| Slice | Tests | Status |
|-------|-------|--------|
|   1   |   4   | ✅ |
|   2   |   2   | ✅ |
|   3   |   8   | ✅ |
|   4   |  12   | ✅ |
|   5   |   2   | ✅ |
|   6   |   1   | ✅ structure-only |
|   7   |   1   | ✅ host-parsing only |
|   8   |   —   | **not started** |
|   9   |   3   | ✅ |
|  10   |   —   | gated on 8 |
|  11   |   —   | gated on 8 |

## Beyond parity (post-rewrite, not gated on the e2e suite)

These are the things the rewrite is *for*. Tracked here so they don't
get forgotten when we're heads-down on parity work.

- **Shelf / Factory primitives.** ✅ Built (docs/shelf.md), with a
  twist on the design: the shelf is a *projection* of the capability
  lattice (live caps + launchable packages), served platform-side
  behind the shelf.v1/factory.v1 capnp interfaces — no shelf grain
  process, no signup provisioning, no backfill. One spawn pipeline
  (`shelf::spawn_from_package`) behind both the HTTP launch door and
  factory.spawn. Deferred: configSchema-driven first-run forms,
  catalogs-as-shareable-shelves.
- **SchemaRegistry.** Serve capnp schema bytes by interface ID, plus
  a tool-use-JSON projection. This is the bridge to agent tool-use.
- **User-installable packages.** Content-addressed package store
  (sha256 → unpacked dir under `data/packages/`). Upload UI lives in
  the shelf app, not platformd.
- **User-supplied LLM provider.** `llm-openai-provider` stops being a
  platform-seeded singleton and becomes a normal installable factory
  whose first-run takes the user's OpenAI key as `initialConfig`.
