use anyhow::{Context, Result};
use darude_runtime::rights::allows;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{cell::RefCell, convert::Infallible, path::PathBuf, rc::Rc};

mod agent;
mod api;
mod cursors;
mod picture;
#[allow(unused_parens, dead_code, clippy::all)]
pub mod whiteboard_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/whiteboard_v1_capnp.rs"));
}

const MAX: usize = 24 * 1024 * 1024;
const START: &str = include_str!("../assets/camp.json");
type Shared = Rc<RefCell<Document>>;
type Body = Full<Bytes>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Ink,
    Calligraphy,
    Marker,
    Rect,
    Ellipse,
    Diamond,
    Arrow,
    Line,
    Note,
    Text,
    Image,
    Sketch,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Binding {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    point: Option<[f64; 2]>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Item {
    id: String,
    kind: Kind,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    #[serde(default)]
    r: f64,
    #[serde(default)]
    color: String,
    #[serde(default)]
    fill: String,
    #[serde(default)]
    size: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    angle: Option<i16>,
    #[serde(default)]
    font: String,
    #[serde(default)]
    text: String,
    #[serde(default, rename = "textAlign", skip_serializing_if = "String::is_empty")]
    text_align: String,
    #[serde(default, rename = "verticalAlign", skip_serializing_if = "String::is_empty")]
    vertical_align: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<Binding>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    route: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    rough: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hatch: bool,
    #[serde(default)]
    art: String,
    #[serde(default)]
    p: Vec<[f64; 3]>,
    #[serde(default)]
    src: String,
}
impl Item {
    fn supports_label(&self) -> bool {
        matches!(self.kind, Kind::Rect | Kind::Ellipse | Kind::Diamond | Kind::Line | Kind::Arrow)
    }

    fn valid(&self) -> bool {
        let hex = |v: &str| {
            v.is_empty()
                || (v.len() == 7
                    && v.starts_with('#')
                    && v[1..].bytes().all(|b| b.is_ascii_hexdigit()))
        };
        valid_id(&self.id)
            && (!self.rough || self.supports_label())
            && (!self.hatch || matches!(self.kind, Kind::Rect | Kind::Ellipse | Kind::Diamond))
            && (self.route.is_empty()
                || (matches!(self.kind, Kind::Arrow | Kind::Line)
                    && matches!(self.route.as_str(), "straight" | "curve" | "elbow")))
            && [&self.from, &self.to].into_iter().flatten().all(|b| {
                matches!(self.kind, Kind::Arrow)
                    && valid_id(&b.id)
                    && b.id != self.id
                    && b.point.iter().flatten().all(|v| (0.0..=1.0).contains(v))
            })
            && !matches!((&self.from, &self.to), (Some(a), Some(b)) if a.id == b.id)
            && self.x.abs() <= 1e7
            && self.y.abs() <= 1e7
            && (0.01..=1e5).contains(&self.w)
            && (0.01..=1e5).contains(&self.h)
            && self.r.abs() <= 1e4
            && self.size >= 0.
            && self.size <= 2048.
            && match self.kind {
                Kind::Calligraphy => self.angle.is_some_and(|angle| (-90..=90).contains(&angle)),
                _ => self.angle.is_none(),
            }
            && hex(&self.color)
            && hex(&self.fill)
            && (matches!(self.kind, Kind::Image)
                || (!self.color.is_empty() && self.size > 0. && self.src.is_empty()))
            && self.text.len() <= 16000
            && ((self.text_align.is_empty() && self.vertical_align.is_empty())
                || (self.supports_label()
                    && matches!(self.text_align.as_str(), "" | "left" | "center" | "right")
                    && matches!(self.vertical_align.as_str(), "" | "top" | "middle" | "bottom")))
            && self.font.len() < 32
            && self.art.len() < 32
            && self.p.len() <= 100000
            && self.p.iter().flatten().all(|n| (0.0..=1.0).contains(n))
            && match self.kind {
                Kind::Image => {
                    self.p.is_empty()
                        && [
                            "data:image/png;base64,",
                            "data:image/jpeg;base64,",
                            "data:image/webp;base64,",
                        ]
                        .iter()
                        .any(|s| self.src.starts_with(s))
                }
                Kind::Note => !self.fill.is_empty() && self.p.is_empty(),
                Kind::Ink | Kind::Marker | Kind::Calligraphy => !self.p.is_empty(),
                Kind::Arrow | Kind::Line => self.p.len() == 2,
                _ => self.p.is_empty(),
            }
    }
}

const MAX_TABS: usize = 100;

#[derive(Serialize, Deserialize, Clone)]
struct Tab {
    id: String,
    title: String,
    items: Vec<Item>,
    updated: u64,
}

#[derive(Serialize, Deserialize, Clone)]
struct Book {
    rev: u64,
    tabs: Vec<Tab>,
}

// A v0.5 file stays untouched until the first successful edit.
// Not an untagged enum: those buffer the input, and buffered floats fail to
// parse when another workspace crate enables serde_json/arbitrary_precision.
#[derive(Deserialize)]
struct Stored {
    rev: u64,
    tabs: Option<Vec<Tab>>,
    title: Option<String>,
    items: Option<Vec<Item>>,
}

impl Book {
    fn load(bytes: &[u8]) -> Result<Self> {
        let stored: Stored = serde_json::from_slice(bytes).context("Invalid board file")?;
        let rev = stored.rev;
        let tabs = match (stored.tabs, stored.title, stored.items) {
            (Some(tabs), _, _) => tabs,
            (None, Some(title), Some(items)) => {
                vec![Tab { id: "main".into(), title, items, updated: rev }]
            }
            _ => anyhow::bail!("Invalid board file"),
        };
        let book = Self { rev, tabs };
        let mut ids = std::collections::HashSet::new();
        anyhow::ensure!(
            !book.tabs.is_empty() && book.tabs.iter().all(|t| valid_id(&t.id) && ids.insert(&t.id)),
            "Invalid tab directory"
        );
        Ok(book)
    }

    fn index(&self, id: &str) -> Option<usize> {
        if id.is_empty() {
            Some(0)
        } else {
            self.tabs.iter().position(|t| t.id == id)
        }
    }

    // Return just the requested canvas and a lightweight directory. Long polls
    // for changes elsewhere need only the directory and the new revision.
    fn view(&self, index: usize, after: Option<u64>, agent: Option<&agent::Undo>) -> Vec<u8> {
        let tab = &self.tabs[index];
        #[derive(Serialize)]
        struct Summary<'a> {
            id: &'a str,
            title: &'a str,
            count: usize,
            updated: u64,
        }
        let tabs = self
            .tabs
            .iter()
            .map(|t| Summary {
                id: &t.id,
                title: &t.title,
                count: t.items.len(),
                updated: t.updated,
            })
            .collect();
        #[derive(Serialize)]
        struct View<'a> {
            rev: u64,
            tab: &'a str,
            title: &'a str,
            tabs: Vec<Summary<'a>>,
            agent: Option<&'a agent::Undo>,
            #[serde(skip_serializing_if = "Option::is_none")]
            items: Option<&'a [Item]>,
        }
        let items = if after.is_some_and(|r| r > 0 && r >= tab.updated && r <= self.rev) {
            None
        } else {
            Some(tab.items.as_slice())
        };
        let view = View { rev: self.rev, tab: &tab.id, title: &tab.title, tabs, items, agent };
        serde_json::to_vec(&view).unwrap()
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Action {
    Create,
    Duplicate,
    UndoAgent,
    Delete,
    Move,
}

#[derive(Deserialize, Default)]
struct Edit {
    base: u64,
    #[serde(default)]
    tab: String,
    action: Option<Action>,
    #[serde(rename = "undoRevision")]
    undo_revision: Option<u64>,
    index: Option<usize>,
    title: Option<String>,
    #[serde(default)]
    remove: Vec<String>,
    #[serde(default)]
    put: Vec<Item>,
    order: Option<Vec<String>>,
}

struct Document {
    book: Book,
    path: PathBuf,
    changed: tokio::sync::watch::Sender<u64>,
    agent: Option<agent::Undo>,
    previews: agent::Previews,
}
impl Document {
    fn open(dir: PathBuf) -> Result<Shared> {
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("board.json");
        let book = match std::fs::read(&path) {
            Ok(b) => Book::load(&b)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Book::load(START.as_bytes())?,
            Err(e) => return Err(e.into()),
        };
        let (changed, _) = tokio::sync::watch::channel(book.rev);
        let previews = tokio::sync::watch::Sender::new(None);
        Ok(Rc::new(RefCell::new(Self { book, path, changed, agent: None, previews })))
    }

    // Validate and commit one revision before publishing it to either transport.
    // Tab operations always address an existing tab by ID, never a stale index.
    fn commit(&mut self, edit: Edit) -> Result<usize, StatusCode> {
        if self.book.rev != edit.base {
            return Err(StatusCode::CONFLICT);
        }
        let bad = StatusCode::UNPROCESSABLE_ENTITY;
        let i = self.book.index(&edit.tab).ok_or(StatusCode::NOT_FOUND)?;
        if edit.title.as_ref().is_some_and(|s| {
            s.trim().is_empty() || s.chars().count() > 120 || s.chars().any(char::is_control)
        }) || !edit.put.iter().all(Item::valid)
            || (edit.action.is_some()
                && (edit.tab.is_empty()
                    || !edit.put.is_empty()
                    || !edit.remove.is_empty()
                    || edit.order.is_some()))
            || (edit.index.is_some() != matches!(edit.action, Some(Action::Move)))
        {
            return Err(bad);
        }
        let mut next = self.book.clone();
        next.rev += 1;
        let tabs = &mut next.tabs;
        let selected = match edit.action {
            Some(Action::Create | Action::Duplicate) => {
                if tabs.len() >= MAX_TABS {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                let title = edit.title.ok_or(bad)?;
                let items = if matches!(edit.action, Some(Action::Duplicate)) {
                    tabs[i].items.clone()
                } else {
                    vec![]
                };
                tabs.insert(
                    i + 1,
                    Tab { id: uuid::Uuid::new_v4().to_string(), title, items, updated: next.rev },
                );
                i + 1
            }
            Some(Action::UndoAgent) => {
                let action = self.agent.as_ref().ok_or(StatusCode::CONFLICT)?;
                if action.tab != edit.tab
                    || action.revision != tabs[i].updated
                    || edit.undo_revision != Some(action.revision)
                {
                    return Err(StatusCode::CONFLICT);
                }
                if let Some(previous) = &action.previous {
                    tabs[i] = previous.clone();
                    tabs[i].updated = next.rev;
                    i
                } else {
                    if tabs.len() == 1 {
                        return Err(bad);
                    }
                    tabs.remove(i);
                    i.min(tabs.len() - 1)
                }
            }
            Some(Action::Delete) => {
                if tabs.len() <= 1 || edit.title.is_some() {
                    return Err(bad);
                }
                tabs.remove(i);
                i.min(tabs.len() - 1)
            }
            Some(Action::Move) => {
                let to = edit.index.ok_or(bad)?;
                if to >= tabs.len() || edit.title.is_some() {
                    return Err(bad);
                }
                let tab = tabs.remove(i);
                tabs.insert(to, tab);
                to
            }
            None => {
                let tab = &mut tabs[i];
                if let Some(title) = edit.title {
                    tab.title = title;
                }
                tab.updated = next.rev;
                let items = &mut tab.items;
                let deleted: std::collections::HashSet<_> = edit.remove.into_iter().collect();
                items.retain(|s| !deleted.contains(&s.id));
                let mut positions: std::collections::HashMap<_, _> =
                    items.iter().enumerate().map(|(i, s)| (s.id.clone(), i)).collect();
                for s in edit.put {
                    if let Some(&i) = positions.get(&s.id) {
                        items[i] = s
                    } else {
                        positions.insert(s.id.clone(), items.len());
                        items.push(s)
                    }
                }
                if items.len() > 6000 {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                if let Some(order) = edit.order {
                    let indices: std::collections::HashMap<_, _> =
                        order.into_iter().enumerate().map(|(i, s)| (s, i)).collect();
                    items.sort_by_key(|s| indices.get(&s.id).copied().unwrap_or(usize::MAX));
                }
                i
            }
        };
        self.publish(next)?;
        Ok(selected)
    }

    fn publish(&mut self, next: Book) -> Result<(), StatusCode> {
        let bytes = serde_json::to_vec(&next).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        if bytes.len() > MAX {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let tmp = self.path.with_extension("tmp");
        let save = || -> std::io::Result<()> {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(tmp, &self.path)
        };
        save().map_err(|_| StatusCode::INSUFFICIENT_STORAGE)?;
        if let Some(a) = &self.agent {
            if !next.tabs.iter().any(|t| t.id == a.tab && t.updated == a.revision) {
                self.agent = None;
            }
        }
        self.book = next;
        self.changed.send_replace(self.book.rev);
        Ok(())
    }
}

fn response(code: StatusCode, mime: &str, data: impl Into<Bytes>) -> Response<Body> {
    Response::builder().status(code).header("content-type",mime)
        .header("cache-control","private, no-store").header("x-content-type-options","nosniff")
        .header("content-security-policy","default-src 'self'; img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'")
        .body(Full::new(data.into())).unwrap()
}
fn error(status: StatusCode) -> Response<Body> {
    response(status, "text/plain", status.to_string())
}

async fn handle(req: Request<Incoming>, doc: Shared, room: cursors::Room) -> Response<Body> {
    let path = req.uri().path();
    if req.method() == Method::GET {
        let (mime, bytes): (&str, &[u8]) = match path {
            "/" | "/index.html" => {
                ("text/html; charset=utf-8", include_bytes!("../assets/index.html"))
            }
            "/icon.svg" => ("image/svg+xml", include_bytes!("../icon.svg")),
            "/board.css" => ("text/css", include_bytes!("../assets/board.css")),
            "/tabs.js" => ("text/javascript", include_bytes!("../assets/tabs.js")),
            "/board.js" => ("text/javascript", include_bytes!("../assets/board.js")),
            "/cursors.js" => ("text/javascript", include_bytes!("../assets/cursors.js")),
            "/ink.js" => ("text/javascript", include_bytes!("../assets/ink.js")),
            "/draw.js" => ("text/javascript", include_bytes!("../assets/draw.js")),
            "/agent.js" => ("text/javascript", include_bytes!("../assets/agent.js")),
            "/diagram.js" => ("text/javascript", include_bytes!("../assets/diagram.js")),
            "/interactions.js" => ("text/javascript", include_bytes!("../assets/interactions.js")),
            "/art.js" => ("text/javascript", include_bytes!("../assets/art.js")),
            "/inter.woff2" => ("font/woff2", include_bytes!("../assets/inter.woff2")),
            "/patrick-hand.woff2" => ("font/woff2", include_bytes!("../assets/patrick-hand.woff2")),
            "/caveat-600.woff2" => ("font/woff2", include_bytes!("../assets/caveat-600.woff2")),
            "/caveat-700.woff2" => ("font/woff2", include_bytes!("../assets/caveat-700.woff2")),
            "/Caveat-LICENSE.txt" => ("text/plain", include_bytes!("../assets/Caveat-LICENSE.txt")),
            "/Inter-LICENSE.txt" => ("text/plain", include_bytes!("../assets/Inter-LICENSE.txt")),
            "/PatrickHand-LICENSE.txt" => {
                ("text/plain", include_bytes!("../assets/PatrickHand-LICENSE.txt"))
            }
            _ => ("", &[]),
        };
        if !mime.is_empty() {
            return response(StatusCode::OK, mime, bytes);
        }
    }
    let rights: Vec<_> = req
        .headers()
        .get("x-darude-permissions")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .collect();
    let can_edit = allows(&rights, "edit");
    if !can_edit && !allows(&rights, "view") {
        return error(StatusCode::FORBIDDEN);
    }
    let param = |key: &str| {
        req.uri().query()?.split('&').find_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            (name == key).then_some(value)
        })
    };
    let requested = param("tab").unwrap_or_default();
    if path == "/api/cursors" {
        let doc = doc.borrow();
        let Some(index) = doc.book.index(requested) else { return error(StatusCode::NOT_FOUND) };
        let tab = doc.book.tabs[index].id.clone();
        return cursors::upgrade(req, room, can_edit, tab, doc.previews.subscribe());
    }
    if path != "/api/board" {
        return error(StatusCode::NOT_FOUND);
    }
    match *req.method() {
        Method::GET => {
            let after = param("after").and_then(|s| s.parse::<u64>().ok());
            let mut events = doc.borrow().changed.subscribe();
            let rev = *events.borrow_and_update();
            if after == Some(rev)
                && tokio::time::timeout(std::time::Duration::from_secs(18), events.changed())
                    .await
                    .is_err()
            {
                return response(StatusCode::NO_CONTENT, "application/json", "");
            }
            let doc = doc.borrow();
            let index = doc.book.index(requested);
            let since = if index.is_some() && !requested.is_empty() { after } else { None };
            let mut res = response(
                StatusCode::OK,
                "application/json",
                doc.book.view(index.unwrap_or(0), since, doc.agent.as_ref()),
            );
            res.headers_mut().insert("x-edit", if can_edit { "1" } else { "0" }.parse().unwrap());
            res
        }
        Method::POST if can_edit => {
            if req
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(';').next())
                != Some("application/json")
            {
                return error(StatusCode::UNSUPPORTED_MEDIA_TYPE);
            }
            let Ok(body) = Limited::new(req.into_body(), MAX).collect().await else {
                return error(StatusCode::PAYLOAD_TOO_LARGE);
            };
            let Ok(edit) = serde_json::from_slice::<Edit>(&body.to_bytes()) else {
                return error(StatusCode::BAD_REQUEST);
            };
            let structural = edit.action.is_some();
            let mut doc = doc.borrow_mut();
            match doc.commit(edit) {
                Ok(index) if structural => {
                    let bytes = doc.book.view(index, None, doc.agent.as_ref());
                    response(StatusCode::OK, "application/json", bytes)
                }
                Ok(_) => response(
                    StatusCode::OK,
                    "application/json",
                    json!({"rev":doc.book.rev}).to_string(),
                ),
                Err(status) => error(status),
            }
        }
        Method::POST => error(StatusCode::FORBIDDEN),
        _ => error(StatusCode::METHOD_NOT_ALLOWED),
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(async {
            let doc = Document::open(std::env::var("DARUDE_STATE_DIR")?.into())?;
            let room = cursors::Room::default();
            let path = std::env::var("DARUDE_HTTP_SOCKET")?;
            let _ = std::fs::remove_file(&path);
            let listener = tokio::net::UnixListener::bind(&path)?;
            if std::env::var_os("DARUDE_PLATFORM_SOCKET").is_some() {
                api::serve(doc.clone())
            }
            loop {
                let (stream, _) = listener.accept().await?;
                let doc = doc.clone();
                let room = room.clone();
                tokio::task::spawn_local(async move {
                    let svc = hyper::service::service_fn(move |req| {
                        let state = doc.clone();
                        let room = room.clone();
                        async move { Ok::<_, Infallible>(handle(req, state, room).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .with_upgrades()
                        .await;
                });
            }
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) struct Fixture(pub PathBuf);
    impl Fixture {
        pub fn new() -> Self {
            Self(std::env::temp_dir().join(format!("darude-board-{}", uuid::Uuid::new_v4())))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn edit(value: serde_json::Value) -> Edit {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn edits_are_atomic_ordered_and_persistent() {
        let dir = Fixture::new();
        let doc = Document::open(dir.0.clone()).unwrap();
        let mut d = doc.borrow_mut();
        let events = d.changed.subscribe();
        assert!(d.book.tabs[0].items.iter().all(Item::valid));
        let mut note =
            d.book.tabs[0].items.iter().find(|i| matches!(i.kind, Kind::Note)).unwrap().clone();
        note.text = "Pack an extra blanket".into();
        let change =
            json!({"base":0,"title":"Camp","put":[note],"order":[note.id],"remove":["camp-1"]});
        assert_eq!(d.commit(edit(change.clone())), Ok(0));
        assert_eq!(d.commit(edit(change)), Err(StatusCode::CONFLICT));
        assert_eq!(*events.borrow(), 1);
        let restored = Document::open(dir.0.clone()).unwrap();
        let board = &restored.borrow().book.tabs[0];
        assert_eq!(board.updated, 1);
        assert_eq!(board.title, "Camp");
        assert_eq!(board.items[0].text, note.text);
        assert!(!board.items.iter().any(|i| i.id == "camp-1"));
    }

    #[test]
    fn labels_round_trip_alongside_older_shapes() {
        let dir = Fixture::new();
        let doc = Document::open(dir.0.clone()).unwrap();
        let change = edit(json!({"base":0, "put":[
            {"id":"plain","kind":"ellipse","x":0,"y":0,"w":50,"h":40,"size":3,"color":"#232634"},
            {"id":"label","kind":"rect","x":90,"y":0,"w":100,"h":80,"size":3,"color":"#232634",
             "text":"Plan","font":"print","textAlign":"right","verticalAlign":"bottom"}
        ]}));
        assert_eq!(doc.borrow_mut().commit(change), Ok(0));
        let restored = Document::open(dir.0.clone()).unwrap();
        let board = &restored.borrow().book.tabs[0];
        let plain =
            serde_json::to_value(board.items.iter().find(|s| s.id == "plain").unwrap()).unwrap();
        assert!(plain.get("textAlign").is_none() && plain.get("verticalAlign").is_none());
        let label = board.items.iter().find(|s| s.id == "label").unwrap();
        assert_eq!(label.text, "Plan");
        assert_eq!(label.font, "print");
        assert_eq!(label.text_align, "right");
        assert_eq!(label.vertical_align, "bottom");
    }

    #[test]
    fn invalid_edits_do_not_advance_revision_or_touch_disk() {
        let dir = Fixture::new();
        let doc = Document::open(dir.0.clone()).unwrap();
        let mut d = doc.borrow_mut();
        let events = d.changed.subscribe();
        for item in [
            json!({"kind":"note","fill":"red"}),
            json!({"kind":"arrow","p":[[0,0,1]]}),
            json!({"kind":"arrow","p":[[0,0,1],[1,1,1]],"from":{"id":"i"}}),
            json!({"kind":"arrow","p":[[0,0,1],[1,1,1]],"to":{"id":"node","point":[2,0]}}),
            json!({"kind":"arrow","p":[[0,0,1],[1,1,1]],"from":{"id":"a"},"to":{"id":"a"}}),
            json!({"kind":"line","p":[[0,0,1],[1,1,1]],"route":"zigzag"}),
            json!({"kind":"rect","to":{"id":"node"}}),
            json!({"kind":"text","rough":true}),
            json!({"kind":"line","p":[[0,0,1],[1,1,1]],"hatch":true}),
            json!({"kind":"ink","p":[[0,0,-1]]}),
            json!({"kind":"calligraphy","angle":91,"p":[[0,0,1]]}),
            json!({"kind":"calligraphy","p":[[0,0,1]]}),
            json!({"kind":"calligraphy","angle":-30,"p":[]}),
            json!({"kind":"image","src":"https://example.invalid/image.png"}),
            json!({"kind":"rect","w":-1}),
            json!({"kind":"rect","textAlign":"top"}),
            json!({"kind":"diamond","verticalAlign":"center"}),
            json!({"kind":"text","textAlign":"right"}),
        ] {
            let mut value =
                json!({"id":"i","kind":"rect","x":0,"y":0,"w":1,"h":1,"color":"#ffaa00","size":3});
            value.as_object_mut().unwrap().extend(item.as_object().unwrap().clone());
            let change = json!({"base":0,"title":"Lost","put":[value]});
            assert_eq!(d.commit(edit(change)), Err(StatusCode::UNPROCESSABLE_ENTITY));
        }
        assert!(!events.has_changed().unwrap());
        assert!(!d.path.exists());
        assert_eq!(d.book.tabs[0].title, "Weekend getaway");
    }

    #[test]
    fn migrates_and_preserves_tabs_by_id() {
        let dir = Fixture::new();
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("board.json");
        let old = br#"{"rev":14,"title":"From v0.5","items":[]}"#;
        std::fs::write(&path, old).unwrap();
        let doc = Document::open(dir.0.clone()).unwrap();
        let mut d = doc.borrow_mut();
        assert_eq!(std::fs::read(&path).unwrap(), old);
        assert_eq!(
            d.commit(edit(json!({"base":14,"tab":"main","action":"delete"}))),
            Err(StatusCode::UNPROCESSABLE_ENTITY)
        );
        assert_eq!(
            d.commit(edit(json!({"base":14,"tab":"main","action":"duplicate","title":"Copy"}))),
            Ok(1)
        );
        let id = d.book.tabs[1].id.clone();
        assert_eq!(d.commit(edit(json!({"base":15,"tab":id,"action":"move","index":0}))), Ok(0));
        assert_eq!(d.commit(edit(json!({"base":16,"tab":id,"title":"Other"}))), Ok(0));
        assert_eq!(d.book.tabs[1].title, "From v0.5");
        assert_eq!(d.book.tabs[1].updated, 14);
        let restored = Document::open(dir.0.clone()).unwrap();
        assert_eq!(restored.borrow().book.tabs[0].title, "Other");
        assert_eq!(d.commit(edit(json!({"base":17,"tab":id,"action":"delete"}))), Ok(0));
        assert_eq!(
            d.commit(edit(json!({"base":18,"tab":id,"title":"Lost"}))),
            Err(StatusCode::NOT_FOUND)
        );
        assert_eq!(d.book.rev, 18);
        assert_eq!(d.book.tabs[0].id, "main");
    }

    #[test]
    fn failed_save_does_not_publish() {
        let dir = Fixture::new();
        let doc = Document::open(dir.0.clone()).unwrap();
        let mut d = doc.borrow_mut();
        std::fs::create_dir(d.path.with_extension("tmp")).unwrap();
        let change = edit(json!({"base":0,"title":"Lost"}));
        assert_eq!(d.commit(change), Err(StatusCode::INSUFFICIENT_STORAGE));
        assert_eq!(d.book.rev, 0);
        assert_eq!(*d.changed.borrow(), 0);
    }
}
