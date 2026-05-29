@0xf86913a5051b3b18;
# code.exec.v1 — run an (LLM-authored) Python script inside a Monty
# sandbox, with the grain's capabilities injected as callable objects.
#
# The script reaches its tools only through injected cap objects
# (e.g. `await web.fetch(url=...)`), each call routed back through the
# broker caretaker — so the membrane extends into the script: audit,
# sever, and quota apply to whatever the script does. The grain holds
# no ambient authority; Monty enforces memory/stack/time limits.
#
# This is the "agent scripts its tools" surface: instead of one
# model-turn per tool call, the agent writes a program that
# orchestrates its caps with real control flow.

using Intro = import "introspectable.capnp";

interface CodeExecV1 {
  # Run `script` to completion. The per-call CapSet is the grain's
  # static `requires` set plus any caps the caller forwards in
  # `tools` (the agent's currently-held caps that it chose to delegate
  # to this script). Each tool becomes a script global named by its
  # OpaqueCap.label. Returns the repr of the script's final
  # expression plus captured stdout; failures (exceptions, limit
  # exceeded, timeout) come back in-band as `error`, not a capnp
  # error, so the agent gets a result it can debug rather than an
  # exception that aborts the loop.
  run @0 (script :Text, tools :List(Intro.OpaqueCap)) -> (resp :RunResponse);

  struct RunResponse {
    ok     @0 :Bool;
    # Repr of the script's final value. Caps embedded in the value
    # tree show up as "<cap:N>" placeholders, where N indexes into
    # `returnCaps` below.
    result @1 :Text;
    stdout @2 :Text;   # captured print() output
    error  @3 :Text;   # non-empty on exception / limit / timeout
    # Caps the script returned (or that appeared anywhere in the
    # return value's structure). The agent receives these the same
    # way it receives caps from any typed-cap method return: the
    # provider mints fresh cap-refs and lowers each cap's interface
    # to new tools, so the model can keep calling them after the
    # script exits.
    returnCaps @4 :List(Intro.OpaqueCap);
  }
}
