// Data layer: thin fetch wrappers over the platformd /api endpoints plus
// the shared name-resolution caches. The caches mirror the globals the
// old vanilla shell kept (instanceNames / userNames / capsById): loaders
// populate them as a side effect so the capabilities, audit and
// share-link views can resolve subject/object ids to friendly names
// without an extra round-trip.

export const caches = {
  me: null,
  instanceNames: new Map(), // id -> instance name (includes tombstoned grains)
  instanceApps: new Map(), // id -> app root-grain name, for grouping caps by app
  userNames: new Map(), // user_id -> handle (admin-visible)
  agents: new Map(), // service-account id -> row from /api/service-accounts
  capsById: new Map(), // capability id -> capability row
};

export function short(id) {
  return (id ?? "").slice(0, 8);
}

export function fmtTs(ts) {
  return new Date(ts).toISOString().replace("T", " ").replace(/\.\d+Z$/, "");
}

// Resolve an id (user, instance, or platform pseudo-subject) to a label.
export function nameFor(id) {
  const me = caches.me;
  if (!id) return "?";
  if (me && id === me.id) return "@" + me.handle;
  if (caches.instanceNames.has(id)) return caches.instanceNames.get(id);
  if (caches.userNames.has(id)) return "@" + caches.userNames.get(id);
  if (id === "platform.egress") return "net.egress";
  return short(id);
}

// --- low-level fetch helpers ------------------------------------------

// Send the user to the login page, coming back here after.
export function toLogin() {
  location.href = "/login?next=" + encodeURIComponent(location.pathname + location.search + location.hash);
}

// A lapsed session must land on the login page, not surface as a bare
// "not logged in" in whatever dialog made the call. The shell has raw
// fetches beyond these helpers, so wrap fetch itself: any same-origin
// /api/ 401 (every one means "no valid session") bounces to login once.
export function installSessionGuard() {
  const orig = window.fetch.bind(window);
  let bounced = false;
  window.fetch = async (input, init) => {
    const r = await orig(input, init);
    if (r.status === 401 && !bounced) {
      const url = new URL(typeof input === "string" ? input : input.url, location.href);
      if (url.origin === location.origin && url.pathname.startsWith("/api/")) {
        bounced = true;
        toLogin();
      }
    }
    return r;
  };
}

async function readJson(r) {
  try {
    return await r.json();
  } catch {
    return {};
  }
}

// GET + parse JSON. Throws on a non-2xx so callers can try/catch; most
// view loaders prefer the softer `send`/`get` variants below.
// Subscribe to a server-sent event stream: `listeners` maps event names to
// handlers; returns a function that closes it. EventSource reconnects on
// its own after a dropped stream, but gives up for good when a reconnect is
// answered with an error (a proxy 502 while the platform restarts), which
// would silently freeze every live view. Reopen it, with backoff, instead.
export function liveEvents(url, listeners) {
  let es = null, timer = null, closed = false, delay = 1000;
  const open = () => {
    es = new EventSource(url);
    for (const [name, fn] of Object.entries(listeners)) es.addEventListener(name, fn);
    es.onopen = () => {
      delay = 1000;
    };
    es.onerror = () => {
      if (closed || es.readyState !== EventSource.CLOSED) return;
      timer = setTimeout(open, delay);
      delay = Math.min(delay * 2, 30000);
    };
  };
  open();
  return () => {
    closed = true;
    clearTimeout(timer);
    es.close();
  };
}

export async function getJson(path) {
  const r = await fetch(path);
  if (!r.ok) throw new Error(`${path}: ${r.status}`);
  return r.json();
}

// Generic mutating request. Returns { ok, status, data } so call sites
// can branch on ok and surface data.error, matching the old shell's
// `if (!r.ok) alert((await r.json()).error)` pattern.
export async function send(method, path, body) {
  const opt = { method };
  if (body !== undefined) {
    opt.headers = { "content-type": "application/json" };
    opt.body = JSON.stringify(body);
  }
  const r = await fetch(path, opt);
  const data = await readJson(r);
  return { ok: r.ok, status: r.status, data };
}

export const post = (path, body) => send("POST", path, body ?? {});
export const del = (path) => send("DELETE", path);

// Upload the current user's avatar. The body is the raw image; the server
// sniffs the bytes and rejects anything that isn't png/jpeg/webp/gif. On
// success the returned user carries a fresh avatar_updated_at, which we fold
// into the `me` cache so the URL's cache-buster updates.
export async function uploadAvatar(file) {
  const r = await fetch("/api/me/avatar", {
    method: "PUT",
    headers: { "content-type": file.type || "application/octet-stream" },
    body: file,
  });
  const data = await readJson(r);
  if (r.ok && caches.me) caches.me = { ...caches.me, ...data };
  return { ok: r.ok, status: r.status, data, error: data.error };
}

export async function removeAvatar() {
  const r = await fetch("/api/me/avatar", { method: "DELETE" });
  const data = await readJson(r);
  if (r.ok && caches.me) caches.me = { ...caches.me, avatar_updated_at: null };
  return { ok: r.ok, status: r.status, data };
}

