@0xc52a6efb69ae228c;

interface WhiteboardV1 {
  # Read the current title, revision and item layout. Coordinates are
  # world units from each item's top left before rotation. Re-read this
  # snapshot after a change notification. No image bytes or stroke data.
  # Empty tabId selects the first tab. Revisions and watches span the grain.
  snapshot @0 (tabId :Text) -> (title :Text, revision :UInt64, items :List(Item), tabId :Text, tabs :List(Tab));

  struct Tab {
    id @0 :Text;
    title @1 :Text;
    count @2 :UInt32;
  }

  # Add a sticky note at x, y. Requires edit rights. Text is plain text
  # up to 500 characters. Color can be yellow, mint, pink or lilac.
  addNote @1 (text :Text, x :Float64, y :Float64, color :Text, tabId :Text) -> (id :Text, revision :UInt64);

  # Notify a durable Trigger when this board changes. Coalesced while
  # awake. whiteboard.changed carries the latest revision. Read snapshot
  # for current state on wake. This is a refresh signal, not a history.
  watch @2 (notifyMe :Capability) -> (watch :Watch);
  interface Watch {
    # End this subscription and forget the saved callback.
    stop @0 ();
  }
  struct Item {
    id @0 :Text;
    kind @1 :Text;
    text @2 :Text;
    x @3 :Float64;
    y @4 :Float64;
    width @5 :Float64;
    height @6 :Float64;
    rotation @7 :Float64;
    # Shape labels use left/center/right and top/middle/bottom.
    # Other item kinds leave these two fields empty.
    textAlign @8 :Text;
    verticalAlign @9 :Text;
    # Stored font choice for labels, notes and text. "print" is Patrick Hand,
    # "hand" is Caveat, "sans" is Inter. Older labels without a font use
    # Inter and older notes and text without a font use Caveat.
    font @10 :Text;
    # Empty endpoint IDs indicate free ends. Missing route means straight.
    fromId @11 :Text;
    toId @12 :Text;
    route @13 :Text;
    rough @14 :Bool;
    hatch @15 :Bool;
  }
}
