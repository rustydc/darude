@0xb7e3a1c95d28f640;
# miniflux.v1 — capnp wrapper around the Miniflux REST API.
#
# Wire model: this grain is ONE feed list (grain-per-feed-list, the
# grist-per-doc analog) — one Miniflux account, the grain owner's, in one
# bundled Postgres. The bridge stamps the OWNER's handle on
# `X-Darude-Username` for every /v1 call, and our trust-header patch
# (apps/miniflux/patches/0001-darude-trust-header.patch) makes the API
# honor it. Miniflux has no "one subscription set, many readers"
# primitive, so sharing is a darude cap over the one account, not a
# per-reader split.
#
# Authority model: every cap-holder operates on the owner's list. The
# read/write distinction is the cap's: a `read` grant can list and read;
# a `write` grant can also subscribe, refresh, mark read, and star. The
# bridge enforces it from the grant's rights (see MinifluxBridge in the
# bridge crate). Severing the cap from the shell's capabilities tab cuts
# access at the next call — the same broker machinery as any other grain.
#
# Why this app earns its place in the catalog: Miniflux exists to fetch
# arbitrary, user-supplied feed URLs from the open web. Its Go fetcher
# uses `http.ProxyFromEnvironment`, so the HTTPS_PROXY the supervisor
# injects into every proxied-egress grain routes EVERY feed poll,
# discovery, and icon fetch through the darude per-grain forward proxy —
# host allowlist, SSRF/metadata-target blocking, and a `net.egress`
# audit row per connection. Egress as a held capability, with zero
# Miniflux config: `requires.net.egress: true` is the entire wiring.

interface MinifluxV1 {
  # === Feeds ===

  # All feeds the principal is subscribed to.
  listFeeds @0 () -> (feeds :List(Feed));

  # Subscribe to a feed by URL. `categoryId` 0 means "default category"
  # (Miniflux assigns the user's first); returns the new feed's id.
  #
  # `feedUrl` is fetched *through the forward proxy* — a blocked host
  # or SSRF target surfaces here as an error and a denied net.egress
  # audit row, never a connection.
  createFeed @1 (req :CreateFeedRequest) -> (feedId :Int64);

  # Re-poll one feed now (another proxied fetch). No-op body on success.
  refreshFeed @2 (feedId :Int64) -> ();

  # Re-poll every feed the principal owns. Fire-and-forget on the
  # Miniflux side; returns once the refresh is enqueued.
  refreshAllFeeds @3 () -> ();

  # Unsubscribe. Errors if the principal doesn't own the feed.
  removeFeed @4 (feedId :Int64) -> ();

  # === Discovery ===

  # Probe a page URL for subscribable feeds *through the forward proxy*,
  # without subscribing. The other classic egress entry point.
  discover @5 (url :Text) -> (subscriptions :List(Subscription));

  # === Categories ===

  listCategories @6 () -> (categories :List(Category));

  # === Entries ===

  # Page through entries visible to the principal. All filters are
  # optional; an unset filter is omitted (Miniflux defaults apply).
  listEntries @7 (req :ListEntriesRequest) -> (resp :ListEntriesResponse);

  # One entry by id (includes full `content`). Errors "not found" if the
  # principal can't see it.
  getEntry @8 (id :Int64) -> (entry :Entry);

  # Mark entries read/unread in bulk. `status` is "read" or "unread".
  updateEntryStatus @9 (ids :List(Int64), status :Text) -> ();

  # Toggle the starred/bookmarked flag on one entry.
  toggleBookmark @10 (id :Int64) -> ();

  # === Durable change notifications (docs/durable-held-caps.md) ===

  # List entries changed after a cursor — new entries from feed polls
  # plus read/star transitions, oldest-first. Call after a `watch`
  # notification to learn what changed. (require: read)
  #
  # Idempotent drain keyed on `changedAt` (unix millis); the
  # notification carries only the cursor, so the Sink calls this to
  # learn WHAT changed. Maps onto /v1/entries?changed_after=….
  changesSince @11 (req :ChangesSinceRequest) -> (resp :ChangesSinceResponse);

