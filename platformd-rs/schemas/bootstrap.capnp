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

  struct Entry {
    name @0 :Text;             # interface name (for provides) /
                                # logical name (for requires)
    cap  @1 :Capability;       # one of the app-shaped interfaces below
  }
}
