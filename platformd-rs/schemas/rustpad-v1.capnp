@0xa8b3d5e7c1f49e62;
# rustpad.v1 — capnp surface for the rustpad pad server running
# alongside this grain. Same pattern as wave.v1 + wave-bridge: the
# rustpad grain bundles a Rust sidecar (rustpad-bridge) that
# connects to platformd over cap.sock and translates capnp calls
# into rustpad's local HTTP + WebSocket protocol.
#
# Primary consumer is the LLM agent: a chat grain holding a pad
# cap can read its contents and append model output. Powerbox-
# offer of a pad cap is the natural acquisition path.

interface RustpadV1 {
  # Fetch the current text of a pad. The pad is created on first
  # access by the upstream rustpad-server; getText on a fresh padId
  # returns an empty string.
  getText @0 (padId :Text) -> (text :Text);

  # Append `text` at the end of the pad. The bridge opens a
  # short-lived WebSocket to the local rustpad-server, walks its
  # initial History message to compute the document's current
  # length, sends an Edit op (retain(len) + insert(text)) at the
  # right revision, waits for the server's ack via the broadcast
  # echo, and closes. Repeated calls each pay one WS handshake;
  # if that matters in practice we'd add an openWriter cap later
  # (parallel to wave.v1's openBlipWriter).
  appendText @1 (padId :Text, text :Text) -> ();
}
