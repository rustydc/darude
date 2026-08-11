@0xe6ba5aed36ef2db1;
# hedgedoc.v1 — read/append/edit API for the single HedgeDoc note an
# agent or script grain wants to operate on through the broker.
#
# One grain = one note (the single-document grain pins it to the fixed
# `/note` alias). The bridge holds a persistent socket.io connection to
# HedgeDoc's realtime server and keeps an in-memory UTF-16 mirror of the
# document, kept in lockstep with the server's operational-transform
# stream. Reads answer from the mirror with no network; edits compose a
# single TextOperation against the mirror and submit it on the same OT
# channel the browser editor uses, so an agent and a human can edit the
# same note concurrently and converge.
#
# Offsets and lengths are in UTF-16 code units (JS `String.length`),
# matching HedgeDoc's own operational-transform counting. For ASCII / BMP
# text — the overwhelming common case for markdown — this is identical to
# the character count; only astral characters (emoji) differ.
#
# Identity: each session cap is opened with identity = the session
# principal's display name, advertised to HedgeDoc so the agent shows up
# as a named collaborator in the editor's user list.
#
# Authority: the manifest declares `rights: [read, write]`, and the
# bridge enforces the split per cap, frozen at session-handshake time
# from the grant's rights. Reads, `listen` and `watch` need only `read`;
# every mutating method needs a write-granting right (`write`, or the
# owner session's `owner` marker) and fails with a "read-only cap" error
# otherwise. The same split governs the HTTP/socket.io surface (a `read`
# share is enforced read-only at the realtime layer).

using TextWriter = import "/text-writer.capnp".TextWriter;
using ChangeListener = import "/change-listener.capnp".ChangeListener;
using ChangeSubscription = import "/change-listener.capnp".Subscription;

interface HedgedocV1 {

  # === Reads (answered from the local mirror) — need only `read` ===
  getText   @0 () -> (text :Text);
  getLength @1 () -> (length :UInt64);                              # UTF-16 units
  getRange  @2 (offset :UInt64, length :UInt64) -> (text :Text);   # clamps

  # === Edits — each is one OT op submitted against the live document.
  # === Every method here requires the `write` right; a read-only cap
  # === gets a "read-only cap" error. ===

  # Insert `text` at `offset` (clamped to document length). Returns the
  # new document length. Requires `write`.
  insertText  @3 (offset :UInt64, text :Text) -> (length :UInt64);
  # Delete `length` units starting at `offset` (both clamped). Returns
  # the new document length. Requires `write`.
  deleteRange @4 (offset :UInt64, length :UInt64) -> (length :UInt64);
  # Append `text` at end of document. For log / stream tails.
  # Requires `write`.
  appendText  @5 (text :Text) -> ();
  # Replace the entire document with `text`. Returns the new length.
  # Requires `write`.
  replaceAll  @6 (text :Text) -> (length :UInt64);

  # === Streaming writer (shared TextWriter interface) ===
  # Holding the writer holds an append handle on the note; TextWriter.append
  # routes to appendText. A write surface, so vending it requires `write`
  # — a read-only cap cannot obtain a TextWriter at all.
  openWriter @7 () -> (writer :TextWriter);

  # === Change subscription (shared ChangeListener interface) ===
  # The listener is called once per remote change with a short description.
  listen @8 (listener :ChangeListener) -> (subscription :ChangeSubscription);

  # === Durable change notifications (docs/durable-held-caps.md) ===

  # Subscribe durably to note change notifications; `notifyMe` fires
  # (coalesced, with a cursor) on each remote change until the returned
  # `Watch` is stopped.
  #
  # `notifyMe` is a persistable Trigger the CALLER owns (it implements
  # restorable.v1 so the platform can rebuild it on wake). The bridge
  # `save()`s it once — getting a durable token + the caller's wakeup
  # policy — and fires it on each coalesced change, waking the caller
  # per that policy. The durable counterpart to `listen`, whose
  # socket.io subscription dies when either grain hibernates. One grain
  # = one note, so there is no cursor feed to drain: the fired
  # payload's `nextCursor` is just the unix millis of detection, and
  # the Sink re-reads the document via `getText`. Detection is a
  # content-hash poll while this grain is awake, so back-to-back edits
  # coalesce into one fire. Returns a `Watch` to stop.
  watch @9 (req :WatchRequest) -> (watch :Watch);

  # Handle to a live subscription from `watch`.
  interface Watch {
    # End it: forget the saved Trigger + drop the bridge's watch state.
    # Idempotent.
    stop @0 ();
  }

  struct WatchRequest {
    # The caller's persistable Trigger (a bare Capability so this schema
    # needn't import trigger.v1; the bridge casts it).
    notifyMe @0 :Capability;
  }
}
