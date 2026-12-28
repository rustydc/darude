"use strict";
const paper = "#fafaf8";
const images = new Map();
const clamp = (x, min, max) => Math.min(max, Math.max(min, x));
const center = (s) => ({ x: s.x + s.w / 2, y: s.y + s.h / 2 });
function rotate(p, o, r) {
  const x = p.x - o.x,
    y = p.y - o.y,
    cos = Math.cos(r),
    sin = Math.sin(r);
  return { x: o.x + x * cos - y * sin, y: o.y + x * sin + y * cos };
}
const corners = (s) =>
  [
    [0, 0],
    [1, 0],
    [1, 1],
    [0, 1],
  ].map(([x, y]) => rotate({ x: s.x + x * s.w, y: s.y + y * s.h }, center(s), s.r || 0));
function extent(points) {
  let x = Infinity,
    y = Infinity,
    a = -Infinity,
    b = -Infinity;
  for (const p of points) {
    x = Math.min(x, p.x);
    y = Math.min(y, p.y);
    a = Math.max(a, p.x);
    b = Math.max(b, p.y);
  }
  return { x, y, w: Math.max(0.1, a - x), h: Math.max(0.1, b - y), r: 0 };
}
const shapeKinds = ["rect", "ellipse", "diamond", "line", "arrow"];
const isShape = (s) => shapeKinds.includes(s.kind);
const connector = (s) => s.kind === "line" || s.kind === "arrow";
const arrowHead = (length, size) => Math.min(length * 0.42, 12 + size * 2.4);
const bounds = (items) =>
  extent(
    items.flatMap((s) => {
      const points = corners(s);
      if (connector(s) && s.route === "curve")
        points.push(...wire(s).map((p) => rotate(p, center(s), s.r || 0)));
      if (connector(s) && s.text) {
        points.push(...corners(shapeLabel(s)).map((p) => rotate(p, center(s), s.r || 0)));
      }
      return points;
    }),
  );
const dist = (a, b) => Math.hypot(a.x - b.x, a.y - b.y);
const rect = (p, o) => extent([p, o]);
function contains(b, p, pad = 0) {
  return p.x >= b.x - pad && p.y >= b.y - pad && p.x <= b.x + b.w + pad && p.y <= b.y + b.h + pad;
}
function onSegment(p, a, b, r) {
  const dx = b.x - a.x,
    dy = b.y - a.y;
  const t = clamp(((p.x - a.x) * dx + (p.y - a.y) * dy) / (dx * dx + dy * dy || 1), 0, 1);
  return Math.hypot(p.x - a.x - t * dx, p.y - a.y - t * dy) <= r;
}
function hit(s, pos, tol) {
  const p = rotate(pos, center(s), -s.r || 0);
  if (connector(s) && s.text) {
    const label = shapeLabel(s);
    if (contains(label, rotate(p, center(label), -label.r), tol + 3)) return true;
  }
  const radius = tol + s.size / 2;
  if (connector(s)) return wire(s).some((q, i, pts) => i > 0 && onSegment(p, pts[i - 1], q, radius));
  if (!contains(s, p, s.p?.length ? radius : tol)) return false;
  if (s.p?.length) {
    const { path, fill, width } = savedInkPath(s),
      x = p.x - s.x,
      y = p.y - s.y;
    if (fill && hitContext.isPointInPath(path, x, y)) return true;
    if (width + 2 * tol <= 0) return false;
    hitContext.lineWidth = width + 2 * tol;
    return hitContext.isPointInStroke(path, x, y);
  }
  const dx = Math.abs(p.x - center(s).x) / (s.w / 2 + tol),
    dy = Math.abs(p.y - center(s).y) / (s.h / 2 + tol);
  return s.kind === "ellipse" ? dx * dx + dy * dy <= 1 : s.kind === "diamond" ? dx + dy <= 1 : true;
}
// Comparable apparent sizes at board zoom. The handwritten faces have
// shorter lowercase letters and need extra room above and below the line.
// Not "cursive" as a fallback: on Apple devices it is a formal script.
const lettering = {
  hand: { name: "Caveat", family: "Caveat, system-ui, sans-serif", size: 29, line: 33, weight: 700, noteWeight: 600 },
  print: { name: "Patrick Hand", family: '"Patrick Hand", system-ui, sans-serif', size: 26, line: 32, weight: 400 },
  sans: {
    name: "Inter",
    family: "Inter, system-ui, sans-serif",
    size: 22,
    line: 27,
    weight: 520,
    labelWeight: 550,
  },
};
// Files predating the picker used Inter for labels and Caveat elsewhere.
const fontId = (s) => (Object.hasOwn(lettering, s.font) ? s.font : isShape(s) ? "sans" : "hand");
function fontFor(s, size = s.size) {
  const face = lettering[fontId(s)];
  const weight = s.kind === "note" ? face.noteWeight : isShape(s) ? face.labelWeight : face.weight;
  return (weight ?? face.weight) + " " + size + "px " + face.family;
}
// Labels share their parent’s transform, but their lettering is independent
// of the stroke weight. Measure once per immutable item, including for export.
const connectorHeight = (s) => lettering[fontId(s)].line * 3;
const labelMeasure = document.createElement("canvas").getContext("2d");
let labelCache = new WeakMap();

