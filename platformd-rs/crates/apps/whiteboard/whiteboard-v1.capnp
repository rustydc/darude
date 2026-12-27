@0xc52a6efb69ae228c;

using Blob = import "/blob.capnp".Blob;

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
  # Draw, label or arrange up to 128 objects in one atomic, undoable action.
  # First snapshot the board and pass its exact revision. Specify tabId, or
  # newTab with a title and no tabId to create and populate a new tab.
  # Use op=create and a unique short id per object. Coordinates are absolute
  # board units, x right and y down. Use kind rect, ellipse, diamond, text,
  # note, arrow, line, ink, marker or calligraphy. For a diagram create nodes
  # first with x,y,width,height,text, then arrows with fromId,toId and optional
  # text and route (straight, curve, elbow). Use points [{x,y,pressure}] for
  # freehand strokes or two points for a free line or arrow. Colors are #rrggbb.
  # Edit by id with op move (absolute x,y), resize (width,height), or label
  # (text). For op align pass ids and mode left/center/right/top/middle/bottom.
  # For distribute use ids and mode horizontal/vertical. On conflict re-read.
  compose @3 (revision :UInt64, tabId :Text, newTab :Text, operations :List(Operation))
      -> (revision :UInt64, tabId :Text, changedIds :List(Text));

  # See a PNG overview of the selected tab, even without an open browser.
  # Coordinates give the world rectangle shown. Lettering and stickers are
  # simplified. Pair with snapshot for exact text, object IDs and bindings.
  render @4 (tabId :Text) -> (revision :UInt64, tabId :Text, image :Blob,
      x :Float64, y :Float64, width :Float64, height :Float64);

  struct Point {
    x @0 :Float64;
    y @1 :Float64;
    pressure @2 :Float64 = 0.7;
  }

  struct Operation {
    op @0 :Text;
    id @1 :Text;
    kind @2 :Text;
    x @3 :Float64;
    y @4 :Float64;
    width @5 :Float64;
    height @6 :Float64;
    text @7 :Text;
    color @8 :Text;
    fill @9 :Text;
    size @10 :Float64;
    fromId @11 :Text;
    toId @12 :Text;
    route @13 :Text;
    points @14 :List(Point);
    ids @15 :List(Text);
    mode @16 :Text;
    font @17 :Text;
    rough @18 :Bool;
    hatch @19 :Bool;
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
    color @16 :Text;
    fill @17 :Text;
    size @18 :Float64;
  }
}
