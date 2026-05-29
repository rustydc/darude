@0xb1c2d3e4f5061718;
# SessionBootstrap — per-session connection bootstrap, served by the
# grain on its `session.sock` listener. platformd dials per
# (Principal, rights) tuple, calls handshake, and gets back the
# provides scoped to that session.
#
# Per-cap state (cursor, identity, etc.) lives on the per-session
# Server impls the grain constructs in response to handshake. Two
# users of the same grain → two connections → two distinct Server
# impl trees → no shared state, no races. capnp-rpc lets calls on
# any connection's caps proceed concurrently.
#
# Rights model: rights are load-bearing. An interface is in the
# response if the grant's rights overlap with what the interface's
# manifest entry declares it honors. Within an interface, the
# grain reads `self.session.rights` to gate individual methods.
# Grain is the single authority on what each right means.
#
# Separate from `BootstrapApi` (on cap.sock), which still handles
# requires negotiation — that's the grain-as-consumer side, set
# once at grain startup. SessionBootstrap is the grain-as-provider
# side, dialed on demand.

using Principal = import "principal.capnp".Principal;

interface SessionBootstrap {
  # Negotiate a session. platformd dials, calls this with the
  # session's Principal + the grant's rights. Grain returns the
  # provides scoped to (principal, rights).
  #
  # Rights filtering: each provided interface in the grain's
  # manifest declares the rights it honors; an interface appears in
  # `provides` if `rights` intersects it (any-of, not all-of).
  # Within an interface, the grain decides per-method whether the
  # right is sufficient and errors with "right required" otherwise.
  #
  # An empty `rights` list means the holder has the grant but no
  # rights — typically yields an empty `provides` list, useful as
  # a placeholder.
  handshake @0 (
    principal :Principal,
    rights    :List(Text),
  ) -> (provides :List(Provide));

  struct Provide {
    name @0 :Text;
    cap  @1 :Capability;
  }
}
