# Shelf + Factory — the user's home as a projection of the lattice

`schemas/shelf.capnp` sketched the Sandstorm-shaped model: every user
has a shelf ("home"), every installed app-class is a factory, spawning
an instance is `factory.spawn()`. This is the implementation, with one
deliberate twist: **the shelf is not a thing, it is a view.**

## The projection

A shelf entry is derived, never stored:

- **grain entries** — every live capability the user holds over a live
  instance. Ownership (`logical='owner'`, parented to the user's root
  cap) and shares alike: the same rows `owners::list_instances_for_user`
  has always walked. Sever the cap — or suspend the user, severing the
  root — and the entry is gone, transitively, with no shelf bookkeeping.
- **factory entries** — every visible (non-`hidden`) package the launch
  policy lets this user instantiate: `published` ⇒ any real user,
  `restricted` ⇒ holders of a launch grant, admins always. Granting a
  launch cap *is* putting the factory on someone's shelf.

The `shelf_entries` table (migration 0031) stores only presentation
state — label override, explicit position, hidden flag — keyed by
(user, kind, ref). Deleting a row restores the derived defaults. No
authority lives there. Two consequences fall out for free: signup needs
no shelf provisioning, and existing users needed no migration backfill —
their shelves materialize from caps they already hold.

## One spawn pipeline

`shelf::spawn_from_package` is the single launch path: policy check,
instance creation, ownership grant (owner = the calling user,
**parented to their root cap, not to the factory** — uninstalling
an app never reaps the grains spawned from it), requires bindings
(`requiresBindings` — the only wiring; install-time `from:` and
launch-time auto-offers died with multi-grain packages), process
start.

Both doors call it:

- `POST /api/apps/:id/launch` — the shell's launch button.
- `factory.v1 spawn()` — the capnp cap inside a shelf entry.

So the policy gate and the ownership shape cannot drift between the
HTTP door and the capability door. `initialConfig` (first-run config,
e.g. a future "paste your API key" form) is written to the default
grain's private `init.dat` before boot — never the control plane,
never audit.

## Serving: platform-side, grain-shaped

`ShelfImpl` / `FactoryImpl` (`rpc/shelf.rs`) are platform-served capnp
servers, the `SpawnImpl` pattern: no shelf grain process exists, but
the interface is the contract — nothing across the membrane can tell.
Every call re-checks `authority_cap_id` against the broker, so sever
and suspension behave exactly like every other cap.

A grain gets its owner's shelf by declaring

```yaml
requires:
  home: { interface: shelf.v1 }
```

At launch, `install::grant_shelf_caps` mints the grant (object = the
owner's user id, chained under the owner's root cap); the supervisor's
requires-resolver serves a `ShelfImpl` for it at every handshake. The
caps inside `list()` entries are the real thing: grain entries carry
broker-minted caretakers resolved through the user's own access row
(dialed under that grant's rights — the shelf never widens anything),
factory entries carry live `FactoryImpl`s. cap-echo's `shelfLabels` /
`shelfSpawn` methods exercise the whole chain; `e2e-shelf-rs.sh`
asserts it end to end, including an agent-style grain spawning an app
through a factory cap it found on the shelf.

`shelf.v1` / `factory.v1` are platform-synthesized interfaces
(`rpc::is_platform_synth`): granted by the platform at launch, never
bound by callers, never delegable through a `SpawnGrant` — and spawned
(subagent) children get **no** shelf: their owner is a grain, not a
user, and a subagent must not be able to walk its user's home or spawn
apps unless the parent explicitly delegates a tool that can.

## The shell is just another client

The sidebar renders from `GET /api/shelf` — the same projection
`shelf.v1 list()` serves, one function underneath. Entry order, label
overrides, hidden flags, and the launchable app list all come from the
shelf; the instances view only supplies live status per row. Mutations
(`PATCH /api/shelf/:entryId`, `POST /api/shelf/reorder`) poke the SSE
bus (`shelf` event), so every open tab converges.

## Deferred

- **configSchema** — `factory.describe()` returns an empty config
  schema until manifests declare first-run config; the transport
  (`initialConfig` → private `init.dat`) already works. This is the
  user-supplied-LLM-key milestone's hook.
- **Catalogs as shelves** — the schema's "a catalog is a shelf owned by
  its curator" story. Today there is one projected home per user; a
  shareable, curated shelf object needs shelf identities beyond the
  user id.
- **Icons** — `iconUrl` is plumbed and empty.
