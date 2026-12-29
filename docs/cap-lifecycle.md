# Life of a capability

Every piece of authority in Darude — a user owning a grain, a share, a
powerbox introduction, an agent's delegated repo access, a spawner's
right to instantiate a package — is the same object: a **capability**.
This doc walks one capability through its whole life: mint → grant row →
delivery → live caretaker → call → hibernation → replay → sever. The
pieces are documented separately in code comments (`rpc/offer.rs`,
`generic_caretaker.rs`, `session_pool.rs`, `broker/src/lib.rs`); this is
the connected walkthrough.

Paths below are relative to `platformd-rs/crates/`.

## The two lives of a cap

A capability exists in two forms, with different lifetimes:

- **The durable grant row** (`capabilities` table, `broker/src/lib.rs`).
  One row per grant: `subject_id` (who holds it), `object_id` (what it's
  over), `rights_json`, `parent_id` (its place in the delegation tree),
  plus bookkeeping (`logical`, `display_tag`, `offerer_username`,
  `offer_label`, `revoked_at`). This is the *authoritative record*. It
  survives restarts, hibernation, everything.

- **The live caretaker** (`platformd/src/rpc/generic_caretaker.rs`). A
  platform-owned forwarding `ClientHook` minted *from* a row when a
  session needs it. On every call it checks a severed flag, appends an
  audit row, re-wraps any caps crossing in either direction, and
  forwards. capnp-rpc references are **session-scoped** — they die when
  the grain restarts or hibernates — so caretakers are cheap, disposable
  projections of the durable row.

The invariant: **no grain ever holds a reference to a real resource that
isn't a caretaker minted from a row.** The row is what lets the platform
re-mint the same authority after a restart, and what makes revocation a
database operation instead of a distributed protocol.

```mermaid
stateDiagram-v2
    [*] --> Granted : mint (share / offer / wiring / spawn)
    Granted --> Live : session handshake mints caretaker
    Live --> Granted : grain hibernates / restarts<br/>(capnp ref dies, row survives)
    Live --> Live : calls forward + audit
    Granted --> Severed : sever (row or any ancestor)
    Live --> Severed : sever → next call fails
    Severed --> [*]
```

## Birth: every way a row gets minted

All mints go through `Broker::grant_capability`
(`broker/src/lib.rs`), so every one lands in the same tree. What differs
is the **parent** — and the parent is the security story, because sever
is transitive down `parent_id` chains.

| Mint path | Parent | Marks |
| --- | --- | --- |
| User root cap at signup (`users.rs::insert_root_cap`) | none — humans are the only parentless roots | `logical: user-root` |
| Agent root cap (`users.rs::create_service_account`) | **the owner's root cap** — an agent's whole authority is an interior subtree | `logical: user-root`, `display_tag: agent` |
| Owning a grain at launch | the launching user's root cap | `logical: owner` |
| Share by handle (`http.rs::route_share_instance`) | the **caller's own access cap** — re-sharing chains under the sharer | `offerer_username: caller` |
| Share `viaAgent` (same endpoint) | the **named agent's cap** on that instance; permissions must be a subset of that cap's rights | `offerer_username: agent` |
| Share link (`share_links.rs`) | creator's cap → the token cap; each redemption mints a **child of the token** | one sever kills one redeemer; severing the token kills all |
| Powerbox offer → `many:` slot (`rpc/offer.rs::offer_cap`) | the offering user's source-side cap | `logical: <slot>`, `display_tag: powerbox-slot:<source>` |
| Powerbox offer → accept channel | same | `display_tag: powerbox:<source>` |
| Agent share delivery (`http.rs::deliver_to_bound_grain`) | **the agent's share cap** — sever the share, the delivery dies | `offerer_username: agent handle` |
| Launch-time wiring (`from:` cluster wires, `offer_to:` auto-offers, `install.rs`) | platform-rooted | `display_tag: cluster-wire` / pinned offer |
| `spawn.v1` (`rpc/spawner.rs::do_spawn`) | **the spawner's authority cap** — severing the spawner cascades to everything it spawned | `display_tag: spawn:<pkg8>` |
| Membrane crossing, raw cap (a grain-local object passed through a caretaker call, `generic_caretaker.rs`) | the cap it crossed through; deduped by cap identity | re-wrapped child row |
| Membrane crossing, branded cap (an already-caretakered cap handed on to a third grain — docs/membrane-completion.md) | **the passed cap's own row**. Repeat passes to the same destination reuse the grant when the account, interface, rights and callback grant match. | `display_tag: membrane-pass` retains the effective session's rights and identity. Return-home and same-holder passes mint nothing. |

Two structural consequences worth stating plainly:

- **Only humans are roots.** Agents, their embodiments, their delegated
  shares, everything an agent's grains were handed — all interior nodes
  under some human's root. Suspending a user is one sever.
- **Delegation depth costs nothing.** A `viaAgent` share of a `viaAgent`
  share is just a deeper chain; sever anywhere, everything below dies.

## Rights: one grain-level vocabulary

