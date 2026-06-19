# Multi-node: a distributed membrane over a trusted platformd mesh

**Status:** design / proposed. Nothing here is implemented. Today Darude is
single-node by construction (the README's "Honest caveats" list it: "Cross-node
capability handoff is deferred; single-node delegation and attenuated subagents
are core"). This note sketches what it would take to lift that, and — more
importantly — which parts are ordinary distributed-systems plumbing and which
part is the one genuinely novel, security-critical piece.

## The shape of the problem

The easy framing — "switch to Postgres, schedule grain launches, route traffic
to the right host" — is the easy 80%. The hard 20% is that Darude's security
model is an **in-process object graph**:

- A caretaker is a live `GenericCaretakerHook` — a capnp `ClientHook` in
  platformd's single RpcSystem. Every cross-grain call runs sever-check +
  audit + `LazyProvider.resolve` + forward against in-process objects over
  local Unix sockets.
- The **export tripwire** (vendored capnp-rpc `write_descriptor`) assumes
  platformd is the capnp client on *every* connection and decides leak-vs-safe
  from the cap's *brand* (0 = platform-local, non-zero = a grain forwarding a
  cap raw → refuse).
- The broker is SQLite with an in-memory revocation set; `ProvidersRegistry`
  and `SessionPool` hold live hooks in-process.

None of that survives a naive "add nodes." So the real question is **how the
membrane composes across a trusted mesh of platformds** — which is the CapTP
three-party-handoff problem, but enormously simplified because every platformd
mutually trusts every other and they share one control plane.

## What distributes trivially

- **Control plane → Postgres.** The broker schema (objects, instances, the
  `capabilities` delegation tree, audit, triggers, sturdy refs) ports almost
  mechanically. It also unblocks **multiple platformd processes** — capnp-rpc
  is `!Send` (the `LocalSet` model), so one platformd is single-threaded at its
  RPC core; sharding grains across platformd processes *on one box* is the same
  distribution problem at smaller blast radius, and a good stepping stone.
- **Stateless L7 routing.** The `slug → instance → current_node` lookup lives
  in Postgres; any node (or a dedicated ingress) reverse-proxies to the owning
  node's grain. The HMAC `darude_grain` cookie and subdomain-slug machinery
  already exist.
- **Scheduling.** Because of hibernation most grains are off, so placement is
  decided **at wake time**: `instances` gains `home_node` / `current_node`, a
  scheduler bin-packs respecting `isolation_tier` (not every node provisions
  runsc), and a wake-on-request may forward to a node other than the one that
  received the request.

## The lever that shrinks the hard part: gang-schedule wired clusters

The agent package launches chat → enforcer → provider → code → fetch → search
as **one cluster wired at install**, and those caps are the *hot path* — they
call each other constantly. Co-locate the whole launch on one node
(`cluster_id` placement key). Then intra-cluster caps never leave the box, and
the **only** cross-node caps are *user-initiated shares* (powerbox offers
between grains from different launches/users). Cross-node goes from "every call"
to "the sharing exception" — turning the membrane work from a hot-path rewrite
into a flaggable edge case.

## Part 1 — Postgres + sever propagation (shippable first, single-node-safe)

Keep the `parent_id` tree; model the subtree query as a recursive CTE.

```sql
CREATE TABLE nodes (
  id        TEXT PRIMARY KEY,
  addr      TEXT NOT NULL,            -- peer-mesh dial address
  isolation TEXT NOT NULL,            -- tiers this node provisions: 'bwrap' | 'bwrap+gvisor'
  last_seen BIGINT NOT NULL,
  drain     BOOLEAN NOT NULL DEFAULT false
);

ALTER TABLE app_instances
  ADD COLUMN home_node    TEXT REFERENCES nodes(id),  -- where state lives (sticky grains)
  ADD COLUMN current_node TEXT REFERENCES nodes(id),  -- where it runs now (NULL = hibernated)
  ADD COLUMN cluster_id   TEXT,                        -- gang-scheduling key (one launch = one cluster)
  ADD COLUMN lease_until  BIGINT;                       -- placement lease, for crash reclaim
```

**Sever = transactional subtree mark, then NOTIFY only the root.** This keeps
the NOTIFY payload tiny and matches the existing "O(depth) ancestor walk"
model: each node holds a set of *severed roots* and answers `is_severed(cap)`
by walking the cap's cached parent chain for any ancestor in that set.

