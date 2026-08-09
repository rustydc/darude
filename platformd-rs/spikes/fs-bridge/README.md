# Spike: the host-side `fs-bridge` (FUSE ↔ `fs.v1`)

The FUSE tier spikes (`../gvisor-fuse`) settled *where* to mount: run the
FUSE client **host-side** and expose it to the consumer through the
gofer. This spike builds the **actual bridge** that does it, driven by
**real `fs.v1` capnp calls** — not the in-memory `SpikeFs` — and proves a
gVisor consumer can read and mmap a file served by a real `fs.v1`
provider.

```
  fs-serve   a directory, served as fs.v1 over a UDS (darude-fs engine)
     ▲  fs.v1 capnp RPC (vendored capnp-rpc, twoparty over the socket)
  fs-bridge  a FUSE mount on the host; each kernel op -> an fs.v1 call
     ▲  gofer / directfs
  gVisor     sandbox reads + mmaps /data/big.bin (MAP_PRIVATE + MAP_SHARED)
```

**Result: `./run.sh` → SPIKE PASS.** The proven `gofer-mmap` verifier
(from `../gvisor-fuse`) reads a deterministic 4 MiB file byte-exact via
mmap under gVisor, its bytes travelling gofer → host FUSE → `fs.v1
readFile` RPC → the server's real file. Native sanity alongside it:
`readdir` lists the tree, a nested `cat sub/hello.txt` works, and a full
`cmp` of the mmap'd file against the source is identical.

## What the bridge actually is (the two hard bits)

- **Threading.** capnp-rpc is single-threaded and `!Send`; `fuser` calls
  `Filesystem` methods synchronously on its own worker thread. So each
  FUSE op is shipped over a channel to a tokio `LocalSet` task that owns
  the `fs.v1` client, and the FUSE callback blocks on a sync reply
  channel. The `LocalSet` drives both the RPC system and the op loop
  cooperatively on one thread.
- **Addressing.** FUSE is inode-based; `fs.v1` is path-based. The bridge
  keeps an inode↔path table, minting inodes on `lookup`/`readdir` and
  resolving them back to paths for `getattr`/`read`. Root inode 1 = the
  `fs.v1` root path `""`.

Read-only v1 — `lookup` / `getattr` / `readdir` / `read` map to `fs.v1`
`stat` / `list` / `readFile`. That covers the media-server and
notebook-read consumers; `write` (→ `writeFile`) is a mechanical
follow-up.

## Pieces

| Bin | Role |
| --- | --- |
| `fs-serve` | a standalone `fs.v1` server over a UDS, backed by a real dir via `darude-fs` (the same engine `VolumeFsImpl` uses) — stands in for a provider grain |
| `fs-bridge` | the real bridge: dial `fs.v1`, mount host-side FUSE, translate |

The schema is the real `../../schemas/fs-v1.capnp`, compiled here — same
wire identity as `darude_wire`, just built standalone for the spike.

## Bearing on the design

This is the component `docs/fs-caps.md`'s v2 mount plane calls for, now
prototyped and proven with real wire calls. To productionize:

- The bridge dials the provider grain's `fs.v1` **session** (through the
  membrane/caretaker path platformd already has) instead of a bare UDS.
- The **supervisor** spawns the bridge host-side for a consumer whose
  `requires` slot binds a grain-served `fs.v1` with a `mount:`, and
  bind-mounts the bridge's mountpoint into the consumer — the same
  launch-time wiring `volume_binds` already does for platform volumes,
  with a host FUSE mount in place of a plain dir.
- Add `write` (→ `writeFile`), and mount lifecycle (unmount on sever /
  restart — the bridge already exits cleanly on umount).
- Async-ify the op loop if one blocked FUSE op serializing the session
  ever matters (fine for read-mostly consumers at v1).

Nothing here needs a per-tier story: the same host-side bridge serves
gVisor and crun consumers alike (see `../gvisor-fuse` for why).
