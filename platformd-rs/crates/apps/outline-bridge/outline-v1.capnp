@0xb7e3f1a9c4d20568;
# outline.v1 — capnp wrapper around the Outline REST API.
#
# Wire model: each cap is principal-bound at session-handshake time.
# The bridge acts as the session's principal: at handshake it mints
# an Outline session token by calling the grain's own /auth/proxy
# route (the same trusted-header path the browser uses — see the
# `proxy` auth plugin), then stamps `Authorization: Bearer <token>`
# on every /api/* call. So the bridge and the browser provision and
# authenticate the same Outline user through one code path; no admin
# token, no API-key bookkeeping.
#
# Multi-user model: this is a SHARED, per-WORKSPACE grain — one
# Outline team, many users. Each principal sees and edits what their
# Outline role allows. The cap's grant rights gate mutations on TOP
# of that: a read-only cap rejects every write method in the bridge,
# regardless of the principal's Outline role.
#
# Encoding: document bodies are Markdown (Outline's native format);
# timestamps are Int64 unix millis; ids are Outline UUIDs as Text.

interface OutlineV1 {
  # === Reads (require the `read` right) ===

  # All collections in the workspace the principal can see.
  listCollections @0 () -> (collections :List(Collection));

  # Page through documents, optionally scoped to one collection.
  # `pageToken` is opaque (carry it back verbatim); empty starts at
  # the first page, and an empty `nextPageToken` means no more.
  listDocuments @1 (req :ListDocumentsRequest) -> (resp :ListDocumentsResponse);

  # Fetch one document (Markdown body included) by id.
  getDocument @2 (id :Text) -> (doc :Document);

  # Full-text search across the workspace; results are ranked, each
  # with a highlighted `context` snippet.
  search @3 (req :SearchRequest) -> (resp :SearchResponse);

  # === Writes (require the `write` right; the bridge rejects
  #     these on a read-only cap before any REST call) ===

  # Create a document in a collection. `publish=false` leaves it as
  # a draft (nested under the user, not in the collection structure).
  createDocument @4 (req :CreateRequest) -> (doc :Document);

  # Update a document. With `append=true`, `text` is appended to the
  # existing body (the agent-friendly "add a section" verb); other-
  # wise `title`/`text`, when non-empty, replace.
  updateDocument @5 (req :UpdateRequest) -> (doc :Document);

  # === Types ===

  struct Collection {
    id @0 :Text;
    name @1 :Text;
  }

  struct Document {
    id @0 :Text;
    title @1 :Text;
    collectionId @2 :Text;
    text @3 :Text;          # Markdown body
    url @4 :Text;           # path for linking, e.g. /doc/<urlId>
    updatedAt @5 :Int64;    # unix millis
  }

  struct ListDocumentsRequest {
    collectionId @0 :Text;  # empty = all collections
    pageSize @1 :UInt32;    # 0 = bridge default
    pageToken @2 :Text;     # opaque; empty = first page
  }

  struct ListDocumentsResponse {
    documents @0 :List(Document);
    nextPageToken @1 :Text;
  }

  struct SearchRequest {
    query @0 :Text;
    pageSize @1 :UInt32;    # 0 = bridge default
  }

  struct SearchResponse {
    results @0 :List(SearchResult);
  }

  struct SearchResult {
    documentId @0 :Text;
    title @1 :Text;
    context @2 :Text;       # highlighted snippet around the match
  }

  struct CreateRequest {
    collectionId @0 :Text;
    title @1 :Text;
    text @2 :Text;          # Markdown body
    publish @3 :Bool;
  }

  struct UpdateRequest {
    id @0 :Text;
    title @1 :Text;         # empty = leave unchanged
    text @2 :Text;          # empty = leave unchanged
    append @3 :Bool;        # true = append `text` to the body
  }
}
