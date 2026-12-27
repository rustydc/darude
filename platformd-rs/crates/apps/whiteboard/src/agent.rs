//! Capability edits are staged privately. No browser can mint an agent action.
//! Only a successful, revision-checked publish gets an undo record.
use super::{whiteboard_v1_capnp::whiteboard_v1 as wb, *};
use anyhow::{bail, ensure};
use std::collections::HashMap;
use tokio::sync::watch;

#[derive(Serialize)]
pub(super) struct Undo {
    pub tab: String,
    pub revision: u64,
    created: bool,
    count: usize,
    #[serde(skip)]
    pub previous: Option<Tab>,
}

impl Undo {
    pub fn note(tab: Tab, revision: u64) -> Self {
        Self { tab: tab.id.clone(), revision, created: false, count: 1, previous: Some(tab) }
    }
}

pub(super) struct Preview {
    pub tab: String,
    pub created: bool,
    pub json: String,
}

pub(super) type Previews = watch::Sender<Option<Rc<Preview>>>;
pub(super) type Feed = watch::Receiver<Option<Rc<Preview>>>;

struct Lease(Previews);

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.send_replace(None);
    }
}

pub(super) struct Plan {
    base: u64,
    tab: Tab,
    created: bool,
    positions: HashMap<String, usize>,
    changed: Vec<String>,
}

fn text(value: capnp::Result<capnp::text::Reader<'_>>) -> Result<String> {
    Ok(value?.to_str()?.to_owned())
}

impl Plan {
    pub fn read(doc: &Document, p: wb::compose_params::Reader<'_>) -> Result<Self> {
        let base = p.get_revision();
        ensure!(base == doc.book.rev, "Board changed. Snapshot again before composing.");
        let id = text(p.get_tab_id())?;
        let title = text(p.get_new_tab())?;
        let created = !title.is_empty();
        let tab = if created {
            ensure!(id.is_empty(), "Specify newTab or tabId, not both");
            ensure!(doc.book.tabs.len() < MAX_TABS, "Tab limit reached");
            ensure!(
                !title.trim().is_empty()
                    && title.chars().count() <= 120
                    && !title.chars().any(char::is_control),
                "Invalid tab name"
            );
            let id = uuid::Uuid::new_v4().to_string();
            Tab { id, title, items: Vec::new(), updated: base }
        } else {
            let index = doc.book.index(&id).context("Unknown tab")?;
            doc.book.tabs[index].clone()
        };
        let positions = tab.items.iter().enumerate().map(|(i, s)| (s.id.clone(), i)).collect();
        let mut plan = Self { base, tab, created, positions, changed: Vec::new() };
        let ops = p.get_operations()?;
        ensure!((1..=128).contains(&ops.len()), "Use 1–128 operations");
        for (i, op) in ops.iter().enumerate() {
            plan.apply(op).with_context(|| format!("Operation {}", i + 1))?;
        }
        plan.reconnect()?;
        ensure!(plan.tab.items.iter().all(Item::valid), "Invalid drawing geometry or style");
        Ok(plan)
    }

    fn index(&self, id: &str) -> Result<usize> {
        self.positions.get(id).copied().context("Unknown object ID")
    }

    fn changed(&mut self, index: usize) {
        let id = &self.tab.items[index].id;
        if !self.changed.contains(id) {
            self.changed.push(id.clone());
        }
    }

    fn apply(&mut self, op: wb::operation::Reader<'_>) -> Result<()> {
        let id = text(op.get_id())?;
        let action = text(op.get_op())?;
        let index = match action.as_str() {
            "create" | "" => {
                ensure!(self.tab.items.len() < 6000, "Tab is full");
                ensure!(valid_id(&id) && !self.positions.contains_key(&id), "Invalid or reused ID");
                let item = create(op, &id)?;
                ensure!(item.valid(), "Invalid geometry, style or text");
                let i = self.tab.items.len();
                self.positions.insert(id, i);
                self.tab.items.push(item);
                i
            }
            "move" | "resize" | "label" => {
                let i = self.index(&id)?;
                let s = &mut self.tab.items[i];
                if action == "label" {
                    let label = text(op.get_text())?;
                    ensure!(
                        s.supports_label() || matches!(s.kind, Kind::Text | Kind::Note),
                        "This item has no label"
                    );
                    s.text = label;
                } else {
                    ensure!(s.from.is_none() && s.to.is_none(), "Move the connected nodes");
                    if action == "move" {
                        s.x = op.get_x();
                        s.y = op.get_y();
                    } else {
                        s.w = op.get_width();
                        s.h = op.get_height();
                    }
                }
                ensure!(s.valid(), "Invalid edit");
                i
            }
            "align" | "distribute" => return self.arrange(op, action == "distribute"),
            _ => bail!("Use create, move, resize, label, align or distribute"),
        };
        self.changed(index);
        ensure!(self.changed.len() <= 128, "At most 128 changed objects");
        Ok(())
    }

