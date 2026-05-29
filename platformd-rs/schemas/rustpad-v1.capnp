@0xa8b3d5e7c1f49e62;
# rustpad.v1 — collaborative-text-pad API.
#
# One grain = one pad. The bridge connects to rustpad-server on
# localhost; per-cap state (cursor, selection, identity) is held by
# the bridge in memory.
#
# RustpadV1 extends Personable: minting a child cap via withIdentity
# gives that cap its own cursor + selection state AND attaches the
# named identity to outbound rustpad-server UserInfo (so human
# collaborators see "alice [agent]" or similar in the rustpad UI).
#
# Design biases:
#   * Positional edits ALWAYS return the post-edit revision so the
#     caller can chain ops without an extra round-trip to learn what
#     changed.
#   * Line addressing is first-class (LLMs and humans both think in
#     lines for code editing).
#   * Cursor + selection are per-cap state; *_AtCursor / *_Selection
#     ops let the caller mutate without juggling offsets between
#     turns.
#   * Search is regex-capable; searchReplace is a single atomic
#     OT op so concurrent edits transform predictably.
#
# Concurrency model: rustpad-server is OT-based. Every edit method
# below sends one Edit op based on the bridge's current snapshot
# and waits for the server's broadcast echo. If a concurrent op
# arrived between the snapshot and the send, the server transforms
# our op and the bridge's reply reflects the transformed result.

using TextWriter = import "text-writer.capnp".TextWriter;
using ChangeListener = import "change-listener.capnp".ChangeListener;
using ChangeSubscription = import "change-listener.capnp".Subscription;
using Personable = import "personable.capnp".Personable;

interface RustpadV1 extends(Personable) {

  # ============================================================
  # Reads
  # ============================================================

  # Full document text and current revision.
  getText @0 () -> (text :Text, revision :UInt64);

  # Substring. offset/length in unicode scalars; clamps to bounds.
  getRange @1 (offset :UInt64, length :UInt64) -> (text :Text);

  # Character count (unicode scalars).
  getLength @2 () -> (length :UInt64);

  # Latest revision the bridge has seen.
  getRevision @3 () -> (revision :UInt64);

  # Line-based reads. Line numbers 1-indexed; line excludes the
  # trailing newline.
  getLineCount @4 () -> (lines :UInt32);
  getLine @5 (line :UInt32) -> (text :Text);
  getLines @6 (firstLine :UInt32, lastLine :UInt32) -> (text :Text);

  # ============================================================
  # Positional edits — all return the post-edit revision.
  # Offsets are in unicode scalars (matching rustpad's OT).
  # ============================================================

  insert @7 (text :Text, offset :UInt64) -> (revision :UInt64);
  delete @8 (offset :UInt64, length :UInt64) -> (revision :UInt64);
  replace @9 (offset :UInt64, length :UInt64, text :Text) -> (revision :UInt64);

  # Append at EOF. Convenience for insert(text, getLength()).
  appendText @10 (text :Text) -> (revision :UInt64);

  # ============================================================
  # Line edits (1-indexed). The bridge translates to offset edits
  # using its current cached document.
  # ============================================================

  # Insert before `line`. line == lineCount+1 appends a new line.
  insertLine @11 (line :UInt32, text :Text) -> (revision :UInt64);

  # Delete `firstLine..=lastLine` inclusive (with their trailing
  # newlines).
  deleteLines @12 (firstLine :UInt32, lastLine :UInt32) -> (revision :UInt64);

  # Replace line content (excluding its trailing newline).
  replaceLine @13 (line :UInt32, text :Text) -> (revision :UInt64);

  # ============================================================
  # Cursor + selection (per-cap state, persists across calls).
  # ============================================================

  getCursor @14 () -> (offset :UInt64);

  # Set absolute cursor. Returns the clamped value actually applied.
  setCursor @15 (offset :UInt64) -> (offset :UInt64);

  # Move cursor by delta. Returns the clamped result.
  moveCursor @16 (delta :Int64) -> (offset :UInt64);

  getSelection @17 () -> (start :UInt64, end :UInt64);

  # Set selection. start <= end; both clamped. start == end means
  # cursor-only.
  setSelection @18 (start :UInt64, end :UInt64) -> (start :UInt64, end :UInt64);

  # Insert at cursor; cursor advances past inserted text. Returns
  # post-edit revision + new cursor.
  insertAtCursor @19 (text :Text) -> (revision :UInt64, cursor :UInt64);

