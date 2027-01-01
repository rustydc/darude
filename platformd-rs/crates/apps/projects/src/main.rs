mod api;
mod board;

#[allow(unused_parens, dead_code, clippy::all)]
pub mod projects_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/projects_v1_capnp.rs"));
}

use board::{Actor, Change, Error, Store};
use darude_runtime::rights::allows;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::json;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    convert::Infallible,
    env,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::net::UnixListener;

type Reply = Response<Full<Bytes>>;
type Shared = Rc<RefCell<Store>>;

struct App {
    store: Shared,
    // Presence is intentionally ephemeral and scoped to this board.
    people: RefCell<BTreeMap<String, (String, Instant)>>,
}

#[derive(Deserialize)]
struct Edit {
    me: String,
    nonce: String,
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
        if user.is_empty() || !(edit || allows(&rights, "view")) {
            return fail(StatusCode::FORBIDDEN, "View access required.");
        }
        let name = match header("x-darude-display-name") {
            "" => header("x-darude-username"),
            display => display,
        }
        .to_string();
        let path = req.uri().path();
        let rev = req
            .uri()
            .query()
            .and_then(|q| q.strip_prefix("revision="))
            .and_then(|s| s.parse().ok());
        let actor = Actor { id: user.clone(), name: name.clone(), via_api: false };
        let mut result = None;
        let mut include_board = true;
        if req.method() == Method::GET {
            if path == "/wait" {
                let mut updates = self.store.borrow().updates.subscribe();
                if rev == Some(*updates.borrow_and_update()) {
                    let _ = tokio::time::timeout(Duration::from_secs(14), updates.changed()).await;
                }
                // Require a new authorized request to read any changes.
                return respond(StatusCode::NO_CONTENT, "text/plain", "");
            }
            if path == "/state" {
                // Presence refreshes needn't resend a large, unchanged board.
                include_board = rev != Some(self.store.borrow().board().revision);
            } else {
                let (mime, bytes): (&str, &[u8]) = match path {
                    "/" | "/index.html" => {
                        ("text/html; charset=utf-8", include_bytes!("../assets/index.html"))
                    }
                    "/projects.js" => ("text/javascript", include_bytes!("../assets/projects.js")),
                    "/projects.css" => ("text/css", include_bytes!("../assets/projects.css")),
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
                return respond(StatusCode::OK, mime, bytes);
            }
        } else if req.method() == Method::POST && path == "/edit" {
            if !edit
                || header("content-type").split(';').next() != Some("application/json")
                || matches!(header("sec-fetch-site"), "same-site" | "cross-site")
            {
                return fail(StatusCode::FORBIDDEN, "Edit access required.");
            }
            let Ok(data) = Limited::new(req.into_body(), 128_000).collect().await else {
                return fail(StatusCode::PAYLOAD_TOO_LARGE, "Edit too large.");
            };
            let Ok(body) = serde_json::from_slice::<Edit>(&data.to_bytes()) else {
                return fail(StatusCode::BAD_REQUEST, "Invalid edit.");
            };
            if body.me != user {
                return fail(StatusCode::FORBIDDEN, "Your account has changed. Reload the board.");
            }
            if uuid::Uuid::parse_str(&body.nonce).is_err() {
                return fail(StatusCode::BAD_REQUEST, "Invalid edit identifier.");
            }
            match self.store.borrow_mut().commit(body.change, body.nonce, &actor) {
                Ok(id) => result = Some(id),
                Err(e) => {
                    return fail(
                        match e {
                            Error::Invalid(_) => StatusCode::BAD_REQUEST,
                            Error::Conflict => StatusCode::CONFLICT,
                            Error::Storage => StatusCode::INTERNAL_SERVER_ERROR,
                        },
                        e.message(),
                    );
                }
            }
        } else {
            return fail(StatusCode::NOT_FOUND, "Not found.");
        }

        if edit {
            self.store.borrow_mut().visit(&actor);
        }
        let mut people = self.people.borrow_mut();
        people.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(35));
        people.insert(user.clone(), (name, Instant::now()));
        let people: Vec<_> =
            people.iter().map(|(id, (name, _))| json!({"id":id,"name":name})).collect();
        let store = self.store.borrow();
        let board = include_board.then_some(store.board());
        let data = json!({"board":board,"me":user,"edit":edit,"people":people,"editors":store.people(),"result":result});
        respond(StatusCode::OK, "application/json", data.to_string())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tokio::task::LocalSet::new().run_until(run()).await
}

async fn run() -> anyhow::Result<()> {
    let dir = PathBuf::from(env::var("DARUDE_STATE_DIR")?);
    std::fs::create_dir_all(&dir)?;
    let store = Rc::new(RefCell::new(Store::open(dir.join("projects.json"))?));
    let app = Rc::new(App { store: store.clone(), people: Default::default() });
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
