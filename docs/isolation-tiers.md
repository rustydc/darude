# Isolation tiers: gVisor by default, host kernel by admin grant

**Status:** implemented and **rolled out — gVisor is the default.** The gVisor
launcher was de-risked by two spikes: `platformd-rs/spikes/gvisor-bootstrap/`
(raw `--host-uds` + capnp-rpc mechanics) and
`platformd-rs/crates/gvisor-session-spike/` (the **real** `session_bootstrap`
+ `llm.chat.v1` through an unmodified `llm-fake` grain under runsc). The
operational rollout is done: runsc (plus `skopeo`/`umoci` for image packaging)
is provisioned in dev (`scripts/setup-ubuntu.sh`), CI (`ci.yml`), and the
deploy image (`deploy/Dockerfile`); the catalog e2es run under gVisor; and the
platform default is the gVisor trust class with
`DARUDE_DEFAULT_ISOLATION=bwrap` as the explicit legacy opt-out (see "Rollout
gate", below).

**Packaging collapsed to one shape.** Every grain now ships as a single OCI
image (`runtime: image`) and runs as a single OCI bundle. The host-binary
(`runtime: command`) and compose (`runtime: compose`) shapes are gone, and with
them the second sandbox description language (a bwrap argv builder that had to
be kept in lockstep with the OCI spec builder), the host `/usr` bind, host
`$PATH` resolution of `command[0]`, `/darude/bin` argv[0] staging, the manifest
`binds:` escape hatch, and the `podman unshare -- bwrap` compose nesting. What
is left is one spec builder and two launchers.

## Motivation

Darude is moving from a first-party-only catalog to **untrusted users
deploying their own grains**. bwrap (namespaces + seccomp, *shared host
kernel*) is the right floor for cooperative first-party code but not for
hostile code: a kernel LPE escapes it.

> **On the host-kernel tier's syscall filter.** When `runtime: command`
> collapsed into the OCI shape, bwrap's seccomp half was silently lost —
> `crun` applies no default profile of its own, so for a while a
> host-kernel grain faced the full host syscall surface with only
> capability drops in the way. `build_oci_config` now emits a
> `linux.seccomp` block (plus `noNewPrivileges` and the standard
> masked/read-only `/proc` paths).
>
> It is a **deny list** — roughly forty syscalls that are unambiguously
> dangerous and essentially never used by an application (module loading,
> `kexec`, `bpf`, `perf_event_open`, the kernel keyring,
> `open_by_handle_at`, `setns`, mount reshaping, `userfaultfd`, host-wide
> time and power control) — not runc's ~350-entry allowlist. The
> allowlist is strictly stronger, but it only stays correct if validated
> against every workload that ships: OpenJDK 8, a bundled PostgreSQL, CPU
> tensorflow, ttyd's PTY handling. This closes the "no filter at all" gap
> with something reviewable by eye; moving to an allowlist is worth doing
> once the catalog can be exercised against it end to end.
>
> `ptrace` and `process_vm_readv`/`writev` stay permitted, matching
> Docker's default since 19.03 — the workspace grain is a developer
> environment where debuggers are the point, and both are contained by
> the PID namespace and `noNewPrivileges`. gVisor/runsc (an intercepting
userspace kernel) gives a second boundary at a compat/perf cost.

We keep **both**. The decision is which sandbox a given package runs under,
and the governing rule is a **fail-safe default**:

> Every package runs under **gVisor** unless an **admin** has explicitly
> granted it a privileged (host-kernel) tier. The grant is keyed to the
> package's content, audited, and revocable — exactly like a capability.

Nothing an app author writes can change its own tier. There is no manifest
"request"; the admin alone decides.

## One axis: trust class → runtime

Packaging used to be a second axis. It isn't any more: every grain is one OCI
image, so the only thing left to decide is which runtime executes the bundle
(`darude_sandbox::{TrustClass, Runtime, resolve}`).

- **Trust class** — the *admin's* choice, the isolation axis.
  `Gvisor` (userspace kernel, the fail-safe default) or `HostKernel`
  (shared kernel, granted per content digest). `TrustClass::from_grant`
  maps any host-kernel grant — `"host-kernel"`, or the legacy
  `"bwrap"`/`"compose"` aliases, which still parse so old grant rows keep
  working — to `HostKernel`; absent/unknown → `Gvisor`.

`resolve(class)` is **total** and both cells are wired:

| | runtime |
| --- | --- |
| **Gvisor** (default) | `Runsc` ✅ |
| **HostKernel** (granted) | `Crun` ✅ |

Both take the *same* OCI bundle from the *same* spec builder
(`gvisor_oci_spec_image`). They differ in two places only: the runtime binary,
and how the writable root is materialized — runsc lays a gVisor overlay over
the shared image cache, crun reflink-or-copies it into a per-instance rootfs
(it has no overlay flag). `build_crun_command` also adds a single-uid user
namespace when platformd is non-root. Unit-tested
(`rootless_userns_adds_single_uid_map`),
e2e `scripts/e2e-crun-rs.sh` (self-skips where crun can't run, e.g. hybrid
cgroups). Single-image **under gVisor** (`Runsc`) is now
wired: a `runtime: image` grain's OCI image is pulled + unpacked to a shared,
digest-cached rootfs (`stage_image_rootfs`), launched read-only behind a runsc
overlay (`gvisor_oci_spec_image` + `--overlay2=root:memory`), with only the run
+ state dirs bound in. Proxied **egress** works via a statically linked (musl)
`darude-egress-bridge` bound into the image as the entrypoint (the glibc bridge
can't be assumed to run in a foreign rootfs) — same mediated, audited per-grain
proxy as every other tier.

The key property: **nothing an author controls picks the trust class.** The
admin grants `HostKernel` against a content digest and the *platform* derives
whether crun or runsc runs the bundle. "bwrap" is therefore not a thing anyone
selects — it survives only as a legacy grant/env value meaning "host kernel",
and the launcher it named is gone. Absent or unrecognized: gVisor. Fail safe,
never silently host-kernel.

## Identity: grant the digest, never the name

The single most important rule. An untrusted author controls their
manifest — `id`, name, everything — so the grant must key on something they
cannot forge and the admin controls: the **package content digest**.

`app_packages` today has `resolved_commit` (git-ref based, and not every
package is from git). Add a stable content hash:

```sql
-- migration 0022_package_content_digest.sql
ALTER TABLE app_packages ADD COLUMN content_digest TEXT;  -- sha256 of the
-- resolved package tree / artifact; the forgery-resistant identity an admin
-- grant references. Backfilled for existing packages.
```

A privileged grant references `content_digest`, not `app_packages.id` and
not the manifest `id`. The digest is a **release** digest: it covers the
manifest and the image (docs/grain-updates.md). When an uploaded package
updates, its digest changes, so it **falls off** the grant until re-approved
(see ops trade-offs). Apps that ship with Darude keep their grant across
releases: whoever can change those can change the platform itself.

## Control plane: a privileged-isolation grant table

Mirror the `capabilities` pattern (grant row + `revoked_at` soft-revoke +
audit). Admin-managed, platform-owned, no grain can reach it.

```sql
-- migration 0023_privileged_isolation.sql
CREATE TABLE privileged_isolation (
  id              TEXT PRIMARY KEY,
  content_digest  TEXT NOT NULL,        -- the package this grant authorizes
  tier            TEXT NOT NULL,        -- 'host-kernel' (legacy rows: 'bwrap' | 'compose')
  reason          TEXT NOT NULL,        -- admin's justification (shown in UI/audit)
  granted_by      TEXT NOT NULL,        -- admin user id
  created_at      INTEGER NOT NULL,
  revoked_at      INTEGER               -- set on revoke; next launch falls back to gVisor
);
CREATE INDEX idx_privesc_digest ON privileged_isolation(content_digest)
  WHERE revoked_at IS NULL;
```

Grant and revoke each emit an `audit_events` row (it's a security-relevant
admin action — the same stream caretaker calls and egress connections write
to), so "who downgraded what, when, and why" is in the log.

## Supervisor: resolving the runtime

At spawn the supervisor derives the trust class and calls the pure
`resolve(class)` (implemented in `crates/sandbox/src/lib.rs`), then dispatches
on the concrete `Runtime`:

```rust
// Admin axis: gVisor by default, governed by the digest-grant whitelist.
// Only the explicit legacy opt-out (DARUDE_DEFAULT_ISOLATION=bwrap) makes
// everything HostKernel. Fail safe: absent/unknown grant => Gvisor.
let class = if darude_sandbox::gvisor_default(env) {
    let digest  = /* the digest of the release this grain runs */;
    let granted = broker.privileged_tier_for_digest(digest.as_deref())?;
    TrustClass::from_grant(granted.as_deref())
} else {
    TrustClass::HostKernel
};

match resolve(class) {
    Runtime::Runsc => /* build_gvisor_command + runsc run (gVisor overlay) */,
    Runtime::Crun  => /* build_crun_command  + crun      (reflink clone)  */,
}
```

`resolve` is total and pure (unit-tested); both cells are implemented. Under
the legacy opt-out `class = HostKernel` for everything, so every grain takes
crun.

`OciGrainSpec` (the `crates/sandbox` input — rootfs, binds, env, limits, caps)
is **tier-agnostic**: one spec drives either launcher. That keeps the grain ABI
identical across tiers (same sockets, same `session_bootstrap`), so moving a
package between tiers is transparent
to the app — a pure ops decision.

## Admin surface (shell)

A new admin-only panel (`user.is_admin`, as the existing admin routes in
`http.rs` already gate):

- **Packages**, each showing: current effective tier, `content_digest`,
  and whether it's running under gVisor or a privileged tier *right now*.
- **Grant / revoke** a privileged tier for a digest, with a required reason
  (audited). Revoke takes effect on next launch.
- A standing **"privileged packages" count** surfaced like other authority
  in the shell — because the health signal for this whole design is *that
  number staying small*. A large privileged list silently rebuilds
  "everything is trusted."

## Ops trade-offs (decide deliberately)

- **Update = re-approval** (uploaded packages). Digest-keyed grants mean a package *falls off*
  the list when it updates. This is a feature (privileged packages get
  re-reviewed on every change) with a friction cost (admin toil). Lean into
  it; make re-approval one click and show a "was granted at digest X, now
  Y" diff.
- **Discover the need by breakage, not by privilege.** A package that needs
  bwrap but isn't granted runs under gVisor and may malfunction. That's a
  loud, safe failure the admin sees and can act on — never a silent
  downgrade.
- **Revoke is cheap and safe.** Remove the grant → next launch is gVisor.
  If the app then breaks, you've learned it genuinely needed the host
  kernel; if it doesn't, the grant was unnecessary.

## Non-goals / invariants

- **No manifest request.** The tier is admin state only; manifests never
  influence it. (Decided: simpler, and removes a forgeable input.)
- **Default is always the stronger sandbox.** Any ambiguity — missing
  digest, unparsable grant, revoked grant, unknown package — resolves to
  gVisor.
- **The capability layer is unchanged.** Broker, caretakers, the membrane,
  the http/egress proxies sit above the launcher and don't know which tier
  ran. This note is only about the isolation primitive underneath the cap
  socket.

## Rollout gate

The gate has **flipped**: the default is gVisor. The knobs:

- **`DARUDE_DEFAULT_ISOLATION`** (default `gvisor`) — by default
  `resolve(class, packaging)` + the digest-grant whitelist govern. Setting
  `bwrap` (or `hostkernel`/`host-kernel`) opts the whole platform back into
  the legacy everything-host-kernel behavior and never touches runsc — the
  dev fast path, and the escape hatch for hosts where runsc can't run.
  Fail-safe parsing (`darude_sandbox::gvisor_default`): unset, `gvisor`, or
  any unrecognized value all mean gVisor — ambiguity never resolves to the
  weaker sandbox.
- **`DARUDE_RUNSC`** / **`DARUDE_RUNSC_PLATFORM`** (default `systrap`) /
  **`DARUDE_RUNSC_IGNORE_CGROUPS`** — runsc binary + platform + the cgroup
  override. The cgroup knob now **auto-detects**: unset, the supervisor probes
  for a writable, delegated cgroup-v2 subtree and enforces the limits if one
  exists, else falls back to `--ignore-cgroups` — graceful, not a hard fail,
  but **loud**: one warning at boot and one per launch say the grain's
  memory/pid/CPU caps are advisory. `1` forces ignore (the warning names the
  override); `0` forces enforce, and with no delegated subtree the launch
  fails at runsc/crun instead of silently running unlimited. The caps
  themselves are 2 GiB, 2048 pids, and `DARUDE_GRAIN_CPUS` CPUs (default 2)
  per grain.
- **`DARUDE_RUNSC_ROOTLESS`** — force runsc's unprivileged-userns mode on/off.
  Unset, the supervisor derives it from platformd's effective uid (non-root →
  rootless), so the *normal* deployment — platformd as a service user — is
  rootless without any knob. A gofer/sentry escape then lands as that
  unprivileged uid, not root.

The gVisor launch path now mirrors bwrap's view of a grain: the host `/usr`
is bound read-only behind the merged-usr symlinks (so interpreters and shared
libs resolve), the workspace is bound read-only at `/darude/workspace`, the
cwd is the grain's app dir, and the manifest's extra `binds` come along — so a
grain's `command`, single-binary or multi-arg (e.g. `[java, -cp, dist, Main]`,
`[/bin/bash, ./start.sh]`), runs unmodified. Proxied egress works too: the
`darude-egress-bridge` listens on `127.0.0.1` (gVisor's netstack `lo`, up under
`--network=none`) and splices to the host forward-proxy UDS via
`--host-uds=all`, so an egress grain reaches the network only through the same
mediated, audited proxy it does under bwrap. And it runs rootless: when
platformd is non-root the supervisor passes `--rootless`, so runsc remaps into
an unprivileged userns (host uid → root inside) — proven end-to-end with
platformd dropped to a service user. And the OCI resource limits are enforced
wherever the host can: the supervisor probes for a writable, delegated
cgroup-v2 subtree, nests the grain's cgroup under it (`cgroupsPath`), and drops
`--ignore-cgroups`; on a host without one (legacy v1, or rootless without
`Delegate=yes`) it falls back to `--ignore-cgroups` so the launch degrades to
limit-less rather than hard-failing. So the whole gVisor tier is functionally
complete and is the shipped default: runsc is provisioned in dev/CI and the
deploy image, the catalog e2es run under it, and only the explicit
`DARUDE_DEFAULT_ISOLATION=bwrap` opt-out reaches the legacy host-kernel path.

