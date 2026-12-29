# Grain state templates: skip first-boot init by cloning

**Status:** implemented. State templates are **package-build
artifacts**: `platformd build-state-template <app-dir>` seals a grain's
first-boot state into the package's shipped `template/` dir
(`apps/<x>/fetch.sh` runs it after packing the image), and instance
creation clones that dir directly (`install::create_instance`). There is
**no runtime build** and no broker table — migration
`0029_drop_state_templates` removed the original `state_templates` table.
miniflux, forgejo, grist, hedgedoc, outline, and mealie are ported (mealie
is the worked example of the `state/`-vs-`run/` secret rule below: its
generated `.secret`/`.session_secret` live behind symlinks into a run/
subdir, so the seal carries only dangling links). The template-less
catalog is template-less deliberately: memos/nodered/rustpad first-boot
in seconds, wave's cost is JVM startup (per boot, not first-boot), and
photoprism awaits its first live run. Remaining: a GC sweep for
superseded shipped templates and an admin surface.

This note is the single source of truth for the template feature **and**
the one startup flow it rides on (readiness, the `http.sock`/`platform.sock`
split, and where per-instance secrets live). It supersedes the earlier
`grain-init-simplification.md`.

(Vocabulary: **template**, not "snapshot" — `platformd/src/snapshot.rs`
already uses that word for the axum-facing mirror of supervisor state, and
"snapshot" also suggests process checkpointing, which is explicitly out of
scope. In code the feature is the manifest key `template: <dir>` on a
grain; "template grain" separately means a non-`auto_start` grain
instantiated via the Spawn cap — unrelated.)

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
version**, seal the resulting state directory as a **template**, ship it
inside the package, and create new instances by **cloning** the template
instead of re-initializing.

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
  cache warming. Runs once, at package-build time, into the template.
- **Instance phase** — everything keyed to the instance: per-instance
  generated secrets, and nothing else for most of the catalog. Runs on
  every instance's first boot, against a cloned copy of the template.

Since the generic-ownership change, grains are **owner-agnostic by
platform rule**: no platform identity reaches a grain's environment at
spawn (identity is per-request headers and the per-session
`initSession` principal, rights come from the grant). That makes the catalog's
boot scripts package-generic end to end — miniflux's entire first boot
(initdb, migrations, the constant account) is template phase. And the
scripts are already idempotent first-boot-or-not (miniflux gates on
`PG_VERSION` existing), so the instance phase is usually just "the
existing boot script, which finds the expensive work pre-done."

Crucially, the app runs **one startup flow** for both phases. It never
learns whether it is building a template or booting an instance: there
is no `DARUDE_TEMPLATE_BUILD` env and no build-mode branch. A template
build is an ordinary boot the platform stops and seals (below); a clone
boot is the same script finding its work pre-done.

## Where the boundary lives: `state/` vs `run/`

Each instance has two platform-managed dirs, and the split between them
**is** the template boundary:

- **`state/`** — persistent, **sealed into the template**. The
  shareable, package-generic provisioned data (the home DB, the repo,
  the constant account).
- **`run/`** — per-instance, **never sealed**, holds sockets, pidfiles,
  and **secrets**. It is recreated empty for every fresh instance
  (a clone starts with an empty `run/`) but persists across restarts of
  the same instance.

A per-instance secret only ends up shared across clones if an app writes
it into `state/`. The rule, therefore: **per-instance secrets live in
`run/`**, referenced from `state/`-resident config by path. Because
`run/` is never sealed, such a secret is *never present* in a template —
not scrubbed out afterward, simply never there. Because `run/` persists
per instance, a generate-if-absent secret survives restarts; because a
clone's `run/` starts empty, each clone mints its own.

This dissolves the only hard part of templating. There is no tension
with "no per-instance authority before registration": that rule forbids
the *platform* from delivering instance **authority** pre-registration. A
grain **self-generating** per-instance **entropy** into `run/` at boot is
local randomness, not platform-delivered authority, and is fine.

## The trap: per-instance state baked into the template

