@0xb81c193f6b41ba16;

interface CalendarV1 {
  # Check availability without event details. Pass ISO dates or UTC timestamps
  # for an exclusive range of up to a year. Date-only spans are all-day.
  busy @0 (from :Text, to :Text, offset :UInt32) -> (spans :List(Span), more :Bool);

  # List occurrences in chronological order, including recurring events. Use
  # YYYY-MM-DD or UTC times, exclusive end. Up to 100 per page. Requires view.
  events @1 (from :Text, to :Text, offset :UInt32) -> (events :List(Occurrence), more :Bool);

  # Read a single event or series master before editing. End is exclusive.
  event @2 (id :Text) -> (version :Text, title :Text, start :Text, end :Text, zone :Text,
                       location :Text, notes :Text, repeat :Text, color :Text);

  # Create an event with a new unique id (UUID recommended) and empty version,
  # or replace an entire event or series using its current version from event.
  #
  # Start and exclusive end are YYYY-MM-DD for all-day, or YYYY-MM-DDTHH:MM
  # with an IANA zone (defaults UTC). Repeat is an optional iCalendar rule,
  # e.g. FREQ=DAILY;COUNT=5. Requires edit. Preserve unchanged fields on edit.
  save @3 (id :Text, version :Text, title :Text, start :Text, end :Text, zone :Text,
           location :Text, notes :Text, repeat :Text, color :Text) -> (id :Text, version :Text);

  # Delete an entire event or repeating series. Requires edit and current version.
  remove @4 (id :Text, version :Text) -> ();

  struct Span { start @0 :Text; end @1 :Text; }
  struct Occurrence { id @0 :Text; start @1 :Text; end @2 :Text; title @3 :Text; location @4 :Text; }

  # Open one event or series. Requires view, or edit for writable.
  openEvent @5 (id :Text, writable :Bool) -> (cap :EventCap, interfaceId :UInt64, schema :Data);
  # Delegate availability only, without titles or other event details.
  availability @6 () -> (cap :Availability, interfaceId :UInt64, schema :Data);
  # Delegate creation of new events only. Requires edit.
  creator @7 () -> (cap :Creator, interfaceId :UInt64, schema :Data);

  interface Availability {
    # Read busy intervals in an exclusive date or UTC range. Up to 100 per page.
    busy @0 (from :Text, to :Text, offset :UInt32) -> (spans :List(Span), more :Bool);
  }
  interface EventCap {
    # Read the current series master. End is exclusive.
    read @0 () -> (version :Text, title :Text, start :Text, end :Text, zone :Text,
                   location :Text, notes :Text, repeat :Text, color :Text);
    # Replace this event using the current version. Preserve unchanged fields.
    update @1 (version :Text, title :Text, start :Text, end :Text, zone :Text,
               location :Text, notes :Text, repeat :Text, color :Text) -> (version :Text);
    # Delete this event or series using the current version.
    remove @2 (version :Text) -> ();
  }
  interface Creator {
    # Create an event. Use exclusive dates or local YYYY-MM-DDTHH:MM with IANA zone.
    create @0 (title :Text, start :Text, end :Text, zone :Text, location :Text,
               notes :Text, repeat :Text, color :Text) -> (id :Text);
  }
}
