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

using TextWriter = import "/text-writer.capnp".TextWriter;
using ChangeListener = import "/change-listener.capnp".ChangeListener;
using ChangeSubscription = import "/change-listener.capnp".Subscription;

interface HedgedocV1 {

  # === Reads (answered from the local mirror) ===
  getText   @0 () -> (text :Text);
  getLength @1 () -> (length :UInt64);                              # UTF-16 units
  getRange  @2 (offset :UInt64, length :UInt64) -> (text :Text);   # clamps

  # === Edits — each is one OT op submitted against the live document ===
  # Insert `text` at `offset` (clamped to document length). Returns the
  # new document length.
  insertText  @3 (offset :UInt64, text :Text) -> (length :UInt64);
  # Delete `length` units starting at `offset` (both clamped). Returns
  # the new document length.
  deleteRange @4 (offset :UInt64, length :UInt64) -> (length :UInt64);
  # Append `text` at end of document. For log / stream tails.
  appendText  @5 (text :Text) -> ();
  # Replace the entire document with `text`. Returns the new length.
  replaceAll  @6 (text :Text) -> (length :UInt64);

  # === Streaming writer (shared TextWriter interface) ===
  # Holding the writer holds an append handle on the note; TextWriter.append
  # routes to appendText.
  openWriter @7 () -> (writer :TextWriter);

  # === Change subscription (shared ChangeListener interface) ===
  # The listener is called once per remote change with a short description.
  listen @8 (listener :ChangeListener) -> (subscription :ChangeSubscription);
}
