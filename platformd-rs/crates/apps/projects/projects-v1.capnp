@0xd6be5fa76ff9cac1;

interface ProjectsV1 {
  # Start here. Read the project title, ordered lists, completion list, recent
  # collaborators and your account ID. Assignment grants no extra access.
  board @0 () -> (title :Text, lists :List(Column), people :List(Person), me :Text, revision :UInt64);

  # Browse a page of cards in board order. Empty filters match all active cards
  # including done. Use openOnly to exclude completed work, or archived to read
  # the archive. dueThrough is inclusive YYYY-MM-DD. Limit defaults to 25, max 50.
  cards @1 (listId :UInt64, assignee :Text, label :Text, query :Text, dueThrough :Text,
            openOnly :Bool, archived :Bool, offset :UInt32, limit :UInt32)
      -> (cards :List(Summary), more :Bool);

  # Read one card including its notes, checklist and recent discussion. For older
  # comments set before to the earliest comment ID returned. Zero means latest.
  card @2 (id :UInt64, before :UInt64)
      -> (card :Summary, notes :Text, steps :List(Step), comments :List(Comment), more :Bool);

  # Changes since revision after, oldest first, up to 50. Continue using next.
  # If truncated is true, reload board and cards to recover older changes.
  activity @3 (after :UInt64) -> (events :List(Event), next :UInt64, more :Bool, truncated :Bool);

  # Create a card. List 0 means the first open list. Optional due is YYYY-MM-DD,
  # labels comma-separated, assignee an account ID from board. Supply a unique
  # nonce for this operation and reuse it only for a retry. Requires edit.
  addCard @4 (title :Text, listId :UInt64, notes :Text, due :Text, labels :Text,
              assignee :Text, nonce :Text) -> (id :UInt64);

  # Set one field (title, notes, labels, due or assignee). Use comma-separated
  # labels, YYYY-MM-DD dates or account IDs from board. Empty clears optional fields.
  # Use the version from cards or card. On conflict re-read before editing. Requires edit.
  editCard @5 (id :UInt64, version :UInt64, field :Text, value :Text) -> ();

  # Move or reorder an active card using its version. Set before to a card in the
  # destination list or 0 to append. Moving into the completion list finishes it.
  # Moving out reopens it. Requires edit.
  moveCard @6 (id :UInt64, version :UInt64, listId :UInt64, before :UInt64) -> ();

  # Archive a card or restore it to its list. Use the current card version. Requires edit.
  archiveCard @7 (id :UInt64, version :UInt64, archived :Bool) -> ();

  # Append a checklist item to card id. Supply a unique nonce for retries. Requires edit.
  addStep @8 (id :UInt64, text :Text, nonce :Text) -> (stepId :UInt64);

  # Check or uncheck one step without changing other steps. Requires edit.
  setStep @9 (id :UInt64, stepId :UInt64, checked :Bool) -> ();

  # Comment as the calling account. Supply a unique nonce for retries. Requires edit.
  comment @10 (id :UInt64, text :Text, nonce :Text) -> (commentId :UInt64);

  # Insert a new open list before the completion list. Use a unique nonce. Requires edit.
  addList @11 (title :Text, nonce :Text) -> (listId :UInt64);

  # Rename the project (listId 0) or a list. Supply its current title. Requires edit.
  rename @12 (listId :UInt64, current :Text, title :Text) -> ();

  # Subscribe a durable Trigger to changes by others. assignmentsOnly restricts
  # wake-ups to new assignments to this account. Read activity for details.
  watch @13 (assignmentsOnly :Bool, notifyMe :Capability) -> (watch :Watch);

  interface Watch {
    # Stop notifications and forget the saved trigger.
    stop @0 ();
  }
  struct Column { id @0 :UInt64; title @1 :Text; done @2 :Bool; count @3 :UInt32; }
  struct Person { id @0 :Text; name @1 :Text; }
  struct Summary {
    id @0 :UInt64;
    title @1 :Text;
    listId @2 :UInt64;
    version @3 :UInt64;
    due @4 :Text;
    labels @5 :Text;
    assignee @6 :Text;
    archived @7 :Bool;
    steps @8 :UInt32;
    checked @9 :UInt32;
    comments @10 :UInt32;
    creator @11 :Text;
  }
  struct Step { id @0 :UInt64; text @1 :Text; checked @2 :Bool; }
  struct Comment { id @0 :UInt64; text @1 :Text; author @2 :Text; atMs @3 :UInt64; viaApi @4 :Bool; }
  struct Event {
    revision @0 :UInt64;
    cardId @1 :UInt64;
    author @2 :Text;
    atMs @3 :UInt64;
    action @4 :Text;
    title @5 :Text;
    assignedTo @6 :Text;
    viaApi @7 :Bool;
  }

  # Open one list by ID. Writable requires edit.
  openList @14 (listId :UInt64, writable :Bool) -> (cap :ListCap, interfaceId :UInt64, schema :Data);
  # Open one card, including after it moves. Writable requires edit.
  openCard @15 (id :UInt64, writable :Bool) -> (cap :CardCap, interfaceId :UInt64, schema :Data);
  # Delegate card creation only in a specific list. Requires edit.
  cardCreator @16 (listId :UInt64) -> (cap :CardCreator, interfaceId :UInt64, schema :Data);

  interface ListCap {
    # Read up to 50 active cards in this list, in board order.
    cards @0 (offset :UInt32) -> (title :Text, cards :List(Summary), more :Bool);
    # Open a card while active in this list. Writable requires edit.
    openCard @1 (id :UInt64, writable :Bool) -> (cap :CardCap, interfaceId :UInt64, schema :Data);
    # Delegate card creation only in this list. Requires write access.
    cardCreator @2 () -> (cap :CardCreator, interfaceId :UInt64, schema :Data);
  }
  interface CardCap {
    # Read this card and up to 20 comments before the given ID (zero for latest).
    read @0 (before :UInt64) -> (card :Summary, notes :Text, steps :List(Step), comments :List(Comment), more :Bool);
    # Set title, notes, due, labels or assignee using the current version.
    edit @1 (version :UInt64, field :Text, value :Text) -> ();
    # Add a comment. Use a unique nonce and reuse it only for retries.
    comment @2 (text :Text, nonce :Text) -> (commentId :UInt64);
    # Delegate just the checklist. Writable requires write access.
    checklist @3 (writable :Bool) -> (cap :Checklist, interfaceId :UInt64, schema :Data);
  }
  interface Checklist {
    # Read just the checklist steps.
    read @0 () -> (steps :List(Step));
    # Add a step. Use a unique nonce and reuse it only for retries.
    add @1 (text :Text, nonce :Text) -> (stepId :UInt64);
    # Check or uncheck a step.
    set @2 (stepId :UInt64, checked :Bool) -> ();
  }
  interface CardCreator {
    # Add a card to the fixed list. Supply a unique nonce for retries. Due is YYYY-MM-DD.
    create @0 (title :Text, notes :Text, due :Text, labels :Text, nonce :Text) -> (id :UInt64);
  }
}
