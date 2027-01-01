@0xc59f647c9f9c9d8c;

interface JotV1 {
  # Read this grain's single note and its checklist, including checked items.
  # The body is optional. The checklist is always enabled.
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
  # for ungrouped items. Requires edit.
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

  # Open one section (empty ID for ungrouped). Writable requires edit.
  openSection @9 (sectionId :Text, writable :Bool) -> (cap :SectionCap, interfaceId :UInt64, schema :Data);
  # Open one item, including after it moves. Writable requires edit.
  openItem @10 (id :Text, writable :Bool) -> (cap :ItemCap, interfaceId :UInt64, schema :Data);
  # Delegate add-only access to one section without exposing its contents.
  appender @11 (sectionId :Text) -> (cap :Appender, interfaceId :UInt64, schema :Data);

  interface SectionCap {
    # Read the heading and items in this section only.
    read @0 () -> (text :Text, items :List(Item));
    # Open an item while it belongs to this section. Writable requires edit.
    openItem @1 (id :Text, writable :Bool) -> (cap :ItemCap, interfaceId :UInt64, schema :Data);
    # Delegate add-only access. Requires a writable section.
    appender @2 () -> (cap :Appender, interfaceId :UInt64, schema :Data);
  }
  interface ItemCap {
    # Read this item.
    read @0 () -> (item :Item);
    # Check or uncheck this item.
    setChecked @1 (checked :Bool) -> ();
    # Rename using the text from read for conflict detection.
    rename @2 (currentText :Text, text :Text) -> ();
  }
  interface Appender {
    # Add one item. An existing match, even if checked, is left untouched.
    append @0 (text :Text) -> ();
  }
}
