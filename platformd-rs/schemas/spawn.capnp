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
# determined per-cap, not by the interface. The platform records
# an allowlist of package ids on each issued Spawn cap; spawn()
# fails if the requested package isn't on it. Today the allowlist
# is "any registered package" (manifest doesn't constrain it yet);
# a future tweak lets manifests scope spawners to specific
# packages.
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
