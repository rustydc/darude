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

  # Drop a token minted by save(): delete its sturdy_refs row so the
  # cap is no longer restorable through it. This is the explicit end
  # of a cap's DURABLE lifetime — distinct from the cap's LIVE
  # lifetime (capnp refcount). A cap is live and GC-able as usual
  # until save() is called; from then on, dropping the wrapper (or
  # hibernating) does NOT end durability — only forget() (or a sever
  # of the token's grant) does. This resolves the otherwise-ambiguous
  # "is the holder gone, or just asleep?" — see
  # platformd-rs/docs/durable-held-caps.md.
  #
  # Authorization: the platform deletes the row only if the caller
  # owns it (the grain that saved it). Idempotent: forgetting an
  # unknown / already-forgotten token is a no-op, not an error (so a
  # crash-retry is safe). For a CAPTURED cap (one you received and
  # saved via the provider's own save()), forget() forwards to the
  # provider the same way save() does.
  forget @1 (token :Data) -> ();
}
