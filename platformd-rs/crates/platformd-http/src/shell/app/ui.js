// Shared presentational bits and data hooks used across the dashboard
// tabs: status pills, the capability attribution chain, and small async
// helpers (a loader hook with reload, and a self-clearing interval).
import { html, Fragment, useState, useEffect, useRef } from "@app/preact.js";
import { caches, nameFor } from "@app/api.js";

export function Pill({ kind, children }) {
  return html`<span class="pill ${kind}">${children ?? kind}</span>`;
}

// Up to two uppercase initials (first + last word) of a display name.
export function initialsOf(name) {
  const w = (name || "").trim().split(/\s+/).filter(Boolean);
  if (!w.length) return "?";
  const s = w[0][0] + (w.length > 1 ? w[w.length - 1][0] : "");
  return s.toUpperCase();
}

// Deterministic background for the initials fallback, keyed on the user id so
// it's stable across renders (mirrors the server's generated SVG).
function avatarColor(seed) {
  let h = 0;
  for (const ch of String(seed || "")) h = (h * 31 + ch.charCodeAt(0)) >>> 0;
  return `hsl(${h % 360}, 52%, 45%)`;
}

// A round user avatar: the uploaded image when the user has one, else colored
// An app/grain icon: the package's manifest `icon:` served by the
// platform, which itself falls back to a generated letter tile — so
// this img always renders. Pass instanceId (grain rows, powerbox
// cards) or packageId (catalog rows).
export function AppIcon({ instanceId, packageId, size = 16 }) {
  const src = instanceId
    ? `/api/instances/${encodeURIComponent(instanceId)}/icon`
    : `/api/apps/${encodeURIComponent(packageId)}/icon`;
  return html`<img class="app-icon" style=${`width:${size}px;height:${size}px`} src=${src} alt="" loading="lazy" />`;
}

// initials. `avatar_updated_at` (null when none) both gates the image and
// busts its cache. Reads /api/users/:id/avatar, which any session may fetch.
export function Avatar({ user, size = 28 }) {
  const base = `width:${size}px;height:${size}px`;
  if (user && user.avatar_updated_at) {
    const src = `/api/users/${encodeURIComponent(user.id)}/avatar?v=${user.avatar_updated_at}`;
    return html`<img class="avatar" style=${base} src=${src} alt="" />`;
  }
  const style = `${base};font-size:${Math.round(size * 0.42)}px;background:${avatarColor(user && user.id)}`;
  return html`<span class="avatar initials" style=${style}>${initialsOf(user && user.display_name)}</span>`;
}

// Walk parent_id up from `cap` to its oldest ancestor, returning the
// list root → leaf. Mirrors the old chainOf over the capsById cache.
export function chainOf(cap) {
  const path = [];
  let cur = cap;
  while (cur) {
    path.unshift(cur);
    cur = cur.parent_id ? caches.capsById.get(cur.parent_id) : null;
  }
  return path;
}

// The set of capability ids reachable as descendants of rootId
// (inclusive). Used by the capabilities-tab subtree filter.
export function descendantsOf(rootId) {
  const out = new Set([rootId]);
  let added = true;
  while (added) {
    added = false;
    for (const c of caches.capsById.values()) {
      if (c.parent_id && out.has(c.parent_id) && !out.has(c.id)) {
        out.add(c.id);
        added = true;
      }
    }
  }
  return out;
}

// Render a capability's attribution chain: the root subject followed by
// each delegation tag along the path (revoked links struck through).
export function Chain({ cap }) {
  const path = cap ? chainOf(cap) : [];
  const root = path[0];
  if (!root) return html`<span class="chain">?</span>`;
  return html`<span class="chain">
    <span class="subj">${nameFor(root.subject_id)}</span>
    ${path
      .filter((p) => p.display_tag)
      .map(
        (p) => html`<${Fragment}>
          <span class="sep">→</span>
          <span class=${p.revoked_at ? "tag revoked-link" : "tag"}>${p.display_tag}</span>
        <//>`,
      )}
  </span>`;
}

// Run an async loader and expose { loading, data, error, reload }. Re-runs
// whenever `deps` change; `reload()` forces a fresh run (e.g. after a
// mutation, or on the 5s auto-refresh tick passed in via deps).
export function useLoader(loader, deps = []) {
  const [tick, setTick] = useState(0);
  const [state, setState] = useState({ loading: true, data: null, error: null });
  useEffect(() => {
    let live = true;
    setState((s) => ({ ...s, loading: true }));
    Promise.resolve()
      .then(loader)
      .then(
        (data) => live && setState({ loading: false, data, error: null }),
        (error) => live && setState({ loading: false, data: null, error }),
      );
    return () => {
      live = false;
    };
    // eslint-disable-next-line
  }, [...deps, tick]);
  return { ...state, reload: () => setTick((t) => t + 1) };
}

// A button that disables itself and shows `busy` text while its async
// onClick runs. Replaces the old "btn.disabled = true; btn.textContent =
// '…'" dance repeated across launch/restart/etc.
export function AsyncButton({ onClick, children, busy, class: cls, ...rest }) {
  const [running, setRunning] = useState(false);
  return html`<button
    class=${cls}
    disabled=${running}
    ...${rest}
    onClick=${async () => {
      setRunning(true);
      try {
        await onClick();
      } finally {
        setRunning(false);
      }
    }}
  >${running && busy ? busy : children}</button>`;
}

// Live tail of a grain's log (data/instances/<id>/log on the server),
// streamed over SSE: /api/events?log=<id> pushes { data, next, reset }
// chunks the moment the grain writes — the same shape the polled REST
// endpoint serves, so the two transports are interchangeable. The
// first chunk of every (re)connection has reset:true and replaces the
// buffer, which is what makes EventSource's automatic reconnect safe.
// Autoscrolls to the newest line unless the user has scrolled up
// (scrolling back to the bottom re-arms it). Owner-or-admin only —
// the endpoint 403s otherwise, so callers gate rendering on role.
export function LogPanel({ id, height = 320 }) {
  const [text, setText] = useState("");
  const preRef = useRef(null);
  const stick = useRef(true);
  useEffect(() => {
    setText("");
    const es = new EventSource(`/api/events?log=${encodeURIComponent(id)}`);
    es.addEventListener("log", (e) => {
      try {
        const r = JSON.parse(e.data);
        if (r.reset) setText(r.data);
        else if (r.data) setText((t) => (t + r.data).slice(-256 * 1024));
      } catch {
        /* malformed frame; the next chunk resyncs */
      }
    });
    return () => es.close();
  }, [id]);
  useEffect(() => {
    const el = preRef.current;
    if (el && stick.current) el.scrollTop = el.scrollHeight;
  }, [text]);
  return html`<pre
    class="grain-log"
    style="max-height:${height}px"
    ref=${preRef}
    onScroll=${(e) => {
      const el = e.target;
      stick.current = el.scrollTop + el.clientHeight >= el.scrollHeight - 8;
    }}
  >${text || "(no log output yet)"}</pre>`;
}

// setInterval that always calls the latest callback and cleans up.
export function useInterval(cb, ms) {
  const ref = useRef(cb);
  ref.current = cb;
  useEffect(() => {
    const id = setInterval(() => ref.current(), ms);
    return () => clearInterval(id);
  }, [ms]);
}
