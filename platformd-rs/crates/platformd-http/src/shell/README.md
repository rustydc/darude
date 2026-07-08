# Shell UI

The platformd shell (`/shell/`) is a **Preact + HTM** single-page app with
**no build step**. The browser loads ES modules directly; an import map in
`index.html` resolves the bare specifiers, and `htm` gives JSX-like markup
via tagged template literals (no transpile). Everything here is embedded
into the platformd binary with `include_str!` (see `http.rs`,
`shell_asset`) and served as static assets under `/shell/`.

## Layout

```
index.html          host page: styles, import map, mounts /shell/app/main.js
app/
  preact.js         re-exports preact + preact/hooks, exports `html` (htm.bind(h))
  api.js            fetch wrappers + the name-resolution caches (instances/users/caps)
  ui.js             shared bits: Pill, Chain, useLoader, useInterval, AsyncButton
  ctx.js            AppCtx — navigation + cross-cutting actions for the tabs
  dashboard.js      the tab views (instances/apps/capabilities/audit/share-links/
                    powerbox/users) + the share & new-user dialogs
  console.js        the console tab (recursive capnp-schema form → invoke/schedule)
  main.js           App shell: sidebar, top bar, routing, grain iframe, auto-refresh, mount
vendor/
  preact.module.js  pinned ESM builds, served locally (no runtime CDN)
  hooks.module.js
  htm.module.js
login.html / signup.html / setup.html   server-rendered auth pages (plain HTML)
```

## Conventions

- Tab components fetch their own data via `useLoader(...)`, keyed on the
  `tick` from `AppCtx` so the 5s auto-refresh re-runs them. The interactive
  `console`/`powerbox` tabs intentionally omit `tick` so typing isn't wiped.
- `nameFor(id)` resolves subject/object ids to friendly names from the
  shared caches in `api.js`; loaders populate those caches as a side effect.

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
