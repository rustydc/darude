@0xc4f1a08b6e3a2b97;
# Restorable — grain-side callback for sub-object SturdyRef restore.
#
# A grain that wants to persist references to its OWN sub-objects
# (rows in its database, specific documents, scoped subcaps it
# issues via accept_cap) advertises `provides: restorable.v1` in its
# manifest and registers an impl at handshake time.
#
# Save side: the grain calls
#   BootstrapApi.saveSubObject(interface, objectId)
# where `objectId` is grain-defined opaque bytes — typically a row
# key, scope id, or whatever the grain needs to reconstruct the
# subcap later. The platform mints a SturdyRef token recording
# (grain_id, interface, objectId) and returns it.
#
# Restore side: when any grain calls BootstrapApi.restore(token)
# with a token whose object_id is set, the platform routes the
# request to the OWNING grain's restorable.v1 cap (waking it if
# hibernated) and asks it to reconstitute. The returned cap is
# wrapped in a caretaker before being handed to the requester —
# audit + sever still apply.

interface Restorable {
  # Re-vend a previously-persisted sub-object cap. `objectId` is
  # whatever bytes the grain handed the platform via saveSubObject.
  # If the underlying object no longer exists, return a failed
  # promise (the platform translates that into a restore failure).
  restore @0 (objectId :Data) -> (cap :Capability);
}
