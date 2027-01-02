// Shared presentational bits and data hooks used across the dashboard
// tabs: status pills, the capability attribution chain, and small async
// helpers (a loader hook with reload, and a self-clearing interval).
import { html, Fragment, useState, useEffect, useLayoutEffect, useRef } from "@app/preact.js";
import { caches, nameFor, liveEvents } from "@app/api.js";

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
// mutation, or on the live refresh tick passed in via deps).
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
export function AsyncButton({ onClick, children, busy, class: cls, disabled, ...rest }) {
  const [running, setRunning] = useState(false);
  return html`<button
    class=${cls}
    disabled=${running || disabled}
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

// For dialogs mounted only while open. Close before unmounting to return
// focus to the trigger, including when editing a name inside grain details.
export function useModal() {
  const ref = useRef(null);
  useLayoutEffect(() => {
    const dialog = ref.current;
    dialog.showModal();
    return () => dialog.close();
  }, []);
  return ref;
}

export function NameDialog({ title, label, hint, initial = "", reset, submit = "Save", save, close }) {
  const ref = useModal();
  const [value, setValue] = useState(initial);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  useLayoutEffect(() => { ref.current.querySelector("input").select(); }, []);
  async function commit(name) {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      const r = await save(name);
      if (r.ok) close();
      else setError(r.data.error || "Couldn’t save changes. Try again.");
    } catch {
      setError("Couldn’t reach Darude. Check your connection and try again.");
    } finally {
      setBusy(false);
    }
  }
  return html`<dialog ref=${ref} aria-label=${title} onCancel=${e => busy && e.preventDefault()} onClose=${close}>
    <form class="body" onSubmit=${e => { e.preventDefault(); if (value.trim()) commit(value.trim()); }}>
      <h3>${title}</h3>
      ${hint && html`<p class="status">${hint}</p>`}
      <label for="name-input">${label}</label>
      <input id="name-input" value=${value} required autofocus autocomplete="off" disabled=${busy}
        onInput=${e => setValue(e.currentTarget.value)} />
      ${error && html`<p role="alert" class="err">${error}</p>`}
      <div class="row">
        ${reset && html`<button class="reset-label" type="button" disabled=${busy}
          onClick=${() => commit("")}>Use original name</button>`}
        <button type="button" disabled=${busy} onClick=${close}>Cancel</button>
        <button class="primary" disabled=${busy || !value.trim() || value.trim() === initial}>
          ${busy ? "Saving…" : submit}</button>
      </div>
    </form>
  </dialog>`;
}

// Keep Undo available while the notification is focused or hovered.
export function Feedback({ notice, close }) {
  const [hover, setHover] = useState(false);
  const [focus, setFocus] = useState(false);
  const [error, setError] = useState(false);
  useEffect(() => {
    if (hover || focus || error) return;
    const timer = setTimeout(close, notice.undo ? 8000 : 4000);
    return () => clearTimeout(timer);
  }, [hover, focus, error, notice]);
  return html`<div class="feedback" onMouseEnter=${() => setHover(true)} onMouseLeave=${() => setHover(false)}
    onFocusIn=${() => setFocus(true)} onFocusOut=${() => setFocus(false)}>
    <${Icon} name=${error ? "warning" : "check"} />
    <span role="status">${error ? "Couldn’t undo. Please try again." : notice.message}</span>
    ${notice.undo && html`<${AsyncButton} busy="Undoing…" onClick=${async () => {
      try { await notice.undo(); close(); }
      catch { setError(true); }
    }}>Undo<//>`}
    <button class="icon-btn" aria-label="Dismiss" onClick=${close}><${Icon} name="close" size=${16} /></button>
  </div>`;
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
// --- ANSI log rendering ------------------------------------------------
// Grain stdout often carries terminal colour (tracing's dim timestamps,
// green INFO, and so on). Render SGR colour/weight as styled spans and drop
// every other escape sequence, so no raw escapes reach the page.
const ANSI_PALETTE = [
  "#3b4252", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2", "#d8dee9",
  "#5c6370", "#ff7b86", "#b5e890", "#ffd88a", "#82c4ff", "#e0a3ff", "#7fdbe6", "#ffffff",
];
function ansi256(n) {
  if (n < 16) return ANSI_PALETTE[n];
  if (n >= 232) {
    const v = 8 + (n - 232) * 10;
    return `rgb(${v},${v},${v})`;
  }
  const i = n - 16;
  const level = (c) => (c ? 55 + c * 40 : 0);
  return `rgb(${level(Math.floor(i / 36))},${level(Math.floor(i / 6) % 6)},${level(i % 6)})`;
}
// CSI (ESC [ … final), OSC (ESC ] … BEL/ST), or a two-byte escape.
const ANSI_ESCAPE = /\x1b(?:\[([0-9;:?]*)[ -\/]*([@-~])|\][^\x07\x1b]*(?:\x07|\x1b\\)?|[@-Z\\-_]?)/g;
function applySgr(style, params) {
  const codes = params === "" ? [0] : params.split(/[;:]/).map((p) => Number(p) || 0);
  for (let i = 0; i < codes.length; i++) {
    const c = codes[i];
    if (c === 0) style = {};
    else if (c === 1) style = { ...style, bold: true };
    else if (c === 2) style = { ...style, dim: true };
    else if (c === 3) style = { ...style, italic: true };
    else if (c === 4) style = { ...style, underline: true };
    else if (c === 7) style = { ...style, inverse: true };
    else if (c === 22) style = { ...style, bold: false, dim: false };
    else if (c === 23) style = { ...style, italic: false };
    else if (c === 24) style = { ...style, underline: false };
    else if (c === 27) style = { ...style, inverse: false };
    else if ((c >= 30 && c <= 37) || (c >= 90 && c <= 97))
      style = { ...style, fg: ANSI_PALETTE[c >= 90 ? c - 82 : c - 30] };
    else if ((c >= 40 && c <= 47) || (c >= 100 && c <= 107))
      style = { ...style, bg: ANSI_PALETTE[c >= 100 ? c - 92 : c - 40] };
    else if (c === 39) style = { ...style, fg: undefined };
    else if (c === 49) style = { ...style, bg: undefined };
    else if (c === 38 || c === 48) {
      const key = c === 38 ? "fg" : "bg";
      if (codes[i + 1] === 5 && i + 2 < codes.length) {
        style = { ...style, [key]: ansi256(codes[i + 2] & 255) };
        i += 2;
      } else if (codes[i + 1] === 2 && i + 4 < codes.length) {
        const [r, g, b] = codes.slice(i + 2, i + 5).map((v) => v & 255);
        style = { ...style, [key]: `rgb(${r},${g},${b})` };
        i += 4;
      }
    }
  }
  return style;
}
function cssOf(style) {
  let fg = style.fg, bg = style.bg;
  if (style.inverse) [fg, bg] = [bg || "#16181d", fg || "#d8dee9"];
  const css = [];
  if (fg) css.push(`color:${fg}`);
  if (bg) css.push(`background:${bg}`);
  if (style.bold) css.push("font-weight:600");
  if (style.dim) css.push("opacity:.6");
  if (style.italic) css.push("font-style:italic");
  if (style.underline) css.push("text-decoration:underline");
  return css.join(";");
}
// Split terminal output into [{text, css}] runs. A bare carriage return
// rewinds its line (progress bars), so only what was last written shows.
export function ansiRuns(raw) {
  const text = raw.replace(/\r\n/g, "\n").replace(/[^\n]*\r/g, "");
  const runs = [];
  let style = {}, last = 0;
  const push = (end) => {
    if (end > last) runs.push({ text: text.slice(last, end), css: cssOf(style) });
  };
  for (const m of text.matchAll(ANSI_ESCAPE)) {
    push(m.index);
    if (m[2] === "m") style = applySgr(style, m[1]);
    last = m.index + m[0].length;
  }
  push(text.length);
  return runs;
}
function AnsiText({ text }) {
  return ansiRuns(text).map((r) =>
    r.css ? html`<span style=${r.css}>${r.text}</span>` : r.text,
  );
}

export function LogPanel({ id, height = 320 }) {
  const [text, setText] = useState("");
  const preRef = useRef(null);
  const stick = useRef(true);
  useEffect(() => {
    setText("");
    return liveEvents(`/api/events?log=${encodeURIComponent(id)}`, {
      log: (e) => {
        try {
          const r = JSON.parse(e.data);
          if (r.reset) setText(r.data);
          else if (r.data)
            setText((t) => {
              const all = t + r.data;
              if (all.length <= 256 * 1024) return all;
              // Cut at a line start, never mid-escape-sequence.
              const cut = all.slice(-256 * 1024);
              return cut.slice(cut.indexOf("\n") + 1);
            });
        } catch {
          /* malformed frame; the next chunk resyncs */
        }
      },
    });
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
  >${text ? html`<${AnsiText} text=${text} />` : "(no log output yet)"}</pre>`;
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

// Local line icons. Controls supply the accessible name.
const paths = {
  home: "M3 10 12 3 21 10V20H15V14H9V20H3Z",
  apps: "M3 3H10V10H3Z M14 3H21V10H14Z M3 14H10V21H3Z M14 14H21V21H14Z",
  agents: "M12 7V3M10 3H14 M6 7H18Q21 7 21 10V17Q21 20 18 20H6Q3 20 3 17V10Q3 7 6 7 M8 12V15 M16 12V15 M1 12V15 M23 12V15",
  drive: "M5 4H19L22 14V20H2V14Z M2 14H22 M6 17H7 M10 17H11",
  key: "M13 13L6 20H3V17L10 10A6 6 0 1 1 13 13 M16 7H17",
  lock: "M5 10H19V21H5Z M8 10V7A4 4 0 0 1 16 7V10 M12 14V17",
  access: "M12 2 21 6V11Q21 18 12 22Q3 18 3 11V6Z M8 12 11 15 16 9",
  activity: "M2 12H7L10 4 14 20 17 12H22",
  terminal: "M4 5 11 12 4 19 M13 19H21",
  admin: "M3 6H7M11 6H21 M3 18H13M17 18H21 M9 3V9M15 15V21 M3 12H16M20 12H21 M18 10V14",
  search: "M17 10A7 7 0 1 1 3 10A7 7 0 1 1 17 10 M15 15 21 21",
  inbox: "M3 13 6 4H18L21 13V20H3Z M3 13H8L10 16H14L16 13H21",
  plus: "M12 5V19M5 12H19",
  close: "M6 6 18 18 M18 6 6 18",
  list: "M4 6H5M9 6H20M4 12H5M9 12H20M4 18H5M9 18H20",
  more: "M5 12a.7.7 0 1 0 .01 0 M12 12a.7.7 0 1 0 .01 0 M19 12a.7.7 0 1 0 .01 0",
  menu: "M3 6H21M3 12H21M3 18H21",
  down: "M6 9 12 15 18 9",
  right: "M5 12H19 M13 6 19 12 13 18",
  folder: "M2 7Q2 5 4 5H10L12 7H20Q22 7 22 9V18Q22 20 20 20H4Q2 20 2 18Z",
  stack: "M2 7 12 2 22 7 12 12Z M2 12 12 17 22 12 M2 17 12 22 22 17",
  upload: "M12 16V3 M6 9 12 3 18 9 M3 16V21H21V16",
  back: "M20 12H4 M10 6 4 12 10 18",
  external: "M14 3H21V10 M21 3 11 13 M10 5H4V20H19V14",
  check: "M4 12 9 17 20 6",
  warning: "M12 3 2 21H22Z M12 10V14 M12 17V17.2",
  edit: "M4 16 16 4Q18 2 20 4Q22 6 20 8L8 20 3 21Z M14 6 18 10",
  arrange: "M4 7 8 3 12 7 M8 3V20 M12 17 16 21 20 17 M16 21V4",
  up: "M5 11 12 4 19 11 M12 4V20",
  moveDown: "M5 13 12 20 19 13 M12 20V4",
  grip: "M9 5V5.8 M15 5V5.8 M9 12V12.8 M15 12V12.8 M9 19V19.8 M15 19V19.8",
  copy: "M9 9H20V21H9Z M15 6V3H4V15H6",
  link: "M9 15 15 9 M10 7 13 4A5 5 0 0 1 20 11L17 14 M14 17 11 20A5 5 0 0 1 4 13L7 10",
};
export function Icon({ name, size = 18 }) {
  return html`<svg width=${size} height=${size} viewBox="0 0 24 24" fill="none"
    stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"
    aria-hidden="true"><path d=${paths[name]} /></svg>`;
}

export function Search({ label, value, onChange }) {
  return html`<label class="search"><${Icon} name="search" size=${16} />
    <input type="search" aria-label=${label} placeholder=${label} value=${value}
      onInput=${e => onChange(e.currentTarget.value)} />
  </label>`;
}

export function Empty({ icon, title, children }) {
  return html`<div class="empty-state">
    <${Icon} name=${icon} size=${28} /><strong>${title}</strong>${children}
  </div>`;
}