// Agent avatars: an agent can never log in, so its face is set by its
// owner (or an admin) through the agents tab. Same raw-image PUT shape
// as uploadAvatar; the server enforces the owner-or-admin gate.
export async function uploadAgentAvatar(agentId, file) {
  const r = await fetch(`/api/service-accounts/${encodeURIComponent(agentId)}/avatar`, {
    method: "PUT",
    headers: { "content-type": file.type || "application/octet-stream" },
    body: file,
  });
  const data = await readJson(r);
  return { ok: r.ok, status: r.status, data, error: data.error };
}

export async function removeAgentAvatar(agentId) {
  const r = await fetch(`/api/service-accounts/${encodeURIComponent(agentId)}/avatar`, {
    method: "DELETE",
  });
  const data = await readJson(r);
  return { ok: r.ok, status: r.status, data, error: data.error };
}

// --- cache-populating loaders -----------------------------------------

// Current user. On 401 the shell bounces to /login (same as the old
// fetchMe). Returns null when unauthenticated.
export async function loadMe() {
  const r = await fetch("/api/me");
  if (!r.ok) {
    toLogin();
    return null;
  }
  const me = await r.json();
  caches.me = me;
  caches.userNames.set(me.id, me.handle);
  return me;
}

export async function loadInstances() {
  return applyInstances(await getJson("/api/instances"));
}

// Ingest an /api/instances payload into the name caches and return it.
// Split from loadInstances so the SSE stream (which PUSHES the same
// payload) feeds the caches identically to a fetch.
export function applyInstances(arr) {
  // Keep tombstoned grains in the name map (audit/caps resolve names from
  // here) but callers filter `deleted` out of live tables themselves.
  caches.instanceNames = new Map(arr.map((i) => [i.id, i.name]));
  // Group caps by a grain's "app": the name of its tree root (the app's
  // primary grain), found by walking parent_id. Falls back to the grain's
  // own name when the parent isn't in the list (e.g. a tombstone).
  const byId = new Map(arr.map((i) => [i.id, i]));
  const rootName = (i) => {
    const seen = new Set();
    let cur = i;
    while (cur && cur.parent_id && byId.has(cur.parent_id) && !seen.has(cur.id)) {
      seen.add(cur.id);
      cur = byId.get(cur.parent_id);
    }
    return (cur && cur.name) || "—";
  };
  caches.instanceApps = new Map(arr.map((i) => [i.id, rootName(i)]));
  return arr;
}

// The live grains nested under `id` in the app tree (parent_id links):
// a multi-grain package's cluster grains and anything they spawned.
// DELETE /api/instances/:id takes this subtree with it, so callers name
// it in the confirm rather than deleting more than the user expected.
export function descendantInstances(id, instances) {
  const kids = new Map();
  for (const i of instances) {
    if (i.deleted || !i.parent_id) continue;
    if (!kids.has(i.parent_id)) kids.set(i.parent_id, []);
    kids.get(i.parent_id).push(i);
  }
  const out = [];
  const seen = new Set([id]);
  const queue = [id];
  while (queue.length) {
    for (const k of kids.get(queue.shift()) || []) {
      if (seen.has(k.id)) continue;
      seen.add(k.id);
      out.push(k);
      queue.push(k.id);
    }
  }
  return out;
}

// Confirm, then delete a grain and the subtree under it. `instances` is
// the current live list (for the nested-grain warning). Returns true iff
// the grain was deleted, so callers know whether to navigate/refresh.
export async function confirmDeleteInstance(inst, instances) {
  const kids = descendantInstances(inst.id, instances || []);
  const names = kids.map((k) => k.name).join(", ");
  const also = kids.length
    ? ` It also deletes the ${kids.length === 1 ? "grain" : `${kids.length} grains`} nested under it (${names}).`
    : "";
  const ok = confirm(
    `Permanently delete "${inst.name}"? This stops it and removes the grain, its capabilities, and its data.${also} This cannot be undone.`,
  );
  if (!ok) return false;
  const r = await del(`/api/instances/${inst.id}`);
  if (!r.ok) {
    alert((r.data && r.data.error) || "delete failed");
    return false;
  }
  return true;
}

export async function loadCaps() {
  const arr = await getJson("/api/capabilities");
  caches.capsById = new Map(arr.map((c) => [c.id, c]));
  // Caps carry resolved handles for principal subjects (the users API
  // is admin-only) — fold them into the name cache.
  for (const c of arr) {
    if (c.subject_handle) caches.userNames.set(c.subject_id, c.subject_handle);
  }
  return arr;
}

export async function loadUsers() {
  const arr = await getJson("/api/users");
  caches.userNames = new Map(arr.map((u) => [u.id, u.handle]));
  if (caches.me) caches.userNames.set(caches.me.id, caches.me.handle);
  // Re-fold agents in: loadUsers replaces the map wholesale, and the
  // two loaders race on the audit/caps tabs.
  for (const [id, a] of caches.agents) caches.userNames.set(id, a.handle);
  return arr;
}

// My service accounts (all of them for admins). Feeds the name cache so
// capability subjects resolve to "@handle" even for non-admins, who
// can't call /api/users.
export async function loadAgents() {
  const arr = await getJson("/api/service-accounts");
  caches.agents = new Map(arr.map((a) => [a.id, a]));
  for (const a of arr) caches.userNames.set(a.id, a.handle);
  return arr;
}
