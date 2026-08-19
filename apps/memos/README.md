# Memos grain

[Memos](https://github.com/usememos/memos) packaged as a darude grain.

## What it is

Memos is an open-source, self-hosted markdown notes / micro-blog
service — quick capture, tags, visibility levels (private /
protected / public). This grain runs an upstream `memos` binary
built with two small darude patches (trust-header auth, avatar
URLs — see `patches/`) alongside a Rust bridge (`memos-bridge`)
that exposes a
`memos.v1` capnp interface for other grains (and the agent) to
talk to.

## Architecture

```
   browser ──http──> http.sock ──socat──> memos:5230
                                              │
   agent / other grain ──capnp──> platformd ──platform.sock──> memos-bridge
                                                      │ (REST/HTTP)
                                                      └──> memos:5230
```

* **memos** — upstream Go binary, listens on `127.0.0.1:5230`.
* **socat** — bridges the UDS `http.sock` the platform proxies to
  memos' TCP port. Same trick `wave` uses.
* **memos-bridge** — capnp ↔ REST. Registers `memos.v1` over the grain's `platform.sock`
  (dial-out; registration = readiness). Per-session it looks up (or auto-provisions) a
  memos user matching the principal, mints an access token, and
  attaches the bearer to every outbound REST call. So memos sees
  the right `creator` on writes and the right visibility scope on
  reads.

## Multi-user model

This is a **shared** grain — one memos database hosts every
principal that touches it. Sharing comes from memos' built-in
visibility:

* `PRIVATE` — only the creator can read.
* `PROTECTED` — visible to all signed-in users (in this grain,
  every darude principal that's ever touched it).
* `PUBLIC` — same as protected for now (memos exposes a public
  page; we don't surface that route through darude yet).

`memos.v1` calls scope reads to "memos I created" by default; pass
`includeOthers: true` on `list()` to see the shared pool.

## Authentication

There is no admin token and no sign-in dance: the packaged memos
binary is patched to trust the `X-Darude-Username` header (host-user
mode), auto-provisioning a matching memos user on first touch. The
bridge stamps that header from the capnp session's principal on every
REST call, so attribution is faithful per-principal.

## Setup

```sh
# fetch the upstream memos binary
./fetch.sh

# build the bridge
cd ../../platformd-rs && cargo build --release -p darude-memos-bridge

# install in your darude (from the shell or CLI):
darude install ./apps/memos
```

## Schema

See `platformd-rs/schemas/memos-v1.capnp`. Methods:

* `list(req)` — paged list of memos visible to the principal.
* `get(id)` — single memo by id.
* `tagList()` — distinct tags across visible memos.
* `create(req)` — create a memo as the principal.
* `update(req)` — update (with `updateMask`) memos the principal owns.
* `delete(id)` — delete a memo the principal owns.
* `subscribe(subscriber)` — live change events. **Not implemented**
  (memos has no native push); use the durable pair below instead.
* `changesSince(req)` — idempotent drain: memo events after a cursor
  (create/update millis), oldest-first.
* `watch(req)` — durable change notification
  (`docs/durable-held-caps.md`): pass a persistable Trigger; the bridge
  `save()`s it and fires it (with a cursor) on each coalesced change,
  waking a hibernated Sink per its wakeup policy. `Watch.stop()` ends it.
