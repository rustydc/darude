@0xc52a6efb69ae228c;

using Blob = import "/blob.capnp".Blob;

interface WhiteboardV1 {
  # Read the tab directory, revision and layout. Empty tabId selects the
  # first tab. Coordinates start at each item's top left before rotation.
  # Use render to see images and strokes. Revisions span all tabs.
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
  # Draw or arrange up to 128 objects in one undoable edit. Pass the exact
  # snapshot revision and either tabId or a newTab title. Create nodes before
  # arrows. Re-read on conflict. Use render to check the layout.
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
    # create, move, resize, label, align or distribute. For unused fields
    # supply empty strings or lists, zero sizes and false flags.
    op @0 :Text;
    # Unique new ID for create, existing ID for move, resize or label.
    # Use letters, digits, underscores or hyphens. For layout use ids instead.
    id @1 :Text;
    # Create a rect, ellipse, diamond, text, note, arrow, line, ink, marker
    # or calligraphy object. Shapes and connectors accept text labels.
    kind @2 :Text;
    # Absolute top left for create or move, x right and y down.
    x @3 :Float64;
    y @4 :Float64;
    width @5 :Float64;
    height @6 :Float64;
    text @7 :Text;
    # Stroke or text color. Use #rrggbb for color and fill.
    color @8 :Text;
    fill @9 :Text;
    # Stroke width, or font size for text and notes. Zero uses defaults.
    size @10 :Float64;
    # Bind an arrow with both fromId and toId. Leave points empty.
    fromId @11 :Text;
    toId @12 :Text;
    # Use straight, curve or elbow for a connector.
    route @13 :Text;
    # Absolute coordinates. Use two points for an unbound line or arrow,
    # or up to 2048 samples with pressure from 0 to 1 for freehand strokes.
    points @14 :List(Point);
    # Objects to arrange together with align or distribute.
    ids @15 :List(Text);
    # Align left, center, right, top, middle or bottom.
    # Distribute horizontal or vertical.
    mode @16 :Text;
    # Optional hand, print or sans lettering.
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
