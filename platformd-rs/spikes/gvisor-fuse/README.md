# Spike: FUSE as a grain filesystem-consumer, per isolation tier

**Question.** The `docs/fs-caps.md` v2 mount plane wants a grain to mount
another grain's `fs.v1` as a real POSIX path (`fs-bridge` → FUSE →
kernel), so apps that can't speak capnp — Jellyfin seeking a media file,
sqlite mmapping a db — get an ordinary directory. The make-or-break
unknown: does this work under gVisor (the default untrusted tier), and
does the historically shaky **mmap** path survive.

**Answer: mount host-side.** Where the FUSE client runs decides
everything, and the winning arrangement works on both tiers:

| Arrangement | gVisor | crun / host kernel |
| --- | --- | --- |
| **FUSE mounted *inside* the sandbox** (`run-spike.sh`) | ❌ basic ops fail via `fuser`; mmap unimplemented (#3234) | ✅ full, mmap incl. |
| **Host dir bind-mounted in** = a volume (`gofer-mmap.sh`) | ✅ **mmap works** (PRIVATE+SHARED) | ✅ |
| **Host FUSE mount bind-mounted in** (`hostfuse-gofer-mmap.sh`) | ✅ **mmap works**, `FUSE_READ`s reach the host server | ✅ |

So: run the FUSE client **host-side** (supervisor), expose the result
through the gofer, and gVisor treats it as an ordinary file — the
in-sandbox FUSE gaps never come up. The three harnesses map the whole
space; details below.

**The in-sandbox result (still recorded, since `run-spike.sh` tests it):
the host kernel serves a full FUSE consumer; a naïve `fuser` mount under
gVisor does not — but that's only partly a real gVisor limit, and it no
longer matters given host-side mounting wins.**

| Tier | mount(2) | INIT | getattr / readdir / read | mmap |
| --- | --- | --- | --- | --- |
| **crun / host kernel** (`native` leg) | ✅ | ✅ | ✅ | ✅ |
| **gVisor / runsc** (in-sandbox, via `fuser`) | ✅ | ✅ | ❌ ENOSYS/EINVAL | ❌ (unimplemented upstream) |

**What is firm.** `mmap`-over-FUSE is **unimplemented in gVisor** —
upstream issue [#3234](https://github.com/google/gvisor/issues/3234) is
still open. So a FUSE mount under the gVisor tier can't serve mmap-ing
consumers (media servers, sqlite) regardless of this spike. The host
kernel (crun tier, verified by the native leg) serves everything,
including mmap.

**What is NOT settled — read before citing this.** The gVisor
getattr/readdir/read failures here are via the Rust `fuser` library,
and they **contradict gVisor's own docs**, which say in-sandbox FUSE
"works the same as FUSE on a regular Linux system"
([gvisor.dev/docs/user_guide/fuse](https://gvisor.dev/docs/user_guide/fuse/)).
The most likely cause is a `fuser`↔gVisor FUSE **protocol/opcode
mismatch** (gVisor validates FUSE_INIT and its fusefs has documented
rough edges — dentry ref leak
[#4074](https://github.com/google/gvisor/issues/4074), MS_NODEV support
added late), not a fundamental "gVisor can't readdir." And gVisor has a
**second FUSE mode this spike does not test** — an external server over
a `--pass-fd` `SOCK_SEQPACKET` socketpair (raw FUSE protocol, no
`/dev/fuse`), which may well serve a consumer under gVisor and is a
better fit for our provider-grain shape besides.

So treat this spike as: (1) proof the host-kernel path works end to end,
mmap included; (2) confirmation that mmap-over-FUSE is out on gVisor; and
(3) a **red flag, not a verdict**, on gVisor in-sandbox FUSE for the
basic ops — the follow-ups below are what would actually settle it.

## The companion result: gofer-backed mmap works on gVisor

`gofer-mmap.sh` tests the **other** path — the supervisor bind-mounts a
plain host directory into the sandbox (exactly what a platform *volume*
is) and the app mmaps a file through gVisor's gofer/directfs, with no
in-sandbox FUSE. Result: **gVisor mmaps it, `MAP_PRIVATE` and
`MAP_SHARED` both**, matching the native control.

```
  gvisor| MAP_PRIVATE OK   MAP_SHARED OK   GOFER_MMAP_OK
  native| MAP_PRIVATE OK   MAP_SHARED OK   GOFER_MMAP_OK
```

So #3234 (unimplemented FUSE mmap) is **specific to in-sandbox FUSE**,
where the sentry is the FUSE client. It does **not** touch host-mounted,
gofer-exposed files — the same machinery gVisor uses to mmap
executables. Design consequences:

- **Platform volumes are fully mmap-capable on the gVisor tier today.**
  Media servers and sqlite over a volume work; no crun requirement.
- **Grain-served providers mount host-side — VERIFIED**
  (`hostfuse-gofer-mmap.sh`). Run the `fs-bridge` (FUSE client) on the
  supervisor, mount the provider's `fs.v1` as a host FUSE mount, and
  bind-mount *that* into the consumer via the gofer. A gVisor sandbox
  then mmaps a file **backed by a host FUSE fs**, `MAP_PRIVATE` and
  `MAP_SHARED` both, and the page faults reach the host FUSE server as
  `FUSE_READ` (64 reads covering the 4 MiB, observed with `FUSE_TRACE=1`
  server-side). So the in-sandbox FUSE gaps — the `fuser` basic-op
  failure and #3234's missing mmap — are **moot**: don't mount
  in-sandbox.

## Bottom line

**Host-side mounting is the path, and it unifies the tiers.** Whether a
consumer runs under gVisor or crun, mount the FUSE client host-side and
expose the result through the gofer; the sandbox gets ordinary file
semantics, mmap included. Volumes (plain host dirs) already do this;
grain-served providers do the same with a host-side `fs-bridge`. The
in-sandbox FUSE mode — with gVisor's basic-op friction and its
unimplemented mmap (#3234) — is not needed, so those loose ends
(`fuser` vs go-fuse, the `--pass-fd` socketpair mode) don't block the
design. The only cost of host-side mounting is that the `fs-bridge`
process runs supervisor-side rather than inside the consumer sandbox.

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

4. **Under gVisor, `fuser`'s mount INITs but the consumer's VFS ops
   don't reach the server.** With `FUSE_TRACE=1` the server prints `init
   called` and a single mount-time `getattr ino=1`, then **nothing** —
   the consumer's `stat`/`readdir`/`read`/`mmap` never reach the server;
   the sentry answers them itself with ENOSYS/EINVAL. The native leg,
   same binary, drives every callback and passes — so the server + tests
   are correct and the gap is on the gVisor side of *this* path. But per
   "What is NOT settled" above, that gap is probably a `fuser`↔gVisor
   protocol mismatch, not a blanket "gVisor won't forward FUSE ops":
   gVisor's docs claim in-sandbox FUSE works like Linux, and the
   untested socketpair mode and a go-fuse server are the way to tell
   which. (mmap is the exception — genuinely unimplemented, #3234.)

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

- **Platform volumes (v1, shipped)** use plain bind mounts and are
  unaffected — they don't touch FUSE.
- **The v2 FUSE consumer bridge works on the crun (host-kernel) tier
  today** — a grain that mounts a grain-served `fs.v1` there holds
  `CAP_SYS_ADMIN` and gets a full mount, mmap included.
- **Whether the gVisor tier can also mount is open**, pending the
  follow-ups above (go-fuse/raw-protocol retry, and the socketpair
  mode). Even if it can, **mmap stays out on gVisor** until #3234, so an
  mmap-ing consumer is crun-tier regardless.
- In all cases a gVisor grain holding an `fs.v1` cap gets the capnp face
  (list/read/search as agent tools) whether or not it can also mount.
- The **provider** side is unaffected in every case — it only serves a
  socket, no FUSE, and already works today.
