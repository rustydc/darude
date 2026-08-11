@0xa8b3d5e7c1f49e62;
# rustpad.v1 — collaborative-text-pad API for agent / script use.
#
# One grain = one pad. The bridge addresses a single hardcoded pad id
# to match the patched rustpad frontend's fixed document id. Per-cap
# state — cursor, selection, identity — lives in the bridge for the
# cap's lifetime; each cap holds its own persistent WebSocket to
# rustpad-server.
#
# Identity is set at session-handshake time: platformd dials the
# bridge's session.sock with (Principal, rights) and gets a
# rustpad.v1 cap whose persistent WS already advertises the
# principal's display name in rustpad-server's user list. The
# legacy provides path (cap.sock dial-out) returns an anonymous root
# cap for in-process callers that haven't been migrated.
#
# Authority model: the read/write distinction is the cap's, frozen
# from the grant's rights at handshake (see RustpadCap in the bridge
# crate). A `read` grant can read, move its cursor/selection, search,
# listen, and watch; document mutation — the methods marked
# (require: write) below — needs an explicit `write` right ("owner"
# implies it). Severing the cap from the shell's capabilities tab
# cuts access at the next call, same as any other grain.
#
# Cursor model
# ============
# The cap's cursor and selection are first-class per-cap state.
# Positional offsets aren't exposed for edits — the agent moves the
# cursor (setCursor / moveCursor / jumpToLine / findNext), then edits
# happen at/around it (insertAtCursor / replaceSelection /
# deleteSelection). appendText is the exception, intended for log /
# stream tails where the cursor is irrelevant.
#
# Cursors and selections are anchored against remote edits: a
# concurrent insert before our cursor shifts it forward, a delete
# that spans it clamps it to the deletion point. setCursor(N) then
# (after drift) insertAtCursor("x") lands at the logical "what was
# at N" position.
#
# Cursor visibility to other clients: hidden until the first
# cursor-mutating call, shown after each subsequent call, hidden
# again after 30s of cap silence. Purely behavior — no API surface.

using TextWriter = import "/text-writer.capnp".TextWriter;
using ChangeListener = import "/change-listener.capnp".ChangeListener;
using ChangeSubscription = import "/change-listener.capnp".Subscription;

interface RustpadV1 {

  # === Reads ===
  getText   @0 () -> (text :Text);
  getRange  @1 (offset :UInt64, length :UInt64) -> (text :Text);   # clamps
  getLength @2 () -> (length :UInt64);

  # === Cursor + selection (per-cap state) ===
  getCursor    @3 () -> (offset :UInt64);
  setCursor    @4 (offset :UInt64) -> (offset :UInt64);            # clamped
  moveCursor   @5 (delta :Int64)   -> (offset :UInt64);            # signed; clamped
  jumpToLine   @6 (line :UInt32)   -> (offset :UInt64);            # 1-indexed
  getSelection @7 () -> (start :UInt64, end :UInt64);
  setSelection @8 (start :UInt64, end :UInt64) -> (start :UInt64, end :UInt64);
  selectLine   @9 (line :UInt32)   -> (start :UInt64, end :UInt64);
  selectAll   @10 ()               -> (start :UInt64, end :UInt64);

  # === Edits — work off the cursor / selection ===
  # Cursor advances past inserted text; selection collapses to it.
  # (require: write)
  insertAtCursor   @11 (text :Text) -> (cursor :UInt64);
  # Empty selection → insertAtCursor. Non-empty → replace selection.
  # (require: write)
  replaceSelection @12 (text :Text) -> (cursor :UInt64);
  # No-op when selection is empty. (require: write)
  deleteSelection  @13 ()           -> (cursor :UInt64);
  # Write at EOF; cursor untouched. For log / stream tails.
  # (require: write)
  appendText       @14 (text :Text) -> ();

  # === Search ===
  struct Match {
    offset @0 :UInt64;
    length @1 :UInt64;
    line   @2 :UInt32;   # 1-indexed at match start
    column @3 :UInt32;   # 1-indexed at match start
    text   @4 :Text;     # matched text (after regex resolution)
  }

  # Read-only. limit == 0 → no limit. (require: read)
  search @15 (pattern :Text, regex :Bool, caseSensitive :Bool, limit :UInt32)
    -> (matches :List(Match));

  # Find next match at or after current cursor. If found, selects
  # the match (cursor at match end, selection covers it). Lets the
  # agent: setCursor(0); while findNext()… replaceSelection or move
  # past.
  findNext @16 (pattern :Text, regex :Bool, caseSensitive :Bool)
    -> (found :Bool, match :Match);

  # Atomic single-OT-op search/replace across the whole document.
  # all == false replaces the first match only. (require: write)
  searchReplace @17 (
    pattern :Text,
    replacement :Text,
    regex :Bool,
    caseSensitive :Bool,
    all :Bool,
  ) -> (count :UInt32);

  # === Streaming writer (shared TextWriter interface) ===
  # The returned TextWriter appends to the pad, so minting one is
  # itself a write. (require: write)
  openWriter @18 () -> (writer :TextWriter);

  # === Change subscription ===
  # Live-only: the callback dies when either grain hibernates. For a
  # subscription that survives sleep, use `watch` below.
  listen @19 (listener :ChangeListener) -> (subscription :ChangeSubscription);

  # === Durable change notifications (docs/durable-held-caps.md) ===

  # Subscribe durably to pad change notifications; `notifyMe` fires
  # (coalesced, with a cursor) on each change until the returned
  # `Watch` is stopped.
  #
  # `notifyMe` is a persistable Trigger the CALLER owns (it implements
  # restorable.v1 so the platform can rebuild it on wake). The bridge
  # `save()`s it once — getting a durable token + the caller's wakeup
  # policy — and fires it on each coalesced change, waking the caller
  # per that policy. The pad is one document, so there is no change
  # feed to drain: the fired payload's `nextCursor` is opaque (unix
  # millis of detection), and the Sink reacts by re-reading the pad via
  # getText. Returns a `Watch` to stop.
  watch @20 (req :WatchRequest) -> (watch :Watch);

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
