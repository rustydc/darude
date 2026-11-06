@0xc4a1d5e7f9012b3c;
# memos.v1 — capnp wrapper around the memos REST API.
#
# Wire model: each cap is principal-bound at session-handshake time.
# The bridge translates calls to memos' /api/v1/memos endpoints,
# acting as the session's principal (looked up or auto-provisioned
# as a memos user). Per-user attribution is baked into the cap;
# every memo created through it has `creator` = the principal.
#
# Multi-user model: this is a SHARED grain — the same memos
# database hosts all principals. Visibility is honored on every
# read: a principal sees their own memos (any visibility), plus
# other principals' PROTECTED and PUBLIC memos when
# `includeOthers` is set. PRIVATE memos are only visible to their
# creator.

using ChangeSubscription = import "/change-listener.capnp".Subscription;
using Blob = import "/blob.capnp".Blob;

interface MemosV1 {
  # === Reads ===

  # Page through memos. Default scope is "memos I created" (any
  # visibility); flip `includeOthers` to also surface PROTECTED and
  # PUBLIC memos from other principals.
  list @0 (req :ListRequest) -> (resp :ListResponse);

  # Fetch one memo by id. Errors with "not found" if the principal
  # can't see this memo per the visibility rules above.
  get @1 (id :Text) -> (memo :Memo);

  # All tags appearing in memos the principal can see, deduplicated.
  # Lightweight enough that paging isn't needed.
  tagList @2 () -> (tags :List(Text));

  # === Writes ===

  # Create a memo. `tags` is auto-extracted from `content` on the
  # memos side; callers don't supply it (mirrors memos' own UI).
  create @3 (req :CreateRequest) -> (memo :Memo);

  # Update a memo. `updateMask` selects which fields actually
  # change — fields not in the mask are left alone even if filled
  # in the request (so callers don't have to round-trip a full
  # Memo to change one field).
  update @4 (req :UpdateRequest) -> (memo :Memo);

  # Delete a memo. Errors if the principal didn't create it (only
  # the creator can delete — memos enforces this server-side too).
  delete @5 (id :Text) -> ();

  # Attach a file (a photo, a PDF) to memo `memoId`. Memos shows a
  # memo's attachments under it — images as a gallery — so nothing needs
  # adding to the content. Returns the attachment (its id is what
  # getAttachment / deleteAttachment take).
  attach @9 (memoId :Text, file :Blob) -> (attachment :Attachment);

  # Fetch an attachment's bytes, by its id (from Memo.attachments).
  getAttachment @10 (id :Text) -> (file :Blob);

  # Delete an attachment (it leaves its memo).
  deleteAttachment @11 (id :Text) -> ();

  # === Streaming ===

  # Subscribe to memo lifecycle events visible to the principal.
  # Returns a Subscription cap; dropping it cancels the stream.
  # The bridge polls the list endpoint (memos has no native push
  # surface in v1), so events have ~1-2s latency by default.
  #
  # This is the LIVE tier — it dies on either grain's hibernation.
  # For a hibernation-correct subscription use `watch` (durable held
  # caps), with `changesSince` as the idempotent drain.
  subscribe @6 (subscriber :Subscriber) -> (subscription :ChangeSubscription);

  # === Durable change notifications (docs/durable-held-caps.md) ===

  # List memo events since a cursor (createTime/updateTime millis),
  # oldest-first. Call after a `watch` notification to learn what
  # changed.
  #
  # Idempotent drain: the notification carries only the cursor, so the
  # Sink calls this to learn WHAT changed. Maps onto the same list
  # endpoint, filtered client-side by `updatedAt > since`.
  changesSince @7 (req :ChangesSinceRequest) -> (resp :ChangesSinceResponse);

  # Subscribe durably to memo change notifications; `notifyMe` fires
  # (coalesced, with a cursor) on each change until the returned
  # `Watch` is stopped.
  #
  # `notifyMe` is a persistable Trigger the CALLER owns (it implements
  # restorable.v1 so the platform can rebuild it on wake). The bridge
  # `save()`s it once — getting a durable token + the caller's wakeup
  # policy — and fires it (with a cursor) on each coalesced change,
  # waking the caller per that policy. No Deliver/Saver needed.
  watch @8 (req :WatchRequest) -> (watch :Watch);

