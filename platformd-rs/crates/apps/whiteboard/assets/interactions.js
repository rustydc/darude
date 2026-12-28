"use strict";
let lockedTool = null;
const repeated = (kind) => shapeKinds.includes(kind) || kind === "note" || kind === "text";
const gapSize = 32;

// Measure in board space, but give snaps a fixed capture radius on the screen.
function snapOffset(g, box, exclude, bypass, lockedAxis) {
  const out = { x: 0, y: 0 };
  const previous = g.guides || [];
  g.guides = [];
  if (!snapping || bypass) return out;
  if (!g.neighbors)
    g.neighbors = doc.items.filter((s) => !exclude.has(s.id) && !connector(s)).map((s) => bounds([s]));
  const tol = 6 / z,
    bias = 3 / z;
  for (const axis of ["x", "y"]) {
    if (lockedAxis === axis) continue;
    const held = previous.find((line) => line.axis === axis);
    const horizontal = axis === "x",
      cross = horizontal ? "y" : "x",
      len = horizontal ? "w" : "h",
      span = horizontal ? "h" : "w";
    const lo = box[axis],
      hi = lo + box[len],
      mid = (lo + hi) / 2;
    // Shape corners represent edges. Free line endpoints can also aim at centers.
    const allowCenter = box[len] > 0 || g.type === "endpoint" || connector(g);
    const top = box[cross],
      bottom = top + box[span];
    let best = Infinity,
      guides = [];
    const offer = (delta, lines) => {
      // Match the snapped leading edge, since the raw delta changes as the pointer moves.
      // A gap's mark follows the pointer on the other axis.
      const target = lo + delta,
        line = lines[0];
      const same =
        held &&
        Math.abs(held.target - target) < 1e-6 &&
        held.gap === line.gap &&
        (line.gap || held.mark === line.mark);
      const score = Math.abs(delta) - (same ? bias : 0);
      if (score > tol || score > best || (score === best && !same)) return;
      best = score;
      out[axis] = delta;
      line.target = target;
      guides = lines;
    };
    // Nearest two non-overlapping neighbors on either side suffice for a repeated gap.
    const left = [],
      right = [];
    for (const b of g.neighbors) {
      const low = b[axis],
        high = low + b[len],
        start = b[cross],
        end = start + b[span];
      if (start > bottom + 600 / z || end < top - 600 / z) continue;
      const align = (mark, pos) => {
        if (Math.abs(mark - pos) <= tol + bias)
          offer(mark - pos, [{ axis, mark, start: Math.min(top, start), end: Math.max(bottom, end) }]);
      };
      for (const edge of [low, high]) {
        align(edge, lo);
        if (box[len]) align(edge, hi);
      }
      if (allowCenter) align((low + high) / 2, mid);
      if (!box[len] || start > bottom + tol || end < top - tol) continue;
      if (high <= lo + tol) left.push({ low, high });
      else if (low >= hi - tol) right.push({ low, high });
    }
    left.sort((a, b) => b.high - a.high);
    right.sort((a, b) => a.low - b.low);
    const [a, aa] = left,
      [b, bb] = right;
    const gap = (start, end) => ({ axis, start, end, gap: true, mark: (top + bottom) / 2 });
    if (a && b) {
      const d = (b.low - hi - lo + a.high) / 2;
      if (lo + d > a.high) offer(d, [gap(a.high, lo + d), gap(hi + d, b.low)]);
    }
    if (aa && aa.high < a.low) {
      const next = a.high + a.low - aa.high;
      offer(next - lo, [gap(aa.high, a.low), gap(a.high, next)]);
    }
    if (bb && bb.low > b.high) {
      const next = b.low - (bb.low - b.high);
      offer(next - hi, [gap(next, b.low), gap(b.high, bb.low)]);
    }
    g.guides.push(...guides);
  }
  return out;
}
function drawGuides(g) {
  ctx.save();
  ctx.strokeStyle = "#e43687";
  ctx.lineWidth = 1.25 / z;
  for (const line of g.guides || []) {
    const { axis, mark, start, end, gap } = line;
    ctx.save();
    if ((axis === "x") !== !!gap) ctx.transform(0, 1, 1, 0, 0, 0);
    ctx.beginPath();
    ctx.moveTo(start, mark);
    ctx.lineTo(end, mark);
    for (const u of [start, end]) {
      ctx.moveTo(u, mark - 4 / z);
      ctx.lineTo(u, mark + 4 / z);
    }
    ctx.stroke();
    ctx.restore();
  }
  ctx.restore();
}
function arrangeItems(mode) {
  const entries = selected()
    .filter((s) => !connector(s))
    .map((s) => ({ s, b: bounds([s]) }));
  if (entries.length < 2) return;
  const box = bounds(entries.map((o) => o.s)),
    changes = new Map();
  function placeAt({ s, b }, x, y) {
    changes.set(s.id, { ...s, x: s.x + x - b.x, y: s.y + y - b.y });
  }
  if (mode === "tidy") {
    const cols = Math.ceil(Math.sqrt(entries.length));
    const width = Math.max(...entries.map((o) => o.b.w));
    let y = box.y;
    entries.sort((a, b) => center(a.b).y - center(b.b).y || a.b.x - b.b.x);
    for (let i = 0; i < entries.length; i += cols) {
      const row = entries.slice(i, i + cols).sort((a, b) => a.b.x - b.b.x);
      const h = Math.max(...row.map((o) => o.b.h));
      row.forEach((o, j) =>
        placeAt(o, box.x + j * (width + gapSize) + (width - o.b.w) / 2, y + (h - o.b.h) / 2),
      );
      y += h + gapSize;
    }
  } else {
    const horizontal = ["left", "center", "right", "across"].includes(mode);
    const axis = horizontal ? "x" : "y",
      size = horizontal ? "w" : "h";
    const distribute = mode === "across" || mode === "down";
    const fraction = { left: 0, top: 0, center: 0.5, middle: 0.5, right: 1, bottom: 1 }[mode];
    entries.sort((a, b) => a.b[axis] - b.b[axis]);
    const slack = box[size] - entries.reduce((n, o) => n + o.b[size], 0);
    const gap = slack < 0 ? gapSize : slack / (entries.length - 1);
    let pos = box[axis];
    for (const o of entries) {
      const dest = distribute ? pos : box[axis] + fraction * (box[size] - o.b[size]);
      placeAt(o, horizontal ? dest : o.b.x, horizontal ? o.b.y : dest);
      pos += o.b[size] + gap;
    }
  }
  modify((s) => changes.get(s.id) || s);
}
function arrangeMenu(at) {
  menu(at, () => {
    option("Tidy up", "tidy", () => arrangeItems("tidy"));
    section("Align");
    for (const names of [
      ["left", "center", "right"],
      ["top", "middle", "bottom"],
    ]) {
      const line = row();
      for (const mode of names)
        line.append(
          button("Align " + mode, mode, () => {
            closePop();
            arrangeItems(mode);
          }),
        );
    }
    section("Space evenly");
    option("Distribute horizontally", "across", () => arrangeItems("across"));
    option("Distribute vertically", "downSpace", () => arrangeItems("down"));
  });
}
function motion(g, p, e, box, exclude) {
  let dx = p.x - g.start.x,
    dy = p.y - g.start.y;
  const lock = e.shiftKey ? (Math.abs(dx) > Math.abs(dy) ? "y" : "x") : null;
  if (lock === "x") dx = 0;
  if (lock === "y") dy = 0;
  const delta = snapOffset(
    g,
    { ...box, x: box.x + dx, y: box.y + dy },
    exclude,
    e.ctrlKey || e.metaKey,
    lock,
  );
  return { dx: dx + delta.x, dy: dy + delta.y };
}
function dragSelection(g, p, e) {
  if (!g.moving) {
    g.moving = selected();
    if (g.copy) {
      g.moving = cloneItems(g.moving, 0, 0);
      g.selection = new Set(g.moving.map((s) => s.id));
    }
    g.initialBounds = bounds(g.moving);
  }
  const { dx, dy } = motion(g, p, e, g.initialBounds, g.selection || sel);
  const move = (s) => {
    const next = { ...s, x: s.x + dx, y: s.y + dy };
    if (connector(s) && !g.copy) {
      for (const k of ["from", "to"]) if (s[k] && !sel.has(s[k].id)) delete next[k];
    }
    return next;
  };
  return g.copy ? [...doc.items, ...g.moving.map(move)] : selectedMap(move);
}
// Autopan recomputes the current gesture from its original board-space start.
// A stationary pointer in the gutter continues to drag the same object.
function edgeScroll(g, e) {
  const speed = (v, max) => clamp((34 - v) / 34, 0, 1) - clamp((v - max + 34) / 34, 0, 1);
  const at = point(e);
  g.vx = speed(at.x, W);
  g.vy = speed(at.y, H);
  g.lastEvent = e;
  if (g.scrollFrame || (!g.vx && !g.vy)) return;
  let last = performance.now() + 140;
  function tick(now) {
    g.scrollFrame = 0;
    if (gesture !== g || (!g.vx && !g.vy)) return;
    if (now > last) {
      const step = Math.min(32, now - last) * 0.58;
      autoFit = false;
      ox += g.vx * step;
      oy += g.vy * step;
      last = now;
      movePointer(g.lastEvent, true);
    }
    g.scrollFrame = requestAnimationFrame(tick);
  }
  g.scrollFrame = requestAnimationFrame(tick);
}

