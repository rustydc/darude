# Shell UI

The platformd shell (`/shell/`) is a **Preact + HTM** single-page app with
**no build step**. The browser loads ES modules directly; an import map in
`index.html` resolves the bare specifiers, and `htm` gives JSX-like markup
via tagged template literals (no transpile). Everything here is embedded
into the platformd binary with `include_str!` (see `http.rs`,
`shell_asset`) and served as static assets under `/shell/`.

## Working in the shell

| Page | Path | Main task |
| --- | --- | --- |
| My grains | `/shell/` | Open a grain, switch between grid and list, or use its ••• button for details, sharing, logs and backups. |
| App library | `/shell/library` | Launch a new grain from an available package. Administrators can upload packages. |
| Agents | `/shell/agents` | Bind a grain to an agent and inspect or revoke its permissions. |
| Access | `/shell/access` | Decide service and network requests. Permissions, Share links, Network and Connect grains live under this path. |
| Activity | `/shell/activity` | Search the latest 200 audit records, filter errors and inspect the access path for a call. |
| Console | `/shell/console` | Invoke a grain method or schedule a call. |
| Administration | `/shell/admin` | Manage users and sandbox grants. Visible to administrators. |

Press **Ctrl+K** or **⌘K** in the shell to find a visible grain or a page.
You can combine words from the app name, original name, grain ID and personal label.
The arrow keys select a result. Enter opens it. A framed grain has its
own keyboard context. The back arrow returns to the last workspace page.

In **My grains → All**, use **Arrange** to move grains with the drag handles
or arrow buttons. **Save order** updates your shelf across devices. Hidden
grains, background services and apps keep their positions. In grain details,
the pencil edits your personal label. **Rename** changes the grain name
for everyone and requires owner or administrator access.

After hiding a grain, select **Undo** or find it again in **Hidden**.
Hiding has no effect on access or on shared shelves. To remove access,
use **Access → Permissions**. Expand the grant to check its holder and
delegation path before revoking it.

In **Access → Requests**, choosing a source shows its declared permissions.
They start checked. Clear any you want to omit before selecting **Approve**.
Approving with all permissions cleared still grants a connection. Choose
**Deny** to decline it entirely.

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
- `app/dashboard.js` handles agents, sharing, access, activity and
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
