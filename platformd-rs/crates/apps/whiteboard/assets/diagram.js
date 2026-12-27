"use strict";
// The stored points also serve as a fallback if a target is removed.
const canBind = (s) => ["rect", "ellipse", "diamond", "note", "text", "image", "sketch"].includes(s.kind);
const wireEnds = (s) => s.p.map(([x, y]) => ({ x: s.x + x * s.w, y: s.y + y * s.h }));
const worldEnds = (s) => wireEnds(s).map((p) => rotate(p, center(s), s.r || 0));
function setEnds(s, a, b) {
  const box = rect(a, b);
  const p = [a, b].map((q) => [clamp((q.x - box.x) / box.w, 0, 1), clamp((q.y - box.y) / box.h, 0, 1), 1]);
  return { ...s, ...box, p };
}
function anchorPoint(target, binding) {
  if (!binding.point) return center(target);
  const [x, y] = binding.point;
  return rotate({ x: target.x + x * target.w, y: target.y + y * target.h }, center(target), target.r || 0);
}
// Intersect the outgoing ray with the target in its own coordinate space.
function edgePoint(s, towards, gap = 0) {
  const o = center(s),
    q = rotate(towards, o, -s.r || 0);
  const dx = q.x - o.x,
    dy = q.y - o.y;
  const x = (Math.abs(dx) * 2) / s.w,
    y = (Math.abs(dy) * 2) / s.h;
  const t = s.kind === "ellipse" ? Math.hypot(x, y) : s.kind === "diamond" ? x + y : Math.max(x, y);
  if (!t) return o;
  const k = 1 / t + gap / Math.hypot(dx, dy);
  return rotate({ x: o.x + dx * k, y: o.y + dy * k }, o, s.r || 0);
}
function curveControl(a, b) {
  const k = Math.min(0.4, 176 / (dist(a, b) || 1));
  return { x: (a.x + b.x) / 2 + (b.y - a.y) * k, y: (a.y + b.y) / 2 - (b.x - a.x) * k };
}
// Derive the exit axis from the targets before clipping the endpoints.
// A symbol keeps this drawing hint out of board files and revision payloads.
const exitAxis = Symbol("exitAxis");
function resolveArrow(s, source, target) {
  if (!s.from && !s.to) return s;
  const [start, end] = worldEnds(s);
  const a = source ? anchorPoint(source, s.from) : start;
  const b = target ? anchorPoint(target, s.to) : end;
  let axis;
  if (s.route === "elbow" && (source || target)) {
    const room = (node, binding, dim) => (node && !binding.point ? bounds([node])[dim] / 2 : 0);
    const dx = Math.abs(b.x - a.x) - room(source, s.from, "w") - room(target, s.to, "w");
    const dy = Math.abs(b.y - a.y) - room(source, s.from, "h") - room(target, s.to, "h");
    axis = dx >= dy ? "x" : "y";
  }
  function terminate(node, bind, here, there) {
    if (!node || bind.point) return here;
    let aim = there;
    if (s.route === "curve") aim = curveControl(a, b);
    if (s.route === "elbow") {
      aim = axis === "x" ? { x: there.x, y: here.y } : { x: here.x, y: there.y };
    }
    return edgePoint(node, aim, (node.size && isShape(node) ? node.size / 2 : 0) + s.size / 2 + 3);
  }
  const left = terminate(source, s.from, a, b),
    right = terminate(target, s.to, b, a);
  const from = source ? s.from : undefined,
    to = target ? s.to : undefined;
  if (
    from === s.from &&
    to === s.to &&
    s[exitAxis] === axis &&
    dist(left, start) < 1e-6 &&
    dist(right, end) < 1e-6
  )
    return s;
  return setEnds({ ...s, from, to, [exitAxis]: axis }, left, right);
}
function reconnect(items) {
  if (!items.some((s) => s.from || s.to)) return items;
  const targets = new Map(items.filter(canBind).map((s) => [s.id, s]));
  return items.map((s) =>
    s.kind === "arrow" ? resolveArrow(s, targets.get(s.from?.id), targets.get(s.to?.id)) : s,
  );
}
function cloneItems(items, dx, dy) {
  const ids = new Map(items.map((s) => [s.id, uid()]));
  const copy = (b) => (b && ids.has(b.id) ? { ...b, id: ids.get(b.id) } : undefined);
  return items.map((s) => ({
    ...s,
    id: ids.get(s.id),
    x: s.x + dx,
    y: s.y + dy,
    from: copy(s.from),
    to: copy(s.to),
  }));
}
// Share the same centerline between drawing, hit testing, bounds and labels.
const wireCache = new WeakMap();
function wire(s) {
  if (wireCache.has(s)) return wireCache.get(s);
  const [a, b] = wireEnds(s),
    points = [a];
  if (s.route === "curve") {
    const c = curveControl(a, b);
    for (let i = 1; i < 32; i++) {
      const t = i / 32,
        u = 1 - t;
      points.push({
        x: u * u * a.x + 2 * u * t * c.x + t * t * b.x,
        y: u * u * a.y + 2 * u * t * c.y + t * t * b.y,
      });
    }
  } else if (s.route === "elbow" && a.x !== b.x && a.y !== b.y) {
    const axis =
      ((s.from || s.to) && s[exitAxis]) || (Math.abs(a.x - b.x) >= Math.abs(a.y - b.y) ? "x" : "y");
    const mid = (a[axis] + b[axis]) / 2;
    points.push({ ...a, [axis]: mid }, { ...b, [axis]: mid });
  }
  points.push(b);
  wireCache.set(s, points);
  return points;
}
function labelSpan(s) {
  const pts = wire(s);
  if (s.route === "curve") {
    const m = pts[16],
      a = pts[0],
      b = pts.at(-1);
    return [a, b].map((q) => ({
      x: m.x + (q.x - (a.x + b.x) / 2) * 0.84,
      y: m.y + (q.y - (a.y + b.y) / 2) * 0.84,
    }));
  }
  if (pts.length === 4) {
    const [a, b, c, d] = pts;
    // A centered caption stays readable even when the middle leg turns vertical.
    if (
      b.x === c.x &&
      (s.textAlign || "center") === "center" &&
      (s.verticalAlign || "middle") === "middle" &&
      dist(b, c) > 42
    ) {
      const y = (b.y + c.y) / 2,
        half = Math.max(24, dist(a, b) - 4);
      return [
        { x: b.x - half, y },
        { x: b.x + half, y },
      ];
    }
    if (dist(b, c) >= dist(a, b) * (b.y === c.y ? 0.75 : 2.2)) return [b, c];
    return s.textAlign === "right" ? [c, d] : [a, b];
  }
  return pts;
}
function validDiagram(s) {
  if (s.rough !== undefined && (typeof s.rough !== "boolean" || (s.rough && !isShape(s)))) return false;
  if (s.hatch !== undefined && (typeof s.hatch !== "boolean" || (s.hatch && (!isShape(s) || connector(s)))))
    return false;
  if (s.route !== undefined && (!connector(s) || !["straight", "curve", "elbow"].includes(s.route)))
    return false;
  if (s.from && s.to && s.from.id === s.to.id) return false;
  return [s.from, s.to].every(
    (b) =>
      b === undefined ||
      (s.kind === "arrow" &&
        b &&
        typeof b.id === "string" &&
        /^[\w-]{1,100}$/.test(b.id) &&
        b.id !== s.id &&
        (b.point === undefined ||
          (Array.isArray(b.point) &&
            b.point.length === 2 &&
            b.point.every((n) => Number.isFinite(n) && n >= 0 && n <= 1)))),
  );
}

