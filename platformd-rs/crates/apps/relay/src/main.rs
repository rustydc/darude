mod activity;
mod alerts;
mod api;
mod calls;
mod channels;
mod emoji;
mod files;
mod links;
mod standalone;
mod store;

#[allow(unused_parens, dead_code, clippy::all)]
pub mod relay_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/relay_v1_capnp.rs"));
}

use darude_runtime::rights::allows;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    HeaderMap, Method, Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    cell::RefCell, collections::HashMap, convert::Infallible, env, net::SocketAddr, path::PathBuf,
    rc::Rc, time::Duration,
};
use store::User;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
};
use uuid::Uuid;

type Reply = Response<http_body_util::Either<Full<Bytes>, files::Download>>;
type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
struct Error(StatusCode, &'static str);
fn bad(why: &'static str) -> Error {
    Error(StatusCode::BAD_REQUEST, why)
}
fn denied() -> Error {
    Error(StatusCode::FORBIDDEN, "You don't have access to this conversation")
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        eprintln!("relay database: {e}");
        Error(StatusCode::INTERNAL_SERVER_ERROR, "Could not access the workspace")
    }
}
fn now() -> i64 {
    darude_runtime::now_millis() as i64
}

enum Mode {
    Grain,
    Standalone { invite: Option<String>, port: u16 },
}

struct Presence {
    active: i64,
    typing: Option<(i64, i64)>,
}

struct App {
    dir: PathBuf,
    workspace: String,
    notify: RefCell<Option<darude_wire::user_notify_v1_capnp::user_notify_v1::Client>>,
    vapid: Option<darude_web_push::Vapid>,
    client: reqwest::Client,
    previews: Option<reqwest::Client>,
    mode: Mode,
    db: RefCell<Connection>,
    changed: watch::Sender<String>,
    calls: RefCell<calls::Calls>,
    here: RefCell<HashMap<i64, Presence>>,
}

#[cfg(test)]
fn test_workspace(previews: Option<reqwest::Client>) -> Rc<App> {
    Rc::new(App {
        dir: Default::default(),
        workspace: "Team".into(),
        mode: Mode::Grain,
        db: RefCell::new(store::open(std::path::Path::new(":memory:")).unwrap()),
        vapid: None,
        notify: Default::default(),
        client: reqwest::Client::new(),
        previews,
        changed: watch::channel(String::new()).0,
        calls: Default::default(),
        here: Default::default(),
    })
}

fn header<'a>(headers: &'a HeaderMap, key: &str) -> &'a str {
    headers.get(key).and_then(|h| std::str::from_utf8(h.as_bytes()).ok()).unwrap_or_default()
}

impl App {
    fn update(&self) {
        self.changed.send_replace(Uuid::new_v4().to_string());
    }

    // Never trust forward-auth headers on the public TCP listener.
    fn identify(&self, headers: &HeaderMap, join: Option<&str>) -> Result<(User, Option<String>)> {
        let db = self.db.borrow();
        let previous = db.total_changes();
        let mut cookie = None;
        let user = match &self.mode {
            Mode::Grain => {
                let id = header(headers, "x-darude-user-id");
                let rights = header(headers, "x-darude-permissions")
                    .split(',')
                    .map(str::trim)
                    .collect::<Vec<_>>();
                let edit = allows(&rights, "edit");
                if id.is_empty() || !(edit || allows(&rights, "view")) {
                    return Err(denied());
                }
                let name = ["x-darude-display-name", "x-darude-username"]
                    .iter()
                    .map(|h| header(headers, h))
                    .find(|s| !s.trim().is_empty())
                    .unwrap_or("Guest");
                let id = store::darude_person(&db, id, name, None)?;
                User { id, edit, local: false }
            }
            Mode::Standalone { invite, port } => {
                let key = format!("relay_{port}=");
                let token = header(headers, "cookie")
                    .split(';')
                    .find_map(|s| s.trim().strip_prefix(&key))
                    .unwrap_or("");
                let id = if let Some(id) = store::person(&db, &format!("local:{token}"), None)? {
                    id
                } else {
                    let required =
                        Error(StatusCode::UNAUTHORIZED, "Enter the workspace invite code");
                    let code = join.ok_or(required)?;
                    if invite.as_deref().is_some_and(|secret| secret != code) {
                        return Err(Error(
                            StatusCode::UNAUTHORIZED,
                            "Enter the workspace invite code",
                        ));
                    }
                    let token = Uuid::new_v4().to_string();
                    cookie = Some(format!(
                        "{key}{token}; HttpOnly; Path=/; SameSite=Lax; Max-Age=31536000"
                    ));
                    let names =
                        ["Finch", "Robin", "Lark", "Wren", "Swift", "Heron", "Raven", "Kite"];
                    let ix = db
                        .query_row("SELECT count(*) FROM people", [], |r| r.get::<_, i64>(0))?
                        as usize;
                    let name = if ix < 8 {
                        names[ix].to_owned()
                    } else {
                        format!("{} {}", names[ix % 8], ix / 8 + 1)
                    };
                    store::person(&db, &format!("local:{token}"), Some(&name))?
                        .ok_or_else(denied)?
                };
                User { id, edit: true, local: true }
            }
        };
        if db.total_changes() != previous {
            self.update();
        }
        Ok((user, cookie))
    }

