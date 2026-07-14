# Vikunja grain

[Vikunja](https://vikunja.io) — self-hosted task manager (projects,
due dates, labels, kanban, CalDAV) — packaged as a darude grain.

## What it is

The catalog's first task app, and the agent's todo surface: a
`vikunja.v1` capnp interface lets agents create, query, complete, and
watch tasks, while humans use the full Vue UI. One static Go binary
(frontend embedded), SQLite state, no template needed.

## Architecture

```
   browser ──http──> http.sock ──ingress bridge──> vikunja:3456
                                                       │
   agent / other grain ──capnp──> session.sock <── vikunja-bridge
                                                       │ (REST + JWT)
                                                       └──> vikunja:3456
```

* **vikunja** — patched upstream binary, listens on `127.0.0.1:3456`,
  SQLite + attachments under `/darude/state`.
* **vikunja-bridge** — capnp ↔ REST. Per session it mints a real
  per-user JWT from the darude token endpoint (below) and attaches it
  to every call, so Vikunja sees the actual principal: creators,
  visibility, and project sharing all stay faithful. Mutations
  additionally require the grant to carry `write` (or `owner`).

## Multi-user model

This is a **shared** grain — one Vikunja instance hosts every
principal that touches it. Each principal is auto-provisioned on first
sight with their own Inbox project. Cross-user visibility is Vikunja's
own project sharing (share a project with a user or team); by default
principals see only their own projects.

## The auth patches

Vikunja has local/OpenID/LDAP auth — none of which fit a platform
whose proxy has *already authenticated* every request. Two patches
(applied by `fetch.sh`, live-verified against v2.3.0):

1. **`0001-darude-trust-header`** — adds `POST /api/v1/darude/token`
   (in the unauthenticated route group): reads the proxy-injected
   `X-Darude-Username` / `X-Darude-Display-Name` headers, gets or
   creates the matching user (+ Inbox, same as `/register`), and
   returns a normal Vikunja JWT via the stock session machinery.
   Requests without the header get 403 — there is no guest fallback.
   Trusting the header is safe because the reverse proxy strips
   client-supplied `X-Darude-*` headers on every request.
2. **`0002-darude-frontend-autologin`** — the web frontend's
   `checkAuth()` calls that endpoint when no JWT is stored, so the
   login screen never appears. Token renewal from then on rides
   Vikunja's stock refresh-cookie flow.

Local login and registration are disabled at runtime
(`VIKUNJA_AUTH_LOCAL_ENABLED=false`), making the darude endpoint the
only way accounts exist. The bridge uses the same endpoint (stamping
the header itself — it's in-grain and equally trusted) to act as each
session's principal.

## Setup

```sh
# clone upstream, apply patches, build frontend + binary + bridge, pack
./fetch.sh

# install in your darude (from the shell or CLI):
darude install ./apps/vikunja
```

## Schema

See `platformd-rs/crates/apps/vikunja-bridge/vikunja-v1.capnp`. Methods:

* `listTasks(req)` — paged; passes through Vikunja's filter language
  (`"done = false && dueDate < now+7d"`), full-text search, and
  sorting. Label filters take label IDs (from `listLabels`), not
  titles.
* `getTask(id)` / `createTask(req)` / `updateTask(req)` /
  `deleteTask(id)` — createTask defaults into the principal's Inbox;
  labels are resolved by title and created on the fly. updateTask
  takes an `updateMask` — Vikunja's own update endpoint is a **full
  replace** (verified), so the bridge does read-merge-write and
  unmasked fields genuinely stay untouched.
* `listProjects()` / `createProject(title)` / `listLabels()`.
* `changesSince(req)` — idempotent drain: task events for the
  principal after a cursor (created/updated millis), oldest-first.
  Deletes are not observable (polling a list can't see them).
* `watch(req)` — durable change notification
  (`docs/durable-held-caps.md`): pass a persistable Trigger; the
  bridge `save()`s it and fires it (with a cursor) on each coalesced
  change, waking a hibernated Sink per its wakeup policy.
  `Watch.stop()` ends it.

## Verification notes

The port was validated against a live patched build during
development: token endpoint (403 bare / mint / idempotent re-mint /
second user), Inbox auto-provisioning, task CRUD including the
full-replace pitfall, label create-attach-detach, filter + sort +
pagination headers — and the frontend auto-login end-to-end in a real
Chromium with proxy-style headers (lands signed-in, no login screen).