    fn arrange(&mut self, op: wb::operation::Reader<'_>, distribute: bool) -> Result<()> {
        let mode = text(op.get_mode())?;
        let (horizontal, fraction) = match (distribute, mode.as_str()) {
            (false, "left") | (true, "horizontal") => (true, 0.0),
            (false, "center") => (true, 0.5),
            (false, "right") => (true, 1.0),
            (false, "top") | (true, "vertical") => (false, 0.0),
            (false, "middle") => (false, 0.5),
            (false, "bottom") => (false, 1.0),
            _ => bail!("Invalid layout mode"),
        };
        let ids = op.get_ids()?;
        ensure!((2..=128).contains(&ids.len()), "Select 2–128 items");
        let mut entries = Vec::new();
        let mut first = f64::INFINITY;
        let mut last = f64::NEG_INFINITY;
        let mut total = 0.0;
        for id in ids.iter() {
            let index = self.index(id?.to_str()?)?;
            ensure!(!entries.iter().any(|&(i, _, _)| i == index), "Repeated ID");
            let s = &self.tab.items[index];
            ensure!(!matches!(s.kind, Kind::Arrow | Kind::Line), "Arrange nodes, not connections");
            let (start, size, cross) = if horizontal { (s.x, s.w, s.h) } else { (s.y, s.h, s.w) };
            let length = size * s.r.cos().abs() + cross * s.r.sin().abs();
            let at = start + (size - length) / 2.0;
            first = first.min(at);
            last = last.max(at + length);
            total += length;
            entries.push((index, at, length));
        }
        entries.sort_by(|a, b| a.1.total_cmp(&b.1));
        let space = last - first - total;
        let gap = if space < 0.0 { 32.0 } else { space / (entries.len() - 1) as f64 };
        let mut pos = first;
        for (i, at, length) in entries {
            let dest = if distribute { pos } else { first + fraction * (last - first - length) };
            let s = &mut self.tab.items[i];
            if horizontal {
                s.x += dest - at;
            } else {
                s.y += dest - at;
            }
            pos += length + gap;
            self.changed(i);
        }
        ensure!(self.changed.len() <= 128, "At most 128 changed objects");
        Ok(())
    }

    fn reconnect(&mut self) -> Result<()> {
        let affected = |b: &Binding| self.changed.contains(&b.id);
        for i in 0..self.tab.items.len() {
            let item = &self.tab.items[i];
            if !matches!(item.kind, Kind::Arrow)
                || (item.from.is_none() && item.to.is_none())
                || !(self.changed.contains(&item.id)
                    || item.from.iter().chain(&item.to).any(affected))
            {
                continue;
            }
            let target = |b: &Binding| -> Result<&Item> {
                let t = &self.tab.items[self.index(&b.id)?];
                ensure!(
                    !matches!(
                        t.kind,
                        Kind::Ink | Kind::Marker | Kind::Calligraphy | Kind::Line | Kind::Arrow
                    ),
                    "Arrow endpoint must be a node"
                );
                Ok(t)
            };
            let from = item.from.as_ref().map(target).transpose()?;
            let to = item.to.as_ref().map(target).transpose()?;
            let (a, b) = endpoints(item, from, to);
            let s = &mut self.tab.items[i];
            s.r = 0.0;
            set_points(s, &[[a.0, a.1, 1.0], [b.0, b.1, 1.0]])?;
        }
        Ok(())
    }