A naive "boot one instance fully, copy its state dir" risks stamping
one instance's private material into every clone. The platform closes
the *identity* half structurally: grains are owner-agnostic (no platform
identity in a grain's environment, ever), and the template build runs
**capless and egressless** — **no** caps delivered (no grant rows exist
for the synthetic build instance) and **no** egress proxy or UDP listener sockets,
regardless of the manifest. Per-instance authority is then not "supposed to be" absent
from templates — it is *unavailable* to the build by construction, the
same way a no-egress grain doesn't "promise" not to use the network.

The residual is *secrets*, and the `state/`-vs-`run/` rule handles it
structurally rather than procedurally. forgejo is the concrete case: its
first boot generates `SECRET_KEY` and `INTERNAL_TOKEN`. Written inline
into `app.ini` (which lives in `state/`), those would be **shared**
across clones — a cross-grain impersonation primitive. The fix is to
write the secret **values** into `run/` and keep only a `*_URI`
reference in the `state/` config (worked example below). No scrub, no
build-mode branch.

(Benign residual, for honesty: non-secret entropy captured at template
time — Postgres' `system_identifier`, for instance — is shared across
clones. Single-node, this is harmless.)

## Identity: a template is content-addressed by its package

An author controls their manifest, so anything trust-relevant must key
on package **content**, which they cannot hold fixed while changing it.
The template ships *inside the package* (`apps/<x>/template/`), so it is
content-addressed by construction: a package change is a package
rebuild, and `fetch.sh` rebuilds the template in the same step that
repacks the image. A template is valid for exactly one
`(package content, grain)` pair — per *grain*, not per package, because
a multi-grain package has one state shape per grain. No staleness class
exists: there is no way to ship new code with a stale template, because
the template is part of the shipped code.

(The build's intermediate seal lands under `data/templates/<digest>/<grain>/`
in the throwaway build dir; the CLI then clones it into the package's
`template/` path. Only the in-package copy is shipped.)

## Mechanism: clone = reflink-or-copy (the filesystem question)

Instantiation is: clone the shipped `template/` dir into
`instances/<id>/state`, then boot normally. The clone primitive
(`state_templates::clone_dir`) is a **ladder**, not a requirement:

1. **`FICLONE` reflink** per file, when source and destination sit on a
   filesystem that supports it (btrfs, XFS with `reflink=1`, ZFS 2.2+).
   O(metadata), effectively instant.
2. **Byte copy** everywhere else — ext4 included.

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
  runs unprivileged by design. FUSE makes unprivileged mounting possible
  (userns-root FUSE mounts, kernel ≥ 4.18 — how rootless podman does
  storage), but it doesn't rescue this option: **no reflink-capable
  filesystem has a production FUSE driver** (btrfs-fuse is
  experimental/read-only; XFS and ZFS have none worth using; `fuse2fs`
  is ext4 — no reflink), so a FUSE-mounted image can't provide the one
  primitive it exists to provide. And any FUSE mount puts a userspace
  daemon in the data path of every grain's database I/O for the life of
  the grain — paying steady-state latency and fsync-fidelity risk under
  Postgres to save a few seconds once at boot inverts the trade.
- **overlayfs, mounted by the sandbox** (contain the CoW inside the
  grain's mount namespace). This genuinely works unprivileged
  (bubblewrap ≥ 0.9 native `--overlay`, unprivileged overlayfs in a
  userns), and is the right tool *if templates ever get huge*. Rejected
  **for now** because it breaks a quiet invariant the platform enjoys:
  an instance's state dir is **self-contained** (backup = tar the dir;
  delete = rm the dir; no structural dependency between instances and
  anything else). With overlay, every instance pins its lowerdir, so
  templates need refcounting and a GC that can never collect a live
  lowerdir, backup needs a flatten step, and Postgres-on-overlayfs adds
  copy-up/fsync caveats. Copy keeps instances as plain directories and
  makes template GC trivial. Revisit only if a real template outgrows
  copy.

The clone happens **host-side in platformd** at instance creation
(`install::create_instance`), before any sandbox launches — the sandbox
layers (bwrap argv, OCI config, runsc) are untouched, so the mechanism
is identical across isolation tiers. Grains are out of
scope: podman owns their storage.

## The template build: one ordinary boot, denied its instance inputs

Opt-in, per grain, by declaring a template directory:

```yaml
runtime: ...
template: template   # path (rel. to the app dir) for the sealed state
```

`platformd build-state-template <app-dir>` (run by `fetch.sh` at package
build) spins up a throwaway platformd in a temp data dir, installs the
app, and for each grain that declares `template:` runs the ordinary
supervisor boot path, sealing the result into the package
(`build_for_grain` → `run_build` → `drive_build`):

1. Spawn the grain exactly as a normal start would — a synthetic,
   never-persisted instance row — except: every `requires` cap withheld
   (no grant rows exist for the synthetic id) and egress forced off.
   (Nothing identity-shaped needs withholding — grains never receive
   platform identity at spawn.)
2. Wait for the grain's normal **readiness** signal (next section). For
   an RPC grain that is its `registerGrain` call, made *last*, after
   first-boot provisioning — so "ready" means "fully provisioned," and is
   the seal trigger with no separate marker. Builds get a 180s readiness budget
   (provisioning can exceed the normal 30s, e.g. grist).
3. Stop through the **hibernation path** (SIGTERM + grace). A SIGKILL
   escalation aborts the build, and sealing additionally requires the
   entrypoint to have **exited 0** — death by signal means whatever was
   mid-write is on disk. Never seal an unclean stop.
4. Seal the `state/` dir; the CLI clones it into the package's
   `template/` path.

One mechanical fact made the clean stop real: **bwrap does not forward
signals.** A SIGTERM to the recorded pid (the bwrap monitor) just tore
the pidns down, SIGKILLing the entrypoint before any trap ran. The
supervisor now delivers graceful stops to the grain entrypoint itself
(descending the procfs child chain past bwrap's monitor and pid-1 init;
runsc grains use the OCI `kill` subcommand), which fixes clean shutdown
for hibernation generally, not just builds. With that, the shutdown half
of the contract is one hibernating grains already honor: consistent
state after SIGTERM (miniflux's cleanup trap runs `pg_ctl -m fast stop`,
so clones boot without WAL recovery). So `template:` asserts a
*behavior*, not a code path:

> Booted with no caps, this grain performs only package-generic init,
> reaches readiness, shuts down clean on SIGTERM — and nothing it writes
> into `state/` is a per-instance secret.

No `template:` declaration → no template, cold boot every time — today's
behavior, byte-for-byte, for every existing package.

## Readiness: grain-authoritative, register last

Readiness is what the build seals on and what gates HTTP (next section),
so it must mean "actually, fully ready" — not "a socket appeared early."
The rule (docs/grain-abi-v2.md):

> A grain that serves RPC signals readiness by dialing the
> platform-bound `$DARUDE_PLATFORM_SOCKET` and calling
> `Bootstrap.registerGrain` — which it does **last**, after first-boot
> provisioning. The register call arriving marks the instance `Ready`
> (for a grain that also serves HTTP, gated on `http.sock` being bound
> too). `http.sock` alone is **not** readiness for an RPC grain. A
> pure-HTTP grain with no cap surface keeps `http.sock` as its only
> readiness signal.

This is already how the bridged apps behave: each launches its in-grain
bridge (which dials and registers) as the *last* step of `start.sh`,
after the provisioning curls — forgejo after repo creation, grist after
the doc bootstrap, miniflux after Postgres init + migrations, hedgedoc
after the umzug migrations. So registration is already
grain-authoritative — the grain declares readiness by performing it, at
exactly the moment it is true — which is what makes "ready" honest with
no separate provisioning marker.

(Caveat: this couples an RPC grain's readiness to its bridge actually
registering. The bridges are bundled in the packaged images, so this
holds in deployment; a dev build missing the bridge binary would never
reach `Ready`.)

## `http.sock` is a data plane; HTTP is proxied only while `Ready`

Each socket in `<instance>/run/` has a specific role.

| socket | binds | dials | role |
|---|---|---|---|
| `platform.sock` | platformd, pre-spawn | grain / in-grain bridge, once, at init-done | **control plane** — `registerGrain` (= readiness + seal trigger), sessions, caps, RPC |
| `http.sock` | grain, or the static ingress bridge | platformd reverse-proxy | **data plane** — browser bytes |
| `egress.sock` | platformd (forward proxy) | grain's egress bridge | Outbound network connections |
| `udp-<slot>.sock` | platformd, for each approved slot | grain | [UDP ingress](udp-ingress.md) and replies to recent peers |

`http.sock` carries no readiness meaning: the ingress bridge may bind it
as soon as the app's TCP port is up, before provisioning finishes. The
invariant that makes that early bind safe is in the HTTP dispatch path:

> The platform proxies HTTP to a grain **only while the instance is
> `Ready`** (read from the Send+Sync snapshot mirror, so a warm grain
> pays no round-trip). A not-`Ready` instance is woken first
> (`ensure_running` blocks until `Ready`) — never proxied into.

No deadlock: grains self-provision over **loopback** (grist's doc
bootstrap is `curl 127.0.0.1:8484`, forgejo's repo create is
`curl 127.0.0.1:3000`), not through the platform's `http.sock`, so
gating the platform proxy on registration readiness never blocks the
provisioning chain. Pure-HTTP grains are unaffected: with no capnp
surface, `Ready` resolves to `http.sock` for them.

### Why not snapshot an ordinary start "before registration"?

The zero-contract version of this idea — start the grain normally and
capture state just before it registers, on the theory that everything
per-instance arrives only with the registration snapshot — fails on two
facts:

- **The registration boundary excludes only caps.** App-generated secrets
  land in `state/` during boot, before readiness, with no platform
  involvement. (The `state/`-vs-`run/` rule is what now keeps those out
  of the template, rather than trying to time a capture around them.)
- **There is no clean capture point inside a running boot.** Capturing a
  live grain means copying a live Postgres/SQLite data dir: torn pages,
  WAL recovery baked into every clone, no guarantee init has finished.

The build above is the repaired form of the same instinct: withhold the
caps instead of outracing them, and capture only after a clean stop.
Readiness (registration, performed last) is the seal *trigger*; the clean
SIGTERM stop is the *capture* — those are deliberately separate.

## Worked examples

### miniflux

Zero secret handling needed. miniflux's entire boot is package-generic:
`initdb`, Postgres up, `createdb`, migrations, and `CREATE_ADMIN` for the
constant `miniflux` account. The build runs the ordinary script to
readiness — `miniflux-bridge` registers last, after Postgres
is up and migrated — then SIGTERM; the cleanup trap stops Postgres
cleanly; seal. An instance's first boot finds `PG_VERSION` and skips
`initdb`, Postgres starts without recovery, migrations are a version
check, `CREATE_ADMIN` no-ops. (Benign residual: Postgres'
`system_identifier` is shared across clones — harmless single-node.)

### forgejo (secrets in `run/` via `*_URI`)

forgejo generates `SECRET_KEY` and `INTERNAL_TOKEN` on first boot. In our
locked config they protect nothing that crosses a grain: `SECRET_KEY`
encrypts at-rest fields that don't exist here (no 2FA, no login sources,
no mirrors — proxy-auth only, `OFFLINE_MODE`, `egress:false`);
`INTERNAL_TOKEN` only authenticates the **loopback** git-hook callback
and is read fresh at hook-exec time. The platform side
(`forgejo-bridge`, the authz patch) uses neither — it authenticates via
the `X-Darude-*` forward-auth headers.

