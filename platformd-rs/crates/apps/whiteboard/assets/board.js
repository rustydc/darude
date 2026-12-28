"use strict";
const $ = (id) => document.getElementById(id);
const canvas = $("board"),
  ctx = canvas.getContext("2d"),
  pop = $("popup"),
  modal = $("modal");
const live = $("live"),
  ink = live.getContext("2d"),
  tip = $("inkTip"),
  tipInk = tip.getContext("2d");
const paths = {
  sparkles: "M9 3Q10 11 17 12Q10 13 9 21Q8 13 1 12Q8 11 9 3ZM19 2V8M16 5H22M19 16V20M17 18H21",
  prevTab: "M20 12H4M10 6l-6 6 6 6",
  nextTab: "M4 12H20M14 6l6 6-6 6",
  cleanEdge: "M3 14L21 10",
  sketchEdge: "M2 15Q9 9 21 11M5 14Q12 15 22 9",
  straight: "M3 18L21 6M13 5L21 6L19 14",
  curve: "M3 19Q4 3 21 8M16 2L21 8L15 13",
  elbow: "M3 18H10V7H21M16 2L21 7L16 12",
  hatch: "M6 12l6-6M6 18L18 6M12 18L18 12M4 4h16v16H4Z",
  solid: "M5 5h14v14H5Z",
  tidy: "M3 3h7v7H3ZM14 3h7v7h-7ZM3 14h7v7H3ZM14 14h7v7h-7Z",
  across: "M3 4v16M21 4v16M7 8h3v8H7ZM14 6h3v12h-3Z",
  downSpace: "M4 3h16M4 21h16M8 7h8v3H8ZM6 14h12v3H6Z",
  snap: "M4 4h6v6H4ZM14 14h6v6h-6ZM12 2v20M2 12h20",
  select: "M4 3l16 10-7 1-4 7Z",
  hand: "M7.5 12V5a1.5 1.5 0 0 1 3 0v5-6.5a1.5 1.5 0 1 1 3 0V10 5a1.5 1.5 0 1 1 3 0v6-3a1.5 1.5 0 1 1 3 0v7a7 7 0 0 1-7 7c-3 0-5-2-6.5-4L3 13a1.8 1.8 0 0 1 2.8-2.1L7.5 13",
  pen: "M4 16L16 4q2-2 4 0t0 4L8 20l-5 1ZM14 6l4 4M4 16l4 4",
  calligraphy:
    "M3 21l3-11 7-4 5 5-4 7-11 3Zm0 0 6-6M12 5l3-3 7 7-3 3ZM11.2 12.8a1.55 1.55 0 1 1-2.2 2.2 1.55 1.55 0 0 1 2.2-2.2",
  people: "M9 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8ZM2 20a7 6 0 0 1 14 0M16 5a3.5 3.5 0 0 1 0 7M17 14q5 1 5 6",
  marker: "M4 14L15 3l6 6-11 11-6-6ZM7 17l-4 4h6l1-1M8 10l6 6",
  eraser: "M4 17q-2-2 0-4L14 3q1-1 3 1l4 4q1 1 0 3L11 21H8ZM9 9l7 7M10 21h11",
  rect: "M5 4h14q2 0 2 2v12q0 2-2 2H5q-2 0-2-2V6q0-2 2-2Z",
  ellipse: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0",
  diamond: "M12 2L22 12 12 22 2 12Z",
  arrow: "M4 20L20 4M7 4h13v13",
  line: "M4 20L20 4",
  text: "M4 8V4h16v4M12 4v16M8 20h8",
  left: "M4 5h16M4 10h10M4 15h16M4 20h8",
  center: "M4 5h16M7 10h10M4 15h16M8 20h8",
  right: "M4 5h16M10 10h10M4 15h16M12 20h8",
  top: "M4 4h16M9 8v12M15 8v7",
  middle: "M3 12h18M9 4v16M15 7v10",
  bottom: "M4 20h16M9 4v12M15 9v7",
  note: "M5 3h14a2 2 0 0 1 2 2v9l-7 7H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2ZM14 21v-5q0-2 2-2h5",
  image:
    "M5 3h14q2 0 2 2v14q0 2-2 2H5q-2 0-2-2V5q0-2 2-2ZM3 16l6-6 5 5 3-3 4 4M15 7a1 1 0 1 0 2 0 1 1 0 1 0-2 0",
  plus: "M12 5v14M5 12h14",
  minus: "M5 12h14",
  x: "M6 6l12 12M6 18L18 6",
  undo: "M8 5L3 10l5 5M3 10h11q7 0 6 8",
  redo: "M16 5l5 5-5 5M21 10H10q-7 0-6 8",
  fit: "M4 9V4h5M15 4h5v5M20 15v5h-5M9 20H4v-5",
  down: "M6 9l6 6 6-6",
  ok: "M4 12l5 5L20 6",
  cloud: "M7 19a5 5 0 0 1-.5-10 6.5 6.5 0 0 1 12 1 4.5 4.5 0 0 1-.5 9M9 15l2.5 2.5L16 13",
  refresh: "M3 10a9 9 0 0 1 16-4l2 2M21 3v5h-5M21 14a9 9 0 0 1-16 4l-2-2M3 21v-5h5",
  warn: "M2 20L12 3l10 17ZM12 10v4M12 17v.2",
  download: "M12 3v12M7 10l5 5 5-5M4 16v4h16v-4",
  upload: "M12 15V3M7 8l5-5 5 5M4 16v4h16v-4",
  help: "M8 8a4 4 0 1 1 6 3.5q-2 1-2 3M12 19v.5",
  grid: "M4 4v.1M12 4v.1M20 4v.1M4 12v.1M12 12v.1M20 12v.1M4 20v.1M12 20v.1M20 20v.1",
  copy: "M9 9h12v12H9zM5 15H3V3h12v2",
  trash: "M3 6h18M9 6V3h6v3M6 6l1 15h10l1-15M10 10v7M14 10v7",
  front: "M3 3h12v12H3zM18 9h3v12H9v-3",
  back: "M9 9h12v12H9zM6 15H3V3h12v3",
  more: "M4 12h1M11.5 12h1M19 12h1",
  lock: "M5 10h14v11H5ZM8 10V7a4 4 0 0 1 8 0v3M12 14v3",
  stamp: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M8 13q4 6 8 0M9 9v.5M15 9v.5",
};
function icon(key) {
  const ns = "http://www.w3.org/2000/svg",
    svg = document.createElementNS(ns, "svg"),
    p = document.createElementNS(ns, "path");
  for (const [k, v] of Object.entries({
    viewBox: "0 0 24 24",
    fill: key === "select" || key === "solid" ? "currentColor" : "none",
    stroke: "currentColor",
    "stroke-width": key === "grid" || key === "more" ? 3 : 1.85,
    "stroke-linecap": "round",
    "stroke-linejoin": "round",
    "aria-hidden": true,
    class: key,
  }))
    svg.setAttribute(k, v);
  p.setAttribute("d", paths[key]);
  svg.append(p);
  return svg;
}
for (const i of document.querySelectorAll("[data-i]")) i.replaceWith(icon(i.dataset.i));
function el(tag, cls = "", text = "") {
  const e = document.createElement(tag);
  e.className = cls;
  e.textContent = text;
  return e;
}
function button(name, key, fn, cls = "icon") {
  const b = el("button", cls);
  b.type = "button";
  b.title = name;
  b.setAttribute("aria-label", name);
  if (key) b.append(icon(key));
  b.onclick = fn;
  return b;
}
let toastTimer;
function notice(msg) {
  $("notice").hidden = false;
  $("notice").textContent = msg;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => ($("notice").hidden = true), 2900);
}
const colors = [
  "#232634",
  "#7b8091",
  "#6354e9",
  "#3891ef",
  "#13a17b",
  "#f4b733",
  "#fd7540",
  "#e64f70",
  "#a96940",
  "#ffffff",
];
const papers = ["#ffea8e", "#ffc6dc", "#dbccff", "#bdefda", "#b7dafe", "#ffcea7"];
const prefs = {
  color: colors[0],
  note: papers[0],
  size: 4,
  highlight: colors[5],
  marker: 22,
  calligraphy: 18,
  angle: 35,
  font: "hand",
  labelFont: "print",
  type: 34,
  fill: false,
  rough: false,
  hatch: false,
  route: "straight",
};
let doc = { rev: -1, items: [], title: "Whiteboard" },
  saved = doc,
  edit = false,
  ready = false;
let sel = new Set(),
  tool = "select",
  shape = "rect",
  gesture = null,
  editor = null,
  space = false,
  anchor = null;
const smoothing = { ink: 55, calligraphy: 55, marker: 60 };
for (const kind of Object.keys(smoothing)) {
  const value = localStorageGet("smoothing-" + kind);
  if (value !== null && Number.isFinite(+value)) smoothing[kind] = clamp(+value, 0, 100);
}
let snapping = localStorageGet("snap") !== "false";
let penOnly = localStorageGet("stylus") === "true",
  grid = localStorageGet("grid") !== "false";
let W = 0,
  H = 0,
  dpr = 1,
  z = 1,
  ox = 0,
  oy = 0,
  frame = 0,
  autoFit = true;
let historyBack = [],
  historyFwd = [];
const uid = () =>
  crypto.randomUUID?.() ||
  Array.from(crypto.getRandomValues(new Uint32Array(4)), (x) => x.toString(16).padStart(8, "0")).join("");
