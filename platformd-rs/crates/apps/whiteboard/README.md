# Whiteboard

One grain holds a set of shared, zoomable canvases. Launch **Whiteboard** from the
Darude app catalog. The first board is an editable camping sketch. Open the
board menu and choose **Start blank** to clear it. The example fits the first
editor’s orientation when they make a change. Saved objects keep their world
coordinates on every device.

## Tabs

- Click **+** next to the tabs to add a blank canvas after the current one.
  Use the down arrow beside the tabs for the full list, including **New tab**
  on phones. Swipe the tab name on compact screens, use Shift+Page Up or
  Shift+Page Down, or focus a tab and use the arrow keys.
- Double-click the active tab to rename it, or use **Rename tab** in the tab
  menu. **Duplicate tab** copies the whole canvas with its arrow connections.
  Drag tabs into order on desktop or use **Move left** and **Move right**.
  **Delete tab** asks for confirmation and keeps at least one tab.
- Everyone sees the same tab names, order and contents. Viewers can switch
  tabs. Editors can manage them. Cursors and the editor list are scoped to
  the current tab.
- Switching saves pending edits. Your browser remembers the active tab across
  reloads. Each tab has its own camera and undo history during the session.
  Copy a selection and paste into another tab to place it at the center of
  your view. Import, export and clearing operate on the current tab only.

## Controls

- Draw with a mouse, touch, or a stylus. Pointer Events supply pressure and
  coalesced samples when available. The stylus eraser or barrel button temporarily
  erases whole objects. **Pen only** reserves single-finger drags for panning.
- With the pen, calligraphy brush or highlighter active, open **Style** and
  drag **Smoothing**. Watch the sample change as you drag. At 0% the brush
  follows the raw path. Higher values steady the line and pressure. Each
  brush remembers its own setting on this device for future strokes.
- A stylus controls width with pressure. With a mouse or finger, draw slowly
  for a heavier line or flick for a thinner one. The highlighter stays even.
- Pan and zoom with two fingers. On desktop, drag with Space held, use the hand
  tool, or drag with the middle button. Scroll to zoom under the cursor.
- Select with V, drag a box, or Shift-click additional objects. Drag a corner
  to resize and the top handle to rotate. Shift constrains transforms.
- Double-click or double-tap a shape to add a label, or select it and press
  Enter. Choose left, center or right and top, middle or bottom. Labels start
  centered on both axes. On lines and arrows, vertical alignment places the
  label above, on or below the stroke.
- Press Shift+Enter for a new line, Enter to save or Escape to cancel. Clearing
  the label keeps the shape. To change the alignment of several labels at once,
  select the shapes and choose **Text alignment**.
- Pick a font while editing text, notes or shape labels. **Patrick Hand** gives
  new labels upright hand printing. **Caveat** gives notes and standalone text
  a looser script. **Inter** keeps older shape labels in their original style.
  Use **Style** to change several selected items together. The board remembers
  your choices for new labels and for notes and text separately during a session.
- Use P for pen, M for highlighter, E for eraser, R for rectangle, O for ellipse,
  D for diamond, A for arrow, L for line, T for text and N for a sticky note.
  On phones the overflow button holds additional tools.
- Press **B** for **Calligraphy** or choose it from **More tools** on a phone.
  In **Style**, try a 35° nib and pull along its edge for a fine line. Pull
  across it for a wide stroke. Pen pressure controls the width. Select an
  existing stroke to adjust its angle, color or width.
- Choose a shape, text or sticky note tool, then tap **Lock tool** or press Q
  to keep placing items. Escape returns to selection. Pens stay active
  automatically. Hold Alt or Option while starting a drag to copy a selection.
- Use **Next note** or Alt/Option+Enter in a sticky note to save it and
  start another to the right. Hold a dragged item near the edge to keep panning.
- Double-tap a note or text to edit. Choose **Done** or press Ctrl/Command+Enter.
  Escape cancels. Press ? for the guide, Shift+1 to fit everything and Shift+2
  to fit the selection.
- Paste, drop or upload a PNG, JPEG or WebP. Images are embedded with a maximum
  edge of 2,048 pixels. Export the board or selection as PNG, or export the
  editable board as JSON. **Open board file** replaces the current tab after
  confirmation. Undo and redo keep up to 100 local steps per tab in the current session.

## Diagrams

- Draw an arrow between objects. A highlighted target attaches the arrow to
  its outline. Pause for a moment for a dot that pins the end to a specific
  spot. Drag the endpoint again to reconnect, or drop it in empty space to
  detach it. Deleting a target leaves the free end in place.
- Tap a **+** beside a selected rectangle, ellipse, diamond or note to add a
  connected sibling. Drag the handle to choose its position.
- In **Style**, pick **Straight**, **Curved** or **Elbow** for a connector.
  Elbows use right angles between endpoints and may cross unrelated objects.
  Choose **Sketch** for hand-drawn edges, **Clean** for precise outlines,
  or **Hatch** for a shaded fill. Sketch strokes are seeded by object ID so
  collaborators and PNG exports see the same marks.
- Pink guides align centers with centers and edges with edges. They also show
  equal gaps. Small pointer movements keep the current guide active.
  Hold Ctrl or Command to bypass snaps and magnets. Toggle **Smart guides**
  in the board menu to switch off alignment snapping on this device.