## Build order

1. ✅ `content_digest` on `app_packages` — migration 0022 + broker
   `set_package_content_digest` / `content_digest_for_package`, **computed at
   install**, now as `releases::release_digest`.
2. ✅ `privileged_isolation` table (migration 0023) + broker
   `grant_/revoke_/privileged_tier_for_digest` with audit emission, mirroring
   the capabilities-grant code (unit-tested).
3. ✅ `darude_sandbox::build_oci_config` + `runsc_global_flags` — done in
   `crates/sandbox/src/lib.rs` (unit-tested; exercised end-to-end by
   `crates/gvisor-session-spike`).
4. ✅ `resolve(class,packaging)` + dispatch at the launcher fork in `supervisor/launch.rs`
   (`build_gvisor_command`), behind the `DARUDE_DEFAULT_ISOLATION` gate.
   **Proven inside a running platformd** by `scripts/e2e-gvisor-rs.sh`
   (launches the real llm-fake grain under `runtime=Runsc`, asserts the real
   `session_bootstrap` completes). runsc is provisioned by
   `scripts/setup-ubuntu.sh`. The default has since flipped to gVisor
   (`darude_sandbox::gvisor_default`); `DARUDE_DEFAULT_ISOLATION=bwrap` is
   the explicit legacy opt-out.
