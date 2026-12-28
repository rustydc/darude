"use strict";

// Work in screen distances so that the same hand motion feels the same at
// every zoom. Only the finished world coordinates and widths go on the wire.
class InkStroke {
  constructor(kind, size, zoom, smoothing, pen) {
    this.kind = kind;
    this.zoom = zoom;
    this.pen = pen;
    this.radius = 42 * (smoothing / 100) ** 0.9;
    this.guide = [];
    this.guided = 0;
    this.path = [];
    this.measured = 0;
    this.taper = !pen && kind === "ink" ? clamp(size * zoom * 1.5, 5, 12) : 0;
    this.raw = [];
    this.points = [];
    this.stable = 0;
    this.speed = 0;
  }

  add(x, y, pressure, time, up = false) {
    const prev = this.raw.at(-1);
    const distance = prev ? Math.hypot(x - prev.x, y - prev.y) * this.zoom : 0;
    if (prev && (distance === 0 || (!up && distance < 0.5))) return;
    const remaining = 100000 - this.raw.length;
    if (!remaining) return;
    const length = (prev?.length ?? 0) + distance;

    let force = 1;
    if (this.kind !== "marker") {
      if (this.pen) {
        // A pointerup normally reports zero even when the last contact was firm.
        force = clamp(pressure || prev?.force || 0.45, 0, 1);
      } else if (prev) {
        const dt = time > this.time ? time - this.time : 8;
        const velocity = Math.min(4, distance / dt);
        this.speed += (velocity - this.speed) * (1 - Math.exp(-dt / 24));
        const thinning = this.kind === "calligraphy" ? 0.16 : 0.52;
        force -= (thinning * this.speed) / (this.speed + 0.65);
      }
    }
    this.time = time;

    // Fill sparse pointer events so a long flick still has a short, soft end.
    const steps = Math.min(20, remaining, Math.ceil(distance / 3));
    for (let i = 1; i < steps; i++) {
      const t = i / steps;
      this.raw.push({
        x: prev.x + (x - prev.x) * t,
        y: prev.y + (y - prev.y) * t,
        force: prev.force + (force - prev.force) * t,
        length: prev.length + distance * t,
      });
    }
    this.raw.push({ x, y, force, length });
  }

  // Smooth once over a short span before measuring arc length. Otherwise a
  // little jitter can double the apparent distance and defeat the stabilizer.
  flush() {
    if (!this.raw.length) return this.points;
    const end = this.raw.at(-1).length;
    const span = Math.min(9, this.radius * 0.5);
    for (let i = this.guided; i < this.raw.length; i++) {
      const q = smoothAt(this.raw, i, span);
      const prev = this.guide[i - 1];
      // Bound the number of neighbors even when the pen hovers over one spot.
      q.length = prev ? prev.length + Math.max(0.25, this.zoom * Math.hypot(q.x - prev.x, q.y - prev.y)) : 0;
      this.guide[i] = q;
      if (end - this.raw[i].length >= span) this.guided = i + 1;
    }

    // Give a tight bend more space along the path. Integrating the stretch
    // between samples lets a fixed smoothing window enter and leave a bend
    // gradually. Changing the window at each point can put a kink in a loop.
    // Pressure still follows the physical distance along the guide.
    const total = this.guide.at(-1).length;
    const fixed = this.guide[this.guided - 1]?.length ?? 0;
    for (let i = this.measured; i < this.guide.length; i++) {
      const q = this.guide[i];
      const { force, straight = 1 } = smoothAt(this.guide, i, this.radius, this.zoom);
      const t = clamp((straight - 0.8) / 0.14, 0, 1);
      const stretch = 1 / (0.28 + 0.72 * t * t * (3 - 2 * t));
      const prev = this.path[i - 1];
      const step = prev ? q.length - this.guide[i - 1].length : 0;
      const length = prev ? prev.length + (step * (stretch + prev.stretch)) / 2 : 0;
      this.path[i] = { x: q.x, y: q.y, force, stretch, length };
      if (fixed - q.length >= this.radius) this.measured = i + 1;
    }

    // Freeze a point on the live canvas only when all the samples used
    // for its position, pressure and taper have settled.
    const settled = this.path[this.measured - 1]?.length ?? 0;
    const ramp = this.taper ? Math.min(1, total / (2 * this.taper)) : 0;
    for (let i = this.stable; i < this.guide.length; i++) {
      const at = this.guide[i].length;
      const { x, y } = smoothAt(this.path, i, this.radius);
      const edge = Math.min(at, total - at);
      const taper = ramp ? 0.44 * ramp * Math.max(0, 1 - edge / this.taper) ** 2 : 0;
      this.points[i] = [x, y, this.path[i].force * (1 - taper)];
      if (settled - this.path[i].length >= this.radius && fixed - at >= 2 * this.taper) this.stable = i + 1;
    }
    return this.points;
  }
}

// Average over travel, not event count. Mirror both ends of the stroke so
// the curve reaches the pointer without losing smoothing just before lift.
function smoothAt(points, i, span, zoom) {
  const a = points[0],
    b = points.at(-1),
    p = points[i];
  const radius = Math.min(span, b.length);
  if (!radius) return { ...p };
  let x = 0,
    y = 0,
    force = 0,
    weight = 0,
    tx = 0,
    ty = 0;
  function accumulate(q, t, width, mirror) {
    const base = 1 - (t / radius) ** 2;
    const w = width * (base * base) * (base * base);
    x += w * (mirror ? 2 * mirror.x - q.x : q.x);
    y += w * (mirror ? 2 * mirror.y - q.y : q.y);
    force += w * q.force;
    weight += w;
    return w;
  }
  let first = i;
  while (first && p.length - points[first - 1].length < radius) first--;
  for (let j = first; j < points.length; j++) {
    const q = points[j];
    if (q.length - p.length >= radius) break;
    const prev = points[j - 1] || a,
      next = points[j + 1] || b;
    const width = next.length - prev.length;
    let w = accumulate(q, q.length - p.length, width);
    const start = q.length + p.length,
      end = 2 * b.length - start;
    if (start < radius) w += accumulate(q, start, width, a);
    if (end < radius) w += accumulate(q, end, width, b);
    if (zoom) {
      tx += ((next.x - prev.x) * w) / width;
      ty += ((next.y - prev.y) * w) / width;
    }
  }
  if (!weight) return { ...p };
  if (zoom) {
    // The average unit tangent has length one along a straight line and
    // gets shorter as the neighbors turn away from each other.
    return { straight: (zoom * Math.hypot(tx, ty)) / weight, force: clamp(force / weight, 0, 1) };
  }
  return {
    x: i === 0 || p === b ? p.x : x / weight,
    y: i === 0 || p === b ? p.y : y / weight,
    force: clamp(force / weight, 0, 1),
  };
}
