# Jot

Jot is a shared checklist with an optional note. Launch one grain per list
from Darude’s app library. Use **Share & access** to give the household
**edit** access or send someone a **view** link. Both can read the whole
note, including checked and hidden items. Each grain has its own data and
permissions.

## Take it shopping

- Tap the title or an item to edit it in place. Choose **More options →
  Add note** to write a reminder under the title. Clear the text and
  tap away to hide the note again.
- Type in the **Add an item** row at the end of a list or section. Press
  Enter to keep adding there. Paste several lines into
  **Add an item** to add them together. Jot also understands copied bullets
  and Markdown checklist prefixes.
- Choose **Add section** for a store or category. Select **Include ungrouped
  items** to put your existing list under that heading. Tap the heading
  to rename it. Its menu lets you reorder sections or remove a heading
  while keeping the items.
- Swipe an active item right to tuck it under the previous top-level
  item in the same section. Swipe left to bring it back out. Jot supports
  one level of sub-items. On desktop, drag the dotted handle sideways or
  use **Alt + → / ←**. The item menu also offers **Indent**, **Outdent**
  and **Add sub-item** where available.
- Drag the handle up or down to reorder items, or drop an item in another
  section. Moving a parent moves its sub-items together. Use **Alt + ↑ / ↓**
  to move between siblings or **Move to section** to choose a destination.
  Deleting a parent keeps its sub-items as top-level items. Undo restores
  the group if the sub-items are still together.
- Tap the small avatar next to an item to see who originally added it.
  Edits, moves and repeat purchases keep that attribution. Items from
  before version 0.2.0 have no recorded author.
- Check or uncheck a parent to do the same to its sub-items. Checking a
  sub-item leaves its siblings alone. Unchecking one reopens its parent.
  Fold **Checked** to hide past purchases on this device. For the next
  trip, type a few letters and choose **Add again**. Adding the same name ignores capitalization and
  restores the original row in its original order within the section.
  Different sections and parents can have items with the same name.
- Use the menu beside **Checked** to uncheck everything or permanently
  delete checked rows. Search matches item text and section names across
  active and checked items. Individual deletions have a short **Undo**
  window while the grain is running.
- Choose a shared color from the palette. Copy
  or download the visible note as text from the top-right menu.

Changes save automatically. Two people can check off different items at
the same time. If they edit the same text, Jot shows both versions so the
second editor can choose. The grain stores the note and recent edit
receipts in a single atomically replaced file, `jot.json`.

## Take a list offline

1. Open the list online from a shelf shortcut or at its own HTTPS grain
   address. In the Darude shell, **More options → Make available offline**
   offers a link to open the grain directly. Use the same browser profile
   you'll use at the store.
2. Choose **More options → Make available offline → Save offline** and
   wait for **Available offline on this device**. This is optional for
   each list. No Android app install is required.
3. Open that grain directly even without a signal. The offline copy
   includes the note, sections, sub-items, item order and checked items.
   Editors can add, edit, indent, move, delete and check off items. Viewers
   can read and search. Bulk actions on checked items require a synced list.
4. Wait for the **Offline** indicator and pending count before closing
   Jot. Return to the list online to sync. **Saved** means the grain has
   accepted the changes. If someone edited the same text, choose **Keep
   current** or **Use mine**. If asked to verify your account, reopen the
   list online and sign in with the same account.

Jot caches its interface with a service worker. IndexedDB holds the
snapshot and pending edits for this grain and account. Reconnection
replays individual changes with their original request IDs. New items
have temporary local IDs until the grain returns permanent ones, including
an existing row's ID when two people add the same item. Without offline
access, pending edits live in the tab. Keep it open until **Saved**.

Only enable offline access in a trusted browser. Someone using the
device offline can read the list. A disconnected copy cannot receive a
revocation. When Jot detects another account or lost permissions, it
clears the previous copy, including pending edits. Browser cleanup or
storage eviction can also lose pending work. Sync first, then choose
**More options → Remove offline copy** before handing over the device.

## Connect another grain

Share `jot.v1` through Darude’s existing agent or grain-sharing flow.
`snapshot` reads the note, revision, ordered sections, and all items with
stable IDs and original authors. Group items by `sectionId` in their
returned order. An empty section ID means ungrouped. Pass a section ID
to `addItem` or `moveItem` to target a store. Use `addSection` and
`renameSection` to organize the list. All changes require edit rights.

Sub-items immediately follow their parent and carry its ID in `parentId`.
Pass that ID to `addItem` or `moveItem` together with the parent's section.
Leave it empty for a top-level item. A writable `ItemCap` can only change
its own row. If checking it would require changing another row, the call
fails. Use the full checklist's `setChecked` to check a group together.

The browser and capability API use the same operations.
See [jot-v1.capnp](jot-v1.capnp) for parameters and preconditions.
No external service or network access is needed.

A note can hold 50,000 characters and 2,000 checklist items of up to
500 characters each, with up to 100 sections of 100 characters each.
Paste up to 200 items at a time.

## Build and test

From `platformd-rs`, with the repository toolchain and Cap’n Proto installed:

```sh
cargo test --locked -p darude-jot
cargo build --locked -p darude-jot
python3 crates/apps/jot/tests/browser.py
python3 crates/apps/jot/tests/offline.py
```

The browser tests use Python Playwright and Chromium, a temporary Unix
socket and a loopback proxy with independent editor and viewer sessions.
The offline test restarts Chromium with a persistent profile and the network
disabled. The packaged test in `scripts/e2e-android-shelves.py` also checks
service worker registration and sync through Darude's grain proxy.
Set `JOT_BIN`, `CHROMIUM` or `JOT_SHOTS` to override paths. Jot embeds
Inter from Whiteboard and serves its license at `./Inter-LICENSE.txt`.

The repository’s `scripts/pack-first-party.sh` builds Jot with the catalog.
To package only Jot, run these commands from the repository root with
the musl target, umoci and skopeo installed.

```sh
(cd platformd-rs && cargo build --locked --release --target x86_64-unknown-linux-musl -p darude-jot)
bash scripts/pack-oci.sh --bin platformd-rs/target/x86_64-unknown-linux-musl/release/jot \
  --at /jot --name darude.local/jot --strip --out platformd-rs/crates/apps/jot/img.tar
tar -czf jot-grain.tar.gz -C platformd-rs/crates/apps/jot darude.app.yaml icon.svg img.tar
```

An administrator can install that archive with **App library → Upload app**.
