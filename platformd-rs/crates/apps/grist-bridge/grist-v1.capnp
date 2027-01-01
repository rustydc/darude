@0xd4b1c2e3f5061829;
# grist.v1 — capnp wrapper around the Grist REST API.
#
# Wire model: this is a GRAIN-PER-DOC schema. The bridge holds
# one Grist doc id (set at start.sh time, persisted in grain
# state) and forwards every call to that doc. Callers never see
# the id; the cap *is* the doc.
#
# Auth: grist runs with GRIST_FORWARD_AUTH_HEADER=X-Darude-Username
# and trusts the header. The bridge sets it to the session
# principal's username on every outbound REST call; grist
# auto-creates the user on first sight and stamps every
# user-action with that identity. No tokens, no API keys.
#
# Value representation: cell values are wire-encoded as JSON
# text. Grist's REST API already speaks JSON for fields, so this
# avoids a typed union here that would have to track every
# possible column type (Text, Numeric, Int, Bool, Date,
# DateTime, Ref, ChoiceList, ...) plus their Grist-specific
# wrappers (timestamps as floats, refs as ints, lists as
# `["L", item, ...]`). Callers parse the JSON; the agent does
# the same with no extra schema work.

interface GristV1 {
  # The bridge checks independent read, write and schema rights on every
  # call, then Grist checks the principal. Reads include SQL and watches.
  # Record mutations require write. Table and column changes require schema.
  # The grain owner has all three rights.

  # === schema introspection ===

  # List the doc's user tables. Internal tables (`_grist_*`) are
  # filtered out — the agent shouldn't see them and the schema
  # endpoints wouldn't accept them anyway.
  listTables @0 () -> (tables :List(Text));

  # Full column schema + total row count for one table.
  getTable @1 (table :Text) -> (schema :TableSchema, rowCount :UInt64);

  # === records ===

  # Paged record list from one table, with optional filter, sort,
  # and paging.
  #
  # `filter` accepts Grist's native filter syntax
  # (`{"Status": ["open", "in_progress"]}`); empty = no filter.
  # `sort` is a column id, optionally prefixed with `-` for
  # descending. `limit` 0 means "server default" (Grist caps at a
  # few thousand).
  listRecords @2 (req :ListRecordsRequest) -> (resp :ListRecordsResponse);

  # Bulk-add records, returning their server-assigned ids in
  # the same order as the request.
  addRecords @3 (req :AddRecordsRequest) -> (resp :AddRecordsResponse);

  # Bulk-update records by id. Fields not present in a record
  # are left alone; passing `null` JSON for a field clears it.
  updateRecords @4 (req :UpdateRecordsRequest) -> ();

  # Bulk-remove records by id. Errors if any id doesn't exist;
  # partial removal is not supported (Grist's BulkRemoveRecord
  # action is all-or-nothing).
  removeRecords @5 (table :Text, ids :List(UInt32)) -> ();

  # === sql ===

  # Read-only SQL against the doc's sqlite. Grist's endpoint is
  # SELECT-only; mutating statements error. Useful as the
  # agent's main "explore the data" verb — joins across tables
  # without round-tripping every row.
  sql @6 (req :SqlRequest) -> (resp :SqlResponse);

  # === schema mutation ===

  # Add a data or formula column. `formula` empty = data column;
  # non-empty = formula column where the agent supplies a Grist
  # Python formula (`$Foo + 1`, `Tasks.lookupOne(...)`, etc.).
  addColumn @7 (req :AddColumnRequest) -> ();

  # Modify an existing column. `setFormula = false` leaves the
  # formula untouched even if `newFormula` is empty (lets the
  # caller change just the type without nuking the formula).
  modifyColumn @8 (req :ModifyColumnRequest) -> ();

  # Remove a column. Errors if the column is referenced by any
  # remaining formula — Grist won't let you orphan refs.
  removeColumn @9 (table :Text, column :Text) -> ();

  # === escape hatch ===

  # Apply Grist actions atomically. Record changes require write, table
  # and column changes require schema. Mixed batches need both. Internal
  # tables, undo and unrecognized actions require owner.
  #
  # Each action is `[name, ...args]` as JSON, matching Grist's
  # own wire format.
  applyActions @10 (actions :List(UserAction)) -> ();

  # === Durable change notifications (docs/durable-held-caps.md) ===