So the move is purely "keep them out of the template":

```ini
[security]
SECRET_KEY_URI     = file:/darude/run/forgejo-secret-key
INTERNAL_TOKEN_URI = file:/darude/run/forgejo-internal-token
[oauth2]
ENABLE = false        ; unused; stops a self-written JWT_SECRET in app.ini
```

`start.sh` writes those two `run/` files at the top of every boot
(generate-if-absent), before any forgejo invocation. `app.ini` lives in
`state/` (and is templated) but carries only the URIs; the secret values
are per-instance, in `run/`, never sealed. hedgedoc is the same shape:
its session-signing secret moved from `state/` to `run/`.

## Where templates live (control plane)

There is **no broker table** (migration 0029 dropped the original
`state_templates`). A template is a directory:

- **Built** at package-build time by `platformd build-state-template`,
  which clones the sealed `state/` into the package's `template/` path.
- **Shipped** inside the package (`apps/<x>/template/`), content-
  addressed by construction.
- **Cloned** at instance creation (`install::create_instance`): if a
  grain declares `template:`, its dir is reflink-or-copied into the new
  instance's `state/`. Presence of a non-empty dir is the only signal.

Failure modes are loud and build-time, not runtime:

- **Build failure** (never ready, nonzero exit, SIGKILL escalation) fails
  `build-state-template`, so `fetch.sh` fails and the package isn't
  produced. No half-built template ships.
