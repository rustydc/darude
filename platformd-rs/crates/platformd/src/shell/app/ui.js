// Shared presentational bits and data hooks used across the dashboard
// tabs: status pills, the capability attribution chain, and small async
// helpers (a loader hook with reload, and a self-clearing interval).
import { html, Fragment, useState, useEffect, useRef } from "@app/preact.js";
import { caches, nameFor } from "@app/api.js";

export function Pill({ kind, children }) {
  return html`<span class="pill ${kind}">${children ?? kind}</span>`;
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

// setInterval that always calls the latest callback and cleans up.
export function useInterval(cb, ms) {
  const ref = useRef(cb);
  ref.current = cb;
  useEffect(() => {
    const id = setInterval(() => ref.current(), ms);
    return () => clearInterval(id);
  }, [ms]);
}
