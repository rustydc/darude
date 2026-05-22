@0xd1a9b3e7f4c821a5;
# Powerbox — user-mediated cap introduction.
#
# A grain holding a Powerbox cap calls requestCap to ask the user
# to introduce it to some other grain providing a particular
# interface. The platform mediates a UI flow:
#
#   1. The grain (typically a chat app driving an LLM) calls
#      `requestCap("wave.v1", "to draft a reply about lunch")`.
#   2. platformd records a pending request keyed by a UUID and the
#      calling grain's instance id. The capnp call hangs (the
#      Promise stays pending) until the user resolves it.
#   3. The chat-app UI, polling `/api/powerbox/pending`, sees the
#      request, shows the user a picker scoped to grains exposing
#      the interface, and POSTs `/api/powerbox/resolve/:id` with
#      the chosen grain id.
#   4. platformd mints a capability row from the chosen grain
#      (object) to the calling grain (subject), wraps it as an
#      OpaqueCap with inline schema bytes, and resolves the
#      capnp Promise with that OpaqueCap as the return value.
#
# The OpaqueCap form is deliberate: the LLM agent loop, which is
# the primary caller, can immediately introspect the cap's
# interface schema and expand its tool surface to include the
# returned cap's methods.

using Intro = import "introspectable.capnp";

interface Powerbox {
  # Ask the user to introduce the caller to a cap providing
  # `interfaceName`. Blocks (capnp promise stays pending) until
  # the user resolves or the request is cancelled — there is no
  # schema-level timeout. Errors with `cancelled` if the user
  # dismisses the request, `no candidates` if no grain owned by
  # the user exposes the interface.
  requestCap @0 (interfaceName :Text, reason :Text) -> (cap :Intro.OpaqueCap);
}