    fn pulse(&self, me: i64, typing: Option<i64>) {
        let at = now();
        let mut here = self.here.borrow_mut();
        let mut changed = false;
        here.retain(|_, p| {
            if p.typing.is_some_and(|(_, expires)| expires < at) {
                p.typing = None;
                changed = true;
            }
            if p.active + 32000 < at {
                changed = true;
                return false;
            }
            true
        });
        let p = here.entry(me).or_insert_with(|| {
            changed = true;
            Presence { active: at, typing: None }
        });
        p.active = at;
        if let Some(room) = typing {
            changed |= p.typing.map(|t| t.0) != Some(room);
            p.typing = (room != 0).then_some((room, at + 4500));
        }
        if changed {
            self.update();
        }
    }

    async fn api(
        self: &Rc<Self>,
        headers: &HeaderMap,
        body: Value,
        upload: Option<files::IncomingFile>,
    ) -> Result<Reply> {
        let op = body["op"].as_str().unwrap_or_default();
        let join = (op == "join").then(|| body["invite"].as_str().unwrap_or_default());
        let (user, cookie) = self.identify(headers, join)?;
        let me = user.id;
        if op != "join" && body["me"].as_i64() != Some(me) {
            return Err(Error(StatusCode::CONFLICT, "Your identity changed. Reload to continue."));
        }
        let owner = if user.local {
            me == 1
        } else {
            header(headers, "x-darude-permissions").split(',').any(|p| p.trim() == "owner")
        };
        let sync_key = format!("{}-{me}", self.workspace);
        if body.get("syncKey").is_some_and(|key| key != &sync_key) {
            return Err(Error(
                StatusCode::CONFLICT,
                "Workspace or account changed. Reload to continue.",
            ));
        }
        let room = body["room"].as_i64().unwrap_or(1);
        let value = match op {
            "join" => {
                self.pulse(me, None);
                json!({"me":me,"syncKey":sync_key})
            }
            "agents" if user.local => standalone::manage(self, room, owner, &body)?,
            "call" => self.call(user, body)?,
            "archive" => {
                let archived =
                    body["archived"].as_bool().ok_or_else(|| bad("Choose archive or restore"))?;
                channels::archive(&mut self.db.borrow_mut(), user, owner, room, archived)?;
                if archived {
                    self.calls.borrow_mut().close_room(room);
                    for p in self.here.borrow_mut().values_mut() {
                        p.typing = p.typing.filter(|(channel, _)| *channel != room);
                    }
                }
                self.update();
                json!({})
            }
            "alerts" => alerts::settings(self, me, room, &body)?,
            "preview" | "removePreview" => {
                let id = body["id"].as_i64().ok_or_else(|| bad("Choose a message"))?;
                links::manage(self, user, id, op == "removePreview", body["link"].as_str()).await?;
                json!({})
            }
            "addEmoji" | "removeEmoji" => {
                if !user.edit {
                    return Err(denied());
                }
                let result = if op == "addEmoji" {
                    emoji::add(self, me, &body).await?
                } else {
                    let id = body["id"].as_i64().ok_or_else(|| bad("Choose an emoji"))?;
                    emoji::remove(&mut self.db.borrow_mut(), me, owner, id)?;
                    json!({})
                };
                self.update();
                result
            }
            "state" => {
                self.pulse(me, None);
                let mut value = store::state(
                    &self.db.borrow(),
                    user,
                    room,
                    body["parent"].as_i64(),
                    body["before"].as_i64(),
                )?;
                let here = self.here.borrow();
                value["online"] = json!(here.keys().collect::<Vec<_>>());
                value["typing"] = json!(here
                    .iter()
                    .filter_map(|(id, p)| {
                        let (channel, end) = p.typing?;
                        (channel == room && *id != me && end > now()).then_some(id)
                    })
                    .collect::<Vec<_>>());
                self.expire_calls();
                if user.edit {
                    let calls = self.calls.borrow();
                    let (counts, screens) = calls.counts(&value["rooms"]);
                    value["callIds"] = calls.ids(&counts, me);
                    value["calls"] = counts;
                    value["screenShares"] = screens;
                    value["callParticipants"] = json!(calls.participants(room));
                    value["callFull"] = calls.full(room, me).into();
                }
                value["owner"] = owner.into();
                value["canArchive"] =
                    channels::can_archive(&self.db.borrow(), user, owner, room)?.into();
                value["linkPreviews"] = self.previews.is_some().into();
                value["emoji"] = emoji::catalog(&self.db.borrow())?;
                value["syncKey"] = sync_key.into();
                value["version"] = json!(*self.changed.borrow());
                value
            }
            "wait" => {
                self.pulse(me, None);
                let mut rx = self.changed.subscribe();
                if body["version"].as_str() == Some(rx.borrow().as_str()) {
                    let _ = tokio::time::timeout(Duration::from_secs(12), rx.changed()).await;
                }
                // Reauthorize with a fresh request before returning any messages.
                json!({})
            }
            "typing" => {
                if !user.edit {
                    return Err(denied());
                }
                if room != 0 {
                    channels::writable(&self.db.borrow(), me, room)?;
                }
                self.pulse(me, Some(room));
                json!({})
            }
            "activity" => activity::page(&self.db.borrow(), me, body["before"].as_i64())?,
            "find" => json!(store::find(
                &self.db.borrow(),
                me,
                body["kind"].as_str().unwrap_or(""),
                room,
                body["query"].as_str().unwrap_or("")
            )?),
            _ => {
                let target = body["agentTarget"].as_i64();
                let mut action: store::Action =
                    serde_json::from_value(body).map_err(|_| bad("Invalid request"))?;
                if let Some(incoming) = upload {
                    let store::Action::Send { room, file: Some(file), .. } = &mut action else {
                        return Err(bad("Missing file metadata"));
                    };
                    if !user.edit {
                        return Err(denied());
                    }
                    channels::writable(&self.db.borrow(), me, *room)?;
                    file.stage(&self.dir, incoming).await?;
                    // change() rechecks membership inside the commit transaction.
                }
                let send = matches!(action, store::Action::Send { .. });
                let result = self.apply(user, action, target)?;
                if send {
                    self.pulse(me, Some(0));
                }
                result
            }
        };
        let mut reply = json_response(StatusCode::OK, value);
        if let Some(c) = cookie {
            reply.headers_mut().insert("set-cookie", c.parse().unwrap());
        }
        Ok(reply)
    }

