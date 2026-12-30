@0xc59f647c9f9c9d8c;

interface JotV1 {
  # Read this grain's single note and its checklist, including checked items.
  # A plain note keeps its list hidden until checklist mode is enabled.
  snapshot @0 () -> (title :Text, body :Text, checklist :Bool, items :List(Item), revision :UInt64, sections :List(Section));

  struct Section {
    id @0 :Text;
    text @1 :Text;
  }

  struct Item {
    id @0 :Text;
    text @1 :Text;
    checked @2 :Bool;
    sectionId @3 :Text;
    addedBy @4 :Text;
    addedByName @5 :Text;
  }

  # Add one item (1 to 500 characters). Reuse a matching checked item or
  # return the existing active item in this section. Use an empty sectionId
  # for ungrouped items. Enables checklist mode. Requires edit.
  addItem @1 (text :Text, sectionId :Text) -> (id :Text);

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

  # Create a store or category heading (1 to 100 characters). Requires edit.
  addSection @6 (text :Text) -> (id :Text);

  # Rename a heading using its current text from snapshot. Requires edit.
  renameSection @7 (id :Text, currentText :Text, text :Text) -> ();

  # Move an item to the end of a section. Use an empty sectionId for
  # ungrouped items. Requires edit.
  moveItem @8 (id :Text, sectionId :Text) -> ();
}
