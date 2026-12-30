# Jot

Jot is a shared note with an optional checklist. Launch one grain per note
from Darude’s app library. Use **Share & access** to give the household
**edit** access or send someone a **view** link. Both can read the whole
note, including checked and hidden items. Each grain has its own data and
permissions.

## Take it shopping

- Tap the title to change it. Add quantities, a store name or a reminder
  in the note underneath. Tap an item to edit it in place.
- Type an item and press Enter to keep adding. Paste several lines into
  **Add an item** to add them together. Jot also understands copied bullets
  and Markdown checklist prefixes.
- Pick up an item by its dotted handle to reorder it. You can also use
  its menu or **Alt + ↑ / ↓**. Set the order once to match the aisles.
- Check an item to move it out of the way. Fold **Checked** to hide past
  purchases on this device. For the next trip, type a few letters and
  choose **Add again**. Adding the same name ignores capitalization and
  restores the original row in its original order.
- Use the menu beside **Checked** to uncheck everything or permanently
  delete checked rows. The search button finds both active and checked
  items. Individual deletions have a short **Undo** window.
- Switch **Checklist → Plain note** for a writing surface. Switching back
  reveals the list again. Choose a shared color from the palette. Copy
  or download the visible note as text from the top-right menu.

Changes save automatically. Two people can check off different items at
the same time. If they edit the same text, Jot shows both versions so the
second editor can choose. On a brief network interruption, **keep the tab
open** until you see **Saved**. Pending changes live in the tab and retry
on reconnect. There is no offline cache of the note. The grain stores a
single atomically replaced file, `jot.json`, in its private state directory.

## Connect another grain

Share `jot.v1` through Darude’s existing agent or grain-sharing flow.
`snapshot` reads the note, revision, and all items with stable IDs.
`addItem`, `renameItem`, `setChecked`, `removeItem` and `editNote` require
edit rights. The browser and capability API use the same operations.
See [jot-v1.capnp](jot-v1.capnp) for parameters and preconditions.
No external service or network access is needed.

A note can hold 50,000 characters and 2,000 checklist items of up to
500 characters each. Paste up to 200 items at a time.

## Build and test

From `platformd-rs`, with the repository toolchain and Cap’n Proto installed:

```sh
cargo test --locked -p darude-jot
cargo build --locked -p darude-jot
python3 crates/apps/jot/tests/browser.py
```

The browser test uses Python Playwright and Chromium. It starts a temporary
Unix socket and a loopback proxy with independent editor and viewer sessions.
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
