@0xe9238c1dd237a173;

using Blob = import "/blob.capnp".Blob;
# silverbullet.v1 — capnp wrapper around SilverBullet's HTTP file API.
#
# Wire model: SilverBullet is single-user per space, so unlike memos.v1
# there is no per-principal attribution inside the app — the grain IS
# the space. What a cap can do is frozen from the session's rights at
# handshake: mutations (writePage/writeFile/delete*) need `write` (or
# `owner`); reads need only `read`. A `read` grant is a genuinely
# read-only view of the space.
#
# Pages vs files: a SilverBullet space is a folder; pages are the .md
# files in it, named without the extension ("journal/2026-07-13"). The
# page methods are conveniences over the file methods — same store,
# page name + ".md" = file path. Attachments and Space Lua files ride
# the file methods.

interface SilverbulletV1 {
  # === Pages (markdown, name = path minus ".md") ===

  # All pages in the space, sorted by path. Meta only — bodies come
  # from readPage. SilverBullet-internal files (dotfiles, non-.md)
  # are excluded; use listFiles for everything.
  listPages @0 () -> (pages :List(FileMeta));

  # Read one page's markdown source. Errors with "not found" for a
  # missing page.
  readPage @1 (name :Text) -> (text :Text, meta :FileMeta);

  # Create or replace a page (PUT semantics — SilverBullet has no
  # separate create). Parent "folders" are implicit in the name.
  writePage @2 (name :Text, text :Text) -> (meta :FileMeta);

  # Delete a page. Errors if it doesn't exist.
  deletePage @3 (name :Text) -> ();

  # === Files (raw bytes — attachments, Lua scripts, anything) ===

  # Every file in the space, SilverBullet-internal ones included.
  listFiles @4 () -> (files :List(FileMeta));

  # Read a file (an attachment, an image) — typed by SilverBullet's
  # Content-Type. Pages read better as text with readPage.
  readFile @5 (path :Text) -> (file :Blob, meta :FileMeta);

  # Create or replace a file — e.g. a photo, then link it from a page
  # with ![caption](path). Write pages with writePage.
  writeFile @6 (path :Text, file :Blob) -> (meta :FileMeta);

  # Delete a file.
  deleteFile @7 (path :Text) -> ();

  # === Durable change notifications (docs/durable-held-caps.md) ===

  # List files changed since a cursor (created/lastModified millis),
  # oldest-first. Call after a `watch` notification to learn what
  # changed; deletes are not observable.
  #
  # Idempotent drain: the notification carries only the cursor, so the
  # Sink calls this to learn WHAT changed. Polls the /.fs listing, so a
  # deleted file simply stops appearing (deletes never surface as
  # changes).
  changesSince @8 (req :ChangesSinceRequest) -> (resp :ChangesSinceResponse);

  # Subscribe durably to space change notifications; `notifyMe` fires
  # (coalesced, with a cursor) on each change until the returned
  # `Watch` is stopped.
  #
  # `notifyMe` is a persistable Trigger the CALLER owns (it implements
  # restorable.v1 so the platform can rebuild it on wake). The bridge
  # `save()`s it once — getting a durable token + the caller's wakeup
  # policy — and fires it (with a cursor) on each coalesced change,
  # waking the caller per that policy. Returns a `Watch` to stop.
  watch @9 (req :WatchRequest) -> (watch :Watch);

  # === Structured page queries (bridge-side) ===

  # Query pages by tag, frontmatter attributes, and/or content regex;
  # all filters are ANDed. Matching lines come back per page when
  # `pattern` is set.
  #
  # SilverBullet's own object index lives in connected clients (there
  # is no server-side index without the Chromium runtime API), so the
  # bridge evaluates this itself over the files: it parses YAML
  # frontmatter + inline #tags from every candidate page per call, and
  # greps the raw text when `pattern` is set. Deliberately smaller
  # than Space Lua queries — equality-only attribute filters, pages
  # only (not tasks/items/paragraphs) — and O(pages read) per call,
  # which is fine at personal-space scale. The regex engine is
  # linear-time (no backtracking), so caller-supplied patterns can't
  # wedge the bridge; an invalid or oversized pattern errors the call.
  queryPages @10 (req :PageQuery) -> (resp :PageQueryResponse);