function labelColor(fill) {
  if (!fill) return "#232634";
  const [r, g, b] = [1, 3, 5].map((i) => {
    const v = parseInt(fill.slice(i, i + 2), 16) / 255;
    return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
  });
  const luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
  return luminance < 0.18 ? "#ffffff" : luminance < 0.28 ? "#11121a" : "#232634";
}
function fitLabel(s, width, height) {
  const { size, line: lineHeight } = lettering[fontId(s)];
  const font = fontFor(s, size);
  const c = labelMeasure;
  c.font = font;
  const space = c.measureText(" ").width;
  const rows = s.text.split("\n").map((row) =>
    row
      .trim()
      .split(/\s+/)
      .map((word) => ({ word, w: c.measureText(word).width })),
  );
  function wrap(scale) {
    const lines = [];
    let longest = 0;
    for (const row of rows) {
      let line = "",
        length = 0;
      for (const { word, w } of row) {
        if (line && (length + space + w) * scale > width) {
          lines.push(line);
          line = "";
          length = 0;
        }
        if (line) {
          line += " ";
          length += space;
        }
        line += word;
        length += w;
        longest = Math.max(longest, length);
      }
      lines.push(line);
    }
    return { font, lineHeight, lines, w: longest * scale, h: lines.length * lineHeight * scale, scale };
  }
  let result = wrap(1);
  if (result.w <= width && result.h <= height) return result;
  // Find the largest fitting type size. Wrapping changes as the box shrinks.
  let lo = Math.min(width / (result.w || 1), height / result.h),
    hi = 1;
  result = wrap(lo);
  for (let i = 0; i < 8; i++) {
    const test = wrap((lo + hi) / 2);
    if (test.w <= width && test.h <= height) {
      lo = test.scale;
      result = test;
    } else hi = test.scale;
  }
  return result;
}
function shapeLabel(s) {
  if (labelCache.has(s)) return labelCache.get(s);
  const horizontal = s.textAlign || "center",
    vertical = s.verticalAlign || "middle";
  const h = { left: -1, center: 0, right: 1 }[horizontal];
  const v = { top: -1, middle: 0, bottom: 1 }[vertical];
  let origin = center(s),
    r = 0,
    width,
    height;
  if (connector(s)) {
    let [a, b] = labelSpan(s);
    const hasHead = b === wire(s).at(-1);
    const reversed = a.x > b.x || (a.x === b.x && a.y > b.y);
    if (reversed) [a, b] = [b, a];
    r = Math.atan2(b.y - a.y, b.x - a.x);
    const len = dist(a, b);
    const head = s.kind === "arrow" && hasHead ? arrowHead(len, s.size) : 0;
    const offset = (head * (reversed ? 1 : -1)) / 2;
    origin = { x: (a.x + b.x) / 2 + Math.cos(r) * offset, y: (a.y + b.y) / 2 + Math.sin(r) * offset };
    width = Math.max(24, len - head - 20);
    height = connectorHeight(s);
  } else {
    // A centered rectangle inscribed in the shape keeps corner-aligned
    // text inside the sloped edges of diamonds and the curves of ellipses.
    const k = s.kind === "ellipse" ? Math.SQRT1_2 : s.kind === "diamond" ? 0.5 : 1;
    const pad = Math.min(Math.min(s.w, s.h) * k * 0.16, s.size / 2 + (s.kind === "rect" ? 12 : 4));
    width = s.w * k - pad * 2;
    height = s.h * k - pad * 2;
  }
  const box = fitLabel(s, width, height);
  const dx = (h * (width - box.w)) / 2;
  const dy = v * (connector(s) ? box.h / 2 + s.size / 2 + 6 : (height - box.h) / 2);
  const pos = rotate({ x: origin.x + dx, y: origin.y + dy }, origin, r);
  const result = { ...box, x: pos.x - box.w / 2, y: pos.y - box.h / 2, r, direction: h, horizontal };
  labelCache.set(s, result);
  return result;
}
function paintLabel(c, s) {
  const label = shapeLabel(s);
  const { x, y } = center(label);
  c.translate(x - s.x, y - s.y);
  c.rotate(label.r);
  if (connector(s) && (s.verticalAlign || "middle") === "middle") {
    c.fillStyle = paper;
    c.beginPath();
    c.roundRect(-label.w / 2 - 5, -label.h / 2 - 1, label.w + 10, label.h + 2, 5);
    c.fill();
  }
  c.scale(label.scale, label.scale);
  c.font = label.font;
  c.fillStyle = labelColor(connector(s) || s.hatch ? paper : s.fill);
  c.textBaseline = "middle";
  c.textAlign = label.horizontal;
  const width = label.w / label.scale;
  label.lines.forEach((line, i) => {
    const left = (label.direction * width) / 2,
      baseline = (i - (label.lines.length - 1) / 2) * label.lineHeight + 1;
    if (s.hatch) {
      c.strokeStyle = paper;
      c.lineWidth = 3;
      c.strokeText(line, left, baseline, width);
    }
    c.fillText(line, left, baseline, width);
  });
}
function layout(c, s) {
  const note = s.kind === "note",
    pad = note ? s.w * 0.089 : 0;
  const maxWidth = Math.max(1, s.w - 2 * pad);
  let size = s.size,
    lines;
  for (let i = 0; i < 16; i++) {
    c.font = fontFor(s, size);
    lines = [];
    for (const row of s.text.split("\n")) {
      let line = "";
      for (const word of row.split(" ")) {
        const next = line ? line + " " + word : word;
        if (line && c.measureText(next).width > maxWidth) {
          lines.push(line);
          line = word;
        } else line = next;
      }
      lines.push(line);
    }
    if (lines.length * size * 1.13 <= s.h - (note ? pad : 0)) break;
    size *= 0.9;
  }
  const lh = size * 1.13;
  c.textBaseline = "middle";
  c.fillStyle = s.color;
  let y = (s.h - (lines.length - 1) * lh) / 2;
  for (const line of lines) {
    const check = line.startsWith("☐");
    if (check) {
      c.strokeStyle = s.color;
      c.lineWidth = Math.max(1, size * 0.061);
      c.beginPath();
      c.roundRect(pad + 1, y - size * 0.22, size * 0.44, size * 0.44, 1.5);
      c.stroke();
    }
    const str = check ? line.substring(1).trimStart() : line;
    const inset = check ? size * 0.71 : 0;
    c.fillText(str, pad + inset, y + (s.font === "sans" ? 1 : 0), Math.max(1, maxWidth - inset));
    y += lh;
  }
}
const inkMid = (a, b) => [(a[0] + b[0]) / 2, (a[1] + b[1]) / 2, (a[2] + b[2]) / 2];
const penWidth = (size, pressure) => size * (0.17 + pressure * 0.83);