const offline = !!window.LOCAL_BOARD;
let cursors;
const selected = () => doc.items.filter((s) => sel.has(s.id));
function localStorageGet(k) {
  try {
    return localStorage.getItem("wb-" + k);
  } catch {
    return null;
  }
}
function setting(k, v) {
  try {
    localStorage.setItem("wb-" + k, String(v));
  } catch {
    /* optional preference */
  }
}
function syncUI(state, text) {
  const b = $("sync");
  b.replaceChildren(icon(state));
  b.title = text;
  b.setAttribute("aria-label", text);
  b.classList.toggle("warn", state === "warn");
  if (state === "warn") notice(text);
}
function change(before, after) {
  const a = new Map(before.items.map((s) => [s.id, s])),
    b = new Set(after.items.map((s) => s.id));
  const put = after.items.filter((s) => s !== a.get(s.id)),
    remove = before.items.filter((s) => !b.has(s.id)).map((s) => s.id);
  const order = after.items.map((s) => s.id);
  return {
    put,
    remove,
    order: order.every((id, i) => before.items[i]?.id === id) ? undefined : order,
    title: before.title === after.title ? undefined : after.title,
  };
}
function apply(base, d) {
  const ids = new Set(d.remove),
    items = new Map(base.items.filter((s) => !ids.has(s.id)).map((s) => [s.id, s]));
  for (const s of d.put) items.set(s.id, s);
  const out = [...items.values()];
  if (d.order) {
    const rank = new Map(d.order.map((id, i) => [id, i]));
    out.sort((a, b) => (rank.get(a.id) ?? Infinity) - (rank.get(b.id) ?? Infinity));
  }
  return { title: d.title ?? base.title, items: reconnect(out), rev: base.rev };
}
// Commits retain only affected object references. A remote refresh never
// becomes a local undo entry. Only one optimistic write is sent at a time.
function commit(items, title = doc.title, selection = sel) {
  if (!edit) return;
  lastTap = null;
  const next = { items: reconnect(items), title, rev: doc.rev },
    d = change(doc, next);
  if (!d.put.length && !d.remove.length && !d.title && !d.order) return;
  historyBack.push([change(next, doc), d]);
  if (historyBack.length > 100) historyBack.shift();
  historyFwd.length = 0;
  doc = next;
  sel = new Set(selection);
  refresh();
  queueSave();
}
function travel(from, to) {
  if (!edit || !from.length || gesture) return;
  lastTap = null;
  const step = from.pop();
  to.push(step);
  doc = apply(doc, step[from === historyBack ? 0 : 1]);
  sel.clear();
  refresh();
  queueSave();
}
$("undo").onclick = () => travel(historyBack, historyFwd);
$("redo").onclick = () => travel(historyFwd, historyBack);
let saving = false,
  saveTimer,
  retryTimer;
function queueSave() {
  syncUI("refresh", "Saving…");
  clearTimeout(saveTimer);
  saveTimer = setTimeout(save, 90);
}
function saveError(message) {
  syncUI("warn", message);
  clearTimeout(retryTimer);
  retryTimer = setTimeout(save, 4500);
}
function postEdit(data) {
  return fetch("/api/board", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    signal: AbortSignal.timeout(25000),
    body: JSON.stringify(data),
  });
}
async function save() {
  if (!ready || !edit || saving || doc === saved) return;
  const next = doc,
    base = saved;
  saving = true;
  try {
    if (offline) {
      next.rev = saveLocal(next);
      saved = next;
    } else {
      const r = await postEdit({
        ...change(base.rev === 0 && starter ? starter : base, next),
        tab: activeTab,
        base: base.rev,
      });
      if (r.status === 409 || r.status === 404) {
        const update = await read();
        while (gesture || editor) await pause(100);
        accept(update);
        if (doc !== saved) queueSave();
        return true;
      }
      if (!r.ok) {
        const text =
          r.status === 413
            ? "Board is too large. Undo or export a copy."
            : r.status === 403
              ? "Edit access changed. Export a copy."
              : r.status === 422
                ? "Invalid edit. Undo or export a copy."
                : "Save failed. Retrying…";
        if (r.status >= 500) saveError(text);
        else syncUI("warn", text);
        return;
      }
      next.rev = (await r.json()).rev;
      if (lastDrawing?.tab === activeTab) {
        lastDrawing = null;
        updateAgent();
      }
      saved = next;
    }
    if (doc === next) syncUI("cloud", offline ? "Saved on this device" : "All changes saved");
    else queueSave();
    return true;
  } catch {
    saveError(offline ? "Device storage unavailable. Export a copy." : "Offline. Retrying save…");
  } finally {
    saving = false;
  }
}
function accept(view) {
  if (view.rev <= saved.rev) return;
  if (view.tab !== activeTab) return removedTab(view);
  directory(view);
  const remote = viewBoard(view);
  const first = autoFit && saved.rev === 0;
  doc = doc === saved ? remote : apply(remote, change(saved, doc));
  saved = remote;
  if (first) fit();
  sel = new Set(selected().map((s) => s.id));
  refresh();
}
async function read(after, tab = activeTab, signal = AbortSignal.timeout(25000)) {
  const params = new URLSearchParams();
  if (tab) params.set("tab", tab);
  if (after != null) params.set("after", after);
  const r = await fetch("/api/board?" + params, { cache: "no-store", signal });
  if (r.status === 401 || r.status === 403) cursors?.suspend();
  if (!r.ok) throw Error("Board unavailable");
  cursors?.resume();
  if (r.status === 204) return null;
  if (!ready) edit = r.headers.get("x-edit") === "1";
  return r.json();
}
const pause = (ms) => new Promise((ok) => setTimeout(ok, ms));
async function updates() {
  while (true) {
    if (document.hidden) {
      await pause(1000);
      continue;
    }
    const controller = (pollController = new AbortController());
    try {
      const remote = await read(saved.rev, activeTab, controller.signal);
      if (remote) {
        while (gesture || editor || saving || switching || modal.open) await pause(75);
        if (!controller.signal.aborted) accept(remote);
      }
      await pause(200);
    } catch {
      if (!controller.signal.aborted) await pause(3200);
    }
  }
}
window.addEventListener("beforeunload", (e) => {
  if (doc !== saved || switching || editor || gesture?.type === "draw") {
    e.preventDefault();
    e.returnValue = "";
  }
});
document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    finishEdit();
    save();
  }
});
$("sync").onclick = () => {
  if (doc !== saved) save();
  notice($("sync").title);
};
function refresh() {
  const used = new Set(doc.items.filter((s) => s.kind === "image").map((s) => s.src));
  for (const src of images.keys()) if (!used.has(src)) images.delete(src);
  refreshTabs();
  updateAgent();
  document.title = doc.title + " · Whiteboard";
  $("undo").disabled = !historyBack.length;
  $("redo").disabled = !historyFwd.length;
  $("history").hidden = $("dock").hidden = !edit;
  $("readonly").hidden = edit;
  updateTools();
  redraw();
}
const world = (p) => ({ x: (p.x - ox) / z, y: (p.y - oy) / z });
const screen = (p) => ({ x: p.x * z + ox, y: p.y * z + oy });
const viewport = () => ({ x: W / 2, y: H / 2 });
function zoomTo(scale, at = viewport(), focus = world(at)) {
  autoFit = false;
  z = clamp(scale, 0.04, 12);
  ox = at.x - focus.x * z;
  oy = at.y - focus.y * z;
  redraw();
}
function fit(items = doc.items) {
  const b = items.length ? bounds(items) : { x: 0, y: 0, w: 1, h: 1 };
  const m = W < 680 ? 32 : Math.min(W * 0.135, 200);
  const ymax = H - (H < 535 ? 120 : W <= 1080 ? 212 : 187);
  zoomTo(
    items.length ? Math.min(1.35, (W - m) / b.w, Math.max(100, ymax) / b.h) : 1,
    { x: W / 2, y: H / 2 - (H < 535 ? 0 : W <= 1080 ? 25 : 7) },
    center(b),
  );
  autoFit = items === doc.items;
}
// Match the bitmap to the canvas’s laid-out size. Returns whether it changed.
function resize() {
  const width = canvas.clientWidth,
    height = canvas.clientHeight;
  if (!width || !height) return false;
  const density = Math.min(devicePixelRatio || 1, 3, Math.sqrt(15000000 / (width * height)));
  if (width === W && height === H && density === dpr) return false;
  const prev = world(viewport());
  if (gesture) {
    gesture = null;
    touches.clear();
  }
  W = width;
  H = height;
  if (starter && doc === saved && doc.rev === 0 && autoFit && !gesture && !editor && !historyBack.length) {
    doc = saved = initialView(starter);
  }
  dpr = density;
  live.width = canvas.width = Math.round(W * dpr);
  live.height = canvas.height = Math.round(H * dpr);
  if (autoFit) fit();
  else zoomTo(z, viewport(), prev);
  if (editor) positionEditor();
  showActiveTab();
  closePop();
  redraw();
  return true;
}
function redraw() {
  if (!frame) frame = requestAnimationFrame(render);
}
// The settled stroke accumulates on the live canvas. A small second canvas
// follows the pointer so the last few samples can settle without leaving a
// trail. Group opacity keeps a highlighter the same shade across both layers.
let liveFrame = 0,
  hasInk = false;
