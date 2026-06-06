@0xb1d4a9f3c2e75a10;

# Minimal stand-in for Darude's session bootstrap. The grain serves this
# over a UDS; the host dials it and calls `hello`. Proving this round-trips
# across the gVisor boundary (over a --host-uds-passed socket the SANDBOX
# created) is the whole point of the spike: it exercises the exact transport
# (vendored capnp-rpc twoparty over a Unix socket) Darude grains use.
interface SpikeBootstrap {
  hello @0 (name :Text) -> (greeting :Text, pid :UInt32, uts :Text);
}
