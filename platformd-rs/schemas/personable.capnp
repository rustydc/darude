@0xc8d52a9f0a3e7b14;
# Personable — generic per-user attribution primitive.
#
# Any cap whose backend cares about acting AS a specific user (e.g.
# wave.v1, a calendar.v1, a per-account scratch space) extends this
# interface. Callers — typically the platform's offer machinery,
# but anyone holding the cap can use it — bind the cap to a user
# identity by calling withIdentity(userId). The returned cap behaves
# identically except that every operation is attributed to that
# user on the backend.
#
# Distinct from Taggable: Taggable.withTag controls audit-log
# display; it doesn't change the backend's view of who's calling.
# Personable.withIdentity DOES change the backend's view — the
# wave bridge, for example, maps withIdentity to its X-Darude-
# Username header, so Wave attributes the operation to that
# participant (auto-creating an account if needed).
#
# Used by the powerbox-offer flow: when a user shares a cap that
# extends Personable into another grain, the platform pre-binds the
# cap to the offerer's identity so downstream calls act as the
# offerer rather than the bridge's sentinel default.

interface Personable {
  # Mint a child cap that pre-binds `userId` for every backend call.
  # Returns an opaque Capability — cast it back to the interface you
  # hold (the child wraps the same provider, just with the identity
  # bound). Implementations should make the binding cheap (the
  # platform may call withIdentity per offered call to stay
  # restart-safe across the backend grain hibernating/restarting).
  withIdentity @0 (userId :Text) -> (cap :Capability);
}