// A quick drop follows the outline. A short dwell locks the point to local
// coordinates on the target, so it follows both rotation and resizing.
function aim(g, key, p, e, skip) {
  const target =
    !e.ctrlKey && !e.metaKey && doc.items.findLast((s) => canBind(s) && s.id !== skip && hit(s, p, 10 / z));
  let focus = g[key];
  if (!target) {
    g[key] = null;
    return;
  }
  if (focus?.target !== target || (!focus.precise && dist(p, focus.start) * z > 5)) {
    focus = g[key] = { target, start: p };
    setTimeout(() => {
      if (gesture !== g || g[key] !== focus || (key === "source" && g.moved)) return;
      focus.precise = true;
      if (key === "source") aim(g, key, p, e, skip);
      else if (g.lastAim) movePointer(g.lastAim, true);
      redraw();
    }, 420);
  }
  const binding = { id: target.id };
  if (focus.precise) {
    const q = rotate(p, center(target), -target.r || 0);
    binding.point = [clamp((q.x - target.x) / target.w, 0, 1), clamp((q.y - target.y) / target.h, 0, 1)];
  }
  focus.binding = binding;
  return binding;
}
function drawArrow(g, p, e) {
  const s = figure(g, p, e.shiftKey);
  g.lastAim = e;
  const from = g.source?.binding;
  const to = aim(g, "targetAim", p, e, from?.id);
  return resolveArrow({ ...s, from, to }, g.source?.target, g.targetAim?.target);
}
function editEndpoint(g, p, e) {
  const s = g.target,
    ends = worldEnds(s);
  const key = g.end ? "to" : "from",
    other = g.end ? "from" : "to";
  g.lastAim = e;
  const binding = s.kind === "arrow" ? aim(g, "targetAim", p, e, s[other]?.id) : undefined;
  if (!binding) {
    const d = snapOffset(g, { ...p, w: 0, h: 0 }, sel, e.ctrlKey || e.metaKey);
    p = { x: p.x + d.x, y: p.y + d.y };
  } else g.guides = [];
  ends[g.end] = p;
  return selectedMap((item) => setEnds({ ...item, [key]: binding }, ...ends));
}
function drawAim(focus) {
  const s = focus.target,
    o = center(s);
  ctx.save();
  ctx.translate(o.x, o.y);
  ctx.rotate(s.r || 0);
  const a = s.w / 2 + 4 / z,
    b = s.h / 2 + 4 / z;
  ctx.lineWidth = 2 / z;
  ctx.strokeStyle = "#6954ee";
  ctx.fillStyle = "#7050ff18";
  ctx.beginPath();
  if (s.kind === "ellipse") ctx.ellipse(0, 0, a, b, 0, 0, Math.PI * 2);
  else if (s.kind === "diamond") {
    ctx.moveTo(-a, 0);
    ctx.lineTo(0, b);
    ctx.lineTo(a, 0);
    ctx.lineTo(0, -b);
    ctx.closePath();
  } else ctx.roundRect(-a, -b, a * 2, b * 2, 10 / z);
  ctx.fill();
  ctx.stroke();
  ctx.restore();
  if (focus.precise) drawHandle(anchorPoint(s, focus.binding), 6, true);
}
function drawHandle(p, r, filled = false, plus = false) {
  ctx.save();
  ctx.fillStyle = filled ? "#6354e9" : "white";
  ctx.strokeStyle = plus ? "#9b91ff" : "#6354e9";
  ctx.lineWidth = 1.5 / z;
  ctx.beginPath();
  ctx.arc(p.x, p.y, r / z, 0, 2 * Math.PI);
  ctx.fill();
  ctx.stroke();
  if (plus) {
    ctx.beginPath();
    ctx.strokeStyle = "#6354e9";
    ctx.moveTo(p.x - 4 / z, p.y);
    ctx.lineTo(p.x + 4 / z, p.y);
    ctx.moveTo(p.x, p.y - 4 / z);
    ctx.lineTo(p.x, p.y + 4 / z);
    ctx.stroke();
  }
  ctx.restore();
}
function siblingPorts(s) {
  if (!["rect", "diamond", "ellipse", "note"].includes(s.kind)) return [];
  const o = center(s);
  return [
    [1, 0],
    [0, 1],
    [-1, 0],
    [0, -1],
  ].map(([x, y]) => {
    const d = rotate({ x, y }, { x: 0, y: 0 }, s.r || 0);
    const reach = (x ? s.w : s.h) / 2 + (y === -1 ? 62 : 24) / z;
    return { x: o.x + d.x * reach, y: o.y + d.y * reach, d, span: x ? s.w : s.h };
  });
}
function startSpecial(g, s, tol) {
  if (connector(s)) {
    const end = worldEnds(s).findIndex((q) => dist(q, g.start) < tol / z);
    if (end !== -1) Object.assign(g, { type: "endpoint", target: s, end });
    return end !== -1;
  }
  const port = siblingPorts(s).find((q) => dist(q, g.start) < Math.max(tol, 12) / z);
  if (!port) return false;
  Object.assign(g, {
    type: "sibling",
    target: s,
    port,
    objectId: uid(),
    arrowId: uid(),
    selection: new Set(),
  });
  g.selection.add(g.objectId);
  return true;
}
function makeSibling(g, p, e) {
  const s = g.target,
    { d, span } = g.port;
  const o = center(s);
  let q = g.moved ? p : { x: o.x + d.x * (span + 86), y: o.y + d.y * (span + 86) };
  const next = { ...s, id: g.objectId, text: "", x: q.x - s.w / 2, y: q.y - s.h / 2 };
  if (g.moved) {
    const delta = snapOffset(g, bounds([next]), g.selection, e.ctrlKey || e.metaKey);
    next.x += delta.x;
    next.y += delta.y;
  }
  const arrow = setEnds(
    {
      id: g.arrowId,
      kind: "arrow",
      color: s.kind === "note" ? colors[0] : s.color,
      size: s.kind === "note" ? 3 : Math.min(5, s.size),
      rough: s.rough || false,
      route: prefs.route,
      from: { id: s.id },
      to: { id: next.id },
    },
    o,
    center(next),
  );
  return [...doc.items, arrow, next];
}
function nextNote(note) {
  const next = { ...note, id: uid(), x: note.x + note.w + 24, text: "" };
  // Continue along the row without covering an existing note.
  const notes = doc.items
    .filter((s) => s.kind === "note" && s.y < next.y + next.h && s.y + s.h > next.y)
    .sort((a, b) => a.x - b.x);
  for (const s of notes) if (s.x < next.x + next.w && s.x + s.w > next.x) next.x = s.x + s.w + 24;
  const q = screen(center(next));
  if (q.x > W - 155 || q.y > H - 140 || q.y < 100) zoomTo(z, viewport(), center(next));
  startEdit(next, true);
}
function continueNote() {
  const note = editor.s;
  if (!writer.value.trim()) return;
  finishEdit();
  nextNote(doc.items.find((s) => s.id === note.id) || note);
}
function toggleLock() {
  if (!repeated(tool)) return;
  lockedTool = lockedTool === tool ? null : tool;
  updateTools();
}
function styleChoices(title, choices, current, update) {
  section(title);
  const group = choiceGroup(title, "style-group");
  for (const [value, name, glyph] of choices) {
    const b = choice(group, name, null, current === value, () => update(value));
    b.append(icon(glyph || value), name);
  }
  pop.append(group);
}
function diagramStyles(first, kind) {
  const chosen = selected();
  function set(key, value, eligible) {
    prefs[key] = value;
    if (first) modify((s) => (eligible(s) ? { ...s, [key]: value } : s));
  }
  const common = (items, read, fallback) =>
    items.length ? (items.every((s) => read(s) === read(items[0])) ? read(items[0]) : null) : fallback;
  styleChoices(
    "Outline",
    [
      [false, "Clean", "cleanEdge"],
      [true, "Sketch", "sketchEdge"],
    ],
    common(chosen.filter(isShape), (s) => !!s.rough, prefs.rough),
    (v) => set("rough", v, isShape),
  );
  if (connector({ kind }) || chosen.some(connector)) {
    styleChoices(
      "Path",
      [
        ["straight", "Straight"],
        ["curve", "Curved"],
        ["elbow", "Elbow"],
      ],
      common(chosen.filter(connector), (s) => s.route || "straight", prefs.route),
      (v) => set("route", v, connector),
    );
  }
  const closed = (s) => isShape(s) && !connector(s);
  if (closed({ kind }) || chosen.some(closed)) {
    const mode = (s) => (s.hatch ? "hatch" : s.fill ? "solid" : "none");
    styleChoices(
      "Fill",
      [
        ["none", "None", "rect"],
        ["solid", "Solid"],
        ["hatch", "Hatch"],
      ],
      common(chosen.filter(closed), mode, mode(prefs)),
      (v) => {
        prefs.hatch = v === "hatch";
        prefs.fill = v !== "none";
        if (first)
          modify((s) =>
            closed(s) ? { ...s, fill: prefs.fill ? s.fill || s.color : "", hatch: prefs.hatch } : s,
          );
      },
    );
  }
}
