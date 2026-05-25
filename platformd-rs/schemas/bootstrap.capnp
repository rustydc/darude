@0xb1c39c5e9e9e6f01;
# BootstrapApi — the single platformd RPC every app issues at startup.
#
# Replaces the TypeScript BootstrapApi in packages/runtime/src/bootstrap.ts.
# Apps connect to the cap.sock UDS, get the platform's main cap (this
# interface), call `handshake` once with their provided impls, and receive
# their required caps in the same round trip. After this exchange the
# platform never calls the app's main again — all further traffic flows
# through the caps exchanged here.

interface BootstrapApi {
  # Exchange the app's "provides" set for its "requires" set.
  #
  # The `provides` map is keyed by INTERFACE NAME (e.g.
  # "llm.chat.v1"); platformd stashes each cap under
  # (instance_id, interface) in the providers registry. The
  # `requires` map is keyed by LOGICAL NAME from the manifest
  # (e.g. "llm" — apps look up requires.llm to get their LLM cap).
  # The two key spaces are different because one app's logical name
  # for a consumer ("llm") needn't match the platform-wide interface
  # name it consumes ("llm.chat.v1"). The TS does it the same way.
  handshake @0 (provides :List(Entry)) -> (requires :List(Entry));

  # Restore a SturdyRef previously minted via `saveBy`. The platform:
  #   1. looks up the token in its sturdy_refs table,
  #   2. checks the requesting grain owns the token,
  #   3. checks the underlying broker grant is not severed,
  #   4. wakes the provider grain via Supervisor.ensure_running if it
  #      has hibernated (the returned caretaker is lazy-resolving,
  #      so even after restore the provider may sleep until first
  #      call — same machinery as the handshake-time caretakers),
  #   5. returns a fresh caretaker pointing at the provider.
  # The returned cap is opaque (capnp Capability) — the caller casts
  # to the interface they expect (and stored knowledge of). Restore
  # fails (returns a failed promise) on unknown token, sever, or
  # owner mismatch.
  restore @1 (token :Data) -> (cap :Capability);

  # Persist a cap the platform vended at handshake time, keyed by
  # its logical name. The platform mints an opaque random token and
  # records (provider_id, interface, owner=this_grain, parent grant).
  # Calling saveBy twice yields two distinct tokens that both
  # resolve to the same cap — same shape as Cap'n Proto's standard
  # Persistent.save (which permits non-deterministic tokens). The
  # token is plain bytes — store it in your state dir, send it to
  # another grain, whatever; restore(token) is the inverse.
  #
  # Limited to caps from `requires:` (handshake-time). The cleaner
  # API is `cap.save()` directly: every saveable interface extends
  # Persistent (see persistent.capnp + e.g. llm-chat-v1.capnp), so
  # grains can call save() on the typed cap itself. saveBy stays
  # because it's convenient when the grain wants to persist by
  # logical name without keeping the cap around.
  saveBy @2 (logical :Text) -> (token :Data);

  # Persist a reference to one of the CALLING GRAIN's sub-objects.
  # `interface` is the capnp interface the sub-object exposes (so
  # restore knows what to cast to); `objectId` is grain-defined
  # opaque bytes — a row key, document id, whatever the grain needs
  # to reconstruct the cap later. The grain must advertise
  # `provides: restorable.v1` so the platform has a callback to
  # route restore() through. The minted token's provider_id is the
  # calling grain itself.
  saveSubObject @3 (interface :Text, objectId :Data) -> (token :Data);

  struct Entry {
    name @0 :Text;             # interface name (for provides) /
                                # logical name (for requires)
    cap  @1 :Capability;       # one of the app-shaped interfaces below
  }
}
