# Grain state templates: skip first-boot init by cloning

**Status:** implemented (capture + clone + the miniflux opt-in):
migration `0024_state_templates`, broker accessors, the clone
primitive + build orchestration in `platformd/src/state_templates.rs`,
the supervisor build mode + trigger, and the clone hook in
`install::create_instance`. Remaining: the GC sweep for superseded
digests, an admin surface, and the forgejo/grist/hedgedoc ports
(build-order list at the bottom).

(Vocabulary: this note says **template**, not "snapshot" —
`platformd/src/snapshot.rs` already uses that word for the axum-facing
mirror of supervisor state, and "snapshot" also suggests process
checkpointing, which is explicitly out of scope here. In code the
feature is **state template** — manifest key `state_template`, table
`state_templates` — because "template grain" already means a
non-`auto_start` grain instantiated via the Spawn cap.)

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

Boot splits into two phases, and the split is the entire security
story (below):

- **Template phase** — everything keyed only to the package: datastore
  init, schema migrations, app-local constant accounts (miniflux's
  pinned `miniflux` account, forgejo's `forgejo.grain` namespace),
  cache warming. Runs once, into the template.
- **Instance phase** — everything keyed to the instance: per-instance
  generated secrets, and nothing else for most of the catalog. Runs on
  every instance's first boot, against a cloned copy of the template.

Since the generic-ownership change, grains are **owner-agnostic by
platform rule**: no platform identity reaches a grain's environment at
spawn (identity is per-request headers and the per-session handshake
`Principal`, rights come from the grant). That makes the catalog's
boot scripts package-generic end to end — miniflux's entire first boot
(initdb, migrations, the constant account) is template phase. And the
scripts are already idempotent first-boot-or-not (miniflux gates on
`PG_VERSION` existing), so the instance phase is usually just "the
existing boot script, which finds the expensive work pre-done." The
template phase is the new artifact.

## The trap: per-instance state baked into the template

A naive "boot one instance fully, copy its state dir" risks stamping
one instance's private material into every clone. The platform closes
the *identity* half of this structurally: grains are owner-agnostic
(the generic-ownership rule — no platform identity in a grain's
environment, ever), and the template build additionally runs **capless
and egressless**: **no** session bootstrap (no `requires` caps
delivered) and **no** egress proxy socket, regardless of the manifest.
Per-instance authority is then not merely "supposed to be" absent from
templates — it is *unavailable* to the build by construction, the same
way a no-egress grain doesn't "promise" not to use the network.

The residual is *secrets*, and it is procedural — it must stay on a
checklist: an app that spontaneously generates entropy-derived secrets
during package-generic init bakes a **shared** secret into the
template. forgejo is the concrete case: its first config write
generates `SECRET_KEY` and an internal API token — shared across
clones, those become a cross-grain impersonation primitive on a
platform whose entire point is that grains do not share authority.
Such apps must move secret generation to the instance phase, or the
instance phase must regenerate them post-clone. This is per-app
porting work, declared by the app author and reviewable in the start
script — it cannot be automated away, which is one reason templates
are **opt-in per grain** (below), never inferred.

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
    state_template: true   # top-level key on a flat manifest
```

The build needs **no special entrypoint mode**. It is a normal boot
with the per-instance inputs withheld, stopped cleanly
(`state_templates.rs::run_build`, through the ordinary
`start_instance`):

1. Spawn the grain exactly as a normal start would — a synthetic,
   never-persisted instance row — except: every `requires` cap
   withheld (no grant rows exist for the synthetic id), egress forced
   off, and `DARUDE_TEMPLATE_BUILD=1` set (advisory, below). (Nothing
   identity-shaped needs withholding — grains never receive platform
   identity at spawn.)
2. Wait for the grain's normal **readiness** signal — the supervisor's
   existing socket-appearance check (`http.sock` / `session.sock`),
   which conveniently requires no caps to have been delivered.
3. Stop it through the **hibernation path** (SIGTERM + grace). A
   SIGKILL escalation aborts the build, and sealing additionally
   requires the entrypoint to have **exited 0** — death by signal
   means whatever was mid-write is on disk. Never seal an unclean
   stop.
4. Seal: move the state dir to
   `data/templates/<digest>/<grain>/` and flip the row to `ready`.

One mechanical discovery made this real: **bwrap does not forward
signals.** A SIGTERM to the recorded pid (the bwrap monitor) just tore
the pidns down, SIGKILLing the entrypoint before any trap ran — so no
bwrap grain had ever actually seen the hibernation SIGTERM. The
supervisor now delivers graceful stops to the grain entrypoint itself
(descending the procfs child chain past bwrap's monitor and its pid-1
init, `supervisor::sigterm_grain`), which fixes clean shutdown for
hibernation generally, not just for builds. With that, the shutdown
half of this contract is one hibernating grains already honor:
consistent state after SIGTERM (miniflux's cleanup trap runs
`pg_ctl -m fast stop`, so clones boot without WAL recovery). So
`state_template: true` asserts a *behavior*, not a code path:

> Booted with no caps, this grain performs only package-generic init,
> reaches readiness, and shuts down clean on SIGTERM — and nothing it
> writes unprompted is a per-instance secret.

`DARUDE_TEMPLATE_BUILD=1` is advisory: a script MAY branch on it to
skip work that is pointless in a build (serving HTTP, starting
bridges) or to exit 0 on its own once init lands — an optimization,
never required.

No `state_template:` declaration → no template, cold boot every time —
today's behavior, byte-for-byte, for every existing package.

### Why not snapshot an ordinary start "before the handshake"?

The zero-contract version of this idea — start the grain normally and
capture state just before the session handshake, on the theory that
everything per-instance arrives only with the handshake — fails on two
facts:

- **The handshake boundary excludes only caps.** App-generated secrets
  (forgejo's `SECRET_KEY`) land in state during boot, before readiness,
  with no platform involvement at all. (Historically the owner's handle
  also arrived at spawn as `DARUDE_GRAIN_OWNER` env — that hole was
  closed platform-wide by the generic-ownership change, which is what
  shrank the leak surface to secrets alone.)
- **There is no clean capture point inside a running boot.** The
  platform observes exactly two moments — spawn and ready (and ready
  is just socket appearance, *after* the entire boot). Capturing
  between them means copying a live Postgres data dir: torn pages, WAL
  recovery baked into every clone, and no guarantee generic init has
  even finished.

The build above is the repaired form of the same instinct: it keeps
"no special build mode" but fixes both holes by **withholding** the
caps instead of trying to outrace them, capturing only after a clean
stop, and making the secrets residual an explicit author assertion.

### Worked example: miniflux

Zero script changes. Since the generic-ownership change, miniflux's
entire boot is package-generic: `initdb`, Postgres up, `createdb`,
miniflux migrations, and `CREATE_ADMIN` for the constant app-local
`miniflux` account (no platform identity involved). The template build
is the ordinary script run to readiness (socat binds `http.sock`),
SIGTERM, the cleanup trap stops Postgres cleanly, seal — account
included. An instance's first boot finds `PG_VERSION` and skips
`initdb`, Postgres starts without recovery, migrations are a version
check, and `CREATE_ADMIN` no-ops (the account is in the template). The
saved work is the entire init sequence.

## Control plane

Mirror of the established grant-table pattern
(`0024_state_templates.sql`):

```sql
CREATE TABLE state_templates (
  id              TEXT PRIMARY KEY,
  content_digest  TEXT NOT NULL,        -- package version this template is of
  grain_id        TEXT NOT NULL,        -- which grain within the package
  state_path      TEXT NOT NULL,        -- sealed template dir ('' until sealed)
  status          TEXT NOT NULL,        -- 'building' | 'ready' | 'failed'
  created_at      INTEGER NOT NULL,
  UNIQUE (content_digest, grain_id)
);
```

Template dirs live under `data/templates/<digest>/<grain_id>/`,
owned by platformd, **immutable after seal**, never bind-mounted into
any grain — grains only ever receive clones. (A template is platform
state derived from running app code; it is not the app's private state
and no app may reach it.)

Lifecycle — capture is at **first launch, synchronously, and it is
REQUIRED** (decided: no cold-boot fallback):

- **Not at install ("seed") time** — install would pay a full app boot
  per catalog package (dev-setup installs the whole catalog), and an
  eager build for a never-instantiated package is pure waste.
- **The first launch builds and waits.** The install/launch handlers
  dispatch `EnsureStateTemplates` to the supervisor and await it
  before `create_instance`; the first launcher pays roughly the cold
  boot it replaces, and **every instance — the first included — is a
  clone**. Concurrent launches coalesce on the single-flight claim
  (the `UNIQUE (content_digest, grain_id)` insert) and await the
  in-flight build.
- **Build failure → the launch fails, loudly.** A failed build (never
  ready, nonzero exit, SIGKILL escalation) marks the row `failed` and
  the launch returns the build error; **no instance is created**. A
  silent cold-boot fallback would hide template breakage as a mere
  slowdown — and a cold boot is state-equivalent, so loudness is the
  entire point of refusing it. Failed rows are **reclaimable**: the
  next launch attempt re-claims and retries, so recovery is
  user-driven (fix the app, launch again) with no doomed background
  boots. A platformd crash mid-build leaves a `building` row, failed
  by a startup sweep. (Spawn-path creation of a `state_template`
  grain likewise hard-fails if no sealed template exists yet.)
- **GC** (not yet wired): rows whose digest no longer matches any
  installed package are deletable along with their dirs at any time
  (clones don't reference them). A sweep alongside the hibernation
  sweep suffices.

## Security invariants (summary)

1. Template builds run **capless and egressless** (and ownerless for
   free — grains never receive platform identity at spawn): authority
   is structurally absent, not policy-absent. Seal only after a clean,
   SIGTERM-initiated stop.
2. Templates are **immutable after seal** and **platform-owned**;
   grains receive copies, never shared writable state — cloning
   introduces no new cross-grain channel.
3. Templates key on **`content_digest`**, never on author-controlled
   names; package update = automatic invalidation.
4. Template failure **fails the launch loudly** — no silent cold-boot
   fallback (decided: a fallback hides breakage as a slowdown; cold
   boot is state-equivalent, so the refusal buys pure visibility). The
   build's stdout/stderr land in the normal supervisor logs, the
   launch error names the cause, and the next launch attempt retries.
5. App-generated secrets during package-generic init are the named
   residual: moving them to the instance phase is part of declaring
   `state_template: true`, reviewable in the start script.

## Build order

```text
1. ✅ migration 0024 + broker accessors (begin/seal/fail/ready +
   stale-build sweep), unit-tested against the grant-table pattern.
2. ✅ clone primitive (state_templates::clone_dir): FICLONE-per-file
   with byte-copy fallback, symlinks + modes preserved; unit-tested.
3. ✅ supervisor build mode: synthetic row through start_instance
   (withheld caps / egress, DARUDE_TEMPLATE_BUILD=1), ready → SIGTERM
   → seal, refuse on SIGKILL escalation or nonzero exit, single-flight
   per digest. Includes the graceful-stop fix: SIGTERM is delivered to
   the grain entrypoint (procfs walk past bwrap), not the bwrap
   monitor — benefiting hibernation platform-wide.
4. ✅ create_instance: consult state_templates, clone-or-coldboot.
5. ✅ miniflux opted in (one trap-shape fix: bash exits 143 on an
   untrapped TERM even when the EXIT trap ran, and sealing requires
   exit 0 — so the script now traps TERM explicitly and exits 0 after
   cleanup). Verified live: build sealed after a clean trap-handled
   SIGTERM; instances clone (identical state marker, no re-init); an
   unclean-stop build refused to seal and the LAUNCH failed with the
   build error (zero instances created), and a retry after fixing the
   app reclaimed the failed row and sealed. Remaining: a checked-in
   e2e script asserting the same.
6. ✅ ports for forgejo, grist, hedgedoc — each demonstrates one
   pattern, all share the trap-TERM-exit-0 shape from (5):
   - forgejo: the **build-trap scrub** for self-written secrets —
     app.ini (generated SECRET_KEY / INTERNAL_TOKEN / oauth2 JWT) is
     deleted by the build's TERM trap and regenerated per instance;
     nothing in the build-time DB derives from those secrets, and
     ROOT_URL is per-instance so regeneration is also correct.
   - grist: **deferred readiness** — normally it binds http.sock the
     moment the port is up (to dodge the 30s readiness deadline on a
     30s+ first boot), but in build mode that would seal a
     mid-bootstrap home DB, so the build defers the socket until
     provisioning completes; the supervisor gives template builds a
     180s readiness budget for exactly this.
   - hedgedoc: the **throwaway secret** — build mode uses an
     unpersisted session-signing secret, so each instance generates
     its own on first boot (no shared cookie-forging key).
   All three patterns verified live through a synthetic app combining
   them (template sealed with secrets absent/scrubbed; clone
   re-generated unique per-instance secrets; 35s-deferred readiness
   sealed fine). The real apps' builds are exercised by dev usage —
   their dists aren't built in CI.
7. GC sweep for superseded digests + admin surface (list / clear-
   failed / privileged count, like the isolation panel).
```