function previewStroke() {
  liveFrame = 0;
  const g = gesture;
  if (g?.type !== "draw") return;
  const points = g.input.flush();
  const scale = dpr * z;
  if (g.drawn === undefined) {
    ink.resetTransform();
    ink.clearRect(0, 0, live.width, live.height);
    ink.setTransform(scale, 0, 0, scale, dpr * ox, dpr * oy);
    $("inkLayer").style.opacity = g.kind === "marker" ? 0.36 : 1;
    g.drawn = 0;
    hasInk = true;
  }

  // Quadratic rails share a midpoint with the previous segment.
  const end = Math.min(g.input.stable, points.length - 1);
  if (end > g.drawn + 1) {
    const batch = points.slice(Math.max(0, g.drawn - 1), end);
    paintInk(ink, g, inkPath(g, batch, g.drawn ? 1 : 0, true));
    g.drawn = end - 1;
  }
  const tail = points.slice(Math.max(0, g.drawn - 1));
  const box = extent(tail.map(([x, y]) => ({ x, y })));
  const pad = Math.ceil((scale * g.size) / 2) + 2;
  const x = Math.floor((box.x * z + ox) * dpr) - pad;
  const y = Math.floor((box.y * z + oy) * dpr) - pad;
  // Grow in chunks to avoid reallocating for every pen movement.
  const capacity = (length) => Math.ceil((length * scale + 2 * pad + 1) / 128) * 128;
  if (tip.width < capacity(box.w)) tip.width = capacity(box.w);
  if (tip.height < capacity(box.h)) tip.height = capacity(box.h);
  tip.style.width = tip.width / dpr + "px";
  tip.style.height = tip.height / dpr + "px";
  tip.style.transform = `translate3d(${x / dpr}px,${y / dpr}px,0)`;
  tip.hidden = false;
  tipInk.resetTransform();
  tipInk.clearRect(0, 0, tip.width, tip.height);
  tipInk.setTransform(scale, 0, 0, scale, dpr * ox - x, dpr * oy - y);
  paintInk(tipInk, g, inkPath(g, tail, g.drawn ? 1 : 0));
  if (g.kind === "calligraphy") positionNib();
}
function border(items) {
  if (!items.length) return null;
  const b = items.length === 1 ? items[0] : bounds(items);
  let padX = 5 / z,
    padY = padX;
  if (connector(b) && b.text) {
    // Clear the label with the handles while keeping the rotation pivot on the stroke.
    const label = extent(corners(shapeLabel(b)));
    padX += Math.max(0, b.x - label.x, label.x + label.w - b.x - b.w);
    padY += Math.max(0, b.y - label.y, label.y + label.h - b.y - b.h);
  }
  return { x: b.x - padX, y: b.y - padY, w: b.w + 2 * padX, h: b.h + 2 * padY, r: b.r || 0, padX, padY };
}
function handles(b) {
  const out = corners(b);
  out.push(rotate({ x: b.x + b.w / 2, y: b.y - 28 / z }, center(b), b.r));
  return out;
}
function render() {
  frame = 0;
  positionNib();
  cursors?.viewportChanged();
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, W, H);
  if (grid) {
    let step = 24 * z;
    while (step < 15) step *= 2;
    while (step > 32) step /= 2;
    ctx.fillStyle = "#d9dbe0";
    ctx.beginPath();
    for (let x = ox % step; x < W; x += step)
      for (let y = oy % step; y < H; y += step) {
        ctx.moveTo(x + 1, y);
        ctx.arc(x, y, 0.92, 0, Math.PI * 2);
      }
    ctx.fill();
  }
  ctx.translate(ox, oy);
  ctx.scale(z, z);
  const g = gesture;
  const items = g?.draft || doc.items;
  for (const s of items) {
    if (editor?.s.id === s.id) {
      if (isShape(s)) paint(ctx, editor.draft, z * dpr);
      continue;
    }
    if (g?.erased?.has(s.id)) continue;
    const mid = screen(center(s)),
      extra = connector(s) && s.text ? connectorHeight(s) + 20 : 0,
      rad = (Math.hypot(s.w, s.h) / 2 + s.size + extra) * z;
    if (mid.x + rad < 0 || mid.x - rad > W || mid.y + rad < 0 || mid.y - rad > H) continue;
    paint(ctx, s, z * dpr);
  }
  paintAgent();
  if (hasInk && g?.type !== "draw") {
    ink.resetTransform();
    ink.clearRect(0, 0, live.width, live.height);
    tip.hidden = true;
    hasInk = false;
  }
  if (g?.shape) paint(ctx, g.shape, z * dpr);
  ctx.strokeStyle = "#6054ea";
  ctx.lineWidth = 1.45 / z;
  if (g?.box) {
    const a = g.box;
    ctx.fillStyle = "#6054ea15";
    ctx.fillRect(a.x, a.y, a.w, a.h);
    ctx.strokeRect(a.x, a.y, a.w, a.h);
  }
  if (g?.guides?.length) drawGuides(g);
  if (g?.source) drawAim(g.source);
  if (g?.targetAim) drawAim(g.targetAim);
  if (sel.size && !editor && tool === "select") {
    const ids = g?.selection || sel;
    const active = items.filter((s) => ids.has(s.id));
    const single = active.length === 1 ? active[0] : null;
    if (single && connector(single)) {
      worldEnds(single).forEach((p, i) => drawHandle(p, 6, !!(i ? single.to : single.from)));
    } else if (active.length) {
      const b = border(active);
      const pts = handles(b);
      ctx.beginPath();
      for (const p of pts.slice(0, 4)) ctx.lineTo(p.x, p.y);
      ctx.closePath();
      ctx.moveTo((pts[0].x + pts[1].x) / 2, (pts[0].y + pts[1].y) / 2);
      ctx.lineTo(pts[4].x, pts[4].y);
      ctx.stroke();
      for (const p of pts) drawHandle(p, 5);
      if (single && !g?.moved) for (const p of siblingPorts(single)) drawHandle(p, 9, false, true);
    }
  }
  $("percent").textContent = Math.round(z * 100) + "%";
}

