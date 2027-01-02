@0xcae4dda300f40ba5;
interface SkylightV1 {
  struct Item { id @0 :Text; text @1 :Text; checked @2 :Bool; }
  # Read the one shopping or to-do list selected by the owner. Requires lists or edit-lists.
  listItems @0 () -> (name :Text, items :List(Item));
  # Append one item to the selected list. Requires edit-lists. Changes may sync to Jot.
  addItem @1 (text :Text) -> (id :Text);
  # Rename one item on the selected list, checking its current text. Requires edit-lists.
  renameItem @2 (id :Text, currentText :Text, text :Text) -> ();
  # Check or reopen one item on the selected list. Requires edit-lists.
  setChecked @3 (id :Text, checked :Bool) -> ();
  # Read events in [start, end) using YYYY-MM-DD dates and an IANA zone. Requires calendar.
  events @4 (start :Text, end :Text, zone :Text) -> (json :Text);
  # Add an event to the frame calendar. Use two RFC3339 timestamps or two YYYY-MM-DD dates (exclusive end). Requires add-events.
  addEvent @5 (title :Text, start :Text, end :Text, zone :Text) -> ();
  # Read family member IDs and names for assigning chores. Requires chores.
  members @6 () -> (json :Text);
  # Read chores for a YYYY-MM-DD date range including overdue chores. Requires chores.
  chores @7 (start :Text, end :Text) -> (json :Text);
  # Create a one-time chore for a family member. Date is optional YYYY-MM-DD. Requires edit-chores.
  addChore @8 (title :Text, memberId :Text, date :Text) -> ();
  # Complete a chore by series ID on YYYY-MM-DD. For a recurring occurrence supply its date and optional HH:MM time. Requires edit-chores.
  completeChore @9 (id :Text, completedOn :Text, instanceDate :Text, instanceTime :Text) -> ();
  # Read scheduled meals for a YYYY-MM-DD date range. Requires meals.
  meals @10 (start :Text, end :Text) -> (json :Text);
  # Read meal slots and recipes with IDs. Requires meals.
  recipes @11 () -> (json :Text);
  # Schedule a recipe for a meal slot on YYYY-MM-DD. Requires plan-meals.
  planMeal @12 (date :Text, slotId :Text, recipeId :Text) -> ();
  # Publish one JPEG or PNG to the selected frame (max 8 MiB). Requires send-photos.
  sendPhoto @13 (image :Data, caption :Text) -> ();
}
