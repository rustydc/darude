# Relay Chat

One Relay grain is a team workspace. Share the grain to invite teammates.
Relay also runs as a standalone HTTP server. Both modes serve the same UI
and keep a SQLite database. Each deployment has its own conversations.

## Standalone

Unpack the Linux x86-64 archive, run `./relay`, and open
[localhost](http://127.0.0.1:8787/). Relay defaults to a loopback listener
and writes `relay-data/relay.sqlite3` under the working directory. Set
`RELAY_DATA` to choose a different directory. Keep the directory private
and stop Relay before copying it for a backup.

Click your name in the sidebar to choose a display name, portrait and theme.
A random HTTP-only cookie identifies each browser profile. A second profile
makes a useful second user for testing. Stay on the same hostname and port.
Clearing the cookie creates a new identity and loses access to past DMs.

For a small trusted group, set `RELAY_BIND` to a socket address and
`RELAY_INVITE` to a strong shared invite code. A non-loopback bind requires a
code. Use an HTTPS reverse proxy and a dedicated origin when sharing beyond
localhost. Set an invite code even when proxying the loopback listener.
New visitors enter the code once. Changing it only affects new visitors.
All standalone members can post. Darude provides managed identities,
read-only invitations and revocation.

## Darude

Launch **Relay Chat** from Apps or install the grain archive first. The shell
supplies identity on each request. Relay trusts Darude headers only on its
Unix socket. Guests use their Darude guest identity. Members appear after
their first visit and stay in the directory for attribution.

- Everyone with access can read every channel. Owners and editors can start
  channels, set topics, post, reply, react and pin. Authors can change or
  delete their own messages. Replies survive a deleted parent.
- DMs are limited to their two participants, including search results,
  threads and attachments. Data is stored in the server database without
  end-to-end encryption. Treat server and backup access accordingly.
- Read positions and saved messages are personal, including for viewers.
- The app requests no network egress, LLM or agent capabilities.

## Using Relay

Use **Ctrl/⌘ K** to find channels and search message text and filenames.
**Threads** shows conversations you've joined. Pins are shared with the
conversation and bookmarks are personal. Hover, tab to or tap a message
for actions. On desktop, Enter sends and Shift+Enter adds a line. On a
phone, tap Send. Drag, paste or attach one file up to 5 MB per message.

Relay keeps text drafts in the current tab's session storage. A dropped
connection preserves the draft for retry. Use your browser's install or
Add to Home Screen action on the standalone or grain URL where supported.
Messages require a live connection. Mentions are highlighted text. This
version has no background push delivery.

## Development

From the repository's `platformd-rs` directory with the Darude Rust toolchain
and `capnp` installed, run

```sh
cargo run --locked -p darude-relay
```

Build and test with

```sh
cargo test --locked -p darude-relay
cargo build --locked -p darude-relay
cd crates/apps/relay
python3 tests/server.py
python3 tests/browser.py
```

The server checks require only Python's standard library. The browser suite
uses Python Playwright and Chromium at `/usr/bin/chromium` or `$CHROMIUM`.
Both scripts accept a binary path as the first argument.

Run `bash scripts/pack-first-party.sh` from the repository root to build
`img.tar` alongside the manifest. For an upload package, run
`tar -czf relay-grain.tar.gz darude.app.yaml icon.svg img.tar` from the app
directory. The server embeds Inter from the Whiteboard assets and serves
its license at `./Inter-LICENSE.txt`.
