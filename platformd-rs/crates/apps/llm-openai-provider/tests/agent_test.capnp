@0xfeed1234beefcafe;
# Interfaces for the agent-dispatch tests.
#
# Hello   — simplest possible round-trip: one primitive in, one
#           primitive out. Used by the basic-dispatch test.
# Bureau  — exercises cap-ref translation: makeGreeter returns a
#           cap (so a new tool surfaces mid-conversation),
#           callGreeter takes a cap (resolved from a cap-ref the
#           LLM passes as a string param).
# Greeter — small interface that Bureau hands out. Stateful
#           (constructed with a name).

interface Hello {
  greet @0 (name :Text) -> (message :Text);
}

interface Greeter {
  greet @0 () -> (message :Text);
}

interface Bureau {
  makeGreeter @0 (name :Text) -> (greeter :Greeter);
  callGreeter @1 (g :Greeter) -> (echoed :Text);
}
