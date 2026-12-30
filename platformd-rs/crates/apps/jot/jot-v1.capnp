@0xc59f647c9f9c9d8c;

interface JotV1 {
  # Read this grain's single note and its checklist, including checked items.
  # A plain note keeps its list hidden until checklist mode is enabled.
  snapshot @0 () -> (title :Text, body :Text, checklist :Bool, items :List(Item), revision :UInt64);

  struct Item {
    id @0 :Text;
    text @1 :Text;
    checked @2 :Bool;
  }

  # Add one item (1 to 500 characters). Reuse a matching checked item or
  # return the existing active item. Enables checklist mode. Requires edit.
  addItem @1 (text :Text) -> (id :Text);

  # Check an item, or uncheck to put it back in the active list. Requires edit.
  setChecked @2 (id :Text, checked :Bool) -> ();

  # Rename an item. Supply its current text from snapshot to avoid overwriting
  # another person's change. Requires edit.
  renameItem @3 (id :Text, currentText :Text, text :Text) -> ();

  # Change the free-form body or title. Field must be "body" or "title".
  # Supply currentText from snapshot, including whitespace. Requires edit.
  editNote @4 (field :Text, currentText :Text, text :Text) -> ();

  # Remove one item permanently. Supply its text and checked state from
  # snapshot. Prefer setChecked for recurring purchases. Requires edit.
  removeItem @5 (id :Text, currentText :Text, checked :Bool) -> ();
}