function closePop() {
  pop.hidden = true;
  anchor?.classList.remove("open");
  anchor = null;
}
function menu(at, build) {
  const open = anchor === at;
  closePop();
  if (open) return;
  pop.replaceChildren();
  anchor = at;
  anchor.classList.add("open");
  build();
  const b = at.getBoundingClientRect(),
    above = b.top > H / 2;
  pop.style.maxHeight = Math.max(120, above ? b.top - 22 : H - b.bottom - 22) + "px";
  pop.hidden = false;
  pop.style.left = clamp(b.left + (b.width - pop.offsetWidth) / 2, 10, W - pop.offsetWidth - 10) + "px";
  pop.style.top = (above ? b.top - pop.offsetHeight - 10 : b.bottom + 10) + "px";
}
document.addEventListener(
  "pointerdown",
  (e) => {
    if (!pop.hidden && !pop.contains(e.target) && !anchor?.contains(e.target)) closePop();
  },
  true,
);
function option(label, key, fn, hint = "") {
  const b = button(
    label,
    key,
    () => {
      closePop();
      fn();
    },
    "",
  );
  b.append(label);
  if (hint) b.append(el("kbd", "", hint));
  pop.append(b);
  return b;
}
function section(text) {
  pop.append(el("small", "", text));
}
function row() {
  const d = el("div", "row");
  pop.append(d);
  return d;
}
function swatch(color) {
  const s = el("span", "swatch");
  s.style.setProperty("--swatch", color);
  return s;
}
function modify(fn) {
  commit(doc.items.map((s) => (sel.has(s.id) ? fn(s) : s)));
}
function remove() {
  commit(
    doc.items.filter((s) => !sel.has(s.id)),
    doc.title,
    [],
  );
}
function place(items, repeat = false) {
  if (!edit) return;
  tool = repeat && lockedTool ? lockedTool : "select";
  commit([...doc.items, ...items], doc.title, tool === "select" ? items.map((s) => s.id) : []);
}
function duplicate(items = selected(), offset = { x: 22 / z, y: 22 / z }) {
  place(cloneItems(items, offset.x, offset.y));
}
function layer(front) {
  const rest = doc.items.filter((s) => !sel.has(s.id));
  commit(front ? [...rest, ...selected()] : [...selected(), ...rest]);
}
const canType = (s) => isShape(s) || s.kind === "text" || s.kind === "note";
// Keep existing labels in their original font when the tool preference changes.
const editingFont = (s) => (isShape(s) && !s.font && !s.text ? prefs.labelFont : fontId(s));
const fontPreference = (s) => (isShape(s) ? "labelFont" : "font");
function choiceGroup(name, cls) {
  const group = el("div", cls);
  group.setAttribute("role", "group");
  group.setAttribute("aria-label", name);
  return group;
}
function choice(group, name, key, active, chooseValue) {
  const b = button(
    name,
    key,
    () => {
      if (b.getAttribute("aria-pressed") === "true") return;
      chooseValue();
      for (const other of group.children) other.setAttribute("aria-pressed", other === b);
    },
    key ? "icon" : "",
  );
  b.setAttribute("aria-pressed", active);
  // Keep the insertion point and keyboard when trying styles in the editor.
  if (editor) b.onmousedown = (e) => e.preventDefault();
  group.append(b);
  return b;
}
function fontPicker(current, changeFont) {
  const group = choiceGroup("Font", "font-group");
  for (const [font, face] of Object.entries(lettering)) {
    const b = choice(
      group,
      face.name,
      null,
      current.every((id) => id === font),
      () => changeFont(font),
    );
    b.textContent = face.name;
    b.style.font = fontFor({ font, kind: "text" }, Math.round(face.size * 0.75));
  }
  return group;
}
function fontMenu(kind) {
  const items = selected().filter(canType);
  const preference = fontPreference({ kind });
  const current = items.length ? items.map(editingFont) : [prefs[preference]];
  section("Font");
  pop.append(
    fontPicker(current, (font) => {
      prefs[preference] = font;
      if (items.length)
        modify((s) => {
          if (!canType(s) || s.font === font) return s;
          const changed = { ...s, font };
          if (s.kind === "text") Object.assign(changed, textBox(changed));
          return changed;
        });
    }),
  );
}
const alignmentAxes = [
  { key: "textAlign", name: "Horizontal", values: ["left", "center", "right"] },
  { key: "verticalAlign", name: "Vertical", values: ["top", "middle", "bottom"] },
];
function alignmentControls(parent, items, changeValue) {
  const row = el("div", "alignments");
  for (const { key, name, values } of alignmentAxes) {
    const group = choiceGroup(name + " alignment", "align-group");
    for (const value of values) {
      choice(
        group,
        "Align " + value,
        value,
        items.every((s) => (s[key] || values[1]) === value),
        () => changeValue(key, value),
      );
    }
    if (parent === pop) {
      const axis = el("div");
      axis.append(el("small", "", name), group);
      row.append(axis);
    } else row.append(group);
  }
  parent.append(row);
}
function alignSelection(at) {
  menu(at, () => {
    fontMenu(selected()[0].kind);
    alignmentControls(pop, selected(), (key, value) => {
      modify((s) => (s[key] === value ? s : { ...s, [key]: value }));
    });
  });
}
function brushSlider(name, min, max, value, unit, onInput) {
  const line = el("label", "brush-slider", name);
  const slider = el("input");
  slider.type = "range";
  slider.min = min;
  slider.max = max;
  slider.value = value;
  slider.setAttribute("aria-label", name);
  const label = el("output");
  const update = () => {
    label.value = slider.value + unit;
    slider.setAttribute("aria-valuetext", label.value);
  };
  slider.oninput = () => {
    update();
    onInput(slider.valueAsNumber);
  };
  update();
  line.append(slider, label);
  pop.append(line);
  return slider;
}
function brushSettings(kind, first, color) {
  const sample = el("canvas", "brush-sample");
  if (color === "#ffffff") sample.style.backgroundColor = "#555666";
  sample.width = 480;
  sample.height = 128;
  pop.append(sample);
  const key = kind === "ink" ? "size" : kind;
  const style = {
    kind,
    color,
    size: Math.min(18, first?.size ?? prefs[key]),
    angle: first?.angle ?? prefs.angle,
  };
  const preview = () => {
    const c = sample.getContext("2d");
    c.setTransform(2, 0, 0, 2, 0, 0);
    c.clearRect(0, 0, 240, 64);
    const input = new InkStroke(kind, style.size, 1, smoothing[kind], true);
    // Use the actual filter on the same slightly uneven hand motion each time.
    for (let i = 0; i <= 200; i++) {
      const t = i / 200;
      const a = t * Math.PI * 5;
      const wobble = Math.sin(i * 0.84) * 1.4 + Math.cos(i * 1.75) * 0.8;
      input.add(14 + t * 212, 32 + 16 * Math.cos(a) + wobble, 0.65 + 0.35 * Math.sin(a), i * 6);
    }
    if (kind === "marker") c.globalAlpha = 0.36;
    paintInk(c, style, inkPath(style, input.flush()));
  };
  if (!first) {
    brushSlider("Smoothing", 0, 100, smoothing[kind], "%", (value) => {
      smoothing[kind] = value;
      setting("smoothing-" + kind, value);
      preview();
    });
  }
  if (kind === "calligraphy") {
    const angle = brushSlider("Nib angle", -90, 90, style.angle, "°", (value) => {
      style.angle = value;
      preview();
    });
    angle.onchange = () => {
      prefs.angle = angle.valueAsNumber;
      if (first) modify((s) => (s.kind === "calligraphy" ? { ...s, angle: prefs.angle } : s));
      positionNib();
    };
  }
  preview();
}
function palette(at) {
  menu(at, () => {
    const first = selected()[0],
      kind = first?.kind || tool;
    const note = kind === "note",
      marker = kind === "marker",
      broad = kind === "calligraphy";
    const current = first
      ? note
        ? first.fill
        : first.color
      : note
        ? prefs.note
        : marker
          ? prefs.highlight
          : prefs.color;
    if (broad || (!first && (kind === "pen" || marker))) {
      brushSettings(kind === "pen" ? "ink" : kind, first, current);
    }
    section(note ? "Paper" : "Color");
    const inks = note ? papers : colors;
    for (let start = 0; start < inks.length; start += note ? 6 : 5) {
      const line = row();
      for (const color of inks.slice(start, start + (note ? 6 : 5))) {
        const b = button(
          "Choose " + color,
          null,
          () => {
            closePop();
            if (note) prefs.note = color;
            else if (marker) prefs.highlight = color;
            else prefs.color = color;
            if (first)
              modify((s) =>
                s.kind === "note"
                  ? { ...s, fill: color }
                  : { ...s, color, ...(s.fill ? { fill: color } : {}) },
              );
            updateTools();
          },
          "circle",
        );
        b.setAttribute("aria-pressed", color === current);
        b.append(swatch(color));
        line.append(b);
      }
    }
    if (isShape({ kind })) diagramStyles(first, kind);
    const type = note || kind === "text";
    if (canType({ kind })) fontMenu(kind);
    const key = type ? "type" : marker ? "marker" : broad ? "calligraphy" : "size";
    section(type ? "Text size" : broad ? "Nib width" : "Weight");
    const weights = row();
    for (const size of type
      ? [22, 28, 34, 46, 62]
      : marker
        ? [10, 15, 22, 32, 44]
        : broad
          ? [6, 11, 18, 28, 42]
          : [2, 4, 7, 11, 17]) {
      const b = button(
        "Size " + size,
        null,
        () => {
          closePop();
          prefs[key] = size;
          if (first) modify((s) => ({ ...s, size, ...(s.kind === "text" ? textBox({ ...s, size }) : {}) }));
        },
        "",
      );
      if (type) b.textContent = size;
      else {
        const pt = el("span", broad ? "thickness chisel" : "thickness");
        pt.style.setProperty("--point", size * (broad ? 0.68 : marker ? 0.5 : 1) + "px");
        b.append(pt);
      }
      if ((first?.size ?? prefs[key]) === size) b.classList.add("chosen");
      weights.append(b);
    }
  });
}
function updateTools() {
  const lock = $("toolLock");
  lock.hidden = !edit || !!editor || !repeated(tool);
  lock.setAttribute("aria-pressed", !!lockedTool);
  lock.querySelector("span").textContent = lockedTool ? "Locked" : "Lock tool";
  lock.onclick = toggleLock;
  const dock = $("dock");
  dock.replaceChildren();
  const add = (id, title, shortcut, wide = false, fn = null) => {
    const b = button(title, id, fn || (() => choose(id)), "icon" + (wide ? " wide" : ""));
    b.dataset.tool = id;
    if (shortcut) {
      b.title += ` (` + shortcut + ")";
      b.append(el("span", "key", shortcut));
    }
    if (tool === id) {
      b.classList.add("active");
      b.setAttribute("aria-pressed", "true");
    }
    dock.append(b);
    return b;
  };
  const divider = () => dock.append(el("b", "divider wide"));
  add("select", "Select", "V");
  add("hand", "Hand", "H", true);
  divider();
  add("pen", "Draw", "P");
  add("calligraphy", "Calligraphy", "B", true);
  add("marker", "Highlighter", "M", true);
  add("eraser", "Eraser", "E");
  divider();
  const shapes = add(shape, "Shapes", "", false, (e) =>
    menu(e.currentTarget, () => {
      for (const [id, name, k] of [
        ["rect", "Rectangle", "R"],
        ["ellipse", "Ellipse", "O"],
        ["diamond", "Diamond", "D"],
        ["line", "Line", "L"],
        ["arrow", "Arrow", "A"],
      ]) {
        option(name, id, () => choose(id), k);
      }
    }),
  );
  shapes.classList.add("choice");
  if (tool === "arrow" && W <= 680) shapes.classList.add("active");
  add("arrow", "Arrow", "A", true);
  add("text", "Text", "T");
  add("note", "Sticky note", "N");
  add("plus", "Insert", "", true, (e) => insertMenu(e.currentTarget));
  const extra = ["marker", "hand", "arrow", "calligraphy"].includes(tool) ? tool : "more";
  add(extra, "More tools", "", false, (e) => insertMenu(e.currentTarget, true)).classList.add("narrow");
  divider();
  const style = button("Style", null, (e) => palette(e.currentTarget));
  style.id = "style";
  const sw = selected()[0];
  style.append(
    swatch(
      sw?.kind === "note"
        ? sw.fill
        : sw?.color || (tool === "note" ? prefs.note : tool === "marker" ? prefs.highlight : prefs.color),
    ),
  );
  dock.append(style);
  const bar = $("context");
  bar.replaceChildren();
  const all = selected(),
    first = all[0];
  bar.hidden = !first || !!editor || tool !== "select";
  if (first && !bar.hidden) {
    if (all.filter((s) => !connector(s)).length > 1)
      bar.append(button("Arrange", "tidy", (e) => arrangeMenu(e.currentTarget)));
    if (!["image", "sketch"].includes(first.kind)) {
      const col = button("Selection style", null, (e) => palette(e.currentTarget));
      col.append(swatch(first.kind === "note" ? first.fill : first.color));
      bar.append(col);
    }
    if (all.length === 1 && canType(first)) {
      if (first.kind === "note") bar.append(button("Next note", "plus", () => nextNote(first)));
      const title = isShape(first) && !first.text ? "Add text" : "Edit text";
      const b = button(title, "text", () => startEdit(first));
      if (isShape(first)) {
        b.classList.add("label-button");
        b.append(el("span", "", title));
      }
      bar.append(b);
    }
    if (all.every(isShape) && all.some((s) => s.text)) {
      const b = button("Text alignment", first.textAlign || "center", (e) => alignSelection(e.currentTarget));
      b.title = "Font and text alignment";
      b.id = "labelOptions";
      b.setAttribute("aria-haspopup", "true");
      bar.append(b);
    }
    bar.append(
      button("Bring to front", "front", () => layer(true)),
      button("Send to back", "back", () => layer(false)),
      button("Duplicate", "copy", () => duplicate()),
      el("b", "divider"),
      button("Delete", "trash", remove, "icon danger"),
    );
  }
  if (anchor?.id === "labelOptions") {
    const trigger = $("labelOptions");
    if (!trigger) closePop();
    else {
      anchor = trigger;
      anchor.classList.add("open");
    }
  }
  cursor();
}
function insertMenu(at, small = false) {
  menu(at, () => {
    if (small) {
      option("Hand", "hand", () => choose("hand"), "H");
      option("Calligraphy", "calligraphy", () => choose("calligraphy"), "B");
      option("Highlighter", "marker", () => choose("marker"), "M");
      option("Arrow", "arrow", () => choose("arrow"), "A");
      pop.append(el("hr"));
    }
    option("Insert image", "image", () => $("photo").click());
    option("Add a sticker", "stamp", () => stickers());
  });
}
function stickers() {
  menu($("dock").querySelector(W <= 680 ? ".narrow" : "[data-tool=plus]"), () => {
    section("Stickers");
    let line;
    ["alpine", "fire", "coffee", "flight", "heart", "spark"].forEach((art, i) => {
      if (i % 3 === 0) line = row();
      const [w, h] = stamps[art];
      const b = button(
        "Insert " + art,
        null,
        () => {
          closePop();
          const p = world(viewport()),
            k = clamp(146 / w, 0.7, 2) / z;
          place([
            {
              id: uid(),
              kind: "sketch",
              art,
              color: prefs.color,
              size: 3,
              x: p.x - (w * k) / 2,
              y: p.y - (h * k) / 2,
              w: w * k,
              h: h * k,
              r: 0,
            },
          ]);
        },
        "",
      );
      const thumb = el("canvas");
      thumb.width = thumb.height = 140;
      thumb.style.width = "62px";
      const t = thumb.getContext("2d"),
        k = 124 / Math.max(w, h);
      t.translate((140 - w * k) / 2, (140 - h * k) / 2);
      t.lineJoin = t.lineCap = "round";
      stamp(t, art, w * k, h * k, colors[0]);
      b.append(thumb);
      line.append(b);
    });
  });
}
function choose(id) {
  if (!ready || (!edit && id !== "hand")) return;
  lastTap = null;
  finishEdit();
  closePop();
  gesture = null;
  if (id !== lockedTool) lockedTool = null;
  tool = id;
  sel.clear();
  if (shapeKinds.includes(id) && id !== "arrow") shape = id;
  updateTools();
  redraw();
}
let hover;
const nib = $("nib");
function positionNib() {
  nib.hidden =
    !hover ||
    tool !== "calligraphy" ||
    space ||
    !!editor ||
    gesture?.type === "pan" ||
    gesture?.type === "pinch";
  if (nib.hidden) return;
  const pressure = gesture?.kind === "calligraphy" ? gesture.input.points.at(-1)[2] : 1;
  const width = prefs.calligraphy * z * (0.26 + 0.74 * pressure);
  nib.style.width = Math.max(4, width) + "px";
  nib.style.height = Math.max(1.5, hairline(width)) + "px";
  nib.style.background = prefs.color;
  nib.style.transform = `translate(${hover.x}px,${hover.y}px) translate(-50%,-50%) rotate(${-prefs.angle}deg)`;
}
canvas.addEventListener("pointermove", (e) => {
  hover = e.pointerType === "touch" ? null : point(e);
  positionNib();
});
canvas.addEventListener("pointerleave", () => {
  hover = null;
  positionNib();
});
function cursor() {
  positionNib();
  canvas.style.cursor =
    gesture?.type === "pan"
      ? "grabbing"
      : space || tool === "hand"
        ? "grab"
        : tool === "calligraphy"
          ? "none"
          : tool === "select"
            ? "default"
            : tool === "text"
              ? "text"
              : "crosshair";
}
function dialog(title, content, submit, fn) {
  $("heading").textContent = title;
  $("inside").replaceChildren(...content);
  $("actions").replaceChildren();
  if (submit) {
    const ok = el("button", "primary", submit);
    $("actions").append(
      button("Cancel", null, () => modal.close(), ""),
      ok,
    );
    $("actions").firstChild.textContent = "Cancel";
  }
  $("dialogform").onsubmit = (e) => {
    e.preventDefault();
    if (fn?.() !== false) modal.close();
  };
  modal.showModal();
}
$("close").onclick = () => modal.close();
function help() {
  const body = [
    el(
      "p",
      "",
      "Use two fingers to pan and pinch to zoom. Double-tap a shape to edit its text, font and alignment. Adjust smoothing for each brush in Style. Pen pressure controls ink width. Turn on Pen only to pan with one finger.",
    ),
  ];
  for (const [key, desc] of [
    ["V / H", "Select / hand"],
    ["P / M / E", "Draw / highlight / erase"],
    ["B", "Calligraphy · adjust nib in Style"],
    ["R / O / D", "Rectangle / ellipse / diamond"],
    ["A / L", "Arrow / line"],
    ["T / N", "Text / note"],
    ["Enter", "Edit selected text or shape label"],
    ["Q", "Lock the active shape, text or note tool"],
    ["Alt + drag", "Duplicate selection"],
    ["Alt + Enter", "Continue on a new sticky note"],
    ["Ctrl / ⌘ + drag", "Bypass guides and arrow magnets"],
    ["Hold arrow tip", "Attach at a precise point"],
    ["Drag +", "Create a connected shape"],
    ["Space + drag", "Pan"],
    ["Shift + click", "Select multiple"],
    ["Ctrl / ⌘ D", "Duplicate"],
    ["Ctrl / ⌘ Z", "Undo"],
    ["Shift + PgUp / PgDn", "Previous / next tab"],
    ["Swipe tab name", "Switch tabs on small screens"],
    ["Shift 1", "Fit board"],
    ["Esc", "Cancel / deselect"],
  ]) {
    const line = el("div", "helpLine", desc);
    line.append(el("kbd", "", key));
    body.push(line);
  }
  dialog("Whiteboard guide", body);
}
$("help").onclick = help;
$("menu").onclick = (e) =>
  menu(e.currentTarget, () => {
    if (edit) {
      const single = tabList.length === 1;
      if (!$("newTab").offsetWidth) option("New tab", "plus", () => newTab());
      option(single ? "Rename board" : "Rename tab", "pen", () => renameTab(single));
      option(single ? "Start blank" : "Clear tab", single ? "plus" : "eraser", () =>
        dialog(
          "Clear this tab?",
          [el("p", "", "This clears the current tab for everyone. You can undo it in this session.")],
          single ? "Start blank" : "Clear tab",
          () => {
            choose("select");
            commit([], single ? "Untitled board" : doc.title, []);
            fit();
          },
        ),
      );
      option("Open board file", "upload", () => $("upload").click());
      option(
        "Smart guides",
        snapping ? "ok" : "snap",
        () => {
          snapping = !snapping;
          setting("snap", snapping);
          notice(snapping ? "Smart guides on" : "Smart guides off");
        },
        snapping ? "On" : "Off",
      );
      pop.append(el("hr"));
      option(
        "Pen only",
        penOnly ? "ok" : "pen",
        () => {
          penOnly = !penOnly;
          setting("stylus", penOnly);
          notice(penOnly ? "Finger pans · pen draws" : "Touch drawing enabled");
        },
        penOnly ? "On" : "Off",
      );
    }
    option(
      "Dot grid",
      "grid",
      () => {
        grid = !grid;
        setting("grid", grid);
        redraw();
      },
      grid ? "On" : "Off",
    );
    option("Zoom to fit", "fit", () => fit(), "⇧ 1");
    cursors?.menuOption();
    option("Keyboard & gestures", "help", help, "?");
    if (edit) option($("sync").title, "cloud", () => save());
  });
