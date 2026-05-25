@0xd87fe9bbd64c0e02;
# Persistent — every saveable cap implements this.
#
# Mirrors capnp's standard `Persistent` interface (which Sandstorm
# adopted for SturdyRef workflows). The platform's caretakers all
# implement Persistent in addition to the interface they wrap, so
# a grain holding a cap can call `cap.castAs(Persistent).save()`
# and get back an opaque token. Later, the grain (or any peer it
# delegates the token to) hands the token to BootstrapApi.restore
# to get a live cap back.
#
# Tokens are random sealed bytes — they identify a row in the
# platform's sturdy_refs table. They are NOT the cap. Anyone with
# the token + restore access to BootstrapApi can recover the cap,
# subject to broker-side ownership/revocation checks.
#
# Why a separate interface (and not e.g. extending every interface):
# this keeps the per-interface schemas free of platform plumbing.
# Caretakers downcast freely because capnp dispatches by interface
# id, not by static type.

interface Persistent {
  # Mint a SturdyRef token for this capability. Subsequent calls
  # return distinct tokens unless the implementation chooses to
  # dedupe. The token itself carries no entropy of meaning — it's
  # an index into platformd's durable record.
  save @0 () -> (token :Data);
}