  # If selection non-empty, replace it. Otherwise insert at cursor.
  replaceSelection @20 (text :Text) -> (revision :UInt64, cursor :UInt64);

  # Delete the selection. No-op when cursor-only.
  deleteSelection @21 () -> (revision :UInt64, cursor :UInt64);

  # ============================================================
  # Search
  # ============================================================

  struct Match {
    offset @0 :UInt64;
    length @1 :UInt64;
    line @2 :UInt32;     # 1-indexed at match start
    column @3 :UInt32;   # 1-indexed at match start
    text @4 :Text;       # matched text (after regex resolution)
  }

  # All occurrences. limit == 0 → no limit.
  search @22 (
    pattern :Text,
    caseSensitive :Bool,
    regex :Bool,
    limit :UInt32,
  ) -> (matches :List(Match));

  # First match at or after `fromOffset`.
  searchNext @23 (
    pattern :Text,
    fromOffset :UInt64,
    caseSensitive :Bool,
    regex :Bool,
  ) -> (found :Bool, match :Match);

  # Replace occurrences as one atomic OT op. Regex captures \1..\9
  # honored when regex=true. all=false replaces the first match only.
  searchReplace @24 (
    pattern :Text,
    replacement :Text,
    caseSensitive :Bool,
    regex :Bool,
    all :Bool,
  ) -> (count :UInt32, revision :UInt64);

  # ============================================================
  # Streaming writer for high-frequency append (LLM token streams,
  # log tailing). Holding the cap holds a server-side write session.
  # ============================================================

  openWriter @25 () -> (writer :TextWriter);

  # ============================================================
  # Change subscription. Same interface shape as wave.v1.listen so a
  # single ChangeListener can be wired to either kind of cap.
  # ============================================================

  listen @26 (listener :ChangeListener) -> (subscription :ChangeSubscription);

  # ============================================================
  # Collaborators (other connected clients).
  # ============================================================

  struct Collaborator {
    userId @0 :Text;
    name @1 :Text;          # display name (Personable identity when set)
    color @2 :UInt32;       # 0xRRGGBB hint from rustpad-server
    cursor @3 :UInt64;      # cursor offset; UINT64_MAX if unknown
    selStart @4 :UInt64;
    selEnd @5 :UInt64;
  }

  # Snapshot of currently-connected collaborators.
  listCollaborators @27 () -> (collaborators :List(Collaborator));

  interface CollaboratorListener {
    # Called whenever the set of collaborators or their presence
    # state (cursor, selection, name) changes.
    changed @0 (collaborators :List(Collaborator)) -> ();
  }

  watchCollaborators @28 (listener :CollaboratorListener)
    -> (subscription :ChangeSubscription);

  # ============================================================
  # History
  # ============================================================

  struct EditEvent {
    revision @0 :UInt64;
    author @1 :Text;       # rustpad user id; empty when anonymous
    timestamp @2 :UInt64;  # epoch millis
    # Human-readable summary, e.g. "insert 5 chars at 42",
    # "delete 12 chars at 100", "replace 3 chars at 0 with 6 chars".
    description @3 :Text;
  }

  # Operations applied since `sinceRevision`. Empty list if up-to-date.
  # limit == 0 → no limit.
  getHistory @29 (sinceRevision :UInt64, limit :UInt32) -> (ops :List(EditEvent));

  # ============================================================
  # Language metadata (syntax highlighting hint).
  # ============================================================

  getLanguage @30 () -> (name :Text);
  setLanguage @31 (name :Text) -> ();

  # ============================================================
  # Batch edits as a single atomic OT op. Each EditOp's offset
  # refers to the document BEFORE any of the batch applies; the
  # bridge composes them in order, adjusting subsequent offsets
  # internally. Useful for multi-hunk patches.
  # ============================================================

  struct EditOp {
    union {
      ins @0 :Ins;
      del @1 :Del;
      rep @2 :Rep;
    }
    struct Ins {
      offset @0 :UInt64;
      text @1 :Text;
    }
    struct Del {
      offset @0 :UInt64;
      length @1 :UInt64;
    }
    struct Rep {
      offset @0 :UInt64;
      length @1 :UInt64;
      text @2 :Text;
    }
  }

  batch @32 (ops :List(EditOp)) -> (revision :UInt64);
}
