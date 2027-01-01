# Grist grain

[Grist](https://github.com/gristlabs/grist-core) packaged as a
**grain-per-doc**: each grain hosts one Grist server that opens on
one document. The cap is the access; sharing happens at the
darude layer and lowers into Grist's own user-action log via
forward-auth.

## Architecture

```
   browser ──http──> http.sock ──socat──> grist:8484
                                              ▲
                                              │ X-Darude-Username: <handle>
                                              │ (platformd's proxy injects on every UI request)
                                              │
   agent / other grain ──capnp──> platformd ──platform.sock──> grist-bridge
                                                      │  X-Darude-Username: <handle>
                                                      └──http──> grist:8484
```

* **grist** — upstream `grist-core` server, listens on
  `127.0.0.1:8484`. Single-org; opens on one document.
* **grist-bridge** — capnp ↔ REST. Registers `grist.v1` over the grain's `platform.sock`
  (dial-out; registration = readiness). Per session it freezes the principal handle
  and sets `X-Darude-Username` on every outbound REST call.
* **socat** — UDS↔TCP bridge for the HTTP UI route.

## Auth model (the whole point)

Grist runs with `GRIST_FORWARD_AUTH_HEADER=X-Darude-Username` —
the same header platformd's reverse proxy already stamps on every
UI request (alongside `X-Darude-User-Id`, `X-Darude-Display-Name`,
`X-Darude-Permissions`). No API keys, no cookies, no sign-in
flow. The two trust entry points are:

* The **bridge** (capnp side) — sets the header from the session
  principal. Same trust boundary as every other darude grain
  bridge.
* The **platformd proxy** (HTTP UI side) — already injects the
  header on every request, scrubbing any client-supplied
  `X-Darude-*` headers first. Nothing new to wire.

Grist auto-provisions users on first sight (it's what
forward-auth proxies like Authelia / oauth2-proxy expect), stamps
the user-action log with the real principal, and applies
access-rule formulas like `user.Email == "alice"` natively. No
side log, no token cache, no double bookkeeping.

The formula sandbox runs with `GRIST_SANDBOX_FLAVOR=unsandboxed`
— bwrap + the empty netns are the isolation layer. The grain has
no egress; formulas can't reach the network even if they tried.

## Grain-per-doc model

Each grain is one Grist doc. Why:

* Doc state lives in one `.grist` sqlite file inside the grain's
  state dir. Hibernation evicts the whole thing cleanly.
* Sharing is darude's: whoever the grain is shared with can use
  everything in it. No multi-tenancy bug surface in Grist.
* Access rules in the doc UI still work — they just refine
  within-grain visibility on top of the cap (e.g. row-level
  filters by `user.Email`).

Grist's own document list still works, and its owner can add more
documents there. They are shared together, as one grain, and
`grist.v1` only ever sees the first. Anything that needs its own
sharing belongs in its own grain.

### Who owns what inside Grist

start.sh sets everything up as `grist.grain`, a constant app-local
user. On each web request `patches/04-darude-org-role.patch` reads
the caller's grant from `X-Darude-Permissions` and settles their
role in the grain's one org, which the documents inherit:

| Grant | Org role |
|---|---|
| carries `owner` (the darude owner) | owner |
| carries `write` | editor |
| anything else | viewer |

The owner may pick a different role for someone in Grist and it is
kept, except that only the darude owner can be an org owner. The
workspace is also open to `everyone@` as an editor (see start.sh),
so the `viewer` role does not yet make a read-only grant read-only
in the web UI.

`test-access.py` checks all of this against a built grist-core.

The doc id is created on first launch by start.sh, stashed
under `/darude/state/.doc-id`, and threaded into the bridge via
`DARUDE_GRIST_DOC_ID`.

## Setup

```sh
# fetch + build grist-core (needs node 18+, yarn, python 3.11+ on the host)
./fetch.sh

# build the bridge
cd ../../platformd-rs && cargo build --release -p darude-grist-bridge

# install in your darude
darude install ./apps/grist
```

## `grist.v1` surface

The [bridge](../../platformd-rs/crates/apps/grist-bridge/grist-v1.capnp)
checks each connection's permissions before contacting Grist. Two grants for
the same user can have different rights. The bridge still forwards the user's
identity so Grist can apply document access rules.

| Right | Operations |
|---|---|
| `read` | List tables, inspect schema, read records, run SQL and subscribe to changes |
| `write` | Add, update and remove records |
| `schema` | Change tables and columns, including formulas that can call connected tools |
| `owner` | All of the above plus internal table operations, undo and unrecognized raw actions |

The first three rights are independent. These checks apply to `grist.v1`.
The web UI uses the org and workspace roles described above.

### Methods

* `listTables()` — visible (non-`_grist_*`) tables.
* `getTable(name)` — column schema + row count.
* `listRecords(req)` — paged record list with Grist filter / sort.
* `addRecords / updateRecords / removeRecords` — record CRUD.
* `sql(req)` — read-only SQL passthrough.
* `addColumn / modifyColumn / removeColumn` — schema mutation,
  including formula columns (the agent writes Python formulas
  like `$Foo + 1` or `Tasks.lookupOne(Owner=user)`).
* `applyActions(actions)` checks the entire batch before forwarding it.
  For example, combining `AddRecord` with `AddColumn` requires both
  `write` and `schema`. A rejected batch changes nothing.
* `watch(req)` — durable doc-changed notification
  (`docs/durable-held-caps.md`): pass a persistable Trigger; the
  bridge `save()`s it and fires it when the doc's `updatedAt`
  advances (Grist coalesces the metadata push ~60s), waking a
  hibernated Sink per its wakeup policy. The Sink re-reads via
  `sql`/`listTables`/`getTable`. `Watch.stop()` ends it.

Cell values cross the wire as JSON text — Grist's REST already
speaks JSON for fields and the agent on the other end parses it
without a type table on this side.

## What's not in v1

* **No `subscribe`.** Grist has a real WebSocket protocol for
  live updates, but it's not a thin SSE — fielding it is its
  own project. Agents that need diffs can poll for now.
* **No attachments.** They work fine via `applyActions` but the
  typed surface for upload/download is deferred.
* **No access-rule helpers.** Same — `applyActions` lets you
  push them; typed wrappers are TODO.
* **No multi-doc `grist.v1`.** The bridge is pinned to the first
  document; others are for the web UI only.
