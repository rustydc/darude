# Shell UI

The platformd shell (`/shell/`) is a **Preact + HTM** single-page app with
**no build step**. The browser loads ES modules directly; an import map in
`index.html` resolves the bare specifiers, and `htm` gives JSX-like markup
via tagged template literals (no transpile). Everything here is embedded
into the platformd binary with `include_str!` (see `http.rs`,
`shell_asset`) and served as static assets under `/shell/`.

## Inviting someone to Darude

As an admin, open **Administration → Users → Invite user**. Enter the
username, create the link and copy it before closing the dialog. Send it
privately. Anyone with the complete link can claim the account and its
pending shares. The link works once and stays valid until accepted or
manually revoked. Opening it alone leaves the invitation pending.

To share before they join, open the grain’s **Share & access → People &
agents** and enter the invited username. Admins can also select a username
under **Invited**. Choose permissions and click **Share**. Sharing again
from the same sender updates the pending permissions and activity label.
The sender, grain owner or an admin can cancel a pending share under
**Access** without affecting the invitation.

When the recipient sets a display name and password, Darude creates a
regular account and activates the shares the sender can still grant
through the original access path. Revoking an invitation under **Pending
invitations** cancels all its pending shares and releases the username.
If you issue another invitation, share the grains again.

## Sharing a grain

Open **Share & access → Create link**. Links require an existing account
by default. Choose **Allow guests** for browser-local guest access, or
enable account creation to let visitors sign up with this link. Enabling
both gives visitors a choice. Leave either limit blank to skip it.

The grain owner can set **Guest access** and **Account creation**
independently under **Share & access → Access**. Each has three options.

- **Disabled** removes the option from all links, including the owner's.
- **Owner only** reserves it for the grain owner.
- **Allowed** lets any signed-in collaborator offer it within their own
  permissions. Guests cannot invite other guests or offer account creation.

Both settings default to **Owner only** on new grains. Existing grains
keep **Allowed** for signed-in collaborators after the upgrade. The user
who owns a parent grain manages its spawned grains. Administrators can
manage a grain with no user owner.

Restrictions apply to old and new links. Switching to **Owner only**
keeps existing visitors' grants. Disabling guest access also asks you
to confirm which guest grants will end. This revokes those grants and
their downstream shares, closes live guest streams, and blocks indirect
guest access through shelves and parent grains while disabled. Other
signed-in grants stay valid. Allowing guests again does not restore
revoked grants or put guest access back on old links.

Owners can inspect and revoke other collaborators' links without seeing
the secret URLs. **Remove guest** withdraws one grant. A visitor with a
usable guest link can join again, so revoke the link to stop new visits.
Account creation controls only signup through the grain's links. Separate
server invitations and existing accounts are unaffected.

Opening the invitation alone never uses a place. A guest needs the same
browser session to return once the limit is reached. An account holder can
sign in again. After expiry, existing recipients can still open the grain
from their shelf. **Access** lets the sender revoke the link, including
after expiry or the last use. Other grants remain intact.

## Notifications

Open Darude over HTTPS. On iOS or iPadOS 16.4 or later, add the Darude
shell to your Home Screen from Safari and launch it there. On Android,
you can use Chrome directly. A separate install for each grain is optional.

1. Open **Account menu → Notifications → Enable on this device** and
   grant browser permission. Repeat on each device you want to use.
2. Under **Grain alerts**, turn on the grains you want. You can also
   open **Notifications** from a supported grain’s details. Each choice
   applies to all devices you enabled for this account.
3. **Test all devices** sends a test to your registered devices. Tapping
   a grain alert opens that grain in Darude.

After an upgrade, existing device registrations still work for platform
access requests. Everyone, including owners, needs to opt into grain alerts.
Turning off one device preserves your grain choices. Revoking the grant
used to subscribe ends delivery. A new invitation needs fresh consent.
Guest preferences end when the guest session expires or is replaced.

Agent Chat sends unattended replies to the requester and reminder results
to the user who set the reminder. Reply previews can appear on a lock
screen, subject to device settings.

## Working in the shell

| Page | Path | Main task |
| --- | --- | --- |
| My grains | `/shell/` | Open a grain, switch between grid and list, or use its ••• button for details, sharing, logs and backups. |
| App library | `/shell/library` | Launch a new grain from an available package. Administrators can upload packages. |
| Agents | `/shell/agents` | Create an agent, bind a chat or automation, choose its tools and review its activity. |
| Access | `/shell/access` | Decide service and network requests. Permissions, Share links, Network and Connect grains live under this path. |
| Activity | `/shell/activity` | Search the latest 200 audit records, filter errors and inspect the access path for a call. |
| Console | `/shell/console` | Invoke a grain method or schedule a call. |
| Administration | `/shell/admin` | Manage users and sandbox grants. Visible to administrators. |