  # Subscribe durably to entry change notifications; `notifyMe` fires
  # (coalesced, with a cursor) on each change until the returned
  # `Watch` is stopped.
  #
  # `notifyMe` is a persistable Trigger the CALLER owns (it implements
  # restorable.v1 so the platform can rebuild it on wake). The bridge
  # `save()`s it once — getting a durable token + the caller's wakeup
  # policy — and fires it (with a cursor) on each coalesced change,
  # waking the caller per that policy. NOTE: miniflux polls feeds only
  # while this grain is awake, so a hibernated reader detects new
  # entries on its next wake — pair a watch with a schedule.v1 wake (or
  # UI traffic) for freshness.
  watch @12 (req :WatchRequest) -> (watch :Watch);

  # Handle to a live subscription from `watch`.
  interface Watch {
    # End it: forget the saved Trigger + drop the bridge's watch state.
    # Idempotent.
    stop @0 ();
  }

  struct ChangesSinceRequest {
    sinceMillis @0 :Int64;  # exclusive cursor; 0 = from the beginning
    limit @1 :UInt32;       # 0 = bridge default
  }

  struct ChangesSinceResponse {
    entries @0 :List(Entry);
    # Pass back as the next `sinceMillis` (max changedAt seen, or the
    # request cursor when nothing changed) — lossless polling.
    nextCursor @1 :Int64;
  }

  struct WatchRequest {
    # The caller's persistable Trigger (a bare Capability so this schema
    # needn't import trigger.v1; the bridge casts it).
    notifyMe @0 :Capability;
    sinceMillis @1 :Int64;  # starting cursor; 0 = changes from now
  }

  # === Types ===

  struct CreateFeedRequest {
    feedUrl @0 :Text;
    # 0 = let Miniflux pick the principal's default category.
    categoryId @1 :Int64;
    # When true, Miniflux scrapes full content on each fetch (also
    # proxied). Off by default — it's an extra outbound request per item.
    crawler @2 :Bool;
  }

  struct ListEntriesRequest {
    # Restrict to one feed. 0 = all the principal's feeds.
    feedId @0 :Int64;
    # Restrict to one category. 0 = all.
    categoryId @1 :Int64;
    # "read" | "unread" | "removed". Empty = any status.
    status @2 :Text;
    # Only starred entries when true.
    starred @3 :Bool;
    # Page size. 0 → Miniflux default (100), hard-capped server-side.
    limit @4 :UInt32;
    # Offset for paging.
    offset @5 :UInt32;
    # "published_at" | "id" | "status" | "category_title". Empty =
    # Miniflux default.
    order @6 :Text;
    # "asc" | "desc". Empty = Miniflux default.
    direction @7 :Text;
  }

  struct ListEntriesResponse {
    entries @0 :List(Entry);
    # Total matching the filter across all pages (Miniflux returns this
    # alongside the page), so callers can drive pagination.
    total @1 :UInt32;
  }

  struct Feed {
    id @0 :Int64;
    title @1 :Text;
    feedUrl @2 :Text;
    siteUrl @3 :Text;
    categoryId @4 :Int64;
    categoryTitle @5 :Text;
    checkedAt @6 :Int64;   # unix millis; 0 if never
    # Miniflux's last fetch error for this feed (empty = healthy). A
    # forward-proxy denial lands here verbatim.
    parsingErrorMessage @7 :Text;
    disabled @8 :Bool;
  }

  struct Entry {
    id @0 :Int64;
    feedId @1 :Int64;
    # Convenience copy of the owning feed's title (Miniflux inlines it).
    feedTitle @2 :Text;
    title @3 :Text;
    url @4 :Text;
    author @5 :Text;
    # Sanitized HTML body. Populated on getEntry; Miniflux also returns
    # it in list responses, so it's filled there too.
    content @6 :Text;
    publishedAt @7 :Int64;  # unix millis
    # "read" | "unread" | "removed".
    status @8 :Text;
    starred @9 :Bool;
    # Miniflux's estimated reading time in minutes.
    readingTime @10 :Int32;
    # Last state change (new, read/unread, star) — unix millis. The
    # changesSince cursor field.
    changedAt @11 :Int64;
  }

  struct Category {
    id @0 :Int64;
    title @1 :Text;
  }

  struct Subscription {
    title @0 :Text;
    url @1 :Text;
    # Feed format Miniflux detected: "RSS" | "Atom" | "JSON" | "RDF".
    type @2 :Text;
  }
}