    // All submitted messages use the same access checks, nonce handling,
    // live updates and notification audience, including API calls.
    fn apply(
        self: &Rc<Self>,
        user: User,
        action: store::Action,
        target: Option<i64>,
    ) -> Result<Value> {
        let send = matches!(action, store::Action::Send { .. });
        let edited = match action {
            store::Action::Edit { id, .. } => Some(id),
            _ => None,
        };
        let removed = match action {
            store::Action::Membership { room, person, add: false } => Some((room, person)),
            _ => None,
        };
        let mut db = self.db.borrow_mut();
        let previous = db.total_changes();
        let result = store::change(&mut db, user, action)?;
        let changed = db.total_changes() != previous;
        drop(db);
        if changed {
            if let Some((room, person)) = removed {
                self.calls.borrow_mut().remove(room, person);
                if let Some(p) = self.here.borrow_mut().get_mut(&person) {
                    p.typing = p.typing.filter(|(channel, _)| *channel != room);
                }
            }
            self.update();
            if send {
                let id = result["id"].as_i64().unwrap();
                links::posted(self, id);
                alerts::dispatch(self, id);
                if user.local {
                    standalone::trigger(self, id, user.id == 1, target);
                }
            } else if let Some(id) = edited {
                links::posted(self, id);
            }
        }
        Ok(result)
    }

