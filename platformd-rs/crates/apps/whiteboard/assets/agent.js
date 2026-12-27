"use strict";

// Drafts are advisory WebSocket frames. Keep them out of hit testing, history,
// clipboard and exports. The long-poll response is the only committed state.
let lastDrawing = null;
let drawingDraft = null;
let dismissedDrawing = -1;
let draftTimeout;

function previewAgent(draft) {
  clearTimeout(draftTimeout);
  drawingDraft = null;
  if (draft && draft.base === saved.rev && (draft.created || draft.tab === activeTab)) {
    const updates = new Map(draft.items.map((s) => [s.id, s]));
    const others = draft.created ? [] : doc.items.filter((s) => !updates.has(s.id));
    const items = reconnect([...others, ...draft.items]).slice(others.length);
    if (items.length) {
      drawingDraft = {
        ...draft,
        items,
        box: bounds(items),
        start: performance.now(),
        still: matchMedia("(prefers-reduced-motion: reduce)").matches,
      };
      draftTimeout = setTimeout(() => previewAgent(null), draft.duration + 1500);
    }
  }
  updateAgent();
  redraw();
}

function updateAgent() {
  const card = $("agentAction");
  const current = lastDrawing;
  const draft = drawingDraft;
  const tab = tabList.find((t) => t.id === current?.tab);
  const complete = current && tab && current.revision !== dismissedDrawing;
  $("agentMini").hidden = true;
  $("agentPointer").hidden = true;
  card.hidden = !draft && !complete;
  if (card.hidden) return;
  card.classList.toggle("drawing", !!draft);
  $("agentProgress").hidden = !draft;
  $("agentDismiss").hidden = !!draft;
  $("agentOpen").hidden = !!draft || current?.tab === activeTab;
  $("agentUndo").hidden = !!draft || !edit || (current?.created && tabList.length === 1);
  const status = draft
    ? "Drawing · " + draft.title
    : current.tab !== activeTab
      ? "Agent · " + tab.title
      : "Agent drew " + current.count + (current.count === 1 ? " object" : " objects");
  $("agentStatus").textContent = status;
  $("agentStatus").title = status;
  $("agentOpen").onclick = () => changeTab(current.tab);
  $("agentDismiss").onclick = () => {
    dismissedDrawing = current.revision;
    updateAgent();
  };
  $("agentUndo").onclick = async () => {
    if (switching || !edit || !current) return;
    if (current.tab === activeTab && (doc !== saved || editor)) {
      return notice("This tab has newer edits");
    }
    if (await changeTab(current.tab, "undoagent", { undoRevision: current.revision })) {
      notice("Drawing undone");
    }
  };
}

// Build the current freehand segment without mutating the cached stroke.
function previewStep(item, progress) {
  if (["ink", "marker", "calligraphy"].includes(item.kind)) {
    const p = item.p.slice(0, Math.max(1, Math.ceil(progress * item.p.length)));
    const [x, y] = p.at(-1);
    return [{ ...item, p }, { x: item.x + x * item.w, y: item.y + y * item.h }];
  }
  if (connector(item)) {
    const path = wire(item);
    const k = progress * (path.length - 1);
    const i = Math.min(path.length - 2, Math.floor(k));
    const a = path[i], b = path[i + 1];
    return [item, { x: a.x + (b.x - a.x) * (k - i), y: a.y + (b.y - a.y) * (k - i) }];
  }
  return [item, { x: item.x + item.w * progress, y: item.y + item.h * progress }];
}

function paintAgent() {
  const draft = drawingDraft;
  if (!draft) return;
  if (saved.rev !== draft.base || (!draft.created && activeTab !== draft.tab)) {
    previewAgent(null);
    return;
  }
  const t = draft.still ? 1 : clamp((performance.now() - draft.start) / draft.duration, 0, 1);
  const n = draft.items.length;
  const index = Math.min(n - 1, Math.floor(t * n));
  const [step, point] = previewStep(draft.items[index], t * n - index);
  const at = screen(point);
  const box = draft.box;
  const corner = screen(box);
  const inset = draft.created || corner.x + box.w * z < 0 || corner.y + box.h * z < 0 ||
    corner.x > W || corner.y > H;
  const mini = $("agentMini");
  mini.hidden = !inset;
  const c = inset ? mini.getContext("2d") : ctx;
  let scale = dpr * z;
  c.save();
  if (inset) {
    c.clearRect(0, 0, mini.width, mini.height);
    scale = Math.min((mini.width - 64) / box.w, (mini.height - 64) / box.h, 4);
    const mid = center(box);
    c.translate(mini.width / 2, mini.height / 2);
    c.scale(scale, scale);
    c.translate(-mid.x, -mid.y);
  }
  c.globalAlpha = inset ? 1 : 0.74;
  for (let i = 0; i < index; i++) paint(c, draft.items[i], scale);
  paint(c, step, scale);
  if (inset) {
    c.fillStyle = "#087969";
    c.beginPath();
    c.arc(point.x, point.y, 9 / scale, 0, 2 * Math.PI);
    c.fill();
  }
  c.restore();
  const pointer = $("agentPointer");
  pointer.hidden = inset || at.x < 0 || at.y < 0 || at.x > W || at.y > H;
  pointer.style.transform = "translate3d(" + at.x + "px," + at.y + "px,0)";
  pointer.classList.toggle("left", at.x > W - 90);
  pointer.classList.toggle("above", at.y > H - 56);
  $("agentProgress").style.transform = "scaleX(" + t + ")";
  if (t < 1) redraw();
}