// Sweep a changing radius along the stroke. The common tangents between
// successive disks give a continuous edge even across large pressure changes.
// All pieces wind the same way so loops and reversals survive a single fill.
// Fill closes each piece implicitly. Calling closePath for every sample
// makes Chromium walk the entire path repeatedly on long strokes.
function penPath(points, size, start, preview) {
  const path = new Path2D();
  const radius = (p) => penWidth(size, p[2]) / 2;
  const dot = (p, r) => {
    path.moveTo(p[0] + r, p[1]);
    path.arc(p[0], p[1], r, 0, 2 * Math.PI);
  };
  // Follow the same midpoint quadratics as a constant-width pen. Subdivide
  // only where the chord would visibly flatten the curve or the pressure.
  function sweep(a, control, b, depth = 0) {
    const r = radius(a),
      s = radius(b);
    const dx = b[0] - a[0],
      dy = b[1] - a[1];
    const cx = control[0] - a[0],
      cy = control[1] - a[1];
    const t = clamp((cx * dx + cy * dy) / (dx * dx + dy * dy || 1), 0, 1);
    const error = Math.hypot(cx - t * dx, cy - t * dy) + Math.abs(radius(control) - (r + t * (s - r)));
    if (error > size * 0.012 && depth < 4) {
      const left = inkMid(a, control),
        right = inkMid(control, b),
        mid = inkMid(left, right);
      sweep(a, left, mid, depth + 1);
      sweep(mid, right, b, depth + 1);
      return;
    }
    const d = Math.hypot(dx, dy);
    if (d <= Math.abs(r - s)) {
      dot(r > s ? a : b, Math.max(r, s));
      return;
    }
    const angle = Math.atan2(dy, dx),
      offset = Math.acos((r - s) / d);
    const left = angle - offset,
      right = angle + offset;
    path.moveTo(a[0] + r * Math.cos(left), a[1] + r * Math.sin(left));
    path.arc(b[0], b[1], s, left, right);
    path.arc(a[0], a[1], r, right, left + 2 * Math.PI);
  }
  let from = start ? inkMid(points[start - 1], points[start]) : points[start];
  for (let i = start; i < points.length - (preview ? 1 : 0); i++) {
    const to = i + 1 < points.length ? inkMid(points[i], points[i + 1]) : points[i];
    sweep(from, points[i], to);
    from = to;
  }
  return path;
}

