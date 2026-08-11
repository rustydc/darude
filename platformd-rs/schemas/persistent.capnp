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

# The Sink's tolerance for being woken to receive a notification on a
# token it owns (docs/durable-held-caps.md). The Sink bears the cold-boot
# cost, so it declares the policy; the platform enforces it. Returned from
# save() (the provider chooses it for the cap being saved) and recorded on
# the holder's saved_caps row.
struct WakeupPolicy {
  kind @0 :Kind;
  # Period for debounce/digest, in milliseconds; ignored otherwise.
  intervalMs @1 :UInt32;
  enum Kind {
    # Wake + deliver on every (coalesced) fire. The default.
    immediate @0;
    # Wake at most once per intervalMs.
    debounce @1;
    # Wake once per intervalMs, only if something is pending.
    digest @2;
    # Never wake proactively; deliver pending on the holder's next
    # natural wake (handshake). Zero extra wakes.
    piggyback @3;
  }
}

interface Persistent {
  # Mint a durable SturdyRef token for this capability — making it
  # restorable later — plus the wakeup policy the platform should apply
  # when delivering through it, and an advisory display `name`.
  #
  # Subsequent calls return distinct tokens unless the implementation
  # dedupes. The token itself carries no entropy of meaning — it's an
  # index into platformd's durable record.
  #
  # Dual role of `token` (docs/durable-held-caps.md, Mechanism 1a): when a
  # holder calls save() on a cap it RECEIVED through the membrane, the
  # caretaker forwards save() to the cap's PROVIDER. In that forward the
  # provider returns, in `token`, its sub-object's opaque RECREATE KEY
  # (objectId) — not a SturdyRef — and the platform mints the real token
  # from (provider, interface, objectId). So a provider implementing save()
  # for one of its sub-objects needs no Saver: it just hands back the bytes
  # its `restorable.restore` will rebuild from. The holder always receives a
  # real platform token.
  # `name` is a PROVIDER-OFFERED display label for this sub-object — the
  # provider is the only party that knows what its objectId means, so it
  # can suggest a human-meaningful name ("doc 42 watch", "acme/backend ·
  # write"). Advisory only: it labels the entry in the holder's discovery
  # walk (Self.held) and UI; it is never authority, and the holder may
  # override it. Empty = unnamed (the holder falls back to the interface).
  save @0 () -> (token :Data, policy :WakeupPolicy, name :Text);

  # Drop a token minted by save(): delete its sturdy_refs row so the
  # cap is no longer restorable through it — the explicit end of a
  # cap's DURABLE lifetime. Idempotent, and only the token's owner can
  # forget it.
  #
  # Distinct from the cap's LIVE lifetime (capnp refcount). A cap is
  # live and GC-able as usual until save() is called; from then on,
  # dropping the wrapper (or hibernating) does NOT end durability —
  # only forget() (or a sever of the token's grant) does. This resolves
  # the otherwise-ambiguous "is the holder gone, or just asleep?" — see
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
