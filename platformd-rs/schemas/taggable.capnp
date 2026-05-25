@0xb1aacf821d48f629;
# Taggable — a generic delegation-tagging primitive, the platform
# analogue of capnp's Persistent.
#
# Any caretaker-wrapped cap supports it: call withTag(tag) to get a
# child cap that audits every call under `tag` (per-user / per-share
# attribution like "alice" or "alice [agent]"). The platform mints a
# broker tagged-child capability (parent = the cap you called it on),
# so revoking the parent severs the tagged child too, and the audit
# log attributes calls through the child to the tag.
#
# This used to be `llm.chat.v1.withTag`, which forced the generic
# caretaker to carry an llm-specific intercept. Lifting it here makes
# it interface-blind: the caretaker handles Taggable.withTag by type
# id for ANY wrapped interface, exactly the way it handles
# Persistent.save.

interface Taggable {
  # Mint a child cap that pre-binds `tag` for audit attribution.
  # Returns an opaque Capability — cast it back to the interface you
  # hold (the child wraps the same provider, just under a tagged
  # broker grant).
  withTag @0 (tag :Text) -> (cap :Capability);
}