$("fit").onclick = () => fit();
$("out").onclick = () => zoomTo(z / 1.25);
$("in").onclick = () => zoomTo(z * 1.25);
$("percent").onclick = (e) =>
  menu(e.currentTarget, () => {
    option("Fit board", "fit", () => fit(), "⇧ 1");
    if (sel.size) option("Fit selection", "fit", () => fit(selected()), "⇧ 2");
    for (const n of [0.5, 1, 2, 4]) option(n * 100 + "%", null, () => zoomTo(n));
  });

const writer = $("writer"),
  editing = $("editing");
function textBox(s) {
  ctx.font = fontFor(s);
  const lines = s.text.split("\n");
  return {
    w: clamp(Math.max(...lines.map((t) => ctx.measureText(t).width)) + 5, 16, 1e5),
    h: Math.min(1e5, lines.length * s.size * 1.18),
  };
}
function positionEditor() {
  if (!editor) return;
  const { s } = editor,
    p = screen(s);
  const view = window.visualViewport,
    vh = view?.height || H,
    top = view?.offsetTop || 0;
  if (isShape(s)) {
    const b = bounds([s]),
      corner = screen(b);
    const right = corner.x + b.w * z,
      bottom = corner.y + b.h * z;
    const width = Math.min(W - 24, 330),
      height = Math.min(vh - 24, 238);
    // Keep the live label visible beside the editor where space permits.
    const beside = right + width + 28 <= W || corner.x >= width + 28;
    const x = beside
      ? right + width + 28 <= W
        ? right + 16
        : corner.x - width - 16
      : (right + corner.x - width) / 2;
    const y = beside
      ? (bottom + corner.y - height) / 2
      : bottom + height + 28 <= top + vh || corner.y - top < top + vh - bottom
        ? bottom + 16
        : corner.y - height - 16;
    Object.assign(editing.style, {
      left: clamp(x, 12, W - width - 12) + "px",
      top: clamp(y, top + 12, top + vh - height - 12) + "px",
      width: width + "px",
      height: height + "px",
      background: "white",
    });
    writer.style.font = fontFor(editor.draft, Math.round(lettering[editor.draft.font].size * 0.84));
    writer.style.color = colors[0];
    writer.style.textAlign = editor.draft.textAlign || "center";
    return;
  }
  writer.style.textAlign = "left";
  const width = Math.min(W - 28, Math.max(304, s.w * z + 24));
  const height = Math.min(vh - 28, Math.max(196, Math.min(H * 0.56, s.h * z + 122)));
  Object.assign(editing.style, {
    left: clamp(p.x - 10, 14, W - width - 14) + "px",
    top: clamp(p.y - 57, top + 14, top + vh - height - 14) + "px",
    width: width + "px",
    height: height + "px",
    background: s.fill || "white",
  });
  writer.style.font = fontFor(editor.draft, clamp(s.size * z, 20, 52));
  writer.style.color = s.color === "#ffffff" ? "#232634" : s.color;
}
function startEdit(s, fresh = false) {
  if (!edit) return;
  closePop();
  const draft = { ...s, text: s.text || "", font: editingFont(s) };
  editor = { s, fresh, draft };
  tool = "select";
  sel.clear();
  editing.hidden = false;
  $("nextNote").hidden = s.kind !== "note";
  $("nextNote").onclick = continueNote;
  writer.value = s.text || "";
  writer.placeholder = isShape(s)
    ? "Add shape text…"
    : s.kind === "note"
      ? "Write a note…"
      : "Type something…";
  $("font-controls").replaceChildren(
    fontPicker([draft.font], (font) => {
      editor.draft = { ...editor.draft, font };
      positionEditor();
      redraw();
    }),
  );
  const controls = $("label-controls");
  editing.classList.toggle("shape-editor", isShape(s));
  controls.hidden = !isShape(s);
  if (isShape(s)) {
    alignmentControls(controls, [draft], (key, value) => {
      editor.draft = { ...editor.draft, [key]: value };
      if (key === "textAlign") writer.style.textAlign = value;
      redraw();
    });
  }
  positionEditor();
  updateTools();
  redraw();
  writer.focus({ preventScroll: true });
  writer.select();
}
function finishEdit(cancel = false) {
  if (!editor) return;
  const { s, fresh, draft } = editor,
    text = writer.value.trimEnd();
  editor = null;
  editing.hidden = true;
  $("font-controls").replaceChildren();
  $("label-controls").replaceChildren();
  canvas.focus({ preventScroll: true });
  const moved = alignmentAxes.some(({ key }) => draft[key] !== s[key]);
  const fontChanged = draft.font !== editingFont(s);
  if (!cancel && (text !== (s.text || "") || moved || fontChanged)) {
    if (fontChanged) prefs[fontPreference(s)] = draft.font;
    const next = { ...draft, text };
    if (s.kind === "text") Object.assign(next, textBox(next));
    if (fresh) {
      if (text) place([next], true);
    } else {
      sel = new Set([s.id]);
      if (text || s.kind !== "text") modify(() => next);
      else remove();
    }
  } else if (!fresh) sel.add(s.id);
  if (lockedTool) {
    tool = lockedTool;
    sel.clear();
  }
  updateTools();
  redraw();
}
writer.oninput = () => {
  if (editor && isShape(editor.s)) {
    editor.draft = { ...editor.draft, text: writer.value };
    redraw();
  }
};
editing.onkeydown = (e) => {
  if (e.isComposing) return;
  if (e.key === "Enter" && e.altKey && editor.s.kind === "note") {
    e.preventDefault();
    e.stopPropagation();
    continueNote();
    return;
  }
  if (
    e.key === "Escape" ||
    (e.target === writer &&
      e.key === "Enter" &&
      !e.shiftKey &&
      (editor.s.kind !== "note" || e.ctrlKey || e.metaKey))
  ) {
    e.preventDefault();
    e.stopPropagation();
    finishEdit(e.key === "Escape");
  }
};
window.visualViewport?.addEventListener("resize", positionEditor);
$("doneText").onclick = () => finishEdit();
$("cancelText").onclick = () => finishEdit(true);
document.addEventListener(
  "pointerdown",
  (e) => {
    if (editor && !editing.contains(e.target) && e.target !== canvas) {
      const next = e.target.closest("#dock button")?.getAttribute("aria-label");
      finishEdit();
      if (next)
        Array.from($("dock").querySelectorAll("button"))
          .find((b) => b.getAttribute("aria-label") === next)
          ?.click();
    }
  },
  true,
);
function newText(kind, p) {
  const note = kind === "note",
    w = note ? 192 : 50,
    h = note ? 180 : prefs.type * 1.2;
  startEdit(
    {
      kind,
      id: uid(),
      x: p.x - (note ? w / 2 : 0),
      y: p.y - h / 2,
      w,
      h,
      r: 0,
      text: "",
      font: prefs.font,
      size: prefs.type,
      color: note ? colors[0] : prefs.color,
      fill: note ? prefs.note : "",
    },
    true,
  );
}

