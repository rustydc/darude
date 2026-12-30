# Filesystem capabilities: `fs.v1` + platform volumes

**Status: v1 built and unit-tested — the `fs.v1` schema (compiled +
registered in the wire crate), platform **volume** objects (migration
0046: broker rows + owner caps chained under the user's root; REST at
`/api/volumes` with create/rename/quota/delete/share/unshare + a
`volume` SSE event), the platform-served `fs.v1` implementation over a
volume directory (`rpc/volume.rs`: rights re-read per call, openDir
subtree attenuation, symlink-escape-safe resolution via the shared
`darude-fs` engine — which also now backs workspace.v1's read side),
share-to-grain (the shelves agent leg: the grant lands in
`Self.held()` and lowers into the agent's tool list), the
bind-mount data plane (manifest `requires` slots with `mount:`,
bound by a share's `slot`, ro/rw from the grant's rights, applied at
launch), the reactive plane (`changesSince` + durable `watch`, host-
side inotify-over-poll — see §Watch), and the **grain-served mount
leg**: a `mount:` slot bound to another grain's `fs.v1` (not a
volume) is served by a host-side FUSE bridge in the supervisor
(`supervisor/fs_bridge.rs`, wired into `start_instance` beside
`volume_binds`) — **read AND write** (create/write/mkdir/remove/
rename mapped onto fs.v1's whole-file primitives; rw/ro from the
grant's `write` right), verified end to end over a live FUSE mount.
The shell has a volumes UI (browse, upload, mkdir, rename, delete, the
quota dialog — `shell/app/main.js`). Deferred: quota ENFORCEMENT (the
column + `quota()` reporting exist; no write path checks them), remote
providers (§Deferred/Staging), and an `fs.v1` face on silverbullet.**

Storage is the second verse of the egress song. Egress proved the
recipe: a capability whose **control plane is the broker** (a grant
row — audited, severable, attenuable) and whose **data plane is
whatever the kernel does fastest** (a spliced socket), with the
platform as merely the default provider. `fs.v1` applies the same
split to files.

## Why: two workloads, two planes

**Agent-scale file exchange is already solved.** Blob
(`platformd-rs/docs/blobs.md`) plus `workspace.v1`'s
`readFile`/`search`/`glob` cover "move a CSV, read a config, hand the
model a PDF" — RPC-framed, audited, MiB-sized, correct.

**App-scale bulk data was the gap.** A torrent grain writing a 40 GB
sparse file while Jellyfin seeks around it for transcoding cannot go
through capnp framing — and neither app speaks capnp anyway; they need
a *path*. So, per the egress doctrine (`docs/egress-caps.md`): the
binding is a broker row, and the bytes flow through the kernel.

The design has three parts:

1. **`fs.v1`** — a capnp face over "a tree of files": the control
   plane, the agent/tool surface, the powerbox currency, the shell
   file browser. Not just the volumes API: the *lingua franca*
   interface any grain can provide when its stuff is files
   (silverbullet's bridge is already isomorphic to it).
2. **The mount** — the data plane for apps: a manifest `requires`
   slot with `mount: /media`. A volume-backed binding becomes a plain
   bind mount in the OCI bundle (kernel-speed, real `ro`
   enforcement); a grain-served binding becomes a host-side FUSE
   bridge over the provider's `fs.v1`, mounted in the supervisor and
   bind-mounted in the same way (read + write, rw/ro from the grant).
3. **Volumes** — the first provider, platform-served: a first-class
   platform object (like a named shelf: a `volumes` row, an `objects`
   row, an owner cap), backed by a plain directory under
   `data/volumes/<id>`, serving `fs.v1` with no grain process
   (`ShelfImpl` precedent: platform-served, grain-shaped — nothing
   across the membrane can tell).

## The `fs.v1` interface

`schemas/fs-v1.capnp`. The read surface is lifted from `workspace.v1`
nearly verbatim — that schema already ran the agent-ergonomics
experiment, and its comments are field-tested tool descriptions:

- `list(path, page)` — paged entries with sizes, mtimes, and
  **allocated** vs apparent size (a preallocated torrent file stats
  at full size while mostly holes; agents and shells should see the
  difference).
- `stat(path)`, `readFile(path, offset, limit) -> Blob` (ranged, the
  `workspace.readFile` shape), `readLines`, `search` (ripgrep
  semantics, `byteOffset` seams), `glob`.
- `writeFile(path, blob)`, `mkdir`, `remove`, `rename`. To publish a file
  atomically, write into `incoming/` and rename into `complete/`.
  Platform volumes support `rename(from, to, noReplace = true)` for atomic
  publication that fails on a destination collision. The default still allows
  replacement. The SFTP provider rejects exclusive renames. The
  [Shared Drive grain](../platformd-rs/crates/apps/drive/) uses this option
  to protect existing files on uploads, copies and moves.
- Platform volumes also expose `appendFile(path, offset, blob)` with write
  access. Write the first chunk to a unique staging path with `writeFile`.
  Append subsequent chunks of up to 16 MiB at the current byte length.
  Concurrent appends to the same file use an advisory file lock. A stale
  offset fails. Check `stat` after an interrupted call and verify the final
  size or hash before renaming. Use a single writer per staging file.
- `copy(from, to)` — server-side, running the reflink ladder
  (`grain-templates.md`): duplicating a 40 GB file is O(metadata) on
  btrfs/XFS/ZFS and never moves bytes through RPC.
- `hash(path)` — content hash without transfer: sync/backup agents
  diff trees cheaply; ids can line up with basic-chat's
  content-addressed blob ids.
- `du(path)` + `quota()` — "what's eating the volume" in one call,
  and ceiling introspection so an agent can react *before* the
  writer hits it.
- `openDir(path) -> Directory` — **subtree attenuation as
  structure**: handing someone a Directory on `complete/` is a
  narrower grant with no policy language, the same trick as
  caretaker rights-narrowing.

Deliberately absent: an `edit`/patch method (ranged read + write is
the workspace precedent) and anything media-aware (thumbnails are
photoprism's job; fs stays dumb).

Rights vocabulary: `read` unlocks the observe surface, `write` (or
`owner`) the mutating one — enforced per call against the live grant
row, like every platform-served impl.

## Volumes

A volume is a platform object, not a grain:

- a `volumes` row (id, name, owner) + an `objects` row (type
  `volume`) + an **owner cap** — an ordinary capability row chained
  under the owner's root cap, so account suspension severs the volume
  and every grant beneath it;
- a plain directory `data/volumes/<id>` — backup = tar the dir,
  delete = rm the dir; the self-contained-state invariant from
  `grain-templates.md` holds per object;
- a platform-served `fs.v1` (`VolumeFsImpl`), rights read fresh per
  call.

Grants are ordinary broker rows on the volume object. Sharing a
volume **with a grain** uses the shelves agent leg verbatim: the
grant's subject is the instance, interface `fs.v1`, so it lands in
the grain's `Self.held()` stash and an agent's stash sync lowers it
into the model's tool list under the volume's name — one grant, and
the model can `list`/`search`/`readFile` a media library.

## The mount: `requires` + `mount:`

A consumer manifest declares a mount the way it declares any
requires slot:

```yaml
requires:
  media:
    interface: fs.v1
    mount: /media        # where the tree appears in the sandbox
    rights: [read]       # what the slot needs; ro mount if no write
```

At launch the supervisor resolves the binding; when the bound source
is a **platform volume**, the data plane is a bind mount of
`data/volumes/<id>` (or a granted subtree of it) at the declared
path — under gVisor, just another entry in the OCI bundle's mount
list, mediated by the same gofer that already serves the state dir.
A grant without `write` becomes a genuinely kernel-enforced
read-only mount. Zero new data-path code; full POSIX (sparse files,
mmap, atomic rename).

The capnp cap is still there — the same binding serves `fs.v1` for
the bridge/agent side of the grain. **One capability, two planes.**

## The worked example: torrent → Jellyfin

1. Owner creates volume `media`.
2. Grants it `rw` to the torrent grain (`mount: /downloads`) and
   `read` to Jellyfin (`mount: /media`).
3. Torrent writes sparse in-progress files under `incoming/`,
   renames into `complete/` on finish — atomic within one fs, which
   both solves "Jellyfin imports half a file" and justifies subtree
   grants as more than decoration.
4. Jellyfin's rescan rides `watch` (§below) — **not** in-sandbox
   inotify, which almost certainly does not propagate host-side
   writes by *another* grain through a gofer mount.
5. Torrent keeps seeding from `complete/`; it holds `rw` on the
   whole volume.

## Watch (built)

`watch(persistable Trigger)` + idempotent `changesSince(cursor)`,
the `durable-held-caps.md` pattern — VolumeFsImpl is the first
**platform-served** watch source (the eleven existing sources are
grains). Shipped:

- **`changesSince(cursor)`** — a stateless mtime scan (`darude-fs`
  `changes_since`), scoped to the cap's subtree (a cap from
  `openDir("complete/")` only reports beneath it — attenuation gives
  scoping free), oldest-first with an idempotent `nextCursor`.
  Deletes aren't enumerated (mtime-based, like a poll); a watch fire
  still signals that *something* changed and the holder re-lists.
- **`watch(Trigger)`** — the platform `save()`s the Trigger (durable
  token via the caretaker, surviving the consumer's hibernation),
  records a `volume_watches` row, and registers with a host-side
  `VolumeWatchRegistry`. A supervisor poll loop (2 s) computes a
  cheap `change_signature` per watched subtree and fires the changed
  ones by token through `triggers::deliver` → `restore_for_fire`,
  which wakes a hibernated consumer. Registrations re-arm from the
  DB across a platform restart. `Watch.stop()` forgets the token and
  drops the row.
- **Host-side is load-bearing, not decoration.** A grain writing
  through the bind-mount plane never touches the capnp face, so only
  disk observation host-side can see it — an in-sandbox inotify in
  the consumer literally can't (the gofer doesn't propagate another
  grain's writes). Same "only works host-side" character as the FUSE
  bridge.
- **inotify poke + poll backstop — a ladder.** inotify (via `notify`,
  which wraps inotify on Linux) is a low-latency poke; the periodic
  signature poll (10 s) is the correctness backstop. On either wake the
  loop signature-verifies before firing, so a spurious inotify event
  fires nothing and a missed one — queue overflow, exhausted
  `max_user_watches`, an fs without inotify — is caught by the
  backstop. inotify only ever moves latency (to ~sub-second where it
  works), never correctness; if it fails to arm at all the loop logs it
  and runs poll-only. A per-subtree **fire cooldown** (5 s) coalesces a
  write burst so a continuous writer can't hammer a hibernating consumer
  with wakeups — it wakes once, drains everything-so-far via
  changesSince, and sleeps. The detection core (`poll_once`, cooldown
  included) is pure + unit-tested; the durable fire reuses the proven
  `deliver` path. (What this environment can't yet e2e-test: a real
  consumer grain hibernating and being woken by a fire — the machinery
  is the same the eleven grain sources use. Verified live: inotify
  arms on boot.)
- Grain-served providers implement watch however they like; the
  schema contract is just trigger + cursor.

## Providers beyond the platform (the first one shipped)

Once "consumer mounts whatever backs the binding" exists, storage
gets egress's "BYO transport is a catalog concern" payoff:

- a grain whose stuff is files serves `fs.v1` as a second face
  (silverbullet: mount your notebook rw into the workspace grain and
  the agent edits notes in `~/notes` while you watch live in the PKM
  UI; photoprism: originals, read-only);
- a **NAS passthrough grain** holds the user's SSH/SMB credential
  (grain-private, like the tailscale auth key) and serves the remote
  tree — sshfs-as-a-grain, composing with `egress-tailscale` to
  reach a home NAS behind NAT;
- an rclone/S3 grain mounts cloud storage into any consumer.

**Shipped: `remote-host` serves `fs.v1` (the sshfs case).** The
`remote-host` grain — already SSH-to-a-machine-darude-doesn't-run,
credential grain-private — now serves `fs.v1` as a **second face**
over the *same* SSH connection (`crates/apps/remote-host/src/fs.rs`,
`SftpFsImpl`): list/stat/readFile/writeFile/mkdir/remove/rename mapped
onto SFTP, rooted at the login dir, `..`-confined, rights riding the
grant (its `observe`/`control` vocabulary maps observe⇒read,
control⇒write). Mount it into a consumer (the workspace grain now
declares an optional `mnt: { interface: fs.v1, mount: /mnt }` slot)
and the agent reads/edits real files on the remote box with ordinary
tools, over the FUSE bridge. Two mechanisms made the second face
first-class:
- **`exports:` in the manifest** — the one case the "one `api:` per
  grain, else split into two grains" doctrine can't cover: two faces
  backed by ONE stateful resource (a live SSH session + credential).
  `exports: [fs.v1]` lists the secondary offerable interface; each
  face still gets its own grant, rights, sever, and audit — only the
  process is shared. `GrainConfig::exports()` folds it in, so the
  offer/powerbox path accepts it while `api:` stays the default.
- **`vend_entry` volume-vs-grain split** — an `fs.v1` grant enumerated
  through `Self.held()` (so an agent can use it as a tool) must route
  by its OBJECT: a platform volume → `VolumeFsImpl` over its dir; a
  grain-served face (object is a provider grain) → dial the provider
  like any cross-grain grant. Without the split, held() mis-vends a
  grain-served fs.v1 as a VolumeFsImpl over a nonexistent volume dir.

The consumer-side data plane for these is the host-side FUSE bridge:
the supervisor runs the FUSE client (`supervisor/fs_bridge.rs`),
translating kernel FUSE ops to the provider's `fs.v1` capnp calls,
and bind-mounts the mountpoint into the consumer via the gofer — so a
gVisor consumer sees ordinary file semantics (mmap included) with no
in-sandbox FUSE (§Honest edges settles why host-side). This is
**shipped and wired into `start_instance`** for the read side; each
of the providers above becomes catalog work (serve `fs.v1`, get
mounted) rather than new plumbing. A NAS/sftp provider is the same
shape one hop out (the grain speaks SFTP to the remote and re-serves
it as `fs.v1`).

**Provider-face doctrine:** a grain *serves* a view of its state
through its bridge (writes go through the app's own API, so
index/cache coherence stays the app's problem, solved by the app).
Mounting a grain's raw state dir into another grain is not a thing
this design permits.

## Out of scope, permanently: the state dir

A grain's private state is **not** a volume and cannot be swapped
for a provided one:

- The five-boots contract (`grain-authoring.md`) — the chown/uid
  dance, template seal/clone, hibernation — is written against "a
  local kernel filesystem with normal ownership and fsync
  semantics." A provider under it makes every grain author reason
  about latency and fsync fidelity (`grain-templates.md` already
  rejected a FUSE daemon in the database I/O path once).
- Storage fail-closed under a database is corruption, not an error
  path — a categorically worse failure domain than egress
  fail-closed, plus a boot circularity (A's wake depending on
  provider B) the supervisor doesn't have today.
- Sever means nothing applied to a grain's own root state —
  "revoke a grain's disk" is "kill the grain" with extra steps.
  State isn't a delegation; it's the grain's identity.

Encryption-at-rest and replication belong *under* `data/` uniformly
(LUKS, ZFS) — an operator concern. The real case hiding inside
"remote state" is **bulk spillover**, and mounts solve it: state
small and hot, bulk on volumes. Templates never see volumes; a
volume is never part of a package artifact.

## The doctrine tension, owned

Sandstorm deliberately had no shared filesystem — grains composed
only via caps. A shared mutable volume is a nonzero step toward
ambient authority *between the grains sharing it*: torrent and
Jellyfin can now communicate through the volume invisibly to the
membrane. The mitigation is what makes the design defensible: the
volume is a **named, severable rendezvous** — a first-class object
with explicit grants, subtree+rights attenuation, and audit on the
edges — not a global `/shared`. Read it the way
`egress-providers.md` read the allowlist-widening trade: a
deliberate delegation, stated plainly.

## Honest edges

- **Revocation differs per plane.** `fs.v1` calls sever live, like
  any cap. A future FUSE mount dies live-ish (sever the socket →
  EIO). Bind mounts are the weak one: a mount can't be cleanly
  yanked from a running runsc sandbox, so **sever applies on
  restart** — exact precedent: "route change restarts the consumer"
  (`egress-providers.md`). The shell should offer sever+restart as
  one action.
- **Audit at open/mount/grant granularity, never per read.** Egress
  audits connections, not bytes; the analog holds. A per-grain "fs
  ledger" of top-level paths touched can mirror the egress ledger
  later if the observability earns it.
- **Symlinks are the attenuation escape hatch.** A subtree Directory
  cap is only a boundary if resolution can't follow a symlink out of
  it. Server-side resolution is `openat2`-with-`RESOLVE_BENEATH`
  semantics from day one — on the capnp face and on any future FUSE
  bridge. Cheap now, a CVE later.
- **Quotas** (deferred) get the opportunistic ladder, per house
  style: XFS project quotas / btrfs qgroups where the filesystem
  supports them, `du`-based soft enforcement (alert + pause the
  writer) elsewhere — the reflink-clone shape again.
- **Multi-node** (`docs/multi-node.md`): `fs.v1` caps travel over
  the peer protocol like any cap; bind mounts don't — a volume is a
  gang-scheduling constraint, joining the `cluster_id` machinery.
  Volumes carry a node affinity from day one so this isn't a
  migration later.
- **Where the FUSE client runs decides everything on gVisor**
  (`platformd-rs/spikes/gvisor-fuse`, + web verification). The key
  distinction — two different gVisor code paths:
  - **Host-mounted, gofer-exposed** (the supervisor mounts on the host
    and bind-mounts the path in — *this is what a platform volume
    is*): the sandbox sees an ordinary gofer/directfs-backed file, no
    in-sandbox FUSE. **gVisor mmaps it fine — `MAP_PRIVATE` AND
    `MAP_SHARED`, verified** (`gofer-mmap.sh`). It's the same path
    gVisor uses to mmap executables. So **volumes are fully
    mmap-capable on the gVisor tier today** — Jellyfin/sqlite-class
    consumers work. #3234 does not apply here.
  - **In-sandbox FUSE** (the FUSE server runs *inside* the consumer,
    sentry is the FUSE client): **`mmap` is unimplemented in gVisor**
    (upstream #3234, open), and our `fuser`-based spike also failed
    `getattr`/`readdir`/`read` — though that basic-op failure
    contradicts gVisor's docs ("in-sandbox FUSE works like regular
    Linux") and is probably a `fuser`↔gVisor protocol mismatch, not a
    hard gap (unresolved).
  The design consequence — and it **unifies the two tiers**: **mount
  host-side.** Run the `fs-bridge` (FUSE client) on the supervisor,
  mount the provider's `fs.v1` as a host FUSE mount, and bind-mount that
  into the consumer via the gofer. Then gVisor treats it as an ordinary
  path and the in-sandbox FUSE gaps never arise — **verified end to end**
  (`hostfuse-gofer-mmap.sh`): a gVisor sandbox mmaps a file backed by a
  *host* FUSE fs, `MAP_PRIVATE` and `MAP_SHARED` both, and the page
  faults travel gofer → host mmap → `FUSE_READ` to the host server (64
  reads covering the 4 MiB, observed server-side). So grain-served
  mounts need **no per-tier story**: host-side mounting works on gVisor
  and crun alike, mmap included. The in-sandbox `fs-bridge` variant is
  not needed (and its gVisor limits — the `fuser` basic-op failure and
  the #3234 mmap gap — are moot). The only cost of host-side mounting is
  *where the fs-bridge process runs* (supervisor-side platform glue
  translating kernel FUSE ops to the provider's `fs.v1` socket), not any
  capability wall. A gVisor grain holding an `fs.v1` cap also always gets
  the capnp face (list/read/search as agent tools).
- **Open spikes:** confirm gofer mounts don't propagate cross-grain
  inotify (the watch design assumes not). (The FUSE tier questions are
  settled: host-side mounting is the path, verified on both tiers with
  mmap; the in-sandbox FUSE mode is not needed, so its `fuser`/socketpair
  loose ends don't block anything.)

## Staging

1. **v1 (this)** — volumes + platform-served `fs.v1` + share-to-
   grain + bind-mount plane, REST plus the shell's volumes UI. Ships
   torrent→Jellyfin and agent-browsable volumes.
2. **v2 (done)** — watch/changesSince on volumes (host-side inotify
   over a poll backstop, §Watch); the FUSE consumer bridge unlocking
   grain-served filesystems as mounts, now **productionized**: the
   spike (`platformd-rs/spikes/fs-bridge`) moved into
   `supervisor/fs_bridge.rs` and wired into `start_instance` beside
   `volume_binds` — a `mount:` slot bound to a provider grain's
   `fs.v1` resolves that grain's face through the membrane (a
   wake-on-call caretaker over `LazyProvider::direct`, so each FUSE op
   wakes a hibernated provider and survives its restart), mounts it
   host-side, and binds the mountpoint in; the reap task drops the
   mount once the sandbox exits. The bridge serves the **write plane**
   too — create/write/mkdir/remove/rename onto fs.v1's whole-file
   primitives, rw/ro from the grant's `write` right — verified end to
   end over a live FUSE mount (root + `/dev/fuse`; the two `#[ignore]d`
   `fs_bridge` e2e tests). Still open in v2: the quota ladder and the
   `fs.v1` provider face on silverbullet (its bridge is already
   isomorphic).
3. **v3** — remote providers (NAS/sftp grain, rclone grain): pure
   catalog work by then.
