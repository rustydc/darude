@0xeb3a517f9d4c2b80;
# spawn.v1 — platform-vended capability that lets a grain create
# instances of installed packages.
#
# Unlike interface caps that come from other grains, Spawn is
# implemented by platformd itself. A grain receives it via the
# normal `requires:` mechanism (its manifest declares
# `requires: { spawner: { interface: spawn.v1 } }`), but the cap on
# the wire is rooted in platformd's BootstrapApi rather than another
# instance's provides registry.
#
# Authorization: which packages a Spawn cap can instantiate is
# determined per-cap, not by the interface. Each issued Spawn cap
# carries an allowlist of package ids, encoded in the broker grant's
# rights_json as `spawn:<package_id>` entries (parsed by
# parse_spawn_allowlist); spawn() is default-deny — it fails if the
# requested package isn't on the list, and an empty allowlist spawns
# nothing (fail-safe, never fail-open).
#
# A spawner requested from a manifest (`requires: { spawner:
# { interface: spawn.v1 } }`) is granted SIBLING-ONLY: the platform
# scopes it to the grain's own package id (install.rs grant_spawn_caps),
# so a package can only spawn copies of itself. Wider, cross-package
# scopes are minted out-of-band (admin / UI), never from the manifest.
#
# Ownership of spawned instances: the new instance's broker cap is
# parented to the calling grain's Spawn-cap grant, so revoking the
# Spawn cap (or any ancestor) cascades to every instance spawned
# through it. This is what gives controllers a clean tear-down
# path — sever the controller, all its workers go away.

# Spawn-time delegation: one capability the spawner hands the new
# instance at birth, so the child is born holding exactly the
# authority its parent chose — no post-launch offer dance, no window
# where the child runs unprovisioned.
#
# `cap` MUST be a broker caretaker the SPAWNER itself holds (a
# requires binding or a stashed powerbox cap). A raw, un-membraned
# cap is refused — fail closed, same rule as the membrane's rewrap.
# For each grant the platform mints a fresh broker row: subject =
# the new instance, object = the cap's provider, parent = the
# spawner's own cap row. That parenting is the point:
#   - severing the child's row revokes only the child's access;
#   - severing the spawner's row (or any ancestor) cascades to the
#     child transitively;
#   - the child's calls audit under the child's row, so actor and
#     authority stay distinct in the log.
#
# `slot` routes the grant. A non-empty slot names a `requires:`
# entry in the spawned grain's manifest — the grant fills that slot
# and the child's session handshake dials it like any launch-wired
# binding (this is how a spawned chat gets its `llm`). An empty
# slot delivers the cap through the child's `accept_cap.v1` inlet
# on readiness — the powerbox stash path (this is how it gets its
# tools). Both are re-delivered from the durable rows on every
# wake, so spawn-time grants survive hibernation.
#
# `rights` attenuates: the child row carries the intersection of
# the parent row's rights and this list (empty = inherit all).
# `label` is the tool handle / display label for stash deliveries.
struct SpawnGrant {
  cap    @0 :Capability;
  slot   @1 :Text;
  rights @2 :List(Text);
  label  @3 :Text;
}

interface Spawn {
  # Instantiate a previously-installed package. `packageId` must
  # name a row in the platform's app_packages table; `interface`
  # picks which of the package's provided interfaces the returned
  # cap is typed against (the package must advertise it). An empty
  # packageId is shorthand for "my own package" when the cap's
  # allowlist has exactly one entry (the sibling-only default), so
  # a grain can self-spawn without knowing its package id.
  #
  # `params` are opaque grain-init bytes — written to the new
  # instance's state directory as `init.dat` before its
  # subprocess starts, so the grain can read them on first boot.
  # Pass empty bytes if you don't need init params.
  #
  # `grants` are processed BEFORE the instance boots (see
  # SpawnGrant above); a grant that fails validation fails the
  # whole spawn — no partially-provisioned orphan is left running.
  #
  # `name` labels the new instance in the shell (empty = the
  # package id).
  #
  # `grainId` disambiguates which grain template to instantiate when
  # a package has several grains advertising the requested `interface`
  # (e.g. the agent package's enforcer, router, and providers all
  # provide llm.chat.v1). Empty = select by interface alone, which is
  # an error if more than one grain matches. When set, the named grain
  # must still advertise `interface`.
  #
  # The returned cap is a fresh caretaker pointing at the new
  # instance's `interface` provider. Calls audit + sever-check
  # the same as any handshake-acquired cap.
  #
  # `keep` makes the spawner's hold on the child DURABLE: besides
  # returning the session-scoped cap, the platform records a
  # powerbox-style offer of the child's `interface` back to the
  # spawner (label = `name`, parented under the spawner's ownership
  # row so the sever walk covers it) and delivers it through the
  # spawner's accept_cap.v1 before spawn returns. The replay-on-ready
  # then re-delivers it on every wake, so the spawner still holds the
  # child after either side hibernates. Requires the spawner's grain
  # to provide accept_cap.v1 — validated before the instance is
  # created, so a keep-spawn that can't be kept fails with no orphan.
  spawn @0 (
    packageId :Text,
    interface :Text,
    params    :Data,
    grants    :List(SpawnGrant),
    name      :Text,
    grainId   :Text,
    keep      :Bool,
  ) -> (cap :Capability, instanceId :Text);
}