**My grains → All** shows owned and shared shelves as folders, followed by
unshelved grains. Open a folder to see its contents in shelf order with
the shelf's labels. You can bookmark the shelf at `/shell/shelf/<id>`.
The link requires existing access. Use **Manage shelf** for sharing and
organization. A grain on several shelves appears inside each one. If you
remove it from the last one, it returns to the top level when you still
have access and haven't hidden it. **Mine** and **Shared** filter by
grain ownership across shelves.

Press **Ctrl+K** or **⌘K** in the shell to find a visible grain, shelf or page.
You can combine words from the app name, original name, grain ID, shelf labels and personal label.
The arrow keys select a result. Enter opens it. A framed grain has its
own keyboard context. The back arrow returns to the last workspace page.

In **My grains → All**, use **Arrange** to move unshelved grains with the drag handles
or arrow buttons. **Save order** updates your shelf across devices. Hidden
grains, background services and apps keep their positions. In grain details,
the pencil edits your personal label. **Rename** changes the grain name
for everyone and requires owner or administrator access.

After hiding a grain, select **Undo** or find it again in **Hidden**.
Hiding has no effect on access or on shared shelves. Expand a grant in
**Access → Permissions** to see its holder and delegation path. Administrators
can revoke grants here. **Manage agent** opens the relevant agent's page.

In **Access → Requests**, choosing a source shows its declared permissions.
They start checked. Clear any you want to omit before selecting **Approve**.
Approving with all permissions cleared still grants a connection. Choose
**Deny** to decline it entirely.

## Working with agents

1. Open **Agents → New agent**. Give it a handle and optionally bind a
   compatible grain, such as Agent Chat. If you need a chat first, launch
   one from the app library. A grain can act as one agent at a time.
2. Under **Access**, select **Grant access** to share another grain's API.
   Choose the permissions explicitly. Tools without a permission list give
   the agent access to the full API. The grant picker lists services you
   own, plus other services for administrators. Each binding receives
   existing and future shares. Delivery problems appear on the agent page.
3. Use **Instructions & notes** on a bound chat or in its grain details.
   The grain's owner or an administrator can edit its instructions (up to
   4,096 UTF-8 bytes). The grain writes its own pinned notes. Each grain
   retains both fields after unbinding.
4. Open **Activity** to review calls made through this agent's permissions
   within the latest 200 audit events visible to you. Calls made with the
   grain's independent permissions are excluded.

**Revoke** removes one direct share and the access delegated through it.
**Unbind** disconnects one grain and removes the permissions it received
through the agent. **Settings → Suspend agent** is permanent and removes
all bindings and grants. Settings also lets you change the agent's avatar.

## Implementation

- `index.html` loads `shell.css`, defines the import map and mounts
  `app/main.js`. Register new assets in `shell_asset` in `../http.rs`.
- `app/nav.js` defines the routes, navigation and keyboard switcher.
  `app/main.js` owns history, the sidebar, grain frames, dialogs and
  live state. `app/ctx.js` shares that state with the pages.
- `app/workspace.js` renders the home, grain details and app library.
  The user's shelf supplies display preferences and launchable factories.
  The instance feed supplies live status. The installed package list
  supplies metadata.
- `app/agents.js` handles service accounts, bindings, agent permissions,
  activity and per-grain profiles.
- `app/dashboard.js` handles sharing, access, activity and
  administration. `app/console.js` builds forms from Cap’n Proto schemas.
- `app/api.js` wraps API calls and caches names. `app/ui.js` contains
  common controls, icons, log rendering and hooks. `app/preact.js`
  re-exports the vendored Preact and HTM modules.
- The shell listens to `/api/events` and polls every 30 seconds as a
  fallback. Both request types feed the same inbox. The console and
  connection forms retain input during refresh.

## Browser regression check

From the repository root, run the following with Python Playwright and
Chromium installed. It uses system Chromium when available and otherwise
uses Playwright’s Chromium. The test intercepts all requests and exercises
the source modules with a fixture workspace.

```sh
python3 platformd-rs/crates/platformd-http/tests/shell_browser.py
```

## Updating the vendored libraries

The files under `vendor/` are the official npm ESM builds. To bump a
version, download the package tarball from the npm registry and copy the
module build out, e.g.:

```sh
curl -sL https://registry.npmjs.org/preact/-/preact-<ver>.tgz | tar xz
cp package/dist/preact.module.js        vendor/preact.module.js
cp package/hooks/dist/hooks.module.js   vendor/hooks.module.js
# htm:
curl -sL https://registry.npmjs.org/htm/-/htm-<ver>.tgz | tar xz
cp package/dist/htm.module.js           vendor/htm.module.js
```

Then rebuild platformd so the new bytes are re-embedded.