```sql
WITH RECURSIVE subtree(id) AS (
  SELECT id FROM capabilities WHERE id = $1
  UNION ALL
  SELECT c.id FROM capabilities c JOIN subtree s ON c.parent_id = s.id
)
UPDATE capabilities SET revoked_at = now_micros()
  WHERE id IN (SELECT id FROM subtree) AND revoked_at IS NULL;

SELECT pg_notify('cap_sever', $1);   -- payload = just the root id
```

```rust
struct SeverCache {
    severed_roots: RwLock<HashSet<CapId>>,   // grows on NOTIFY('cap_sever')
    parents:       RwLock<HashMap<CapId, CapId>>,
}
impl SeverCache {
    fn is_severed(&self, cap: CapId) -> bool {       // the per-call check; no DB round-trip
        let (roots, parents) = (self.severed_roots.read(), self.parents.read());
        let mut cur = Some(cap);
        while let Some(id) = cur {
            if roots.contains(&id) { return true; }
            cur = parents.get(&id).copied();
        }
        false
    }
    fn on_notify(&self, root: CapId) { self.severed_roots.write().insert(root); }
}
```

Two correctness points:

- **A cap born after its ancestor was severed is born dead.** Minting reads the
  ancestor's `revoked_at` in the same txn and refuses (or mints already-revoked);
  the severed-roots set keeps it dead on every node.
- **The NOTIFY-latency race is the new honest caveat.** Between sever-commit and
  the last node invalidating, a call can forward when it shouldn't. Two-speed it:
  async NOTIFY is the default; for "sever *now*" from the UI, fan out a
  synchronous `peer.sever(root)` to every live node and await acks before
  returning success. Document the async-path window the way egress/secrets
  caveats are documented today.

This is shippable single-node (NOTIFY-to-self is a no-op) behind
`DARUDE_STORE=postgres`, with zero behavior change.

## Part 2 — The peer mesh and the tripwire change (the load-bearing piece)

Each platformd exposes one tiny interface to its trusted siblings over an mTLS
mesh. It never reaches a grain.

```capnp
# schemas/peer-v1.capnp — platformd ↔ platformd only.
interface PeerV1 {
  # Resolve the resource behind a capability row to a live, B-local reference,
  # scoped to a principal. B verifies against shared Postgres: capId valid and
  # not revoked, object is B-homed, rights ⊆ row.rights, caller is a trusted peer.
  openCap       @0 (capId :Text, principal :Text, rights :List(Text)) -> (cap :Capability);
  sever         @1 (root :Text) -> ();                    # synchronous sever fan-out
  ensureRunning @2 (instanceId :Text) -> (ready :Bool);   # wake-on-remote-route
}
```

**One caretaker per capability row, hosted on the subject's node** (the
holder's local platformd — the floor the holder first crosses). If `chat@A`
holds a cap over `enforcer@B`:

```
grain(chat)@A ──UDS──► [caretaker on A] ──mesh──► PeerV1@B.openCap ──UDS──► grain(enforcer)@B
                          │ is_severed()  (local SeverCache, no DB)
                          │ audit row     (ONCE, here — the floor)
                          └ LazyProvider → PeerProvider(peer=B, capId, principal, rights)
```

`LazyProvider.resolve()` grows a remote arm: when the object's grain has
`current_node != self`, it returns a `PeerProvider` that calls `openCap` on the
right peer (looked up via `instances.current_node`) and caches the returned cap
per `(peer, capId, principal, rights)`.

Key properties:

- **Single audit, single floor.** B returns the resolved reference *raw*; A's
  caretaker is the only membrane object in the path, so the call logs once and
  severs once. B does not re-wrap (no double caretaker).
- **Lifetime coupling for free.** capnp refs are session-scoped: while A holds
  the open peer session referencing `enforcer@B`, B treats it as a live call
  (`active_calls > 0`) and the hibernation sweep skips the grain. Drop the
  caretaker (sever or idle-evict) → peer session closes → B's grain can
  hibernate. No new keepalive concept.
- **Returned caps stay membraned.** A cap *returned* by `enforcer@B` crosses
  A's caretaker on the way out and is re-wrapped by the existing transitive
  logic, so it too gets an A-side floor. On the wire it transits A↔B as a raw
  B-grain cap, which the tripwire must allow (below).

### The tripwire generalization

Today `write_descriptor` refuses to export any non-platform-brand cap, because
the only destination is a grain and a foreign-grain cap to a grain raw is the
silent leak. The mesh adds a second, *trusted* destination class, so the
tripwire decides on **(cap origin class, destination connection class)**, not
brand alone:

