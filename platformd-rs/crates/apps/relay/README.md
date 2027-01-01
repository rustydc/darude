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

Relay displays your Darude profile photo or initials throughout the grain.
Darude serves the image directly to your browser. Relay shows initials
offline and keeps the portrait picker for standalone workspaces.

- Everyone with access can read public channels. Owners and editors can start
  channels, set topics, post, reply, react and pin. Authors can change or
  delete their own messages. Replies survive a deleted parent.
- Only conversation members can see private channels and DMs, including
  search results, threads, files, calls and notifications. The server
  stores data without end-to-end encryption. Protect databases and backups.
- Read positions and saved messages are personal, including for viewers.
- The grain uses Darude's notification and capability discovery interfaces.
  It requests proxied egress for link previews. Other grains can use the
  [`relay.v1` API](relay-v1.capnp) through Darude's existing grants.

## Using Relay

Use **Ctrl/⌘ K** to find channels and search message text and filenames.
**Activity** brings together your posts and reactions, incoming DMs and
group messages, @mentions, replies in threads you've joined, and reactions
to your messages. The newest items appear first. Select an item to jump
to its message or thread reply. Muting alerts does not hide activity.
Messages use their current text. Deleted messages and withdrawn reactions
disappear. On upgrade, Relay matches past mentions using current handles.
Reactions made before version 0.9.0 have no recorded time and remain on
their messages only.

Pins are shared with the
conversation and bookmarks are personal. Hover, tab to or tap a message
for actions. On desktop, Enter sends and Shift+Enter adds a line. On a
phone, tap Send. Drag, paste or attach one file up to 100 MB per message.
On a touch device, tap **+** in a message or reply to choose **Photos &
videos**, **Files**, **Take photo** or **Record video**. The device and
browser decide which picker or camera opens. On desktop **+** opens
the file chooser directly.

Type `@` or tap the **@** button in a message or thread reply. Search by
name or handle, then tap a match or use the arrow keys and Enter or Tab.
Escape dismisses the suggestions. Only members of this conversation are
suggested. Relay uses underscores for spaces and adds a number to resolve
duplicate handles. The bell settings still control who gets a notification.

Choose **New message → New group message** and select at least two other
people. Selecting the same people reopens their history. Changing the
participants opens a different conversation.

Select **Private channel** when creating a channel. The creator can add
and remove people from **Members**. New members see earlier messages
and files. Other members with edit access can leave. Workspace rights
still apply, so a viewer invited to the channel remains a viewer.
Existing public channels stay public.

### Organize your sidebar

On a phone, swipe right from the left edge of the conversation or tap the
menu button. Swipe left on the drawer, tap outside it or choose a channel
to close it.

Choose **Organize channels** (the sliders beside **Channels**). Drag the
handles or use the arrows to reorder channels and move them between
sections. Add a section, edit its name, or remove it to return its channels
to **Channels**. Choose **Save layout**. Each member, including a viewer,
has a personal layout that syncs across sessions for the same account.
Direct messages stay sorted by recent activity.

Tap a section name to collapse it. The current channel stays visible and
the section heading shows unread messages in hidden channels. New channels
appear under **Channels**.

### Archive and restore

Select a channel's name above the conversation and choose **Archive
channel**. This ends calls and makes the channel read-only for all members.
Find it again under **Archived** or in search. Members can still read
messages and threads, download files and save messages. **Restore** returns
the channel to its previous section. Private members can leave or be
removed while a channel is archived. Restore it before adding new members.

With edit access, the creator can archive and restore a channel. Workspace
owners can also manage public channels, including older channels with no
recorded creator. Only the creator manages private channels. **#general**
and direct messages always stay active.

### Link previews and video

In public channels, Relay looks up the first eligible HTTPS link when
someone posts or edits a message. To skip a link, put it in angle brackets
like `<https://example.org/>` or use inline code. In private channels and
DMs, the author must choose **More actions → Add link preview** and confirm.
Fetching discloses the URL, including its query string, to the site. Avoid
previewing sensitive links. The site may redirect or specify an image on
another host. Relay sends no browser cookies and stores a small local
thumbnail under the message's access rules. The author can remove the
preview from the same menu. Editing or deleting the message clears it.

Darude checks each connection against the grain's egress policy. In prompt
mode, approve new sites in the shell and use **Add link preview** to retry.
Blocked requests leave the message intact. Standalone previews are off by
default. To enable them, set `RELAY_PREVIEW_PROXY` to a trusted HTTP CONNECT
proxy that resolves destinations itself and blocks private, loopback and
metadata addresses, including after DNS resolution.