function roundPath(p, start, preview) {
  const path = new Path2D();
  if (start) path.moveTo((p[start - 1][0] + p[start][0]) / 2, (p[start - 1][1] + p[start][1]) / 2);
  else path.moveTo(p[0][0], p[0][1]);
  for (let i = start + 1; i < p.length; i++) {
    const a = p[i - 1],
      b = p[i];
    path.quadraticCurveTo(a[0], a[1], (a[0] + b[0]) / 2, (a[1] + b[1]) / 2);
  }
  if (!preview) path.lineTo(p.at(-1)[0], p.at(-1)[1]);
  return path;
}
// A broad nib sweeps a ribbon. Each side follows a smoothed quadratic rail,
// offset along the fixed nib axis by the pressure at that sample. Strokes
// parallel to the nib still leave a fine line from its physical thickness.
const hairline = (size) => size * 0.095;
const inkPaths = new WeakMap();
const hitContext = document.createElement("canvas").getContext("2d");
hitContext.lineJoin = hitContext.lineCap = "round";
function nibPath(points, size, angle, start = 0, preview = false) {
  const rad = (-angle * Math.PI) / 180;
  const dx = Math.cos(rad),
    dy = Math.sin(rad);
  const path = new Path2D();
  const sampleAt = (i) => {
    const [x, y, p] = points[i];
    return [x, y, ((size - hairline(size)) * (0.18 + 0.82 * p)) / 2];
  };
  let a = sampleAt(start);
  let from = start ? inkMid(sampleAt(start - 1), a) : a;
  if (points.length === 1) {
    path.moveTo(a[0] - a[2] * dx, a[1] - a[2] * dy);
    path.lineTo(a[0] + a[2] * dx, a[1] + a[2] * dy);
  }
  const end = points.length - (preview ? 1 : 0);
  for (let i = start; i < end; i++) {
    const b = i + 1 < points.length ? sampleAt(i + 1) : a;
    const to = inkMid(a, b);
    // Consistent winding keeps loops and reversals filled where they overlap.
    const sign = (to[0] - from[0]) * dy - (to[1] - from[1]) * dx < 0 ? -1 : 1;
    const x = dx * sign,
      y = dy * sign;
    path.moveTo(from[0] + from[2] * x, from[1] + from[2] * y);
    path.quadraticCurveTo(a[0] + a[2] * x, a[1] + a[2] * y, to[0] + to[2] * x, to[1] + to[2] * y);
    path.lineTo(to[0] - to[2] * x, to[1] - to[2] * y);
    path.quadraticCurveTo(a[0] - a[2] * x, a[1] - a[2] * y, from[0] - from[2] * x, from[1] - from[2] * y);
    if (i === 0) path.lineTo(from[0] + from[2] * x, from[1] + from[2] * y);
    from = to;
    a = b;
  }
  return path;
}
function inkPath(s, points, start = 0, preview = false) {
  if (s.kind === "calligraphy")
    return { path: nibPath(points, s.size, s.angle, start, preview), fill: true, width: hairline(s.size) };
  const marker = s.kind === "marker";
  const pressure = points[0][2];
  if (marker || points.every((p) => Math.abs(p[2] - pressure) < 1e-6)) {
    const width = marker ? s.size : penWidth(s.size, pressure);
    // A zero-length canvas stroke can disappear even with round caps.
    if (points.length === 1) {
      const path = new Path2D();
      path.arc(points[0][0], points[0][1], width / 2, 0, 2 * Math.PI);
      return { path, fill: true, width: 0 };
    }
    return { path: roundPath(points, start, preview), fill: false, width };
  }
  return { path: penPath(points, s.size, start, preview), fill: true, width: 0 };
}
function savedInkPath(s) {
  if (!inkPaths.has(s)) {
    const points = s.p.map(([x, y, f]) => [x * s.w, y * s.h, f]);
    inkPaths.set(s, inkPath(s, points));
  }
  return inkPaths.get(s);
}
function paintInk(c, s, { path, fill, width }) {
  c.lineJoin = c.lineCap = "round";
  c.fillStyle = c.strokeStyle = s.color;
  if (fill) c.fill(path);
  if (width) {
    c.lineWidth = width;
    c.stroke(path);
  }
}
function getImage(src) {
  let img = images.get(src);
  if (!img) {
    img = new Image();
    img.onload = redraw;
    img.src = src;
    images.set(src, img);
  }
  return img;
}
function paint(c, s, z = 1) {
  c.save();
  const { w, h, size, kind } = s;
  c.translate(s.x + w / 2, s.y + h / 2);
  c.rotate(s.r || 0);
  c.translate(-w / 2, -h / 2);
  c.lineJoin = c.lineCap = "round";
  c.strokeStyle = s.color;
  c.lineWidth = size;
  c.fillStyle = s.fill || s.color;
  switch (kind) {
    case "calligraphy":
    case "ink":
    case "marker":
      if (kind === "marker") c.globalAlpha = 0.36;
      paintInk(c, s, savedInkPath(s));
      break;
    case "arrow":
    case "line": {
      paintWire(c, s);
      if (s.text) paintLabel(c, s);
      break;
    }
    case "text":
      layout(c, s);
      break;
    case "note": {
      c.shadowColor = "rgba(48,36,15,.15)";
      c.shadowOffsetY = z * 5;
      c.shadowBlur = z * 10;
      const gradient = c.createLinearGradient(0, 0, 0, h);
      gradient.addColorStop(0, s.fill);
      gradient.addColorStop(1, s.fill + "de");
      c.fillStyle = gradient;
      c.beginPath();
      c.roundRect(0, 0, w, h, 3);
      c.fill();
      c.shadowColor = "transparent";
      layout(c, s);
      break;
    }
    case "sketch":
      stamp(c, s.art, w, h, s.color);
      break;
    case "image": {
      const img = getImage(s.src);
      if (img.naturalWidth) c.drawImage(img, 0, 0, w, h);
      break;
    }
    default:
      paintFigure(c, s);
      if (s.text) paintLabel(c, s);
  }
  c.restore();
}