const touches = new Map();
let penUntil = 0,
  lastTap = null;
const point = (e) => ({ x: e.clientX, y: e.clientY });
const midpoint = (a, b) => ({ x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 });
const topAt = (p, tol, skip) => doc.items.findLast((s) => !skip?.has(s.id) && hit(s, p, tol));
const selectedMap = (fn) => doc.items.map((s) => (sel.has(s.id) ? fn(s) : s));
function sample(g, e) {
  const p = world(point(e));
  g.input.add(p.x, p.y, e.pressure, e.timeStamp, e.type === "pointerup");
}
function stroke(g) {
  const points = g.input.flush();
  const b = extent(points.map(([x, y]) => ({ x, y })));
  if (g.kind === "calligraphy") {
    // Keep the entire broad edge inside the selection, even for a single dab.
    const angle = (g.angle * Math.PI) / 180;
    const width = g.size - hairline(g.size);
    const dx = width * Math.abs(Math.cos(angle)) + hairline(g.size);
    const dy = width * Math.abs(Math.sin(angle)) + hairline(g.size);
    b.x -= dx / 2;
    b.y -= dy / 2;
    b.w += dx;
    b.h += dy;
  }
  return {
    ...b,
    id: uid(),
    kind: g.kind,
    color: g.color,
    size: g.size,
    ...(g.kind === "calligraphy" ? { angle: g.angle } : {}),
    p: points.map(([x, y, f]) => [clamp((x - b.x) / b.w, 0, 1), clamp((y - b.y) / b.h, 0, 1), f]),
  };
}
function figure(g, p, constrain) {
  const kind = g.kind,
    line = kind === "line" || kind === "arrow";
  let a = g.start;
  if (!g.moved) {
    a = { x: p.x - 80 / z, y: p.y - (line ? 0 : 52 / z) };
    p = { x: p.x + 80 / z, y: p.y + (line ? 0 : 52 / z) };
  } else if (constrain) {
    const dx = p.x - a.x,
      dy = p.y - a.y,
      size = Math.max(Math.abs(dx), Math.abs(dy));
    const angle = (Math.round((Math.atan2(dy, dx) * 4) / Math.PI) * Math.PI) / 4;
    p = line
      ? { x: a.x + dist(a, p) * Math.cos(angle), y: a.y + dist(a, p) * Math.sin(angle) }
      : { x: a.x + Math.sign(dx || 1) * size, y: a.y + Math.sign(dy || 1) * size };
  }
  const b = rect(a, p);
  return {
    ...b,
    id: g.objectId,
    kind,
    color: prefs.color,
    size: prefs.size,
    rough: prefs.rough,
    ...(line ? { route: prefs.route } : { hatch: prefs.hatch }),
    fill: !line && prefs.fill ? prefs.color : "",
    p: line ? [a, p].map((o) => [(o.x - b.x) / b.w, (o.y - b.y) / b.h, 1]) : [],
  };
}
function erase(g, p) {
  const a = g.last || p,
    n = Math.min(512, Math.max(1, Math.ceil((dist(a, p) * z) / 6)));
  for (let i = 1; i <= n; i++) {
    const s = topAt({ x: a.x + ((p.x - a.x) * i) / n, y: a.y + ((p.y - a.y) * i) / n }, 7 / z, g.erased);
    if (s) g.erased.add(s.id);
  }
  g.last = p;
}
function beginSelect(g, e) {
  const items = selected(),
    b = border(items),
    tol = e.pointerType === "touch" ? 15 : 10;
  if (items.length === 1 && startSpecial(g, items[0], tol)) return;
  if (b && !(items.length === 1 && connector(items[0]))) {
    const pts = handles(b),
      i = pts.findIndex((a) => dist(a, g.start) < tol / z);
    if (i >= 0) {
      g.type = i === 4 ? "rotate" : "resize";
      g.b = b;
      g.i = i;
      g.fixed = pts[(i + 2) % 4];
      return;
    }
  }
  const s = topAt(g.start, (e.pointerType === "touch" ? 8 : 4) / z);
  if (s) {
    g.target = s;
    g.type = "move";
    g.copy = e.altKey;
    if (e.shiftKey && sel.has(s.id)) {
      sel.delete(s.id);
      g.type = "toggle";
    } else if (e.shiftKey) sel.add(s.id);
    else if (!sel.has(s.id)) sel = new Set([s.id]);
  } else {
    g.type = "marquee";
    if (!e.shiftKey) sel.clear();
    g.initial = new Set(sel);
  }
  updateTools();
}
function transform(g, p, shift) {
  const b = g.b,
    o = center(b);
  if (g.type === "rotate") {
    const angle = (q) => Math.atan2(q.y - o.y, q.x - o.x);
    let delta = angle(p) - angle(g.start);
    if (shift) delta = (Math.round((delta * 12) / Math.PI) * Math.PI) / 12;
    return selectedMap((s) => {
      const q = rotate(center(s), o, delta);
      return { ...s, x: q.x - s.w / 2, y: q.y - s.h / 2, r: (s.r || 0) + delta };
    });
  }
  // Resolve the pointer in the selection's axes, pinning the opposite corner.
  const fixed = g.fixed,
    q = rotate(p, fixed, -b.r);
  const sx = g.i === 1 || g.i === 2 ? 1 : -1,
    sy = g.i < 2 ? -1 : 1,
    padX = 2 * b.padX,
    padY = 2 * b.padY;
  const w = b.w - padX,
    h = b.h - padY;
  let kx = clamp(((q.x - fixed.x) * sx - padX) / w, 0.03, 100);
  let ky = clamp(((q.y - fixed.y) * sy - padY) / h, 0.03, 100);
  if (shift || sel.size > 1 || ["image", "sketch", "text", "calligraphy"].includes(selected()[0].kind)) {
    kx = ky = (kx * w * w + ky * h * h) / (w * w + h * h);
  }
  const dest = rotate(
    { x: fixed.x + (sx * (w * kx + padX)) / 2, y: fixed.y + (sy * (h * ky + padY)) / 2 },
    fixed,
    b.r,
  );
  return selectedMap((s) => {
    const a = center(s),
      width = Math.max(0.01, s.w * kx),
      height = Math.max(0.01, s.h * ky);
    return {
      ...s,
      x: dest.x + (a.x - o.x) * kx - width / 2,
      y: dest.y + (a.y - o.y) * ky - height / 2,
      w: width,
      h: height,
      size: ["text", "note", "calligraphy"].includes(s.kind)
        ? clamp(s.size * Math.min(kx, ky), 2, 2048)
        : s.size,
    };
  });
}
function startPinch() {
  const [a, b] = touches.values();
  gesture = { type: "pinch", focus: world(midpoint(a, b)), scale: z / Math.max(1, dist(a, b)) };
  redraw();
}
canvas.oncontextmenu = (e) => e.preventDefault();
canvas.onpointerdown = (e) => {
  if (!ready || (e.button === 2 && e.pointerType !== "pen")) return;
  e.preventDefault();
  if (editor) {
    finishEdit();
    return;
  }
  const pen = e.pointerType === "pen",
    finger = e.pointerType === "touch",
    at = point(e);
  if (finger && (gesture?.pen || performance.now() < penUntil)) return;
  if (pen) touches.clear();
  if (finger) touches.set(e.pointerId, at);
  canvas.setPointerCapture(e.pointerId);
  if (touches.size >= 2) {
    startPinch();
    return;
  }
  if (gesture && !pen) return;
  canvas.focus({ preventScroll: true });
  const g = (gesture = { id: e.pointerId, pen, at, start: world(at), moved: false, type: "pan", ox, oy });
  const active =
    !edit || space || e.button === 1 || (finger && penOnly)
      ? "hand"
      : pen && (e.button === 5 || e.button === 2 || e.buttons & 32)
        ? "eraser"
        : tool;
  switch (active) {
    case "hand":
      break;
    case "select":
      beginSelect(g, e);
      break;
    case "pen":
    case "calligraphy":
    case "marker": {
      const high = active === "marker";
      Object.assign(g, {
        type: "draw",
        kind: active === "pen" ? "ink" : active,
        size: active === "pen" ? prefs.size : prefs[active],
        angle: prefs.angle,
        color: high ? prefs.highlight : prefs.color,
      });
      g.input = new InkStroke(g.kind, g.size, z, smoothing[g.kind], pen);
      sample(g, e);
      previewStroke();
      break;
    }
    case "eraser":
      g.type = "erase";
      g.erased = new Set();
      erase(g, g.start);
      break;
    case "text":
    case "note":
      g.type = "write";
      g.kind = active;
      break;
    default:
      g.type = "shape";
      g.kind = active;
      g.objectId = uid();
      if (active === "arrow") aim(g, "source", g.start, e);
  }
  cursor();
  redraw();
};