- **Missing/empty template at install** — a grain that declares
  `template:` but ships no built dir **fails instance creation loudly**
  ("build the package"). There is no runtime build and no cold-boot
  fallback: a silent fallback would hide template breakage as a mere
  slowdown, and a cold boot is state-equivalent, so the refusal buys
  pure visibility.

Templates are **immutable after seal** and **platform-shipped**; grains
only ever receive clones, never the shared dir — cloning introduces no
new cross-grain channel.

## Security invariants

1. Template builds run **capless and egressless** (and ownerless for
   free — grains never receive platform identity at spawn): authority is
   structurally absent, not policy-absent. Seal only after a clean,
   SIGTERM-initiated, exit-0 stop.
2. Templates are **immutable after seal** and shipped read-only inside
   the package; grains receive copies, never shared writable state.
3. Templates are **content-addressed by their package**: a package change
   is a package rebuild, which rebuilds the template — no staleness class.
4. **Per-instance secrets live in `run/`, never `state/`** — so they are
   *never present* in a template, by construction (not by scrub). An app
   that cannot move a secret out of `state/` either shares it
   deliberately (justified per app — forgejo's analysis above) or needs a
   seal-time scrub; neither requires an app-side build branch.
5. **`http.sock` is proxied only while `Ready`** (= registration for
   RPC grains). Early/whenever `http.sock` binding never exposes a
   half-provisioned grain.
6. **Missing template fails loudly** at install — no silent cold-boot
   fallback.

## Remaining

- **GC** for superseded shipped templates — trivially deletable (clones
  don't reference them), but not yet swept.
- **Admin surface** — list templates / which packages ship them, akin to
  the isolation panel.