5. ✅ Admin shell panel — `GET/POST /api/admin/isolation[/grant|/revoke]`
   + the dashboard "isolation" tab (list / grant / revoke / count).
6. ✅ Multi-arg / workspace-binary runtimes — `build_gvisor_command` +
   `gvisor_oci_spec` give a grain the same view bwrap does (host `/usr` ro
   behind the merged-usr symlinks, workspace ro at `/darude/workspace`, app-dir
   cwd, `$PATH`-resolved argv[0], manifest `binds`, PATH/HOME/NODE_PATH
   defaults), so any `command` grain — single binary or multi-arg — runs
   unmodified. Unit-tested (`gvisor_oci_spec`, `stage_usr_rootfs`) and asserted
   end-to-end by `scripts/e2e-gvisor-rs.sh` (the generated OCI bundle carries
   the bwrap-parity binds).
7. ✅ Egress parity under gVisor — `build_gvisor_command` no longer refuses a
   proxied-egress grain; the `darude-egress-bridge` listens on netstack `lo`
   (`--network=none`) and splices to the host forward-proxy UDS
   (`--host-uds=all`), and `gvisor_oci_spec` binds the host trust store for the
   grain's end-to-end TLS. Unit-tested (`gvisor_spec_egress_binds_host_trust_store`)
   and proven end-to-end by `scripts/e2e-gvisor-rs.sh` (the real web-fetch grain
   reaches ready under runsc inside its bridge, handshakes, and its bundle wires
   bridge → egress.sock → `/etc/ssl`). The bridge is a single **static (musl)**
   binary shared by every tier (it must run inside an image rootfs too; a static
   link also runs over host /usr, so binary/bwrap grains use the same artifact)
   — built by `scripts/build-egress-bridge-static.sh`, wired into `pnpm build` /
   `dev-setup.sh` / CI; the supervisor refuses any bridged grain loudly if it's
   missing.
