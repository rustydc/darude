# Grain state templates: skip first-boot init by cloning

**Status:** design note. Nothing here is implemented. The closest
existing machinery is the package `content_digest` (migration 0022,
`install::manifest_content_digest`) and the supervisor's
readiness/hibernation lifecycle, both of which this design reuses.

(Vocabulary: this note says **template**, not "snapshot" —
`platformd/src/snapshot.rs` already uses that word for the axum-facing
mirror of supervisor state, and "snapshot" also suggests process
checkpointing, which is explicitly out of scope here.)

## Motivation

Grain creation is cheap for first-party Rust grains (milliseconds) and
expensive for the bridged catalog. The cost is **first-boot
initialization**, and it is paid per instance in a platform whose whole
multi-user model multiplies instances: a chat grain per signup, a
forgejo grain per repo, a nodered grain per flow.

`apps/miniflux/start.sh` is the canonical offender. Every new grain
runs `initdb`, polls Postgres to readiness, `createdb`, then miniflux's
full migration chain — several seconds of work whose output is
**byte-identical for every instance of the same package**. forgejo,
grist, and hedgedoc have analogous first-run setup.

The fix: run the package-generic part of first boot **once per package
version**, seal the resulting state directory as a **template**, and
create new instances by **cloning** the template instead of
re-initializing.

What this is *not*: process checkpointing (CRIU / `runsc checkpoint`)
for faster hibernation wake. That is a separate feature with a separate
threat model (secrets serialized in process images) and is deliberately
out of scope.

## The two-phase boot split

The design hinges on one observation about the catalog's boot scripts:
the expensive part of first boot is **owner-independent** and the
per-instance part is **cheap**. In miniflux's case:

```text
template phase (expensive, identical per package version)
  initdb; start postgres; createdb; miniflux migrations
instance phase (cheap, per-instance)
  CREATE_ADMIN with ADMIN_USERNAME=$DARUDE_GRAIN_OWNER
```

So boot splits into two phases, and the split is the entire security
story (below):

- **Template phase** — everything keyed only to the package: datastore
  init, schema migrations, cache warming. Runs once, into the template.
- **Instance phase** — everything keyed to the instance or its owner:
  account creation, generated keys, anything derived from
  `DARUDE_GRAIN_OWNER`. Runs on every instance's first boot, against a
  cloned copy of the template.

Most start scripts are already idempotent first-boot-or-not (miniflux
gates on `PG_VERSION` existing), so the instance phase is usually just
"the existing boot script, which now finds the expensive work
pre-done." The template phase is the new artifact.

## The trap: per-instance identity baked into the template

A naive "boot one instance fully, copy its state dir" is a security
bug, and `start.sh` shows it concretely: a full miniflux boot writes
the **owner's handle** into the database (`CREATE_ADMIN` +
`ADMIN_USERNAME="$DARUDE_GRAIN_OWNER"`). A template captured after full
boot would stamp one user's identity into every clone. forgejo is
worse: its first config write generates `SECRET_KEY`, an internal API
token, and SSH host keys — secrets that, shared across clones, become a
cross-grain impersonation primitive on a platform whose entire point is
that grains do not share authority.

The defense is structural, not procedural:

> **The template build runs ownerless, capless, and egressless.**

The supervisor launches the template build in the normal sandbox shape
for the grain but with **no** `DARUDE_GRAIN_OWNER`, **no** session
bootstrap (no `requires` caps delivered), and **no** egress proxy
socket, regardless of the manifest. Per-instance identity is then not
merely "supposed to be" absent from templates — it is *unavailable* to
the build by construction, the same way a no-egress grain doesn't
"promise" not to use the network.

