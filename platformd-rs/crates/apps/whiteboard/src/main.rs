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

mod api;
mod cursors;
#[allow(unused_parens, dead_code, clippy::all)]
pub mod whiteboard_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/whiteboard_v1_capnp.rs"));
}

const MAX: usize = 24 * 1024 * 1024;
const START: &str = include_str!("../assets/camp.json");
type Shared = Rc<RefCell<Document>>;
type Body = Full<Bytes>;

#[derive(Clone, Debug, Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize, Clone)]
struct Board {
    rev: u64,
    title: String,
    items: Vec<Item>,
}

#[derive(Deserialize)]
struct Edit {
    base: u64,
    title: Option<String>,
    #[serde(default)]
    remove: Vec<String>,
    #[serde(default)]
    put: Vec<Item>,
    order: Option<Vec<String>>,
}

struct Document {
    board: Board,
    path: PathBuf,
    changed: tokio::sync::watch::Sender<u64>,
}
impl Document {
    fn open(dir: PathBuf) -> Result<Shared> {
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("board.json");
        let board: Board = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).context("Invalid board file")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::from_str(START)?,
            Err(e) => return Err(e.into()),
        };
        let (changed, _) = tokio::sync::watch::channel(board.rev);
        Ok(Rc::new(RefCell::new(Self { board, path, changed })))
    }

    // Validate and commit one revision before publishing it to either transport.
    fn commit(&mut self, edit: Edit) -> Result<u64, StatusCode> {
        if self.board.rev != edit.base {
            return Err(StatusCode::CONFLICT);
        }
        let bad = StatusCode::UNPROCESSABLE_ENTITY;
        let title = edit.title.unwrap_or_else(|| self.board.title.clone());
        if title.trim().is_empty()
            || title.chars().count() > 120
            || title.chars().any(char::is_control)
            || !edit.put.iter().all(Item::valid)
        {
            return Err(bad);
        }
        let mut items = self.board.items.clone();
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
        let next = Board { rev: self.board.rev + 1, title, items };
        let bytes = serde_json::to_vec(&next).map_err(|_| bad)?;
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
        self.board = next;
        self.changed.send_replace(self.board.rev);
        Ok(self.board.rev)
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
            "/board.js" => ("text/javascript", include_bytes!("../assets/board.js")),
            "/cursors.js" => ("text/javascript", include_bytes!("../assets/cursors.js")),
            "/draw.js" => ("text/javascript", include_bytes!("../assets/draw.js")),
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
    if path == "/api/cursors" {
        return cursors::upgrade(req, room, can_edit);
    }
    if path != "/api/board" {
        return error(StatusCode::NOT_FOUND);
    }
    match *req.method() {
        Method::GET => {
            let after = req
                .uri()
                .query()
                .and_then(|q| q.strip_prefix("after="))
                .and_then(|s| s.parse::<u64>().ok());
            let mut events = doc.borrow().changed.subscribe();
            let rev = *events.borrow_and_update();
            if after == Some(rev)
                && tokio::time::timeout(std::time::Duration::from_secs(18), events.changed())
                    .await
                    .is_err()
            {
                return response(StatusCode::NO_CONTENT, "application/json", "");
            }
            let mut res = response(
                StatusCode::OK,
                "application/json",
                serde_json::to_vec(&doc.borrow().board).unwrap(),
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
            let Ok(edit) = serde_json::from_slice(&body.to_bytes()) else {
                return error(StatusCode::BAD_REQUEST);
            };
            match doc.borrow_mut().commit(edit) {
                Ok(rev) => {
                    response(StatusCode::OK, "application/json", json!({"rev":rev}).to_string())
                }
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
        assert!(d.board.items.iter().all(Item::valid));
        let mut note = d.board.items.iter().find(|i| matches!(i.kind, Kind::Note)).unwrap().clone();
        note.text = "Pack an extra blanket".into();
        let change =
            json!({"base":0,"title":"Camp","put":[note],"order":[note.id],"remove":["camp-1"]});
        assert_eq!(d.commit(edit(change.clone())), Ok(1));
        assert_eq!(d.commit(edit(change)), Err(StatusCode::CONFLICT));
        assert_eq!(*events.borrow(), 1);
        let restored = Document::open(dir.0.clone()).unwrap();
        let board = &restored.borrow().board;
        assert_eq!(board.rev, 1);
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
        assert_eq!(doc.borrow_mut().commit(change), Ok(1));
        let restored = Document::open(dir.0.clone()).unwrap();
        let board = &restored.borrow().board;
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
        assert_eq!(d.board.title, "Weekend getaway");
    }

    #[test]
    fn failed_save_does_not_publish() {
        let dir = Fixture::new();
        let doc = Document::open(dir.0.clone()).unwrap();
        let mut d = doc.borrow_mut();
        std::fs::create_dir(d.path.with_extension("tmp")).unwrap();
        let change = edit(json!({"base":0,"title":"Lost"}));
        assert_eq!(d.commit(change), Err(StatusCode::INSUFFICIENT_STORAGE));
        assert_eq!(d.board.rev, 0);
        assert_eq!(*d.changed.borrow(), 0);
    }
}
