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

using TextWriter = import "text-writer.capnp".TextWriter;

interface RustpadV1 {
  # Fetch the current text of a pad. The pad is created on first
  # access by the upstream rustpad-server; getText on a fresh padId
  # returns an empty string.
  getText @0 (padId :Text) -> (text :Text);

  # One-shot append. Opens a short-lived WebSocket to the local
  # rustpad-server, walks its initial History message to compute
  # the document's current length, sends an Edit op (retain(len) +
  # insert(text)) at the right revision, waits for the server's
  # echo, and closes. Suitable for the "append this one piece of
  # text and forget" case (e.g. an LLM tool-call that doesn't need
  # streaming).
  appendText @1 (padId :Text, text :Text) -> ();

  # Open a streaming writer onto a pad. The returned cap implements
  # TextWriter (same interface wave.v1.openBlipWriter returns), so
  # the LLM agent can hold one cap and call .append() repeatedly
  # without per-call WebSocket handshake. Holding the cap keeps the
  # WS alive; drop it (or sever via broker) and the bridge closes.
  openWriter @2 (padId :Text) -> (writer :TextWriter);
}