Rights are a property of the **grain** — the unit of ownership and
sharing — not of an individual provided interface. A grain declares its
vocabulary once, as a grain-level `rights:` list in the manifest
(`manifest::grain_declared_roles`), and that same list is used
everywhere authority over the grain is expressed:

- the **share dialog** offers it (minus `owner`);
- it flows to **`ctx.rights`** at the capnp handshake;
- it flows to **`X-Darude-Permissions`** for HTTP grains;
- the **offer/slot path** attenuates against it.

So an HTTP-only grain (basic-chat: `rights: [edit, view]`) and a
cap grain (forgejo: `rights: [read, write]`) declare rights the same
way, and the vocabulary the dialog offers is exactly the one the grain
enforces — no separate UI "permissions" list, no view/edit-vs-read/write
mismatch.

`owner` is **not** a declared right — it's the ownership relation.
Ownership is a cap row with `logical: owner` (identity), and the owner
cap's rights are `grain_owner_roles` = the declared rights **plus** the
`owner` marker. So an owner acts with the grain's concrete, enforceable
rights (and apps that key an admin tier off the literal `owner`, like the
memos trust-header patch, still see it). No `owner`-token expansion
scattered across bridges.

A grant's `rights_json` is fixed when the row is minted:

- **Offers / shares** (`rpc/offer.rs`, `route_share_instance`):
  `rights: None` → the grain's full declared roles; `Some(picked)` →
  intersected with them (the UI can't smuggle an unknown right; an empty
  result is a legitimate read-nothing grant).
- **Slot binding coverage**: a `many:` requires slot's declared
  `rights:` are the **minimum a grant needs to bind** — the resolver
  skips grants missing a declared right rather than silently
  downgrading. Declare the minimum (the workspace's `repos` declares
  `[read]`); a wider grant's rights ride through untouched.
- **Agent share delivery**: the share's permissions ∩ the source grain's
  declared roles (one vocabulary, so this always lands cleanly — a
  `[read]` forgejo share delivers a `[read]` cap); `None` only for a
  grain that declares no rights (a pure provider, all-or-nothing cap).
- **`viaAgent` shares**: requested permissions must be a **subset of the
  delegating agent's cap rights** — delegation can only attenuate.

