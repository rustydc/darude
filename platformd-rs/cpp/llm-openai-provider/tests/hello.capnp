@0xfeed1234beefcafe;
# Minimal interface for the agent-dispatch test.
# greet(name :Text) -> (message :Text) is the simplest possible
# round-trip — one primitive in, one primitive out — so the test
# verifies the full dynamic-dispatch path without other concerns.

interface Hello {
  greet @0 (name :Text) -> (message :Text);
}