One residual is procedural and must stay on a checklist: an app that
spontaneously generates entropy-derived secrets during package-generic
init (forgejo's `SECRET_KEY` is exactly this) bakes a *shared* secret
into the template even though no platform identity leaked. Such apps
must move secret generation to the instance phase, or the instance
phase must regenerate them post-clone. This is per-app porting work,
declared by the app author and reviewable in the start script — it
cannot be automated away, which is one reason templates are **opt-in
per grain** (below), never inferred.

(Benign residual, for honesty: non-secret entropy captured at template
time — Postgres' `system_identifier`, for instance — is shared across
clones. Single-node, this is harmless.)

## Identity: templates are keyed by content digest

Same rule as privileged-isolation grants, same reason: an author
controls their manifest, so anything trust-relevant must key on the
**package `content_digest`**, which they cannot hold fixed while
changing content. A template is valid for exactly one
`(content_digest, grain_id)` pair — per *grain*, not per package,
because a multi-grain package (the agent cluster) has one state shape
per grain. A package update changes the digest, so its templates
**fall off** and the next instance creation triggers a fresh template
build. No staleness class exists.

## Mechanism: clone = reflink-or-copy (the filesystem question)

Instantiation is: clone the template directory into
`instances/<id>/state`, then boot normally. The clone primitive is a
**ladder**, not a requirement:

1. **`FICLONE` reflink** per file, when source and destination sit on a
   filesystem that supports it (btrfs, XFS with `reflink=1`, ZFS 2.2+).
   O(metadata), effectively instant.
2. **Byte copy** (`copy_file_range`, falling back to read/write)
   everywhere else — ext4 included.

This is `cp --reflink=auto` semantics, and it is the deliberate answer
to "do we depend on btrfs/XFS?": **no — the dependency is contained to
an opportunistic fast path with identical observable results.** The
savings being bought is *compute* (initdb, migration chains, cache
builds), not bytes; templates are tens of MB, so even the ext4 byte
copy is a fraction of a second against the multi-second cold boot it
replaces.

Two "make the fast path universal" alternatives were considered and
rejected:

- **A loopback btrfs/XFS image for the instances dir** (contain the
  filesystem choice inside a file). Rejected: loop-device attach and
  mount need `CAP_SYS_ADMIN` in the initial namespace, and platformd
  runs unprivileged by design. FUSE does make unprivileged mounting
  possible (userns-root FUSE mounts, kernel ≥ 4.18 — how rootless
  podman does storage), but it doesn't rescue this option: **no
  reflink-capable filesystem has a production FUSE driver** (btrfs-fuse
  is experimental/read-only, XFS and ZFS have none worth using, and
  `fuse2fs` is ext4 — no reflink), so a FUSE-mounted image can't
  provide the one primitive it exists to provide. The FUSE tool that
  *is* production-grade, `fuse-overlayfs`, only re-creates overlay
  semantics for kernels too old for unprivileged kernel overlayfs —
  on our kernels it's a strictly slower version of the bwrap-native
  overlay rejected below, inheriting all of those objections. And any
  FUSE mount puts a userspace daemon in the data path of every grain's
  database I/O for the life of the grain — paying steady-state latency
  and fsync-fidelity risk under Postgres to save a few seconds once at
  boot inverts the trade.
- **overlayfs, mounted by the sandbox** (contain the CoW inside the
  grain's mount namespace). This one genuinely works unprivileged —
  bubblewrap ≥ 0.9 has native `--overlay-src`/`--overlay`, and
  unprivileged overlayfs inside a userns is fine on our kernels — and
  it is the right tool *if templates ever get huge*. Rejected **for
  now** because it breaks a quiet invariant the platform currently
  enjoys: an instance's state dir is **self-contained** (backup = tar
  the dir; delete = rm the dir; platformd never holds a structural
  dependency between instances and anything else). With overlay, every
  instance pins its lowerdir, so templates need refcounting and a GC
  that can never collect a live lowerdir, the backup story needs a
  flatten step, and Postgres-on-overlayfs adds copy-up/fsync caveats.
  Copy keeps instances as plain directories and makes template GC
  trivial: a template with a superseded digest is deletable the moment
  no *build* is using it, because no instance references it after
  clone. Revisit only if a real template outgrows copy.

The clone happens **host-side in platformd** at instance creation
(`install::create_instance`), before any sandbox launches — the
sandbox layers (bwrap argv, OCI config, runsc) are untouched, which
also means the mechanism is identical across isolation tiers.
Compose grains (immich) are out of scope: podman owns their storage.

## The template build: an ordinary boot, denied its instance inputs

Opt-in, per grain, declared by the author:

```yaml
grains:
  - id: main
    runtime: ...
    template: true
```

The build needs **no special entrypoint mode**. It is a normal boot
with the per-instance inputs withheld, stopped cleanly:

1. Spawn the grain exactly as a normal start would, except:
   `DARUDE_GRAIN_OWNER` withheld, every `requires` cap withheld, no
   egress socket, and `DARUDE_TEMPLATE_BUILD=1` set (advisory, below).
2. Wait for the grain's normal **readiness** signal — the supervisor's
   existing socket-appearance check (`http.sock` / `session.sock`),
   which conveniently requires no caps to have been delivered.
3. Stop it through the **hibernation path** (SIGTERM + grace). A
   SIGKILL escalation aborts the build — never seal an unclean stop.
4. Seal the state dir as the template.

The shutdown half of this contract is one hibernating grains already
honor: consistent state after SIGTERM (miniflux's cleanup trap runs
`pg_ctl -m fast stop`, so clones boot without WAL recovery). So
`template: true` asserts a *behavior*, not a code path:

> Booted with no owner and no caps, this grain performs only
> package-generic init — no fallback-identity writes — reaches
> readiness, and shuts down clean on SIGTERM.

`DARUDE_TEMPLATE_BUILD=1` is advisory: a script MAY branch on it to
skip work that is pointless in a build (serving HTTP, starting
bridges) or to exit 0 on its own once init lands — an optimization,
never required.

No `template:` declaration → no template, cold boot every time —
today's behavior, byte-for-byte, for every existing package.

### Why not snapshot an ordinary start "before the handshake"?

The zero-contract version of this idea — start the grain normally and
capture state just before the session handshake, on the theory that
per-instance authority arrives only with the handshake — fails on two
facts:

- **Identity arrives at spawn, not at the handshake.** The owner's
  handle is injected as *environment* (`DARUDE_GRAIN_OWNER`,
  `supervisor.rs`), and miniflux writes the owner's account into
  Postgres during boot, long before readiness. The handshake boundary
  excludes only caps — not identity, not app-generated secrets.
- **There is no clean capture point inside a running boot.** The
  platform observes exactly two moments — spawn and ready (and ready
  is just socket appearance, *after* the entire boot, instance phase
  included). Capturing between them means copying a live Postgres
  data dir: torn pages, WAL recovery baked into every clone, and no
  guarantee generic init has even finished.

The build above is the repaired form of the same instinct: it keeps
"no special build mode" but fixes both holes by **withholding** the
instance inputs instead of trying to outrace them, and by capturing
only after a clean stop.

### Worked example: miniflux

One behavioral change to `start.sh`: run `CREATE_ADMIN` only when
`DARUDE_GRAIN_OWNER` is set — today it falls back to a literal
`owner` account, which a build would bake into every clone. The
template build is then the ordinary script: `initdb`, Postgres up,
`createdb`, miniflux migrations — no admin created — socat binds
`http.sock` (readiness), SIGTERM, the cleanup trap stops Postgres
cleanly, seal. An instance's first boot finds `PG_VERSION` and skips
`initdb`, Postgres starts without recovery, migrations are a version
check, and `CREATE_ADMIN` creates the real owner's account. The saved
work is exactly the expensive half.

## Control plane

Mirror the established grant-table pattern (migration 0024):

```sql
CREATE TABLE grain_templates (
  id              TEXT PRIMARY KEY,
  content_digest  TEXT NOT NULL,        -- package version this template is of
  grain_id        TEXT NOT NULL,        -- which grain within the package
  state_path      TEXT NOT NULL,        -- sealed template dir (platform-owned)
  status          TEXT NOT NULL,        -- 'building' | 'ready' | 'failed'
  created_at      INTEGER NOT NULL,
  UNIQUE (content_digest, grain_id)
);
```

Template dirs live under `data/templates/<digest>/<grain_id>/`,
owned by platformd, **read-only after seal**, never bind-mounted into
any grain — grains only ever receive clones. (A template is platform
state derived from running app code; it is not the app's private state
and no app may reach it.)

Lifecycle:

- **Built lazily**, on the first instance creation that wants one
  (install stays fast; the first launcher pays the build, exactly like
  today's cold boot). One in-flight build per `(digest, grain_id)`;
  concurrent creations wait on it.
- **Build failure → cold boot, loudly.** A failed or timed-out build
  marks the row `failed`, logs at `warn`, and instance creation
  proceeds with today's empty-dir path. Templates are an optimization;
  they are never load-bearing for correctness, and a failure mode must
  not block grain creation.
- **GC**: rows whose digest no longer matches any installed package
  are deletable along with their dirs at any time (clones don't
  reference them). A sweep alongside the hibernation sweep suffices.

## Security invariants (summary)

1. Template builds run **ownerless, capless, egressless** — platform
   identity and authority are structurally absent, not policy-absent —
   and seal only after a clean, SIGTERM-initiated stop.
2. Templates are **immutable after seal** and **platform-owned**;
   grains receive copies, never shared writable state — cloning
   introduces no new cross-grain channel.
3. Templates key on **`content_digest`**, never on author-controlled
   names; package update = automatic invalidation.
4. Template failure **fails open to cold boot** (an availability
   optimization may not become a launch denial), and the build's
   stdout/stderr land in the normal supervisor logs for review.
5. App-generated secrets during package-generic init are the named
   residual: moving them to the instance phase is part of declaring
   `template: true`, reviewable in the start script.

## Build order

```text
1. migration 0024 + broker accessors (template_for / begin_build /
   seal / fail), unit-tested against the grant-table pattern.
2. clone primitive in platformd: reflink-per-file with byte-copy
   fallback, unit-tested on tmpfs (copy path) at minimum.
3. supervisor: template-build launch mode (withheld owner / caps /
   egress, ready → SIGTERM → seal, abort on grace-kill escalation,
   single-flight per digest).
4. create_instance: consult grain_templates, clone-or-coldboot.
5. miniflux as the proving app (the one-line CREATE_ADMIN owner
   gate); e2e: second instance of the same package boots without
   running initdb (assert on the supervisor log + boot latency).
6. ports for forgejo (must move SECRET_KEY/host-key generation to the
   instance phase — the checklist case), grist, hedgedoc.
7. GC sweep for superseded digests.
```