```rust
enum ConnClass { Grain, Peer, PlatformLocal }                 // dest, by connection identity (mTLS for Peer)
enum CapOrigin { PlatformLocal, ForeignGrain, ForeignPeer }   // by which connection hosts the cap

fn classify_export(cap: CapOrigin, dest: ConnClass) -> Decision {
    use {CapOrigin::*, ConnClass::*, Decision::*};
    match (cap, dest) {
        (PlatformLocal, _)            => Allow,   // caretaker / raw platform service — unchanged
        (_,             Peer)         => Allow,   // a trusted peer re-establishes the floor
        (ForeignGrain,  Grain)        => Refuse,  // THE leak guard — unchanged
        (ForeignPeer,   Grain)        => Refuse,  // peer-hosted cap raw to a grain = same leak
        (ForeignGrain,  PlatformLocal)
      | (ForeignPeer,   PlatformLocal) => Allow,  // staying inside platformd
    }
}
```

The invariant is unchanged in spirit: **never hand a grain a raw non-platform
cap** — where "non-platform" now includes peer-hosted, and "export to a trusted
peer" is exempt because the peer puts a floor under it on its side. The auditor
still fails closed (broken cap + `error` log) on `Refuse`. The only new input is
the destination connection's class, which the mesh already knows.

## Build order

| Step | Scope | Ships | Risk |
|---|---|---|---|
| 1 | Postgres broker backend behind `DARUDE_STORE=postgres`; recursive-CTE sever; startup rehydrate | nothing (single node, no behavior change) | low |
| 2 | `SeverCache` = severed-roots + ancestor walk; `LISTEN/NOTIFY` wiring | proves the cache model, still single node | low |
| 3 | `nodes` registry + heartbeat; scheduler + `current_node`; **gang-schedule clusters by `cluster_id`**; routing resolves `slug → node` and proxies cross-node HTTP | **real horizontal capacity** — cross-node *shares* refused for now | medium |
| 4 | peer mesh (mTLS) + `PeerV1.openCap`; `PeerProvider` arm in `LazyProvider`; tripwire `(origin × dest)` matrix | cross-node caps light up; behind `DARUDE_PEER_MESH` | **high — the security-critical step** |
| 5 | state drain/migration; at-rest sealing for movable secret grains | node-loss tolerance, free placement | medium |

Step 3 is the inflection point: with clusters gang-scheduled, you have a working
multi-node platform where the *only* thing that doesn't work is sharing a grain
across a node boundary — a clean, flaggable gap rather than a hot-path rewrite.
Step 4 is where all the novelty and all the danger live; it deserves the same
adversarial tests the single-node membrane got — a cross-node analogue of the
`e2e-mvp` sever scenario, plus a tripwire test asserting a raw grain cap
exported toward a `Grain` connection is still refused.

## State placement (the other constraint)

Grains are stateful (per-grain SQLite + bind-mounted state dir; the provider
grain holds the API key as a file there). Two strategies, mixable per grain:

- **Sticky local state + drain-migration** — state on the node's disk, grain
  pinned to `home_node`; moving means drain (stop, snapshot, reassign).
  Simplest, keeps the secret file local (good for the provider-grain threat
  model), but node loss = grain unavailable until restored.
- **Networked state** (volume / NFS / object-store snapshot-on-wake) — grain
  runs anywhere, scheduler unconstrained, but the key file now rides shared
  storage, which forces the *already-deferred* at-rest sealing (TPM/KMS or
  operator passphrase) to finally land.

Recommendation: sticky for secret-holders and heavy stateful bridges, networked
for cheap/ephemeral grains (code-exec, web-fetch). The isolation-tier resolver
already proves Darude is comfortable with "different grains, different runtime";
this extends it to "different grains, different placement policy."

## Relationship to the existing design

This is the distributed realization of the invariant in `plan.md`: *the broker
protects exactly the capabilities it granted; every such capability carries a
broker-minted caretaker; the membrane is transitive, so no reference to a real
resource ever escapes the floor.* Multi-node keeps every clause — it just lets
the delegation tree span hosts, with the floor placed at each node boundary by a
platformd that wraps at its own edge, and the export tripwire taught that a
trusted peer is allowed to carry a raw cap because it will put a floor under it.
The cross-node link is a *trusted-gateway-to-trusted-gateway* handoff — the
tractable subset of CapTP, not the full untrusted-introducer protocol.
</content>
</invoke>