  # Handle to a live subscription from `watch`.
  interface Watch {
    # End it: forget the saved Trigger + drop the bridge's watch state.
    # Idempotent.
    stop @0 ();
  }

  # === Types ===

  struct ChangesSinceRequest {
    sinceMillis @0 :Int64;      # exclusive cursor; 0 = from the beginning
    includeOthers @1 :Bool;     # include others' PROTECTED/PUBLIC memos
    limit @2 :UInt32;           # 0 = bridge default
  }

  struct ChangesSinceResponse {
    changes @0 :List(ChangeEvent);
    # Pass back as the next `sinceMillis` (max event time seen, or the
    # request cursor when nothing changed) — lossless polling.
    nextCursor @1 :Int64;
  }

  struct WatchRequest {
    # The caller's persistable Trigger (a bare Capability so this schema
    # needn't import trigger.v1; the bridge casts it).
    notifyMe @0 :Capability;
    includeOthers @1 :Bool;
    sinceMillis @2 :Int64;      # starting cursor; 0 = changes from now
  }

  struct ListRequest {
    # Memos per page. Default 20, server-capped at 100. The
    # default mirrors what memos' own web UI requests so behavior
    # stays predictable.
    pageSize @0 :UInt32;
    # Opaque cursor from a prior ListResponse.nextPageToken.
    pageToken @1 :Text;
    # CEL filter expression, passed through to memos. Empty = no
    # filter. See memos' docs for the supported attribute set
    # (creator, content, visibility, tags, create_time).
    filter @2 :Text;
    # When true, also include PROTECTED and PUBLIC memos from
    # other principals. Defaults to "my memos only" — agents
    # opting into the shared pool have to ask.
    includeOthers @3 :Bool;
  }

  struct ListResponse {
    memos @0 :List(Memo);
    # Empty when this page was the last one.
    nextPageToken @1 :Text;
  }

  struct CreateRequest {
    # Markdown body. Tags (#foo) are auto-extracted server-side.
    content @0 :Text;
    visibility @1 :Visibility;
    pinned @2 :Bool;
  }

  struct UpdateRequest {
    id @0 :Text;
    content @1 :Text;
    visibility @2 :Visibility;
    pinned @3 :Bool;
    # Which fields above to actually apply. Allowed values:
    # "content", "visibility", "pinned". Empty mask = no-op
    # (returns the memo unchanged).
    updateMask @4 :List(Text);
  }

  enum Visibility {
    # Wire-default; treated as `private` on writes, "any" on reads.
    unset @0;
    private @1;
    protected @2;
    public @3;
  }

  struct Memo {
    # Bare id, no "memos/" prefix. Pass this back as the `id`
    # field on get/update/delete.
    id @0 :Text;
    # The principal that owns this memo (memos username).
    creator @1 :Text;
    createdAt @2 :Int64;  # unix millis
    updatedAt @3 :Int64;
    content @4 :Text;     # markdown source
    visibility @5 :Visibility;
    # Tags extracted from `content`, in source order. Read-only;
    # ignored on update — change the content to change tags.
    tags @6 :List(Text);
    pinned @7 :Bool;
    # Short text preview (~100 chars) for list views that don't
    # want to render full markdown. Computed by memos.
    snippet @8 :Text;
    # Files attached to the memo (attach), oldest first.
    attachments @9 :List(Attachment);
  }

  struct Attachment {
    # Bare id, no "attachments/" prefix.
    id @0 :Text;
    filename @1 :Text;
    contentType @2 :Text;
    size @3 :UInt64;
  }

  interface Subscriber {
    # Delivered once per visible memo lifecycle event. The bridge
    # batches when polling catches up (so a flurry of edits may
    # collapse into one Modified event with the latest content).
    event @0 (event :ChangeEvent) -> ();
  }

  struct ChangeEvent {
    id @0 :Text;
    kind @1 :EventKind;
    # Full memo body for Added/Modified; empty (id only) for
    # Deleted, since memos returns nothing for the deleted row.
    memo @2 :Memo;
  }

  enum EventKind {
    added @0;
    modified @1;
    deleted @2;
  }
}