  # Handle to a live subscription from `watch`.
  interface Watch {
    # End it: forget the saved Trigger + drop the bridge's watch state.
    # Idempotent.
    stop @0 ();
  }

  # === Types ===

  struct FileMeta {
    # Space-relative file path ("journal/2026-07-13.md"). For page
    # methods this is still the FILE path — strip ".md" to get the
    # page name back.
    path @0 :Text;
    contentType @1 :Text;
    size @2 :UInt64;
    createdAt @3 :Int64;   # unix millis
    updatedAt @4 :Int64;   # unix millis (lastModified)
    # True when SilverBullet reports the file read-only (perm "ro" —
    # e.g. the bundled Library/Std pages). Independent of the cap's
    # own rights gating.
    readOnly @5 :Bool;
  }

  struct ChangesSinceRequest {
    sinceMillis @0 :Int64;  # exclusive cursor; 0 = from the beginning
    limit @1 :UInt32;       # 0 = bridge default
  }

  struct ChangesSinceResponse {
    changes @0 :List(ChangeEvent);
    # Pass back as the next `sinceMillis` (max event time seen, or the
    # request cursor when nothing changed) — lossless polling.
    nextCursor @1 :Int64;
  }

  struct ChangeEvent {
    path @0 :Text;
    kind @1 :EventKind;
    meta @2 :FileMeta;
  }

  enum EventKind {
    added @0;     # created == lastModified
    modified @1;  # lastModified > created
  }

  struct WatchRequest {
    # The caller's persistable Trigger (a bare Capability so this
    # schema needs no imports; the bridge casts it).
    notifyMe @0 :Capability;
    sinceMillis @1 :Int64;  # starting cursor; 0 = changes from now
  }

  struct PageQuery {
    # Require this tag (no leading '#'). Matches frontmatter `tags`
    # and inline #tags. Empty = no tag filter.
    tag @0 :Text;
    # Frontmatter attribute equality filters, ANDed. Empty = none.
    where @1 :List(AttrMatch);
    # Restrict to pages whose name starts with this ("journal/").
    # Empty = the whole space.
    prefix @2 :Text;
    # Max pages returned. 0 = bridge default (100), capped at 1000.
    limit @3 :UInt32;
    # Content regex (Rust `regex` syntax), evaluated per line of the
    # raw file (frontmatter lines included — grep semantics). A page
    # matches when any line does; matching lines come back in
    # PageObject.matches. Empty = no content filter.
    pattern @4 :Text;
    # Pattern case sensitivity. Default false = case-insensitive,
    # the agent-friendly default.
    caseSensitive @5 :Bool;
    # Max matching lines returned per page. 0 = bridge default (5).
    # A page returning exactly this many may have more.
    maxMatchesPerPage @6 :UInt32;
  }

  struct AttrMatch {
    # Frontmatter key; nested maps flatten to dotted paths
    # ("meta.author"). A list-valued key matches if ANY element
    # equals `value` (so `where author=x` works on `author: [x, y]`).
    key @0 :Text;
    # Stringified scalar to compare against ("42", "true", "draft").
    value @1 :Text;
  }

  struct PageQueryResponse {
    # Matching pages, sorted by name.
    pages @0 :List(PageObject);
    # True when `limit` cut the result off (more matches exist).
    truncated @1 :Bool;
  }

  struct PageObject {
    name @0 :Text;             # page name (path minus ".md")
    meta @1 :FileMeta;
    # Frontmatter `tags` + inline #tags, deduplicated, no '#'.
    tags @2 :List(Text);
    # Frontmatter scalars, stringified, dotted paths for nesting.
    # List values appear as one entry per element (same key).
    attributes @3 :List(Attr);
    # Lines matching PageQuery.pattern (empty when no pattern was
    # set). Capped at maxMatchesPerPage; long lines are truncated.
    matches @4 :List(LineMatch);
  }

  struct Attr {
    key @0 :Text;
    value @1 :Text;
  }

  struct LineMatch {
    line @0 :UInt32;  # 1-based line number in the raw file
    text @1 :Text;    # the matching line, truncated to ~500 chars
  }
}