    async fn route(self: &Rc<Self>, req: Request<Incoming>) -> Result<Reply> {
        if let Mode::Standalone { invite: None, .. } = self.mode {
            let host = header(req.headers(), "host").split(':').next().unwrap_or("");
            if !matches!(host, "localhost" | "127.0.0.1")
                && !header(req.headers(), "host").starts_with("[::1]")
            {
                return Err(denied());
            }
        }
        let path = req.uri().path();
        if req.method() == Method::GET {
            if let Some(id) = path.strip_prefix("/previews/") {
                let (user, _) = self.identify(req.headers(), None)?;
                return links::image(&self.db.borrow(), user.id, id.parse().map_err(|_| denied())?);
            }
            if let Some(id) = path.strip_prefix("/emoji/") {
                self.identify(req.headers(), None)?;
                return emoji::image(
                    &self.db.borrow(),
                    id.parse().map_err(|_| bad("Invalid emoji"))?,
                );
            }
            if let Some(id) = path.strip_prefix("/files/") {
                let (user, _) = self.identify(req.headers(), None)?;
                return files::download(self.clone(), user.id, id.parse().map_err(|_| denied())?);
            }
            let (mime, data): (&str, &'static [u8]) = match path {
                "/" | "/index.html" => {
                    ("text/html; charset=utf-8", include_bytes!("../assets/index.html"))
                }
                "/relay.css" => ("text/css", include_bytes!("../assets/relay.css")),
                "/worker.js" => ("text/javascript", include_bytes!("../assets/worker.js")),
                "/device.js" => ("text/javascript", include_bytes!("../assets/device.js")),
                "/relay.js" => ("text/javascript", include_bytes!("../assets/relay.js")),
                "/sidebar.js" => ("text/javascript", include_bytes!("../assets/sidebar.js")),
                "/links.js" => ("text/javascript", include_bytes!("../assets/links.js")),
                "/emoji.js" => ("text/javascript", include_bytes!("../assets/emoji.js")),
                "/calls.js" => ("text/javascript", include_bytes!("../assets/calls.js")),
                "/art.js" => ("text/javascript", include_bytes!("../assets/art.js")),
                "/welcome.svg" => ("image/svg+xml", include_bytes!("../assets/welcome.svg")),
                "/icon.svg" => ("image/svg+xml", include_bytes!("../icon.svg")),
                "/icon-192.png" => ("image/png", include_bytes!("../assets/icon-192.png")),
                "/icon-512.png" => ("image/png", include_bytes!("../assets/icon-512.png")),
                "/manifest.webmanifest" => {
                    ("application/manifest+json", include_bytes!("../assets/manifest.webmanifest"))
                }
                "/inter.woff2" => {
                    ("font/woff2", include_bytes!("../../whiteboard/assets/inter.woff2"))
                }
                "/Inter-LICENSE.txt" => {
                    ("text/plain", include_bytes!("../../whiteboard/assets/Inter-LICENSE.txt"))
                }
                _ => return Err(Error(StatusCode::NOT_FOUND, "Not found")),
            };
            return Ok(response(StatusCode::OK, mime, Bytes::from_static(data)));
        }
        if req.method() != Method::POST
            || path != "/api"
            || header(req.headers(), "sec-fetch-site") == "cross-site"
        {
            return Err(denied());
        }
        let (parts, stream) = req.into_parts();
        match header(&parts.headers, "content-type").split(';').next() {
            Some("application/octet-stream") => {
                let (body, file) = files::split(stream).await?;
                self.api(&parts.headers, body, Some(file)).await
            }
            Some("application/json") => {
                // Includes small, base64-encoded files already in old outboxes.
                let data = Limited::new(stream, 7 * 1024 * 1024)
                    .collect()
                    .await
                    .map_err(|_| Error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large"))?
                    .to_bytes();
                let body = serde_json::from_slice(&data).map_err(|_| bad("Invalid request"))?;
                self.api(&parts.headers, body, None).await
            }
            _ => Err(denied()),
        }
    }
}

fn response(status: StatusCode, mime: &str, data: impl Into<Bytes>) -> Reply {
    Response::builder().status(status).header("content-type",mime)
        .header("cache-control","private, no-store").header("x-content-type-options","nosniff")
        .header("referrer-policy","no-referrer")
        .header("content-security-policy","default-src 'self'; img-src 'self' blob:; frame-src https://www.youtube-nocookie.com https://platform.twitter.com; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; form-action 'self'")
        .body(http_body_util::Either::Left(Full::new(data.into()))).unwrap()
}
fn json_response(status: StatusCode, value: Value) -> Reply {
    response(status, "application/json", value.to_string())
}
fn serve(stream: impl AsyncRead + AsyncWrite + Unpin + 'static, app: Rc<App>) {
    tokio::task::spawn_local(async move {
        let service = hyper::service::service_fn(move |req| {
            let app = app.clone();
            async move {
                Ok::<_, Infallible>(app.route(req).await.unwrap_or_else(|Error(code, reason)| {
                    json_response(code, json!({"error":reason}))
                }))
            }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .await;
    });
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tokio::task::LocalSet::new().run_until(run()).await
}
async fn run() -> anyhow::Result<()> {
    let socket = env::var_os("DARUDE_HTTP_SOCKET");
    let (mode, dir, tcp) = if socket.is_some() {
        (Mode::Grain, PathBuf::from(env::var("DARUDE_STATE_DIR")?), None)
    } else {
        let addr: SocketAddr =
            env::var("RELAY_BIND").unwrap_or_else(|_| "127.0.0.1:8787".into()).parse()?;
        let invite = env::var("RELAY_INVITE").ok().filter(|s| !s.is_empty());
        anyhow::ensure!(
            addr.ip().is_loopback() || invite.is_some(),
            "Set RELAY_INVITE before sharing on the network"
        );
        let tcp = tokio::net::TcpListener::bind(addr).await?;
        let dir =
            env::var_os("RELAY_DATA").map(PathBuf::from).unwrap_or_else(|| "relay-data".into());
        (Mode::Standalone { invite, port: tcp.local_addr()?.port() }, dir, Some(tcp))
    };
    std::fs::create_dir_all(&dir)?;
    let db = store::open(&dir.join("relay.sqlite3"))
        .map_err(|_| anyhow::anyhow!("Cannot open Relay data in {}", dir.display()))?;
    let workspace = db.query_row("SELECT token FROM workspace WHERE id=1", [], |r| r.get(0))?;
    let vapid =
        if tcp.is_some() { Some(darude_web_push::Vapid::load_or_create(&dir)?) } else { None };
    let app = Rc::new(App {
        workspace,
        dir: dir.clone(),
        vapid,
        notify: RefCell::new(None),
        client: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(90))
            .build()?,
        previews: links::client(&mode),
        mode,
        db: RefCell::new(db),
        calls: RefCell::new(calls::Calls::load(&dir)?),
        here: RefCell::new(HashMap::new()),
        changed: watch::channel(Uuid::new_v4().to_string()).0,
    });
    calls::media::start(app.clone()).await;
    // Cancel ringing even if the caller disappears and no tab is polling.
    let timer = Rc::downgrade(&app);
    tokio::task::spawn_local(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let Some(app) = timer.upgrade() else { break };
            app.expire_calls();
        }
    });
    if let Some(socket) = socket {
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(socket)?;
        if env::var_os("DARUDE_PLATFORM_SOCKET").is_some() {
            api::register(app.clone(), darude_runtime::objects::Keys::open(&dir)?);
        }
        loop {
            serve(listener.accept().await?.0, app.clone());
        }
    }
    let listener = tcp.unwrap();
    println!("Relay Chat at http://{}  ({})", listener.local_addr()?, dir.display());
    loop {
        serve(listener.accept().await?.0, app.clone());
    }
}
