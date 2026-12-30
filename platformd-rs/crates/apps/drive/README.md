# Shared Drive

One grain presents a collection of Darude volumes. Files stay on their original
volumes. Workspace, Agent Chat and other holders of the same volume see the
changes there.

## Set up a drive

1. Launch **Shared Drive** from the app library.
2. In the Darude sidebar, open a volume. Choose **Share with a grain** and
   select this Drive. Leave the mount slot blank. Enable **Can write** only
   for volumes where Drive editors should be able to change and delete files.
3. Refresh Drive. Repeat for additional volumes. Use the grain's **Share**
   action to invite people.

**Every viewer can read and download every attached volume.** Editors can
also write to volumes shared with write access. This includes permanent,
recursive deletion. Use separate grains for groups with different access.
Revoking a volume share in Darude stops new reads and writes, including
subsequent chunks. Files already delivered to a browser cannot be recalled.

## Using Drive

- Open a volume to browse in list or grid view. Double-click an item or select
  it and choose **Open**. Use Ctrl/Cmd or Shift for multiple selections.
- Drop files into a writable folder, or use the file and folder pickers.
  Rename and move within a volume. Copy individual files or a selection of
  files between volumes. Existing destination files are never replaced.
- Search filenames across all volumes. This uses `fs.v1.glob`, including its
  ignore rules and a limit of 200 matches per volume. Recent and Starred
  store shortcuts in the current browser for this account and Drive.
- Preview images, audio, video, plain text (including Markdown source) and
  PDFs. The embedded PDF.js reader supports continuous scrolling, page jumps,
  text selection, search (Ctrl/Cmd+F), zoom, fit and rotation. Search needs a
  document text layer. Password-protected documents require downloading.
  The reader and its worker run locally without a third-party viewer.

## Implementation

The grain uses `Self.held()` for each request and accepts readable, unslotted
`fs.v1` volume grants. Each is addressed by its opaque grant key. Labels may
collide or be reused. Revocation and regranting yield a different key.
The platform verifies live authority on each filesystem operation. There is
no host mount, personal volume API, external network grant or second file store.
Agents can use Darude's existing volume grants directly.

Downloads support a single HTTP byte range and stream 4 MiB chunks.
Uploads and file copies stage data beside the destination in a
`.drive-<uuid>.part` file. Each append checks its offset. The closing rename
uses the platform volume's atomic `noReplace` option. An interrupted upload
can leave a part file that an editor can remove. A batch commits one file at a time.

## Build and test

The bundled assets are checked in for the Rust-only catalog build. To change the
UI, edit `ui/`, then run `npm ci && npm run build` there and commit the updated
assets. The app serves third-party notices at `./licenses.txt`.

From the repository root, on a development machine with the Darude build
toolchain, gVisor, Chromium and Python Playwright installed, run

```sh
(cd platformd-rs && cargo test --locked -p darude-drive && cargo build --locked --bin platformd)
(cd platformd-rs && cargo build --release --locked --target x86_64-unknown-linux-musl -p darude-drive)
bash scripts/pack-oci.sh --bin platformd-rs/target/x86_64-unknown-linux-musl/release/drive \
  --at /drive --name darude.local/drive --strip --out platformd-rs/crates/apps/drive/img.tar
RUST_LOG=info DARUDE_DEFAULT_ISOLATION=gvisor python3 platformd-rs/crates/apps/drive/tests/browser.py
```

The browser test uses a temporary platformd directory and two independent
accounts. Set `CHROMIUM` to override the browser executable or `DRIVE_SHOTS`
to save test screenshots. The shared test harness accepts `RELAY_TEST_PORT`.