    // Hold neither a document borrow nor a lock while collaborators see a draft.
    // Dropping the RPC future clears the preview even on cancellation.
    pub async fn run(self, shared: Shared) -> Result<(u64, String, Vec<String>)> {
        let tx = shared.borrow().previews.clone();
        ensure!(tx.borrow().is_none(), "A drawing is in progress. Snapshot and retry.");
        let tab = self.tab.id.clone();
        let duration = (480 + self.changed.len() * 165).min(3200);
        let _lease = if tx.receiver_count() > 0 {
            let items: Vec<_> = self
                .changed
                .iter()
                .map(|id| &self.tab.items[self.positions[id]])
                .filter(|s| s.src.is_empty() && s.p.len() <= 2048)
                .collect();
            let data = json!({
                "agentDraft": {
                    "tab": tab, "created": self.created, "base": self.base,
                    "title": self.tab.title, "items": items, "duration": duration
                }
            });
            let json = data.to_string();
            if json.len() <= 512 * 1024 && !items.is_empty() {
                let preview = Preview { tab: tab.clone(), created: self.created, json };
                tx.send_replace(Some(Rc::new(preview)));
                let lease = Lease(tx);
                tokio::time::sleep(std::time::Duration::from_millis(duration as u64)).await;
                Some(lease)
            } else {
                None
            }
        } else {
            None
        };
        let mut doc = shared.borrow_mut();
        ensure!(doc.book.rev == self.base, "Board changed. Snapshot again before composing.");
        let mut next = doc.book.clone();
        next.rev += 1;
        let revision = next.rev;
        let mut updated = self.tab;
        updated.updated = revision;
        let previous = if self.created {
            next.tabs.push(updated);
            None
        } else {
            let index = next.index(&tab).context("Tab removed")?;
            Some(std::mem::replace(&mut next.tabs[index], updated))
        };
        doc.publish(next).map_err(|e| anyhow::anyhow!("Drawing not saved: {e}"))?;
        doc.agent = Some(Undo {
            tab: tab.clone(),
            revision,
            created: self.created,
            count: self.changed.len(),
            previous,
        });
        Ok((revision, tab, self.changed))
    }
}

fn create(op: wb::operation::Reader<'_>, id: &str) -> Result<Item> {
    let kind = text(op.get_kind())?;
    let mut fill = text(op.get_fill())?;
    let mut color = text(op.get_color())?;
    let font = text(op.get_font())?;
    let label = text(op.get_text())?;
    let from = text(op.get_from_id())?;
    let to = text(op.get_to_id())?;
    let points = op.get_points()?;
    ensure!(points.len() <= 2048, "Use at most 2048 points per stroke");
    ensure!(matches!(font.as_str(), "" | "hand" | "print" | "sans"), "Invalid font");
    let (w, h, size) = match kind.as_str() {
        "rect" | "ellipse" | "diamond" => (180.0, 96.0, 3.0),
        "note" => {
            if fill.is_empty() {
                fill = "#ffea8e".into();
            }
            (192.0, 180.0, 28.0)
        }
        "text" => {
            ensure!(!label.trim().is_empty(), "Missing text");
            let size = if op.get_size() == 0.0 { 32.0 } else { op.get_size() };
            let longest = label.lines().map(|s| s.chars().count()).max().unwrap_or(1);
            (longest as f64 * size * 0.58 + 8.0, size * 1.18 * label.lines().count() as f64, size)
        }
        "line" | "arrow" => (1.0, 1.0, 3.0),
        "ink" => (1.0, 1.0, 4.0),
        "marker" => (1.0, 1.0, 22.0),
        "calligraphy" => (1.0, 1.0, 18.0),
        _ => bail!("Unsupported kind"),
    };
    if color.is_empty() {
        color = if kind == "marker" { "#f4b733" } else { "#232634" }.into();
    }
    let value = |v: f64, default| if v == 0.0 { default } else { v };
    let mut s: Item = serde_json::from_value(json!({
        "id": id, "kind": kind, "text": label, "x": op.get_x(), "y": op.get_y(),
        "w": value(op.get_width(), w), "h": value(op.get_height(), h),
        "size": value(op.get_size(), size), "color": color, "fill": fill, "font": font,
        "route": text(op.get_route())?, "rough": op.get_rough(), "hatch": op.get_hatch()
    }))?;
    if !from.is_empty() || !to.is_empty() {
        ensure!(
            kind == "arrow" && !from.is_empty() && !to.is_empty() && points.is_empty(),
            "Use both fromId and toId on a bound arrow"
        );
        s.from = Some(Binding { id: from, point: None });
        s.to = Some(Binding { id: to, point: None });
        s.p = vec![[0.0, 0.0, 1.0], [1.0, 1.0, 1.0]];
    } else if !points.is_empty() {
        let samples: Vec<_> = points
            .iter()
            .map(|p| [p.get_x(), p.get_y(), p.get_pressure()])
            .collect();
        set_points(&mut s, &samples)?;
    }
    if kind == "calligraphy" {
        s.angle = Some(35);
    }
    Ok(s)
}