// Local, repeatable imperfections. No frame-time randomness or zoom-dependent geometry.
function pencilRandom(id) {
  let n = 71;
  for (const ch of id) n = Math.imul(n ^ ch.charCodeAt(0), 16777619);
  return () => {
    n ^= n << 13;
    n ^= n >>> 17;
    n ^= n << 5;
    return n / 2147483648;
  };
}
function contour(s) {
  const w = s.w,
    h = s.h;
  if (s.kind === "ellipse")
    return Array.from({ length: 48 }, (_, i) => {
      const a = (i * Math.PI) / 24;
      return { x: (w * (1 + Math.cos(a))) / 2, y: (h * (1 + Math.sin(a))) / 2 };
    });
  return (
    s.kind === "diamond"
      ? [
          [0.5, 0],
          [1, 0.5],
          [0.5, 1],
          [0, 0.5],
        ]
      : [
          [0, 0],
          [1, 0],
          [1, 1],
          [0, 1],
        ]
  ).map(([x, y]) => ({ x: x * w, y: y * h }));
}
function trace(c, points, close, random, amount, smooth = false) {
  if (!amount) {
    c.beginPath();
    for (const p of points) c.lineTo(p.x, p.y);
    if (close) c.closePath();
    return;
  }
  // Vary the offset slowly around an ellipse or along an arc.
  const stride = smooth ? 5 : 1;
  const offsets = Array.from({ length: Math.ceil(points.length / stride) + 1 }, () => ({
    x: random() * amount,
    y: random() * amount,
  }));
  const pts = points.map((p, i) => {
    const j = Math.floor(i / stride),
      t = (i % stride) / stride;
    const a = offsets[j],
      b = offsets[j + 1];
    return { x: p.x + a.x * (1 - t) + b.x * t, y: p.y + a.y * (1 - t) + b.y * t };
  });
  if (close) pts.push(pts[0]);
  c.beginPath();
  c.moveTo(pts[0].x, pts[0].y);
  for (let i = 1; i < pts.length; i++) {
    const a = pts[i - 1],
      b = pts[i];
    if (smooth && i < pts.length - 1)
      c.quadraticCurveTo(b.x, b.y, (b.x + pts[i + 1].x) / 2, (b.y + pts[i + 1].y) / 2);
    else {
      const k = Math.min(0.035, (amount * 2) / (dist(a, b) || 1)) * random();
      c.quadraticCurveTo((a.x + b.x) / 2 + (b.y - a.y) * k, (a.y + b.y) / 2 - (b.x - a.x) * k, b.x, b.y);
    }
  }
  if (close) c.closePath();
}
function outline(c, s, points, close, random) {
  const amount = s.rough ? Math.min(2.5, 1 + s.size * 0.2, Math.max(s.w, s.h) / 14) : 0;
  c.save();
  for (let i = 0; i < (s.rough ? 2 : 1); i++) {
    if (s.rough) {
      c.globalAlpha = i ? 0.67 : 0.95;
      c.lineWidth = s.size * (i ? 0.34 : 0.72);
    }
    trace(c, points, close, random, amount * (i ? 1.45 : 0.82), points.length > 12);
    c.stroke();
  }
  c.restore();
}
function paintWire(c, s) {
  const pts = wire(s).map((p) => ({ x: p.x - s.x, y: p.y - s.y }));
  const rand = pencilRandom(s.id);
  outline(c, s, pts, false, rand);
  if (s.kind !== "arrow") return;
  const a = pts.at(-2),
    b = pts.at(-1);
  const angle = Math.atan2(b.y - a.y, b.x - a.x);
  const len = arrowHead(dist(s.route === "curve" ? pts[0] : a, b), s.size);
  const tip = (off) => ({ x: b.x - len * Math.cos(angle + off), y: b.y - len * Math.sin(angle + off) });
  outline(c, s, [tip(-0.54), b, tip(0.54)], false, rand);
}
const figureCache = new WeakMap();
function figurePaths(s) {
  if (figureCache.has(s)) return figureCache.get(s);
  const { w, h, kind } = s;
  const path = new Path2D();
  if (kind === "rect") path.roundRect(0, 0, w, h, Math.min(10, w * 0.1, h * 0.1));
  if (kind === "ellipse") path.ellipse(w / 2, h / 2, w / 2, h / 2, 0, 0, Math.PI * 2);
  if (kind === "diamond") {
    path.moveTo(w / 2, 0);
    path.lineTo(w, h / 2);
    path.lineTo(w / 2, h);
    path.lineTo(0, h / 2);
    path.closePath();
  }
  const hatch = new Path2D();
  if (s.hatch) {
    const rand = pencilRandom("hatch" + s.id);
    const step = Math.max(10, (w + h) / 550);
    for (let x = -h; x < w; x += step) {
      hatch.moveTo(x + rand() * 2, h);
      hatch.quadraticCurveTo(x + h / 2 + rand() * 3, h / 2 + rand() * 3, x + h + rand() * 2, 0);
    }
  }
  const paths = { path, hatch, points: s.rough ? contour(s) : null };
  figureCache.set(s, paths);
  return paths;
}
function paintFigure(c, s) {
  const { path, hatch, points } = figurePaths(s);
  if (s.hatch) {
    c.save();
    c.clip(path);
    c.fillStyle = paper;
    c.fill(path);
    c.globalAlpha = 0.13;
    c.fillStyle = s.fill || s.color;
    c.fill(path);
    c.globalAlpha = 0.32;
    c.lineWidth = clamp(s.size * 0.45, 1, 3);
    c.stroke(hatch);
    c.restore();
  } else if (s.fill) c.fill(path);
  if (s.rough) outline(c, s, points, true, pencilRandom(s.id));
  else c.stroke(path);
}
