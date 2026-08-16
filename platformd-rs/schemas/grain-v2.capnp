@0xb3d7f8a2c95e4d11;
# Grain ABI v2 — the dial-in registration protocol
# (docs/grain-abi-v2.md, "Lifecycle"). platformd binds one
# platform.sock per grain into the run dir; the grain boots holding
# exactly that socket, dials it when — and only when — its
# initialization is done, and registers. THE REGISTER CALL ARRIVING IS
# READINESS: no socket polling, no handshake retry loops, no
# ready_secs heuristics. Connection drop is grain-gone;
# re-registration after a wake carries a fresh slot snapshot, which is
# the entire hibernation-resync protocol.
#
# Sessions are OBJECTS on this one connection, not connections of
# their own: the platform calls initSession per (principal, rights)
# and holds the returned Session; eviction is dropping the reference.
# Session.get is the pull that replaced the v1 provides list — nothing
# is snapshotted, so nothing goes stale, and the rebind nudge has no
# reason to exist for a v2 grain.
#
# v1 (session.capnp) and v2 run side by side, selected per grain by
# `abi: 2` in the manifest: platformd binds platform.sock and sets
# DARUDE_PLATFORM_SOCKET only for v2 grains, and the runtime's
# serve_sessions helper dials-and-registers when the env var is
# present, so most grains convert by manifest edit alone.

using P = import "principal.capnp";

interface Bootstrap {
  # Register the grain: readiness, by definition. `slots` is the
  # current wiring snapshot; `ctl` is the machine's platform handle
  # for claims.
  #
  # Slots are the manifest requires bindings, each pre-resolved —
  # rows projected once at the sync point. A re-registration (wake,
  # restart) replaces the previous one and carries fresh slots.
  registerGrain @0 (grain :Grain) -> (ctl :GrainCtl, slots :List(SlotBinding));
}

# Grain-implemented: the machine the platform calls into.
interface Grain {
  # Open a serving context. principal/rights are DATA about who is
  # calling — render their view, enforce app logic — never an
  # authority channel.
  #
  # Attribution of the grain's own outgoing calls is explicit
  # (Cap.attenuate(tag), docs/grain-abi-v2.md "Attribution").
  # Session death = the platform dropping the cap.
  initSession @0 (principal :P.Principal, rights :List(Text), isPlatform :Bool)
      -> (session :Session);
}

# Grain-implemented: one serving context.
interface Session {
  # Pull a served interface. `found` false (cap null) when this
  # session doesn't serve `interface` — the platform's caretakers
  # pull on first use and cache per session, pipelined so the first
  # method call and the pull share a round trip.
  get @0 (interface :Text) -> (cap :Capability, found :Bool);
}

# Platform-implemented: the machine's half of the claims registry
# (docs/grain-abi-v2.md, "The registry"). The v2 face of
# Self.announce/retract — same table, same rules: provenance is this
# grain, re-announcing upserts, wire-known names claim the fact
# without the bytes.
interface GrainCtl {
  announce @0 (name :Text, interfaceId :UInt64, schema :Data) -> ();
  retract  @1 (name :Text) -> ();
}

# One wiring binding, as delivered at registration. `slot` is the
# manifest requires logical; `label` distinguishes bindings of a
# `many:` slot (== slot for singular ones).
struct SlotBinding {
  slot  @0 :Text;
  label @1 :Text;
  cap   @2 :Capability;
}