8. ✅ Rootless runsc — the supervisor derives `--rootless` from platformd's
   effective uid (non-root → on; `DARUDE_RUNSC_ROOTLESS` overrides), so runsc
   remaps into an unprivileged userns via a single-uid `/proc/self/uid_map` (no
   `/etc/subuid` ranges, no `newuidmap` helper). Unit-tested
   (`runsc_flags_realize_the_isolation_model`) and proven end-to-end by
   `scripts/e2e-gvisor-rs.sh`, which drops platformd to a service user and
   asserts the grain (incl. egress) runs `--rootless`.
9. ✅ Enforced OCI resource limits — the supervisor's `cgroup2_enforceable`
   probes for a unified cgroup-v2 hierarchy whose subtree platformd may write
   (a systemd slice with `Delegate=yes`, or root on a complete cgroup2 host)
   and that delegates the memory+pids controllers. When present it sets the OCI
   `cgroupsPath` to nest the grain's cgroup under platformd's own and drops
   `--ignore-cgroups` (limits bite); when absent it keeps `--ignore-cgroups` so
   the launch degrades gracefully instead of hard-failing. `1`/`0` forces
   either way. Unit-tested (`cgroup2_enforceable_*`, `oci_config_cgroups_path_*`)
   and the graceful fallback is asserted by `scripts/e2e-gvisor-rs.sh`; actual
   enforcement is gVisor's contract on a delegated cgroup-v2 host (not the CI
   container, whose cgroup layout is incomplete).

