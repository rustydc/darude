@0xe74dfb59b7358506;
# vikunja.v1 — capnp wrapper around the Vikunja REST API.
#
# Wire model: each cap is principal-bound at session-handshake time.
# The bridge mints a per-principal JWT from the grain's darude token
# endpoint (patches/0001 — the same endpoint the web UI's auto-login
# uses) and attaches it to every REST call, so Vikunja sees the real
# user: task creators, assignees, and per-user visibility all stay
# faithful. Mutations additionally require the grant to carry `write`
# (or `owner`) — a `read` share is read-only at the cap layer before
# Vikunja's own authorization even runs.
#
# Multi-user model: this is a SHARED grain — one Vikunja instance
# hosts every principal that touches it. Each principal is
# auto-provisioned on first sight with their own Inbox project;
# Vikunja's project sharing (users/teams) governs what crosses
# between them.

interface VikunjaV1 {
  # === Reads ===

  # Page through tasks visible to the principal (own projects +
  # projects shared with them).
  listTasks @0 (req :ListTasksRequest) -> (resp :ListTasksResponse);

  # Fetch one task. Errors if the principal can't see it.
  getTask @1 (id :Int64) -> (task :Task);

  # The principal's projects (own + shared), sorted by id.
  listProjects @2 () -> (projects :List(Project));

  # All labels owned by the principal.
  listLabels @3 () -> (labels :List(Label));

  # === Writes ===

  # Create a task. projectId 0 = the principal's first project (their
  # auto-provisioned Inbox). Labels are resolved by title,
  # created on the fly when missing.
  createTask @4 (req :CreateTaskRequest) -> (task :Task);

  # Update a task. `updateMask` selects which fields apply ("title",
  # "description", "done", "dueDate", "priority", "labels") — Vikunja's
  # own update is a full replace, so the bridge does read-merge-write
  # and untouched fields genuinely stay untouched.
  updateTask @5 (req :UpdateTaskRequest) -> (task :Task);

  # Delete a task.
  deleteTask @6 (id :Int64) -> ();

  # Create a project.
  createProject @7 (title :Text) -> (project :Project);

  # === Durable change notifications (docs/durable-held-caps.md) ===

  # Idempotent drain: task events visible to the principal since a
  # cursor (created/updated millis), oldest-first. Deletes are not
  # observable (the bridge polls the task list; a deleted task just
  # stops appearing).
  changesSince @8 (req :ChangesSinceRequest) -> (resp :ChangesSinceResponse);

  # Subscribe durably. `notifyMe` is a persistable Trigger the CALLER
  # owns; the bridge `save()`s it once and fires it (with a cursor) on
  # each coalesced change, waking a hibernated Sink per its wakeup
  # policy. Returns a `Watch` to stop.
  watch @9 (req :WatchRequest) -> (watch :Watch);

  interface Watch {
    # End it: forget the saved Trigger + drop the watch state.
    # Idempotent.
    stop @0 ();
  }

  # === Types ===

  struct ListTasksRequest {
    # Vikunja filter query (https://vikunja.io/docs/filters), passed
    # through: "done = false && dueDate < now+7d". Label filters take
    # label IDs (from listLabels), not titles. Empty = no filter.
    filter @0 :Text;
    # Full-text search over task text. Empty = none.
    search @1 :Text;
    # Sort field ("due_date", "updated", "priority", ...). Empty =
    # Vikunja's default order.
    sortBy @2 :Text;
    # true = descending (only meaningful with sortBy).
    descending @3 :Bool;
    page @4 :UInt32;      # 1-based; 0 = first page
    pageSize @5 :UInt32;  # 0 = bridge default (50, the server cap)
  }

  struct ListTasksResponse {
    tasks @0 :List(Task);
    # Total pages for this query (from Vikunja's pagination headers);
    # request the next `page` until you've seen them all.
    totalPages @1 :UInt32;
  }

  struct CreateTaskRequest {
    projectId @0 :Int64;   # 0 = the principal's Inbox
    title @1 :Text;
    description @2 :Text;  # may contain HTML, like Vikunja's own UI
    dueDate @3 :Int64;     # unix millis; 0 = none
    priority @4 :Int32;    # 0 unset, 1 low .. 5 DO NOW
    labels @5 :List(Text); # by title; missing ones are created
  }

  struct UpdateTaskRequest {
    id @0 :Int64;
    title @1 :Text;
    description @2 :Text;
    done @3 :Bool;
    dueDate @4 :Int64;     # unix millis; 0 clears the due date
    priority @5 :Int32;
    labels @6 :List(Text); # full replacement set when masked
    # Which fields above to apply: "title", "description", "done",
    # "dueDate", "priority", "labels". Empty mask = no-op.
    updateMask @7 :List(Text);
  }

  struct Task {
    id @0 :Int64;
    projectId @1 :Int64;
    title @2 :Text;
    description @3 :Text;
    done @4 :Bool;
    doneAt @5 :Int64;      # unix millis; 0 = not done
    dueDate @6 :Int64;     # unix millis; 0 = none
    priority @7 :Int32;
    labels @8 :List(Text); # titles, in Vikunja's order
    # Human-facing task number within its project ("#12").
    identifier @9 :Text;
    createdAt @10 :Int64;
    updatedAt @11 :Int64;
  }

  struct Project {
    id @0 :Int64;
    title @1 :Text;
    description @2 :Text;
    isArchived @3 :Bool;
  }

  struct Label {
    id @0 :Int64;
    title @1 :Text;
    hexColor @2 :Text;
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
    id @0 :Int64;
    kind @1 :EventKind;
    task @2 :Task;
  }

  enum EventKind {
    added @0;     # updated == created
    modified @1;  # updated > created
  }

  struct WatchRequest {
    # The caller's persistable Trigger (a bare Capability so this
    # schema needs no imports; the bridge casts it).
    notifyMe @0 :Capability;
    sinceMillis @1 :Int64;  # starting cursor; 0 = changes from now
  }
}