function movePointer(e, replay = false) {
  const g = gesture,
    at = point(e);
  if (!g) return;
  if (touches.has(e.pointerId)) touches.set(e.pointerId, at);
  if (g.type === "pinch") {
    const [a, b] = touches.values();
    zoomTo(g.scale * dist(a, b), midpoint(a, b), g.focus);
    return;
  }
  if (g.id !== e.pointerId) return;
  const p = world(at);
  if (dist(at, g.at) > 3) g.moved = true;
  if (g.type === "draw" || g.type === "erase") {
    const add = g.type === "draw" ? (q) => sample(g, q) : (q) => erase(g, world(point(q)));
    for (const q of e.getCoalescedEvents?.() || []) add(q);
    if (g.type === "draw" || !g.last || dist(g.last, p) > 0.1 / z) add(e);
    if (g.type === "draw") {
      if (!liveFrame) liveFrame = requestAnimationFrame(previewStroke);
    } else redraw();
    return;
  }
  if (!g.moved) return;
  if (!replay && g.type !== "pan" && e.type === "pointermove") edgeScroll(g, e);
  switch (g.type) {
    case "pan":
      autoFit = false;
      ox = g.ox + at.x - g.at.x;
      oy = g.oy + at.y - g.at.y;
      break;
    case "move":
      g.draft = dragSelection(g, p, e);
      break;
    case "sibling":
      g.draft = makeSibling(g, p, e);
      break;
    case "endpoint":
      g.draft = editEndpoint(g, p, e);
      break;
    case "resize":
      if (!g.b.r && !e.shiftKey && sel.size === 1) {
        const edge = {
          x: p.x + (g.i === 1 || g.i === 2 ? -1 : 1) * g.b.padX,
          y: p.y + (g.i < 2 ? 1 : -1) * g.b.padY,
        };
        const d = snapOffset(g, { ...edge, w: 0, h: 0 }, sel, e.ctrlKey || e.metaKey);
        g.draft = transform(g, { x: p.x + d.x, y: p.y + d.y }, false);
        break;
      }
      g.guides = [];
      g.draft = transform(g, p, e.shiftKey);
      break;
    case "rotate":
      g.draft = transform(g, p, e.shiftKey);
      break;
    case "marquee": {
      const b = (g.box = rect(g.start, p));
      sel = new Set(g.initial);
      for (const s of doc.items) {
        const a = bounds([s]);
        if (a.x <= b.x + b.w && a.y <= b.y + b.h && a.x + a.w >= b.x && a.y + a.h >= b.y) sel.add(s.id);
      }
      break;
    }
    case "shape": {
      if (g.kind === "arrow") g.shape = drawArrow(g, p, e);
      else {
        const d = snapOffset(g, { ...p, w: 0, h: 0 }, sel, e.shiftKey || e.ctrlKey || e.metaKey);
        g.shape = figure(g, { x: p.x + d.x, y: p.y + d.y }, e.shiftKey);
      }
      break;
    }
  }
  if (g.draft) g.draft = reconnect(g.draft);
  redraw();
}
canvas.onpointermove = movePointer;
function endPointer(e) {
  const g = gesture,
    up = e.type === "pointerup";
  const wasTouch = touches.delete(e.pointerId);
  if (!g) return;
  if (g.type === "pinch") {
    if (!wasTouch) return;
    if (touches.size >= 2) {
      startPinch();
      return;
    }
    const [id, at] = touches.entries().next().value;
    gesture = { id, at, start: world(at), type: "pan", ox, oy };
    return;
  }
  if (g.id !== e.pointerId) return;
  if (g.pen) penUntil = performance.now() + 180;
  if (up) movePointer(e);
  gesture = null;
  if (up) {
    if (g.type === "draw") commit([...doc.items, stroke(g)]);
    else if (g.type === "erase")
      commit(
        doc.items.filter((s) => !g.erased.has(s.id)),
        doc.title,
        [],
      );
    else if (g.type === "shape") place([g.shape || figure(g, g.start, false)], true);
    else if (g.type === "sibling") commit(g.draft || makeSibling(g, g.start, e), doc.title, g.selection);
    else if (g.type === "write") {
      const target = g.kind === "text" && topAt(g.start, 5 / z);
      if (target && isShape(target)) startEdit(target);
      else newText(g.kind, g.start);
    } else if (g.draft) commit(g.draft, doc.title, g.selection || sel);
    else if (g.type === "move" && !g.moved && !e.shiftKey) {
      sel = new Set([g.target.id]);
      const now = performance.now();
      if (
        canType(g.target) &&
        lastTap?.id === g.target.id &&
        now - lastTap.time < 380 &&
        dist(g.at, lastTap.at) < 18
      ) {
        lastTap = null;
        startEdit(g.target);
      } else lastTap = { id: g.target.id, time: now, at: g.at };
    }
  }
  updateTools();
  redraw();
}
canvas.onpointerup = canvas.onpointercancel = canvas.onlostpointercapture = endPointer;
canvas.addEventListener(
  "wheel",
  (e) => {
    e.preventDefault();
    if (gesture || editor) return;
    const unit = e.deltaMode ? 18 : 1;
    if (!e.ctrlKey && !e.metaKey && (e.deltaX || e.shiftKey)) {
      autoFit = false;
      ox -= (e.deltaX || e.deltaY) * unit;
      if (!e.shiftKey) oy -= e.deltaY * unit;
      redraw();
    } else zoomTo(z * Math.exp(-e.deltaY * unit * (e.ctrlKey ? 0.009 : 0.0025)), point(e));
  },
  { passive: false },
);
const shortcuts = {
  v: "select",
  h: "hand",
  p: "pen",
  b: "calligraphy",
  m: "marker",
  e: "eraser",
  r: "rect",
  o: "ellipse",
  d: "diamond",
  a: "arrow",
  l: "line",
  t: "text",
  n: "note",
};
window.addEventListener("keydown", (e) => {
  if (
    edit &&
    !gesture &&
    !editor &&
    !modal.open &&
    e.altKey &&
    e.key === "Enter" &&
    sel.size === 1 &&
    selected()[0].kind === "note"
  ) {
    e.preventDefault();
    nextNote(selected()[0]);
    return;
  }
  if (
    !ready ||
    modal.open ||
    editor ||
    e.altKey ||
    e.isComposing ||
    (e.target.matches("input") && e.key !== "Escape")
  )
    return;
  const key = e.key.toLowerCase(),
    mod = e.ctrlKey || e.metaKey;
  if (key === "escape") {
    if (!pop.hidden) {
      if (pop.contains(document.activeElement)) anchor?.focus({ preventScroll: true });
      closePop();
    } else {
      touches.clear();
      gesture = null;
      choose(edit ? "select" : "hand");
    }
    return;
  }
  if (gesture || switching) return;
  if (e.shiftKey && (key === "pageup" || key === "pagedown")) {
    e.preventDefault();
    stepTab(key === "pageup" ? -1 : 1);
    return;
  }
  if (mod) {
    if (key === "s") exportBoard();
    else if (!edit) return;
    else if (key === "a") {
      choose("select");
      sel = new Set(doc.items.map((s) => s.id));
      updateTools();
      redraw();
    } else if (key === "z" || key === "y")
      e.shiftKey || key === "y" ? travel(historyFwd, historyBack) : travel(historyBack, historyFwd);
    else if (key === "d" && sel.size) duplicate();
    else return;
  } else if (key === " ") {
    if (e.target.closest("button")) return;
    space = true;
    cursor();
  } else if (key === "?") help();
  else if (e.code === "Digit1" && e.shiftKey) fit();
  else if (e.code === "Digit2" && e.shiftKey && sel.size) fit(selected());
  else if (key === "+" || key === "=") zoomTo(z * 1.25);
  else if (key === "-") zoomTo(z / 1.25);
  else if (edit && key === "q" && repeated(tool)) toggleLock();
  else if (edit && Object.hasOwn(shortcuts, key)) choose(shortcuts[key]);
  else if (edit && sel.size) {
    if (key === "delete" || key === "backspace") remove();
    else if (key.startsWith("arrow")) {
      const n = e.shiftKey ? 10 : 1,
        dx = key === "arrowleft" ? -n : key === "arrowright" ? n : 0,
        dy = key === "arrowup" ? -n : key === "arrowdown" ? n : 0;
      modify((s) => ({ ...s, x: s.x + dx, y: s.y + dy }));
    } else if (key === "enter" && sel.size === 1 && canType(selected()[0]) && !e.target.closest("button"))
      startEdit(selected()[0]);
    else return;
  } else return;
  e.preventDefault();
});
window.addEventListener("keyup", (e) => {
  if (e.key === " ") {
    space = false;
    cursor();
  }
});
window.addEventListener("blur", () => {
  space = false;
  gesture = null;
  touches.clear();
  cursor();
  redraw();
});