- Select two or more objects and choose **Arrange** to align edges or centers,
  distribute horizontally or vertically, or **Tidy up** into a grid. Attached
  arrows follow the layout. Each action is one undo step.

## Sharing and storage

The app runs without egress. The frontend uses Canvas 2D, browser APIs, original
vector artwork, and locally bundled Inter, Caveat and Patrick Hand fonts
(SIL OFL 1.1, see the licenses in `assets/`). Rust embeds the frontend at compile time.

The HTTP proxy supplies the grain rights. A `view` grant allows reading and
exporting. An `edit` grant also allows modifying the canvas. Owners have both.
The grain saves each accepted revision to `DARUDE_STATE_DIR/board.json` before
notifying readers. Clients submit changed objects and long-poll for updates.
A revision conflict causes the client to reapply outstanding edits on the
new snapshot. Independent edits survive. Concurrent edits to the same object
use the last accepted change. There is no character-level merging.
The grain can hold 100 tabs and up to 24 MiB in total, with up to 6,000 objects
per tab. Older single-board files open as the first tab. The first accepted
edit writes the new format. The editable JSON export remains a single board.

## Drawing with an agent

Grant the agent access to this Whiteboard grain. With **view** access it can
read the tab directory and inspect a board. Give it **edit** access to draw.
Review tool calls in chat as usual. Try asking it to

> Draw our sign-in flow on a new tab called Authentication. Connect the
> browser, identity provider and API with labeled arrows. Check the result
> and fix any overlapping labels.

With live cursors enabled, a teal Agent pointer previews the drawing on the
current canvas. New tabs and offscreen drawings appear in a small preview.
Select **Open** to visit a new tab. Preview frames are temporary and can be
skipped for large drawings. They never change saved content.

**Undo drawing** restores the tab before the most recent agent action. If
the agent created a tab, undo removes it, provided another tab remains.
Editors share this one undo record. It expires when the target tab changes,
another agent action succeeds or the grain restarts. The drawing itself is
saved normally.

### Whiteboard API

Other grains can request [`whiteboard.v1`](whiteboard-v1.capnp).

- `snapshot` returns the tab directory, revision, title, object layout, text,
  styles and bindings. It omits image data and pen samples.
- `render` returns a PNG overview and its world bounds for visual inspection
  without an open browser. Fonts, stickers and strokes are approximate.
  Use the snapshot for exact labels and IDs.
- `compose` applies up to 128 operations as a single edit. Use `tabId` for an
  existing tab or `newTab` for a new tab. Pass the latest snapshot revision.
  If anyone edits the grain before the drawing is saved, read it again and
  reconsider the layout. Invalid batches leave the board untouched.
- `addNote` adds one sticky note with edit access.
- `watch` notifies a durable Trigger when the grain changes. Revisions and
  change notifications cover all tabs. An empty tab ID selects the first tab
  unless creating a new one.

For example, given a snapshot at revision 12, this `compose` call creates a
new tab with two editable nodes and a bound arrow. Unused fields are omitted
for readability.

```json
{
  "revision": 12, "tabId": "", "newTab": "Login",
  "operations": [
    {"op": "create", "id": "web", "kind": "rect", "x": 0, "y": 0, "text": "Browser"},
    {"op": "create", "id": "api", "kind": "ellipse", "x": 400, "y": 0, "text": "API"},
    {"op": "create", "id": "request", "kind": "arrow", "fromId": "web", "toId": "api", "text": "Sign in"}
  ]
}
```

Use `move`, `resize` or `label` with an object ID to revise an existing drawing.
Use `align` or `distribute` with an array of IDs to arrange nodes together.
Bound arrows follow the nodes. Ink, marker and calligraphy strokes accept
absolute points with optional pressure between 0 and 1.

## Collaborator cursors

**Live cursors** uses a separate same-origin WebSocket at `/api/cursors`.
Editors share their Darude display names and pointer positions. Viewers can
see editor pointers without publishing their own. Click the initials to jump
to another editor’s pointer. Use the board menu to turn off both sharing and
display on this device. Hidden tabs disconnect. The grain holds this data in
memory only, outside the undo history, board files and change notifications.

## Build and test

From the repository root with the standard Rust and Cap’n Proto toolchain,
Python Playwright and Chromium installed, run

```sh
cd platformd-rs
cargo build --locked -p darude-whiteboard
cargo test --locked -p darude-whiteboard
python3 crates/apps/whiteboard/tests/board_browser.py
python3 crates/apps/whiteboard/tests/diagram_browser.py
python3 crates/apps/whiteboard/tests/tabs_browser.py
```

The browser test runs the compiled binary on a temporary Unix socket with a
loopback test proxy. Set `WHITEBOARD_BIN` to test another binary. Set
`WHITEBOARD_SCREENSHOTS` to an output directory to save the renders.

The normal `scripts/pack-first-party.sh` build produces `img.tar`. To package
only this grain using the repository’s OCI tools, start in `platformd-rs` and run

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --locked --release --target x86_64-unknown-linux-musl -p darude-whiteboard
bash ../scripts/pack-oci.sh \
  --bin target/x86_64-unknown-linux-musl/release/whiteboard \
  --at /whiteboard --name darude.local/whiteboard --strip \
  --out crates/apps/whiteboard/img.tar
tar -czf whiteboard.tar.gz -C crates/apps/whiteboard darude.app.yaml icon.svg img.tar
```

An administrator can upload the resulting archive through Darude’s app installer.