10. ✅ Image packaging under gVisor (`(Gvisor, Image) → Runsc`) — a
    `runtime: image` manifest variant (`RuntimeSpec::Image { image, archive,
    command, port }`), `Packaging::Image` selection, `stage_image_rootfs`
    (`skopeo copy` → **digest-verify against the pin** → `umoci unpack`, cached
    at `<data>/runsc/images/<digest>/` and shared read-only), and
    `gvisor_oci_spec_image` (image rootfs as root,
    overlay-writable via `--overlay2=root:memory`, no host `/usr`/workspace
    binds, `HOME`/XDG → the persistent state dir). Unit-tested
    (`parses_image_runtime`, `image_spec_*`, `runsc_flags_realize_the_isolation_model`).
    **Proxied egress works:** the shared static grain bridge (step 7) is bound
    into the image and run as the entrypoint, so an image grain reaches the
    network only through the same mediated, audited per-grain proxy as every
    other tier — the image carries its own CA trust store, so no host `/etc` is
    bound. **HTTP ingress works:** a foreign app
    that serves HTTP on a TCP port (declared as `runtime.port`) doesn't bind
    `$DARUDE_HTTP_SOCKET` itself, so the same bridge — extended with an
    `--http-sock`/`--http-to` mode (the mirror of egress: UDS→TCP) — binds the
    socket and forwards to the app's port, binding it only once the app's port
    is up so the readiness signal tracks the app. One bridge process (PID 1)
    carries egress, ingress, and signal relay. Unit-tested
    (`splice_duplex_pumps_both_ways`).

    **Install model — local archive by default, no control-plane egress.** The
    image bytes come from `runtime.archive` (a path under the app dir to an OCI
    archive/layout that ships with the app); `stage_image_rootfs` copies from
    there, so the control plane makes *no* outbound connection — the
    single-node, air-gap-friendly path. A registry pull of `image` is the
    fallback, **off by default** (it gives the control plane ambient egress,
    outside the per-grain proxy) and enabled with `DARUDE_ALLOW_REGISTRY_PULL=1`
    (proxying that pull is a follow-up). Either way the staged manifest digest
    is **verified against the `@sha256:` pin, fail-closed** — so we run exactly
    the bytes the manifest names (the identity an admin grants a tier against),
    regardless of source. Unit-tested (`oci_copy_source_picks_transport_by_kind`,
    `read_oci_index_digest_reads_manifest_digest`).

    **Uploading a package.** `POST /api/apps/upload` (admin-only) takes a
    tar(.gz) of the app dir — `darude.app.yaml` + the `runtime.archive` image +
    any state templates at the tar root. The body is streamed to disk (a
    multi-GB image doesn't buffer in memory), extracted into the platform's
    **data dir** (`<data>/packages/<id>/`, which the control plane owns and can
    write — unlike the possibly read-only workspace), and installed via
    `install_app_external`, which is restricted to self-contained **image**
    packages (a `command`/`compose` grain resolves files relative to the
    workspace, so it stays in-tree). So a package + its image install in one
    upload, with no registry and no workspace write. Unit-tested
    (`external_install_requires_image_grains`).

    **Proven end-to-end** by `scripts/e2e-gvisor-rs.sh`: it builds a real local
    OCI image (umoci, no registry) from a static busybox httpd, **uploads the
    package as a tarball** to `/api/apps/upload`, and asserts it installs
    (external, image-only), stages from the archive + digest-verifies, reaches
    ready under runsc, its bundle has the image-rootfs shape + unified bridge,
    and a live request through `http.sock` is served by busybox inside the
    image. **Remaining for a useful image grain:** reading the image's own
    CMD/WORKDIR (the manifest states argv + port explicitly for now).
    Devcontainer-as-image build is a further follow-up.

    **Packing a binary into an image (no Docker).** `scripts/pack-oci.sh`
    turns a binary into an OCI archive with umoci + skopeo — daemonless, no
    Dockerfile. For a *static* binary the result is a `FROM scratch` image
    (rootfs = the binary), so a first-party grain images at ~its binary size
    with no base-layer weight: `llm-fake` static-musl packs to a 1.2 MB archive
    / 2.7 MB rootfs (vs. the 4.5 MB glibc binary), needs no host `/usr`, and
    runs host-kernel under crun (or gVisor) at ~bwrap speed. Proven by the
    `e2e-gvisor-rs.sh` A/B: the *same* grain, binary vs. packed scratch image,
    both reach ready and complete the `llm.chat.v1` `session_bootstrap`. This is
    the path for moving the catalog off `runtime: command` onto images without a
    container-build pipeline or per-grain base images.

    **First-party catalog ported to images.** The first-party grains
    (`basic-chat`, `llm-enforcer`, `llm-router`, both LLM providers,
    `web-search`, `cap-echo`, and the `agent` cluster's grains) now ship as
    `runtime: image` with an **un-pinned** local archive: their binary changes
    every build, so the checked-in manifest carries no digest pin — instead
    `stage_image_rootfs` *discovers* the digest from the locally-built archive
    (first-party, trusted; the pin/verify path remains for uploads + registry).
    `scripts/pack-first-party.sh` builds each grain static-musl and packs its
    archive (a gitignored build artifact; `npm run build`, `dev-setup.sh`, and
    CI run it; needs `musl-tools` for the sqlite/ring C deps). **No exceptions
    remain** — `code-exec`, `github-bridge`, `ha-bridge`, `workspace-monitor`,
    `llm-fake` and `web-fetch` are imaged too (all six build static-musl; the
    long-standing claim that `code-exec`'s Monty interpreter could not was
    simply stale), and the two shell-based e2e fixtures carry busybox images.
    `dev-setup.sh` and the chat-chain e2es default
    `DARUDE_DEFAULT_ISOLATION=gvisor`. A native imaged grain (e.g. `basic-chat`)
    still binds `$DARUDE_HTTP_SOCKET` itself — ingress-bridging is keyed on a
    declared `runtime.port` (foreign TCP apps), not on having http routes.
    Verified end-to-end: `e2e-mvp-rs.sh` runs the imaged `basic-chat`+`enforcer`
    membrane chain under runsc, and `e2e-gvisor-rs.sh` boots the seeded
    image-packaged `cap-echo`.

With 1–10 done the gVisor tier runs the real catalog, mediates egress, runs
rootless, enforces limits where the host allows, and launches self-contained
OCI images — and the operational rollout is complete: runsc (and
`skopeo`/`umoci`) are provisioned in dev (`scripts/setup-ubuntu.sh`), CI
(`.github/workflows/ci.yml`), and the deploy image (`deploy/Dockerfile`); the
catalog e2es default to gVisor; and the supervisor's default trust class is
gVisor, with `DARUDE_DEFAULT_ISOLATION=bwrap` as the explicit host-kernel
opt-out.

**11. ✅ Collapse to one packaging.** With the whole catalog imaged, the
host-binary and compose shapes had no users left, so they're gone — along with
the `bwrap` argv builder that was a *second, hand-synchronized* description of
the same isolation policy, the `gvisor_oci_spec` restatement of it in OCI form,
the `Packaging` axis, the manifest `binds:` field, `crates/compose-runner` and
`crates/apps/immich`. `resolve` is now `TrustClass -> Runtime` over two wired
cells, and one spec builder feeds both launchers. The catalog moves that
unblocked it: photoprism packed as an image (it was the last grain whose host
`/usr` borrowing was load-bearing — ffmpeg is bundled, exiftool/darktable are
not, see its README), and collab-notes deleted (a wave spike that never ran and
the only `binds:` user; `scripts/e2e-wave-rs.sh`, which tested collab-notes
despite its name, now tests wave).
```