function download(blob, suffix, title = doc.title) {
  const a = el("a");
  a.href = URL.createObjectURL(blob);
  a.download = title.replace(/[\\/:*?"<>|]/g, "-") + suffix;
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 30000);
}
function exportBoard(board = doc) {
  download(new Blob([JSON.stringify(board)], { type: "application/json" }), ".board.json", board.title);
}
async function exportPNG(items) {
  const title = doc.title;
  if (!items.length) {
    notice("Add something to the canvas first");
    return;
  }
  try {
    await fontsReady;
    for (const s of items) if (s.kind === "image") await getImage(s.src).decode();
    const b = bounds(items),
      pad = 32 + Math.max(...items.map((s) => s.size || 0)) / 2;
    const w = b.w + 2 * pad,
      h = b.h + 2 * pad,
      k = Math.min(2, 4096 / Math.max(w, h));
    const copy = el("canvas");
    copy.width = Math.ceil(w * k);
    copy.height = Math.ceil(h * k);
    const c = copy.getContext("2d");
    c.fillStyle = paper;
    c.fillRect(0, 0, copy.width, copy.height);
    c.scale(k, k);
    c.translate(pad - b.x, pad - b.y);
    for (const s of items) paint(c, s, k);
    copy.toBlob((blob) => (blob ? download(blob, ".png", title) : notice("Couldn't export image")));
  } catch {
    notice("Couldn't export image");
  }
}
$("export").onclick = (e) =>
  menu(e.currentTarget, () => {
    if (sel.size) option("Selection as PNG", "select", () => exportPNG(selected()));
    option("Board as PNG", "image", () => exportPNG(doc.items));
    option("Editable board", "download", exportBoard, "JSON");
  });
async function addImage(file, p = world(viewport())) {
  if (!file || !edit) return;
  if (!["image/png", "image/jpeg", "image/webp"].includes(file.type) || file.size > 24 * 1024 ** 2) {
    notice("Use a PNG, JPEG or WebP up to 24 MB");
    return;
  }
  const target = activeTab;
  const url = URL.createObjectURL(file);
  try {
    const img = new Image();
    img.src = url;
    await img.decode();
    if (switching || target !== activeTab) return notice("Tab changed. Insert the image again.");
    const w = img.naturalWidth,
      h = img.naturalHeight,
      scale = Math.min(1, 2048 / Math.max(w, h));
    const copy = el("canvas");
    copy.width = Math.max(1, w * scale);
    copy.height = Math.max(1, h * scale);
    copy.getContext("2d").drawImage(img, 0, 0, copy.width, copy.height);
    const src = copy.toDataURL(file.type === "image/jpeg" ? file.type : "image/png", 0.9);
    const k = Math.min(1, Math.min(580, W * 0.68) / w, (H * 0.57) / h) / z;
    place([
      {
        id: uid(),
        kind: "image",
        x: p.x - (w * k) / 2,
        y: p.y - (h * k) / 2,
        w: w * k,
        h: h * k,
        r: 0,
        size: 0,
        src,
      },
    ]);
  } catch {
    notice("Couldn't open image");
  } finally {
    URL.revokeObjectURL(url);
  }
}
$("photo").onchange = (e) => {
  addImage(e.target.files[0]);
  e.target.value = "";
};
canvas.ondragover = (e) => e.preventDefault();
canvas.ondrop = (e) => {
  e.preventDefault();
  addImage(e.dataTransfer.files[0], world(point(e)));
};
let clipboard, clipboardTab;
document.addEventListener("copy", (e) => {
  if (!edit || !sel.size || editor || modal.open) return;
  clipboardTab = activeTab;
  clipboard = selected();
  e.preventDefault();
  e.clipboardData.setData("text/plain", clipboard.map((s) => s.text || s.kind).join("\n"));
  e.clipboardData.setData("application/x-whiteboard", clipboard.map((s) => s.id).join(","));
});
document.addEventListener("paste", (e) => {
  if (!edit || editor || modal.open || gesture) return;
  const data = e.clipboardData;
  if (data.files.length) {
    e.preventDefault();
    addImage(data.files[0]);
    return;
  }
  if (clipboard && data.getData("application/x-whiteboard") === clipboard.map((s) => s.id).join(",")) {
    e.preventDefault();
    if (clipboardTab === activeTab) duplicate(clipboard);
    else {
      const from = center(bounds(clipboard)),
        to = world(viewport());
      duplicate(clipboard, { x: to.x - from.x, y: to.y - from.y });
    }
    return;
  }
  const text = data.getData("text/plain").trim().slice(0, 4000);
  if (text) {
    e.preventDefault();
    const p = world(viewport());
    const s = { id: uid(), kind: "text", color: prefs.color, size: prefs.type, font: prefs.font, text, r: 0 };
    const b = textBox(s);
    place([{ ...s, ...b, x: p.x - b.w / 2, y: p.y - b.h / 2 }]);
  }
});
function validItem(s) {
  const hex = (v) => /^#[0-9a-f]{6}$/i.test(v);
  if (
    !s ||
    !validDiagram(s) ||
    !["image", "sketch", "note", "text", "ink", "marker", "calligraphy", ...shapeKinds].includes(s.kind) ||
    (s.kind === "calligraphy" ? !Number.isInteger(s.angle) || Math.abs(s.angle) > 90 : s.angle != null) ||
    alignmentAxes.some(
      ({ key, values }) => s[key] !== undefined && (!isShape(s) || !values.includes(s[key])),
    ) ||
    !/^[\w-]{1,100}$/.test(s.id) ||
    typeof s.id !== "string" ||
    ![s.x, s.y, s.w, s.h, s.r === undefined ? 0 : s.r, s.size === undefined ? 0 : s.size].every(
      Number.isFinite,
    ) ||
    Math.max(Math.abs(s.x), Math.abs(s.y)) > 1e7 ||
    Math.abs(s.r || 0) > 1e4 ||
    Math.min(s.w, s.h) < 0.01 ||
    Math.max(s.w, s.h) > 1e5 ||
    s.size < 0 ||
    s.size > 2048 ||
    (s.fill && !hex(s.fill)) ||
    (s.color && !hex(s.color))
  )
    return false;
  if (
    ["color", "fill", "font", "art", "text", "src"].some(
      (k) => s[k] !== undefined && typeof s[k] !== "string",
    ) ||
    s.font?.length >= 32 ||
    s.art?.length >= 32 ||
    new TextEncoder().encode(s.text || "").length > 16000
  )
    return false;
  if (s.kind === "image")
    return (
      (s.p === undefined || (Array.isArray(s.p) && !s.p.length)) &&
      /^data:image\/(png|jpeg|webp);base64,[a-z0-9+/]+=*$/i.test(s.src)
    );
  if (s.src) return false;
  if (!hex(s.color) || !(s.size > 0)) return false;
  if (s.kind === "note" && !hex(s.fill)) return false;
  if (s.kind === "sketch" && !Object.hasOwn(stamps, s.art)) return false;
  if (["text", "note"].includes(s.kind) && !(typeof s.text === "string" && s.text.length <= 16000))
    return false;
  if (["ink", "marker", "calligraphy", "line", "arrow"].includes(s.kind)) {
    return (
      Array.isArray(s.p) &&
      s.p.length > 0 &&
      s.p.length <= 100000 &&
      (!["line", "arrow"].includes(s.kind) || s.p.length === 2) &&
      s.p.every(
        (a) => Array.isArray(a) && a.length === 3 && a.every((n) => Number.isFinite(n) && n >= 0 && n <= 1),
      )
    );
  }
  return s.p === undefined || (Array.isArray(s.p) && !s.p.length);
}
$("upload").onchange = async (e) => {
  const file = e.target.files[0];
  e.target.value = "";
  if (!file || !edit) return;
  try {
    if (file.size > 24 * 1024 ** 2) throw Error();
    const target = activeTab;
    const { items, title } = JSON.parse(await file.text());
    if (switching || target !== activeTab) return notice("Tab changed. Open the file again.");
    if (
      typeof title !== "string" ||
      !title.trim() ||
      title.length > 120 ||
      /[\x00-\x1f]/.test(title) ||
      !Array.isArray(items) ||
      items.length > 6000 ||
      !items.every(validItem) ||
      new Set(items.map((s) => s.id)).size !== items.length
    )
      throw Error();
    dialog(
      "Open board?",
      [
        el(
          "p",
          "",
          "Opening “" + title + "” replaces only the current tab. You can undo it in this session.",
        ),
      ],
      "Open",
      () => {
        choose("select");
        commit(items, title, []);
        fit();
      },
    );
  } catch {
    notice("Couldn’t read this board file");
  }
};
// Only the untouched example is responsive. On the first edit its actual
// positions are committed together so every collaborator sees the same layout.
let starter = null;
function initialView(base, portrait = H / W >= 1.16) {
  if (!portrait) return base;
  const positions = [
    [58, 6],
    [139, 104],
    [22, 23],
    [429, 117, 0.78],
    [0, 183],
    [36, 583, 1.09],
    [80, 569, 1.09],
    [324, 593, 1.09],
    [393, 582, 1.09],
    [497, 754],
    [47, 159],
    [20, 194],
    [550, 542],
    [44, 859],
    [91, 1013],
    [194, 956, 0.8],
    [394, 841],
    [332, 1011],
    [332, 958, 0.9],
    [276, 885],
    [223, 535, 0.72],
  ];
  return {
    ...base,
    items: base.items.map((s, i) => {
      const [x, y, k = 1] = positions[i];
      return { ...s, x, y, w: s.w * k, h: s.h * k, size: s.size * k };
    }),
  };
}
async function boot() {
  try {
    const id = previousTab();
    if (offline) edit = true;
    const view = offline ? openLocal(id) : await read(null, id);
    // Avoid a first drawing in fallback lettering, but don't hold the board
    // for fonts that are slow or missing.
    await Promise.race([fontsReady, new Promise((done) => setTimeout(done, 1200))]);
    ready = true;
    enterTab(view, true);
    if (!offline) {
      updates();
      cursors = createCursors();
    }
  } catch {
    dialog(
      "Unable to open board",
      [el("p", "", "Check your connection and board access, then try again.")],
      "Retry",
      () => boot(),
    );
  }
}
window.addEventListener("resize", resize);
// A page opened in a small preview can grow to full screen without a window
// resize event, which would leave the old bitmap stretched over the new size.
function repaint() {
  cancelAnimationFrame(frame);
  render();
}
new ResizeObserver(() => {
  // Resizing clears the canvas, so draw again before this frame is shown.
  if (resize()) repaint();
}).observe(canvas);
// Frames requested while the page was hidden may never have run.
function resume() {
  if (document.hidden) return;
  resize();
  repaint();
}
document.addEventListener("visibilitychange", resume);
window.addEventListener("pageshow", resume);
function relabel() {
  labelCache = new WeakMap();
  redraw();
}
document.fonts.addEventListener("loadingdone", relabel);
resize();
const fontsReady = Promise.allSettled(
  ["600 30px Caveat", "700 34px Caveat", "520 24px Inter", '400 26px "Patrick Hand"'].map((f) =>
    document.fonts.load(f),
  ),
).then(relabel);
boot();