// Normalize absolute samples using the browser's local bounding box convention.
fn set_points(s: &mut Item, points: &[[f64; 3]]) -> Result<()> {
    let (mut x, mut y) = (f64::INFINITY, f64::INFINITY);
    let (mut right, mut bottom) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for &[px, py, pressure] in points {
        ensure!(
            px.abs() <= 1e7 && py.abs() <= 1e7 && (0.0..=1.0).contains(&pressure),
            "Invalid point"
        );
        x = x.min(px);
        right = right.max(px);
        y = y.min(py);
        bottom = bottom.max(py);
    }
    s.x = x;
    s.y = y;
    s.w = (right - x).max(0.1);
    s.h = (bottom - y).max(0.1);
    s.p = points.iter().map(|p| [(p[0] - x) / s.w, (p[1] - y) / s.h, p[2]]).collect();
    Ok(())
}

pub(super) type Point = (f64, f64);

pub(super) fn rotate((x, y): Point, (cx, cy): Point, angle: f64) -> Point {
    let (sin, cos) = angle.sin_cos();
    (cx + (x - cx) * cos - (y - cy) * sin, cy + (x - cx) * sin + (y - cy) * cos)
}

impl Item {
    pub fn center(&self) -> Point {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn point(&self, x: f64, y: f64) -> Point {
        rotate((self.x + self.w * x, self.y + self.h * y), self.center(), self.r)
    }
}

pub(super) fn control(a: Point, b: Point) -> Point {
    let k = (176.0 / (a.0 - b.0).hypot(a.1 - b.1)).min(0.4);
    ((a.0 + b.0) / 2.0 + (b.1 - a.1) * k, (a.1 + b.1) / 2.0 - (b.0 - a.0) * k)
}

fn endpoints(s: &Item, from: Option<&Item>, to: Option<&Item>) -> (Point, Point) {
    let anchor = |node: Option<&Item>, binding: &Option<Binding>, i: usize| {
        let Some(t) = node else { return s.point(s.p[i][0], s.p[i][1]) };
        let [x, y] = binding.as_ref().and_then(|v| v.point).unwrap_or([0.5, 0.5]);
        t.point(x, y)
    };
    let a = anchor(from, &s.from, 0);
    let b = anchor(to, &s.to, 1);
    let room = |node: Option<&Item>, binding: &Option<Binding>| {
        node.filter(|_| binding.as_ref().is_some_and(|v| v.point.is_none()))
            .map_or(0.0, |t| (t.w - t.h) * (t.r.cos().abs() - t.r.sin().abs()) / 2.0)
    };
    let horizontal = (b.0 - a.0).abs() - (b.1 - a.1).abs() >= room(from, &s.from) + room(to, &s.to);
    let end = |node: Option<&Item>, binding: &Option<Binding>, p: Point, q: Point| {
        let Some(t) = node else { return p };
        if binding.as_ref().is_some_and(|v| v.point.is_some()) {
            return p;
        }
        let aim = match s.route.as_str() {
            "curve" => control(a, b),
            "elbow" if horizontal => (q.0, p.1),
            "elbow" => (p.0, q.1),
            _ => q,
        };
        let (x, y) = rotate(aim, p, -t.r);
        let (dx, dy) = (x - p.0, y - p.1);
        let (u, v) = (2.0 * dx.abs() / t.w, 2.0 * dy.abs() / t.h);
        let scale = match t.kind {
            Kind::Ellipse => u.hypot(v),
            Kind::Diamond => u + v,
            _ => u.max(v),
        };
        if scale == 0.0 {
            return p;
        }
        let gap = 3.0 + s.size / 2.0 + if t.supports_label() { t.size / 2.0 } else { 0.0 };
        let k = 1.0 / scale + gap / dx.hypot(dy);
        rotate((p.0 + dx * k, p.1 + dy * k), p, t.r)
    };
    (end(from, &s.from, a, b), end(to, &s.to, b, a))
}