YouTube videos and Twitter/X posts appear inline in messages and threads.
Use the player’s own controls to start playback. YouTube links keep their
start time, including `?t=90`, `?t=1m30s`, `?start=90` and `#t=1:30`.
The link below each player opens the original page if embedding is
restricted or sign-in is required.

The browser loads these embeds as you scroll, including in private channels
and DMs. This connects to the provider and shares the Relay origin even
when server-side previews are disabled. To send a plain link without an
embed, wrap it in angle brackets or inline code.

### Custom emoji

Open **Emoji → Add emoji** in a message or reaction picker. Choose a PNG,
JPEG, WebP or animated GIF and give it a name like `big_win`. Type
`:big` in a draft or reply to find it. Use the arrow keys and Tab or
Enter to complete `:big_win:`, or tap a suggestion. Shortcodes are
searchable and stay readable offline and through the API.

Editors can add emoji. Everyone in the workspace can see them, including
emoji uploaded from a private channel or DM. The uploader or workspace
owner can remove an emoji under **Emoji → Manage**. Removing it clears
its reactions and leaves the shortcodes in messages.

Each workspace holds up to 256 emoji. Uploads can be up to 2 MB and
2048 × 2048 pixels. GIFs can have up to 100 frames at 256 × 256 pixels
and must fit in 512 KiB after encoding. Relay re-encodes images at up to
128 × 128 pixels and stores them in the workspace. No external host is
contacted.

## Offline access

Open Relay on its own HTTPS origin (localhost works for development) and
select **Notifications & offline → Make available offline**. This is
optional per device. To launch Relay directly, add its own address to the
Home Screen. Use a grain subdomain in Darude. The path proxy is for tests.

Relay keeps the most recent 60 top-level posts in each conversation you
open, plus threads you visit, in IndexedDB. It caches the app shell
separately. Received attachments, search, edits, reactions and membership
changes require a connection. Text drafts stay in the current tab.

Send posts and replies offline, including a file up to 100 MB if the
browser has enough local storage. The outbox
persists across reloads. Open Relay when back online to sync. Each send
keeps its original nonce across retries. Use the outbox banner to review
or discard pending sends. Server rejections stay visible for retry.

Only enable this on a trusted device. Local copies can be read while it
is disconnected. Clearing site data or browser eviction can lose unsent
work. A different account or workspace clears the previous account's
offline data, including unsent messages. Relay removes cached channels
and threads when a refresh shows you lost access. Revocation cannot erase
copies on a disconnected device. Use **Remove offline copies** before
handing a device to another person.

## Mobile push

Choose the bell for each channel to receive all messages, mentions and
thread replies, or none. DMs default to on. Already-read messages and your
own posts do not generate alerts. Lock screens can show channel names.
Message text and attachment names stay out of push payloads.

- In Darude, run the platform version from this branch. The shell's
  **Account → Notifications** panel registers each device and opts into
  the Relay grain. Delivery uses the new explicit-recipient
  `user-notify.v1.notifyUsers` method. Older hosts cannot deliver these
  notifications. The platform rechecks current grants, guest sessions and
  subscriptions, and applies its six-call-per-minute grain limit.
- In standalone mode, serve over HTTPS, set `RELAY_PUSH_CONTACT` to an
  operator contact such as `mailto:admin@example.org`, and use **Enable on
  this device**. Keep `vapid_key.txt` private and backed up with the
  database. The localhost default contact is for development. Relay uses
  standard Web Push with Apple, Google, Mozilla or Windows push endpoints.
- On iPhone or iPad, add the relevant app to the Home Screen and launch
  it there before granting permission. Use Darude for grain notifications
  and Relay for standalone notifications.

## Live calls

Open a channel or a DM with another person and choose the video camera in
the header. Preview yourself, choose your mic and camera, then select
**Start call** or **Join call**. Both devices start off. You can join just
to listen. Expand the grid or keep the conversation visible underneath.
Browse other channels, DMs and threads while the call continues in its
original conversation. Messages go to the conversation you are reading.
Use the sidebar controls (below the header on phones) to mute, toggle
your camera, stop sharing or leave. Select the call's name to return.
If you are sharing your entire display, viewers can see what you open.

