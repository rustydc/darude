---
name: verify
description: Boot platformd locally and drive a change end-to-end through the shell HTTP API and browser UI.
---

# Verifying platformd changes end-to-end

## Build + boot

```bash
cd platformd-rs && cargo build --bin platformd   # debug binary is fine
cd .. && rm -rf /tmp/dv-data && mkdir -p /tmp/dv-data
DARUDE_DATA_DIR=/tmp/dv-data DARUDE_PORT=7797 DARUDE_WORKSPACE=$(pwd) \
  platformd-rs/target/debug/platformd > /tmp/dv.log 2>&1 &
# wait for {"ok":true}
curl -sf http://localhost:7797/healthz
```

Gotchas:
- **Keep DARUDE_DATA_DIR short** (e.g. `/tmp/dv-data`). Grain sockets
  live at `<data>/instances/<uuid>/run/http.sock`; a deep data dir
  overflows `SUN_LEN` and the grain proxy fails with
  "path must be shorter than SUN_LEN".
- **Shell JS is `include_str!`'d into the binary.** After editing
  anything under `src/shell/`, you must `cargo build --bin platformd`
  and restart — `cargo test` alone rebuilds the lib but not the bin
  you're running.
- `pkill -f platformd` matches the bash wrapper that launched it;
  check with `ps` before concluding a stray server is running.

## Admin session + a driveable grain

```bash
TOKEN=$(grep -oE 'setup\?token=[A-Za-z0-9_-]+' /tmp/dv.log | head -1 | sed 's/^setup?token=//')
curl -sf -c /tmp/dv.cookies -H 'content-type: application/json' \
  --data "{\"token\":\"$TOKEN\",\"handle\":\"alice\",\"displayName\":\"Alice\",\"password\":\"hunter2hunter2\"}" \
  http://localhost:7797/setup
# install+launch an app dir (workspace-relative, field is appDir):
curl -s -b /tmp/dv.cookies -X POST -H 'content-type: application/json' \
  --data '{"appDir":"apps/<x>"}' http://localhost:7797/api/apps
```

First-party catalog apps are mostly `runtime: image` (need gVisor/crun).
For a plain-bwrap driveable grain, drop a throwaway app dir in the
workspace with `runtime: {type: command, command: [/usr/local/bin/python3, serve.py]}`
and a python `socketserver.UnixStreamServer` HTTP server bound to
`$DARUDE_HTTP_SOCKET`, writing test state under `$DARUDE_STATE_DIR`.
Reach it via the path proxy: `curl -b /tmp/dv.cookies http://localhost:7797/app/<iid>/...`
(delete the app dir afterwards; don't commit it).

## Browser UI

Playwright + the preinstalled `/opt/pw-browsers/chromium` works:
login page fields are `#handle` / `#password`; the dashboard tab nav
is `nav#nav >> text=<tab>` (a bare `text=apps` hits the sidebar
"APPS" label instead). `confirm()` dialogs → `page.on('dialog')`;
file pickers on dynamically-created inputs still fire `filechooser`.
Never wait on `networkidle` — the shell holds a permanently-open
/api/events SSE stream, so the network is never idle; wait on
selectors instead. To exercise authed endpoints outside the browser,
note the session cookie's jar line starts with `#HttpOnly_` (a naive
`grep -v '^#'` drops it); driving fetches via `page.evaluate` is
easier. SSE streams are curl-able: `curl -N -b cookies
localhost:7797/api/events` (add `?log=<iid>` for a grain's log).

The e2e scripts in `scripts/e2e-*-rs.sh` + `scripts/lib-e2e.sh` are
the reference for the full image/gVisor flows.