Enforcement is at the provider: the platform threads the **grant's**
rights into the provider-side session (see next section), and the
provider gates its own surface on them (the forgejo bridge's
`deny_if_readonly`, the workspace's `control` gate).

> One hard-won rule (fixed 2026-07): the requires resolver dials the
> provider under the **grant row's** rights, never the consumer
> session's. Anything else silently un-attenuates a delegated cap.

## Delivery: how a row becomes a live cap in a grain

A grain receives caps in exactly one way: **slot bindings over its
registered ABI v2 connection** — the snapshot in the `registerGrain`
response, plus best-effort `slotBound` diffs while it stays registered
(docs/grain-abi-v2.md). Image packaging swaps the rootfs, not the grain
ABI. The flow, for a slot-routed cap:

```mermaid
sequenceDiagram
    participant U as owner (HTTP)
    participant P as platformd
    participant B as broker (SQLite)
    participant W as workspace grain
    participant F as forgejo grain

    U->>P: POST /api/instances/:forgejo/share {handle: "@coder", permissions: [read, write]}
    P->>B: grant row (subject=@coder, parent=caller's cap)
    Note over P: target is an agent → deliver to bound grains
    P->>B: grant row (subject=workspace, logical=repos,<br/>parent=@coder's share, offerer=@coder)
    Note over P,W: resolver walks workspace's cap rows,<br/>mints one caretaker per row
    P->>W: slotBound(repos, label, caretaker)<br/>(or the snapshot at the next registerGrain)
    W->>W: serve git shim :9419, pre-clone ~/repos/<label>
    W->>P: git push → caretaker (sever-check + audit)
    P->>F: forgejo.v1 gitRpc on session dialed as @coder,<br/>rights = the GRANT's rights
```

The mechanics (`rpc/session_pool.rs`,
`supervisor/resolvers.rs::SupervisorRequiresResolver`):

- **The broker row IS the delivery** for slot binds — no accept call.
  The offer path writes the row, then best-effort pushes a `slotBound`
  diff to the registered grain (waking an unregistered target first so
  the push lands). A durable grant that misses the diff is picked up in
  the snapshot at the grain's next registration.
- The resolver walks `capabilities` rows for the grain (subject), skips
  rows whose `logical` the manifest no longer declares, skips rows
  failing rights coverage, and mints a session-bound caretaker per row.
  Platform interfaces (`spawn.v1`, `schedule.v1`, `saver.v1`,
  `deliver.v1`) are synthesized in-process instead, anchored to the
  grant as their authority cap.
- **Per-binding label** = `offer_label` (else the logical name); `many:`
  consumers key on it — the workspace names `~/repos/<label>` from it.
- **Source-side principal** = the row's `offerer_username` when present
  (powerbox/agent deliveries), else the session's own principal. Forwarded
  capabilities retain the original account, including anonymous sessions.
  The platform resolves the account ID and agent flag for the handshake. This is
  why a push from the workspace reaches Forgejo *as `@coder`*: the cap
  carries its actor.
- Each registration's slot snapshot is **complete — replace, don't
  append** (`runtime/src/sessions.rs`): a re-registration after
  hibernation converges on the platform's current truth, squaring away
  any drift the best-effort diffs left. Drive grains through the
  console (`POST /api/grain/:id/invoke`), which goes through a
  caretaker.
- Accept-channel caps (the chat's tools) arrive differently: the wrapped
  cap is pushed through the receiver's `accept_cap.v1` with the label
  and schema; receivers dedup on `(source, interface)`.

## Use: what one call costs

A caretaker call (`generic_caretaker.rs`) is: check the local severed
flag → append one audit row → forward. No per-call database join, no ACL
walk. Audit rows land on `caretaker_id` = the grant row's id, buffered
and flushed on a timer (`/api/audit` flushes before reading). The
generic caretaker is interface-blind, so operations log as
`interface#ordinal` — a git push is `forgejo.v1#18` (`gitRpc`), not a
method name.

Caps that cross a call — arguments in, results out — are re-wrapped by
walking the interface's capnp schema; an uninspectable interface is
refused, not forwarded raw. Beneath all of it sits the **export
tripwire** in the vendored capnp-rpc fork: any cap about to leave the
platform for a grain without a caretaker brand is replaced with a broken
cap and logged at `error`. A missed wrapping site yields a dead cap,
never a silent leak.

## Hibernation and replay

capnp references die with the connection; rows don't. On wake
(`supervisor/mod.rs::mark_ready`):

- **Slot rows need no replay at all** — every re-handshake re-reads
  them. The warmed owner session triggers that.
- **Accept-channel rows** (`display_tag: powerbox:*`) are re-delivered
  by `replay_auto_offers_for_target` (`rpc/offer.rs`), reusing the same
  row ids and the recorded rights — so severs still hold and a cap never
  silently downgrades across a nap. The distinct `powerbox-slot:` tag
  keeps slot rows out of this replay.
- A cap *returned* from a call ("captured") is valid only for the
  provider session that produced it unless saved through `Persistent` /
  the durable-held-caps machinery (`docs/durable-held-caps.md`).

## Death: sever

`Broker::sever` stamps `revoked_at` **only on the directly-severed
row** and adds it to an in-memory severed set. Descendants are severed
*logically*: `is_severed(cap)` walks the `parent_id` chain and answers
true if any ancestor is in the set. Consequences:

- Don't audit transitive sever by querying `revoked_at` on descendants —
  it stays NULL. The honest check is behavioral: the next use fails
  (`scripts/e2e-workspace-agent-rs.sh` asserts exactly this).
- Sever is cheap and immediate: caretakers check the flag per call, and
  requires-bound rows trigger a re-handshake (`RebindRequires`) so the
  grain's binding set shrinks.
- Bigger severs are compositions: **suspend a user** = sever their root
  plus a sweep of caps where they're subject; **unbind an agent's
  grain** = sever the acts-as cap plus a sweep of exactly the caps
  delivered through that binding (`offerer_username` = agent +
  `powerbox:` tag); **revoke a share link** = sever the token (children
  — all redemptions — die by chain).

## Worked example: the workspace-agent chain

`scripts/e2e-workspace-agent-rs.sh` builds this tree and then severs it
bottom-up and top-down:

```mermaid
graph TD
    A["alice's root cap<br/>(parentless — human)"] --> AO["owner: forgejo grain"]
    A --> C["@coder root<br/>(agent — interior node)"]
    A --> R["@reviewer root"]
    C --> CB["acts-as: workspace-1<br/>(embodiment)"]
    R --> RB["acts-as: workspace-2"]
    AO --> CS["share → @coder<br/>rights [read, write]"]
    CS --> WS1["delivery → workspace-1 repos slot<br/>offerer=@coder, rights [read, write]"]
    CS --> RS["viaAgent share → @reviewer<br/>rights [read] (subset-enforced)"]
    RS --> WS2["delivery → workspace-2 repos slot<br/>offerer=@reviewer, rights [read]"]

    style CS fill:#fdd,stroke:#c33
    style WS1 fill:#fdd,stroke:#c33
    style RS fill:#fdd,stroke:#c33
    style WS2 fill:#fdd,stroke:#c33
```

- Sever `RS` (the reviewer's share): `WS2` dies by chain; `WS1` is
  untouched — the coder still pushes.
- Sever `CS` (the coder's share): everything shaded dies at once —
  coder's slot, the reviewer's re-delegated share, the reviewer's slot.
  One sever, both agents cut off.
- Suspend `@coder`: severs `C`, taking the embodiment too.

The push itself is the lifecycle in one line: a git process in a
sandboxed workspace hits a loopback shim, which calls a caretaker minted
from `WS1`, which audits `forgejo.v1#18` on that row and forwards to a
forgejo session dialed as `@coder` with the grant's rights — where the
bridge and Forgejo's own ACL both enforce them. The cap is the
credential, the identity, and the kill switch.
