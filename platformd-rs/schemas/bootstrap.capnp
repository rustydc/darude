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
  # Both maps are flat string→capability. Logical names match the
  # manifest (apps/foo/darude.app.yaml: `provides.llm` etc.). The
  # platform validates that every key in `provides` is declared by the
  # manifest, and that the set of keys in the response equals what the
  # manifest declares under `requires`.
  handshake @0 (provides :List(Entry)) -> (requires :List(Entry));

  struct Entry {
    name @0 :Text;             # logical name from manifest
    cap  @1 :Capability;       # one of the app-shaped interfaces below
  }
}