  # Subscribe durably to doc change notifications; `notifyMe`
  # fires (coalesced, with an `updatedAt` cursor) on each change
  # until the returned `Watch` is stopped.
  #
  # `notifyMe` is a persistable Trigger the CALLER owns (it
  # implements restorable.v1 so the platform can rebuild it on
  # wake). The bridge `save()`s it once — getting a durable token
  # + the caller's wakeup policy — and fires it on each coalesced
  # change, waking the caller per that policy. One grain = one doc
  # and Grist keeps no per-event feed we could page, so there is
  # no changesSince here: the fired payload's `nextCursor` is the
  # doc's `updatedAt` (unix millis, from the doc-metadata
  # endpoint), and the Sink re-reads whatever it cares about
  # through the read methods (`sql`, `listTables`, `getTable`,
  # `listRecords`). Detection is an `updatedAt` poll while this
  # grain is awake — Grist's metadata manager coalesces edits and
  # pushes the new timestamp within about a minute — so
  # back-to-back edits collapse into one fire, and a hibernated
  # watcher detects changes on its next wake: pair a watch with a
  # schedule.v1 wake (or UI traffic) for freshness. The probe
  # polls as the registering principal, same as every other call
  # this cap makes. Returns a `Watch` to stop.
  watch @11 (req :WatchRequest) -> (watch :Watch);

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

  # === types ===

  struct TableSchema {
    name @0 :Text;
    columns @1 :List(Column);
  }

  struct Column {
    # Internal id used in formulas + REST (`$id` references this).
    id @0 :Text;
    # Human label shown in the UI. Often same as `id`.
    label @1 :Text;
    # Grist column type. Examples: "Text", "Numeric", "Int",
    # "Bool", "Date", "DateTime:UTC", "Ref:Tasks",
    # "RefList:Tasks", "Choice", "ChoiceList", "Attachments".
    type @2 :Text;
    # Empty for data columns. For formula columns, the Python
    # expression Grist evaluates.
    formula @3 :Text;
    # True for formula columns AND for trigger-formula data
    # columns that compute a default value on insert.
    isFormula @4 :Bool;
  }

  struct ListRecordsRequest {
    table @0 :Text;
    filter @1 :Text;
    sort @2 :Text;
    limit @3 :UInt32;
    offset @4 :UInt32;
  }

  struct ListRecordsResponse {
    records @0 :List(Record);
  }

  struct Record {
    # Grist's row id, stable for the life of the row. Used by
    # update/remove and by Ref columns elsewhere in the doc.
    id @0 :UInt32;
    fields @1 :List(Field);
  }

  struct Field {
    key @0 :Text;
    # JSON-encoded value. String -> "..."; number -> 1.5; bool
    # -> true; null -> null; Ref column -> the integer row id;
    # DateTime -> number (unix seconds); ChoiceList -> ["L",
    # "tag1", "tag2"] (Grist's list marker).
    valueJson @1 :Text;
  }

  struct AddRecordsRequest {
    table @0 :Text;
    records @1 :List(NewRecord);
  }

  struct NewRecord {
    # Same as Record.fields but with no id (server assigns).
    fields @0 :List(Field);
  }

  struct AddRecordsResponse {
    ids @0 :List(UInt32);
  }

  struct UpdateRecordsRequest {
    table @0 :Text;
    records @1 :List(Record);
  }

  struct SqlRequest {
    query @0 :Text;
    # Positional params for `?` placeholders in `query`. Grist
    # only supports text args here (the underlying sqlite call
    # binds them as TEXT).
    args @1 :List(Text);
  }

  struct SqlResponse {
    cols @0 :List(Text);
    rows @1 :List(SqlRow);
  }

  struct SqlRow {
    # Cell values as JSON text, same encoding as Field.valueJson.
    values @0 :List(Text);
  }

  struct AddColumnRequest {
    table @0 :Text;
    id @1 :Text;
    label @2 :Text;
    type @3 :Text;
    formula @4 :Text;
  }

  struct ModifyColumnRequest {
    table @0 :Text;
    column @1 :Text;
    # Empty = no rename.
    newId @2 :Text;
    newLabel @3 :Text;
    newType @4 :Text;
    newFormula @5 :Text;
    # Disambiguates empty `newFormula`: false = leave the
    # formula alone, true = apply `newFormula` (so empty means
    # "convert to data column").
    setFormula @6 :Bool;
  }

  struct UserAction {
    # Action name (e.g. "AddTable", "BulkRemoveRecord",
    # "ApplyUndoActions"). See Grist's actions reference.
    name @0 :Text;
    # JSON array of the action's positional args, as Grist's
    # action engine expects on the wire.
    argsJson @1 :Text;
  }
}
