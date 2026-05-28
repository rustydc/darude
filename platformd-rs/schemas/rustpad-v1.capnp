@0xa8b3d5e7c1f49e62;
# rustpad.v1 — capnp surface for the rustpad pad server running
# alongside this grain. Same pattern as wave.v1 + wave-bridge: the
# rustpad grain bundles a Rust sidecar (rustpad-bridge) that
# connects to platformd over cap.sock and translates capnp calls
# into rustpad's local HTTP + WebSocket protocol.
#
# Each grain holds exactly one pad — the grain *is* the pad, so
# there's no padId on any method. The bridge addresses a fixed
# document key in the colocated rustpad-server.
#
# Primary consumer is the LLM agent: a chat grain holding a pad
# cap can read its contents and append model output. Powerbox-
# offer of a pad cap is the natural acquisition path.

using TextWriter = import "text-writer.capnp".TextWriter;
using ChangeListener = import "change-listener.capnp".ChangeListener;
using ChangeSubscription = import "change-listener.capnp".Subscription;

interface RustpadV1 {
  # Fetch the current text of the pad. Returns an empty string for
  # a fresh pad (the upstream rustpad-server creates the document on
  # first access).
  getText @0 () -> (text :Text);

  # One-shot append. Opens a short-lived WebSocket to the local
  # rustpad-server, walks its initial History message to compute
  # the document's current length, sends an Edit op (retain(len) +
  # insert(text)) at the right revision, waits for the server's
  # echo, and closes. Suitable for the "append this one piece of
  # text and forget" case (e.g. an LLM tool-call that doesn't need
  # streaming).
  appendText @1 (text :Text) -> ();

  # Open a streaming writer onto the pad. The returned cap
  # implements TextWriter (same interface wave.v1.openBlipWriter
  # returns), so the LLM agent can hold one cap and call .append()
  # repeatedly without per-call WebSocket handshake. Holding the
  # cap keeps the WS alive; drop it (or sever via broker) and the
  # bridge closes.
  openWriter @2 () -> (writer :TextWriter);

  # Subscribe to pad changes. The bridge keeps a WebSocket open to
  # rustpad-server; on each History broadcast it calls
  # listener.changed(description) with a textual summary of what
  # changed (e.g. "5 ops applied, doc now 142 chars"). Holding the
  # returned Subscription cap keeps the WS alive; drop it (or
  # sever via broker) and the bridge closes.
  listen @3 (listener :ChangeListener) -> (subscription :ChangeSubscription);
}