Starting another call in this tab prompts you to leave the current call
first. The new call opens in preview with your mic and camera off.
Changing conversations during a preview cancels it. Leaving a call or
closing the page ends your participation.

Channels and group DMs support up to six people per call. One-to-one
DM calls are limited to the pair.
Participants need edit access. One tab or device can represent a member in
each call. Joining from a second tab replaces the first. The room list
shows active call counts to eligible members. Open a conversation to see
who's in the call and whether a screen is being shared. Expand the banner
to see all participants, or select **Join** to preview your mic and camera
settings.

On Darude, the first participant in a one-to-one or group DM call rings
other unmuted members who have edit access and have opted in on
[Android](../../../../android/README.md#receive-incoming-calls). The alert
shows the caller and grain names. Answer opens a preview with the camera
and mic off. Joining on another device, muting the conversation or
declining stops your alert. When the caller leaves, all outstanding rings
stop. Android invitations expire after 30 seconds. Channels stay drop-in.
Standalone Relay continues to use in-app call indicators.

Once in the call, choose **Share screen** and pick a tab, window or display
in the browser. You can present even when you're the only person in the
call. Anyone who joins sees your screen and hears any shared audio. Members
with call access see a screen icon and can choose **Join to watch** with
their mic and camera off. Only participants receive the media. Each
participant can share a screen at the same time. Late joiners see all
active screens.

Screen audio starts off. To share sound, turn on **Include audio** (the
speaker beside **Share screen**) before sharing, then enable audio in
the browser picker. Prefer tab or window audio when available. System
audio may include other apps and play the call back to participants.
The browser and operating system determine which sources offer audio.
If the browser returns video alone, Relay continues with just the picture.
You can mute shared audio and your microphone independently. To add
audio to a silent capture, stop sharing and start again.

Select any screen to focus on it. Use the presenter names to switch
between screens or choose **All screens** to compare them. Focusing
silences the other screens for you. Each remote screen with audio has a
mute button and volume control, independent of voice chat. On smaller
tiles, focus the screen to access the slider. Press Escape to return to chat.

Use **Stop sharing** or the browser's stop control to end your own presentation.
Sharing stays on when other participants leave and stops when you leave
the call. Browsers without screen capture support can still view presentations.

Use HTTPS (or localhost). Two callers try a direct WebRTC connection first.
Other participants may see your IP address. With the optional Darude media
listener, Relay also provides STUN address discovery and a selective forwarding
unit (SFU). The pair switches to the SFU if a direct connection fails or
hasn't connected within eight seconds. Groups of three or more use the SFU
from the start. Each browser uploads its active tracks once, including
separate screen video and optional screen audio. Relay terminates
WebRTC encryption and forwards Opus audio and VP8 video to the
other members of the room over separately encrypted connections. Membership
changes can briefly interrupt media as the connections are rebuilt.

Without a media listener, including a normal standalone install, each
browser connects to every other participant and upload bandwidth grows
with the group. Relay keeps signaling in memory and doesn't record media.
Signaling requests recheck access. Clients close
connections on a failed check and remove unresponsive peers after a
15-second heartbeat timeout. Direct media cannot be forcibly cut off by
the server if both endpoints choose to keep exchanging it.

### Network setup

To enable the SFU, follow the [Darude UDP ingress guide](../../../../docs/udp-ingress.md)
and grant the `media` slot. Each Relay grain needs one reachable UDP port.
The default configuration uses no third-party servers. If the listener
is unavailable, you can supply external STUN servers for address discovery.
Include TURN over TCP or TLS for networks that block UDP, even with the SFU
enabled. Relay doesn't provide a TURN server.

Set `RELAY_ICE_SERVERS` or put an `ice-servers.json` file in the workspace
data directory (the grain state directory in Darude). Restart Relay after
changing it. The environment value takes precedence. Use the browser's
`RTCIceServer` array format, for example

```json
[
  {"urls": "stun:rtc.example.org:3478"},
  {"urls": ["turn:rtc.example.org:3478?transport=udp", "turns:rtc.example.org:443?transport=tcp"],
   "username": "relay", "credential": "replace-with-a-scoped-credential"}
]
```

Every member joining a call receives this configuration. Use dedicated,
quota-limited credentials and rotate them. Never put a TURN server's
administrative secret in this file.

## Sharing Relay with tools and agents

In Darude, open **Agents** and choose an identity such as `@tars`. Bind a
chat or automation to the identity. Under **Access → Grant access**, choose
the Relay workspace and select its permissions. Darude turns the methods
in [`relay.v1`](relay-v1.capnp) into tools for compatible callers.

| Grant | Available operations |
| --- | --- |
| `view` | List `conversations` and `members`, read `history` (including threads), `search`, get an `attachment` and `watch` for new messages. |
| `edit` | All of the above, plus `direct` and `group` to open DMs and `post` to send a message or reply. |

Ask TARS to list the channels. Its first authorized call adds it to the
member list with an **Agent** badge. You can now DM it or mention `@tars`.
It can see public channels and the private channels and DMs it belongs to.
Mentioning an agent does not grant it membership. The conversation list
marks archived channels with `archived`. Posting there is disabled even
with an edit grant. A caller
can retry a send with the same `nonce` to avoid posting twice.

The `attachment` tool returns a whole file up to 8 MiB by default.
For bigger files, request up to 4 MiB at a time with `offset` and `limit`.
Start at zero and continue at `nextOffset` until it equals `totalBytes`.
Each request checks the caller's current access. An agent with a separate
writable volume grant can pass blob references directly to `writeFile`
and then `appendFile` at each offset, verify the file and rename it.
That volume copy has its own access controls.

Relay uses the same Darude account ID for browser and API sessions.
Choose the identity before connecting a tool.

- **Share → People & agents → @tars** gives TARS its own membership.
  Chats bound to that service account share its inbox. Add TARS to
  private channels or include it in DMs to share those conversations.
- **Access → Connect grains** gives the receiving grain a capability
  acting as you. With `view` it can read your DMs, private channels and
  their files. With `edit` it can also post under your name. The same
  applies if the receiver forwards that capability.

Each grant keeps its own permissions. Revoking one leaves independent
grants intact. Deploy the updated platformd with Relay. API calls without
a platform account ID are rejected. Earlier API-only inboxes are not
merged into the account.

To receive future mentions and DMs, the caller can pass a durable Trigger to
`watch` with `roomId = 0` and `mentionsOnly = true`. Each `relay.message`
event supplies `roomId`, `threadId` and `nextCursor`. The caller reads the
text with `history` and decides whether to reply. Sharing alone doesn't
start a model or automatically respond to mentions. Call `stop` on the
returned watch to unsubscribe.

## Optional standalone assistant

Set `RELAY_AGENT_URL` to an OpenAI-compatible chat completions endpoint
(full HTTPS URL or loopback HTTP) and `RELAY_AGENT_MODEL` to the model
name. Optional `RELAY_AGENT_KEY` and `RELAY_AGENT_NAME` set the server-side
bearer token and display name.

The first standalone profile manages the assistant. Set up that profile
before sharing the server. Use the robot button in a channel to add the
assistant and choose a handle. By default only the first profile can
invoke it. You can allow all members to ask it in that channel.

Start a post or reply with the handle, for example `@helper draft a launch
checklist`. The configured model receives the text after the mention and
its answer appears in the same thread. The standalone assistant cannot
join DMs or private channels. Removing it from a channel suppresses outstanding replies. Work
already dispatched may continue. Interrupted calls aren't replayed.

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
python3 tests/agents.py
python3 tests/browser.py
python3 tests/device.py
python3 tests/calls.py
```

The server checks require only Python's standard library. The browser suite
uses Python Playwright and Chromium at `/usr/bin/chromium` or `$CHROMIUM`.
All five scripts accept a binary path as the first argument.
The call test uses three isolated Chromium sessions with synthetic devices,
canvases and distinct audio tones. It checks decoded video and audio from
two presenters without capturing your desktop.
If direct WebRTC is disabled, set `RELAY_TEST_ICE_SERVERS` to an ICE server
array containing a reachable TURN service.

Run `bash scripts/pack-first-party.sh` from the repository root to build
`img.tar` alongside the manifest. For an upload package, run
`tar -czf relay-grain.tar.gz darude.app.yaml icon.svg img.tar` from the app
directory. The server embeds Inter from the Whiteboard assets and serves
its license at `./Inter-LICENSE.txt`.

To test grants, private messages and subscription revocation across live
grains, run `python3 tests/delegation.py` after packaging Relay, basic-chat
and llm-fake. The test starts a temporary loopback server using
`platformd-rs/target/debug/platformd` or `$BIN` and a scripted local model.
Set `RELAY_TEST_VOLUME=1` to transfer a 100 MB attachment through the
agent to a new test volume, verify its digest and read back a range.
