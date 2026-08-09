# Spike: FUSE as a grain filesystem-consumer, per isolation tier

**Question.** The `docs/fs-caps.md` v2 mount plane wants a grain to mount
another grain's `fs.v1` as a real POSIX path (`fs-bridge` → FUSE →
kernel), so apps that can't speak capnp — Jellyfin seeking a media file,
sqlite mmapping a db — get an ordinary directory. FUSE is a
**consumer-side** mechanism (only the side that needs the path mounts
anything). The make-or-break unknown flagged in the doc: **does a
userspace FUSE server work inside our sandboxes** — specifically under
gVisor (the default untrusted tier), and does the historically shaky
**mmap-over-FUSE** path survive.

**Result: a clean tier split.**

| Tier | mount(2) | INIT | getattr / readdir / read / mmap |
| --- | --- | --- | --- |
| **crun / host kernel** (`native` leg) | ✅ | ✅ | ✅ **all four, incl. mmap** |
| **gVisor / runsc** | ✅ | ✅ | ❌ **ENOSYS / EINVAL** |

So: **grain-served mounts are viable on the host-kernel (crun) tier and
NOT on the gVisor tier today.** That's exactly the fallback
`docs/fs-caps.md` anticipated — gVisor consumers use the capnp `fs.v1`
face (agent-usable, not mountable); real mounts are a crun-tier feature.

## What the spike does

One self-contained binary (`fuse-spike`) plays **both** ends inside one
sandbox — the point is the kernel FUSE boundary in the middle, not an RPC
transport. A background thread serves a tiny read-only fs (a dir, a small
file, and a 4 MiB deterministic file) mounted via the `mount(2)` syscall
(fuser with libfuse **off**, so it mounts by syscall, not the absent
`fusermount` helper). The main thread is the consumer and runs the ops a
mounted grain filesystem must support, each a distinct FUSE code path:

- **getattr** — `stat` the tree (FUSE_GETATTR)
- **readdir** — the listing a browser/agent walks (FUSE_OPENDIR + READDIR)
- **read** — the full 4 MiB, many FUSE_READ round trips, every byte verified
- **mmap** — page faults serviced by FUSE_READ through the runtime's
  memory manager; verified sequentially **and** with a back-to-front
  one-byte-per-page sweep so readahead can't mask a broken fault path

`run-spike.sh` builds the binary, assembles a readonly rootfs + a
runtime-agnostic OCI bundle, and runs the **same bundle** under runsc and
(best-effort) crun, plus a native host-kernel run as the authoritative
control. It PASSES when it confirms the split (host serves a full
consumer; gVisor does not).

```
$ ./run-spike.sh
  gvisor:  SPIKE_PARTIAL     # mount+init ok; getattr/readdir/read/mmap ENOSYS
  native:  SPIKE_OK          # all four ops, incl. mmap, verified
  crun:    N/A (skip)        # hybrid-cgroup host; see below
SPIKE PASS: FUSE consumer works on the host-kernel path (native)
            and is NOT served by gVisor's sentry — the documented tier split.
```

## The findings, in order (each cost a debugging round)

1. **FUSE is default-on in this runsc** (`release-20260727.0`). The old
   `--fuse` global flag is `DEPRECATED … no effect (default true)`, and
   `/dev/fuse` is present in the guest — no special flag needed.

2. **mount(2) needs `CAP_SYS_ADMIN`** (sandbox-scoped, not host root).
   Without it the syscall is EPERM. fuser then *masked* this: on EPERM it
   silently retries via the `fusermount` binary, which isn't installed,
   surfacing as a misleading `ENOENT`. The bundle grants `CAP_SYS_ADMIN`
   — the real design's `fs-bridge` grain would declare it in its manifest
   caps (as workspace grains declare `CAP_SETUID`), or the supervisor
   would set the mount up around the grain. Either way, **mounting is a
   held capability**, which is on-theme.

3. **fuser's `FSName` breaks under gVisor.** fuser passes it as the
   mount(2) `source`; a real kernel ignores source for fuse, but the
   sentry resolves it as a path and ENOENTs a bare label. Omit it →
   source stays `/dev/fuse`.

4. **gVisor mounts + INITs but does not serve VFS ops.** With
   `FUSE_TRACE=1` the server prints `init called` and a single mount-time
   `getattr ino=1`, then **nothing** — the consumer's `stat`/`readdir`/
   `read`/`mmap` never reach the server; the sentry answers them itself
   with ENOSYS/EINVAL. gVisor establishes the FUSE connection but its VFS
   layer doesn't forward the operations a consumer actually makes. The
   native leg, same binary, drives every callback and passes — proving
   the server + tests are correct and isolating the gap to gVisor.

## Caveats / notes

- **crun self-skips here.** This host has a hybrid cgroup v1+v2 layout;
  crun aborts container creation with *"cgroups in hybrid mode not
  supported"* — the identical condition `scripts/e2e-crun-rs.sh` skips
  on. crun doesn't intercept FUSE (it's the host kernel), so the
  **native** run is a faithful stand-in for the crun tier's FUSE path.
  On a pure-cgroup-v2 host the crun leg runs and is expected `SPIKE_OK`.
- **Re-check on runsc upgrades.** If a future gVisor serves FUSE VFS ops,
  the gVisor leg flips to `SPIKE_OK` and the harness prints a NOTE to
  revisit `docs/fs-caps.md` — gVisor-tier mounts would then be on the
  table.
- Diagnostics: `FUSE_TRACE=1` prints server-side callbacks (the
  load-bearing evidence for finding #4); `FUSE_MOUNT_MATRIX=1` tries a
  matrix of raw `mount(2)` variants (how finding #2's EPERM was found).

## Bearing on the design

`docs/fs-caps.md` staging is unchanged and now evidence-backed:

- **Platform volumes (v1, shipped)** use plain bind mounts and are
  unaffected — they don't touch FUSE.
- **The v2 FUSE consumer bridge is a crun-tier feature.** A grain that
  mounts a grain-served `fs.v1` must run host-kernel (crun) and hold
  `CAP_SYS_ADMIN`. gVisor grains that hold an `fs.v1` cap still get the
  capnp face (list/read/search as agent tools), just not a mountpoint.
- The **provider** side is unaffected in every case — it only serves a
  socket, no FUSE, and already works today.
