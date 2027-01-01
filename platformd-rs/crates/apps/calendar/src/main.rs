mod api;
mod dav;
mod ical;
mod store;

#[allow(unused_parens, dead_code, clippy::all)]
pub mod calendar_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/calendar_v1_capnp.rs"));
}

use darude_runtime::rights::allows;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::json;
use std::{cell::RefCell, convert::Infallible, env, path::PathBuf, rc::Rc, time::Duration};
use store::{Change, Store};
use tokio::net::UnixListener;

type Reply = Response<Full<Bytes>>;
type Shared = Rc<RefCell<Store>>;

struct App {
    store: Shared,
}

#[derive(Deserialize)]
struct Edit {
    me: String,
    change: Change,
}

fn respond(status: StatusCode, mime: &str, body: impl Into<Bytes>) -> Reply {
    const CSP: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; form-action 'none'";
    Response::builder()
        .status(status)
        .header("content-type", mime)
        .header("cache-control", "private, no-store")
        .header("x-content-type-options", "nosniff")
        .header("referrer-policy", "no-referrer")
        .header("content-security-policy", CSP)
        .body(Full::new(body.into()))
        .unwrap()
}

fn fail(status: StatusCode, reason: &str) -> Reply {
    respond(status, "application/json", json!({"error":reason}).to_string())
}

impl App {
    async fn route(&self, req: Request<Incoming>) -> Reply {
        let header = |name: &str| {
            req.headers()
                .get(name)
                .and_then(|s| std::str::from_utf8(s.as_bytes()).ok())
                .unwrap_or("")
        };
        let user = header("x-darude-user-id").to_string();
        let rights: Vec<_> = header("x-darude-permissions").split(',').map(str::trim).collect();
        let edit = allows(&rights, "edit");

        let view = edit || allows(&rights, "view");
        if user.is_empty() || !(view || allows(&rights, "busy")) {
            return fail(StatusCode::FORBIDDEN, "Calendar access required.");
        }
        let path = req.uri().path();
        if path.starts_with(dav::ROOT) {
            if !view {
                return fail(StatusCode::FORBIDDEN, "View access required.");
            }
            return dav::serve(req, &self.store, edit).await;
        }
        if req.method() == Method::GET {
            let query = |key: &str| {
                req.uri()
                    .query()?
                    .split('&')
                    .find_map(|p| p.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
            };
            if path == "/wait" {
                let mut updates = self.store.borrow().updates.subscribe();
                if query("revision").and_then(|s| s.parse::<u64>().ok())
                    == Some(*updates.borrow_and_update())
                {
                    let _ = tokio::time::timeout(Duration::from_secs(18), updates.changed()).await;
                }
                return respond(StatusCode::NO_CONTENT, "text/plain", "");
            }
            let store = self.store.borrow();
            if path == "/state" {
                let slots =
                    match store.between(query("from").unwrap_or(""), query("to").unwrap_or("")) {
                        Ok(slots) => slots,
                        Err(e) => return fail(StatusCode::BAD_REQUEST, &e.to_string()),
                    };
                let mut masters = std::collections::BTreeMap::new();
                let mut events = vec![];
                for slot in slots {
                    if view {
                        let r = slot.resource;
                        masters
                            .entry(slot.id)
                            .or_insert_with(|| json!({"version":r.etag,"fields":r.master.fields}));
                        let f = &slot.event.fields;
                        events.push(json!({"id":slot.id,"start":slot.start,"end":slot.end,"title":f.title,"color":f.color,"location":f.location}));
                    } else if slot.event.busy {
                        events.push(json!({"start":slot.start,"end":slot.end,"title":"Busy","color":"iris"}));
                    }
                }
                return respond(StatusCode::OK,"application/json",json!({"me":user,"edit":edit,"view":view,"revision":store.revision,"events":events,"masters":masters}).to_string());
            }
            if path == "/calendar.ics" && view {
                let mut reply = respond(
                    StatusCode::OK,
                    dav::ICS,
                    ical::export(store.files.values().map(|r| r.as_ref())),
                );
                reply.headers_mut().insert(
                    "content-disposition",
                    hyper::header::HeaderValue::from_static("attachment; filename=calendar.ics"),
                );
                return reply;
            }
            let (mime, bytes): (&str, &[u8]) = match path {
                "/" | "/index.html" => {
                    ("text/html; charset=utf-8", include_bytes!("../assets/index.html"))
                }
                "/calendar.js" => ("text/javascript", include_bytes!("../assets/calendar.js")),
                "/calendar.css" => ("text/css", include_bytes!("../assets/calendar.css")),
                "/icon.svg" => ("image/svg+xml", include_bytes!("../icon.svg")),
                "/licenses.txt" => ("text/plain", include_bytes!("../assets/licenses.txt")),
                "/inter.woff2" => {
                    ("font/woff2", include_bytes!("../../whiteboard/assets/inter.woff2"))
                }
                "/Inter-LICENSE.txt" => {
                    ("text/plain", include_bytes!("../../whiteboard/assets/Inter-LICENSE.txt"))
                }
                _ => return fail(StatusCode::NOT_FOUND, "Not found."),
            };
            respond(StatusCode::OK, mime, bytes)
        } else if req.method() == Method::POST && path == "/edit" {
            if !edit
                || header("content-type").split(';').next() != Some("application/json")
                || matches!(header("sec-fetch-site"), "same-site" | "cross-site")
            {
                return fail(StatusCode::FORBIDDEN, "Edit access required.");
            }
            let Ok(data) = Limited::new(req.into_body(), 6 * 1024 * 1024).collect().await else {
                return fail(StatusCode::PAYLOAD_TOO_LARGE, "Import an ICS file up to 4 MiB.");
            };
            let Ok(body) = serde_json::from_slice::<Edit>(&data.to_bytes()) else {
                return fail(StatusCode::BAD_REQUEST, "Invalid change.");
            };
            if body.me != user {
                return fail(StatusCode::FORBIDDEN, "Account changed. Reload Calendar.");
            }
            match self.store.borrow_mut().change(body.change) {
                Ok(result) => respond(
                    StatusCode::OK,
                    "application/json",
                    json!({"result":result}).to_string(),
                ),
                Err(e) => fail(StatusCode::CONFLICT, &e.to_string()),
            }
        } else {
            fail(StatusCode::NOT_FOUND, "Not found.")
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tokio::task::LocalSet::new().run_until(run()).await
}

async fn run() -> anyhow::Result<()> {
    let dir = PathBuf::from(env::var("DARUDE_STATE_DIR")?);
    std::fs::create_dir_all(&dir)?;
    let store = Rc::new(RefCell::new(Store::open(dir.join("calendar.json"))?));
    let app = Rc::new(App { store: store.clone() });
    let socket = env::var("DARUDE_HTTP_SOCKET")?;
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(socket)?;
    if env::var_os("DARUDE_PLATFORM_SOCKET").is_some() {
        api::register(store, darude_runtime::objects::Keys::open(&dir)?);
    }
    loop {
        let (stream, _) = listener.accept().await?;
        let app = app.clone();
        tokio::task::spawn_local(async move {
            let service = hyper::service::service_fn(move |req| {
                let app = app.clone();
                async move { Ok::<_, Infallible>(app.route(req).await) }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}
