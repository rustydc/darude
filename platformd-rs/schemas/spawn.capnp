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

interface Spawn {
  # Instantiate a previously-installed package. `packageId` must
  # name a row in the platform's app_packages table; `interface`
  # picks which of the package's provided interfaces the returned
  # cap is typed against (the package must advertise it).
  #
  # `params` are opaque grain-init bytes — written to the new
  # instance's state directory as `init.dat` before its
  # subprocess starts, so the grain can read them on first boot.
  # Pass empty bytes if you don't need init params.
  #
  # The returned cap is a fresh caretaker pointing at the new
  # instance's `interface` provider. Calls audit + sever-check
  # the same as any handshake-acquired cap.
  spawn @0 (
    packageId :Text,
    interface :Text,
    params    :Data,
  ) -> (cap :Capability, instanceId :Text);
}
