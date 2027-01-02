//! Only the owner can establish a session or choose a source/destination.
//! Secrets and even the list of available households stay off shared surfaces.
use super::*;
use darude_runtime::rights::{allows, owner};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    Method, Request, Response,
};
use hyper_util::rt::TokioIo;
use std::convert::Infallible;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum Action {
    Begin,
    Finish { url: String },
    Frames,
    SelectFrame { id: String },
    Lists,
    SelectList { id: String },
    Targets,
    Preview { id: String },
    Connect { id: String, code: String },
    Run,
    Resolve { decision: sync::Decision },
    Automatic { enabled: bool },
    Unpair,
    Disconnect,
}

impl Bridge {
    fn status(&self) -> Value {
        let link = self.state.link.as_ref().map(sync::Link::status);
        json!({"owner":true,"connected":self.state.auth.is_some(),"frame":self.state.frame,"list":self.state.list,
            "link":link,"error":self.error})
    }
    async fn action(&mut self, op: Action) -> Result<Value> {
        self.healthy()?;
        match op {
            Action::Begin => return Ok(json!({"url":self.begin()?})),
            Action::Finish { url } => {
                self.finish(&url).await?;
                self.error = None;
            }
            Action::Frames => return Ok(json!({"choices":self.frames().await?})),
            Action::SelectFrame { id } => {
                ensure!(self.state.frame.is_none(), "This bridge is already bound to a frame.");
                let f = self
                    .frames()
                    .await?
                    .into_iter()
                    .find(|c| c.id == id)
                    .context("Frame unavailable.")?;
                self.state.frame = Some(f);
            }
            Action::Lists => return Ok(json!({"choices":self.lists().await?})),
            Action::SelectList { id } => {
                ensure!(self.state.list.is_none(), "This bridge is already bound to a list.");
                let list = self
                    .lists()
                    .await?
                    .into_iter()
                    .find(|c| c.id == id)
                    .context("List unavailable.")?;
                self.state.list = Some(list);
            }
            Action::Targets => {
                let choices: Vec<_> = self.targets().await?.into_iter().map(|t| t.choice).collect();
                return Ok(json!({"choices":choices}));
            }
            Action::Preview { id } => return self.preview(&id, None).await,
            Action::Connect { id, code } => {
                self.preview(&id, Some(&code)).await?;
                self.error = None;
            }
            Action::Run => {
                self.synchronize(None).await?;
                self.error = None;
            }
            Action::Resolve { decision } => {
                self.synchronize(Some(decision)).await?;
                self.error = None;
            }
            Action::Automatic { enabled } => {
                self.state.link.as_mut().context("Pair a list first.")?.enabled = enabled
            }
            Action::Unpair => {
                self.state.link = None;
                self.error = None;
            }
            Action::Disconnect => {
                self.state.auth = None;
                self.login = None;
                if let Some(link) = &mut self.state.link {
                    link.enabled = false;
                }
                self.error = None;
            }
        }
        self.save()?;
        Ok(self.status())
    }
}

fn reply(code: u16, mime: &str, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    Response::builder()
        .status(code)
        .header("content-type", mime)
        .header("cache-control", "no-store")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff")
        .header(
            "content-security-policy",
            "default-src 'self'; object-src 'none'; base-uri 'none'; form-action 'none'",
        )
        .body(Full::new(body.into()))
        .unwrap()
}
fn answer(code: u16, v: Value) -> Response<Full<Bytes>> {
    reply(code, "application/json", v.to_string())
}

async fn route(app: App, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let rights: Vec<_> = req
        .headers()
        .get("x-darude-permissions")
        .and_then(|s| s.to_str().ok())
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .collect();
    let admin = owner(&rights);
    let lists = allows(&rights, "lists") || allows(&rights, "edit-lists");
    match (req.method(), req.uri().path()) {
        (&Method::GET, "/" | "/index.html") => {
            reply(200, "text/html; charset=utf-8", include_str!("../assets/index.html"))
        }
        (&Method::GET, "/app.js") => {
            reply(200, "text/javascript", include_str!("../assets/app.js"))
        }
        (&Method::GET, "/app.css") => reply(200, "text/css", include_str!("../assets/app.css")),
        (&Method::GET, "/icon.svg") => reply(200, "image/svg+xml", include_str!("../icon.svg")),
        (&Method::GET, "/status") => {
            let b = app.lock().await;
            answer(200, if admin { b.status() } else { json!({"owner":false,"canRead":lists}) })
        }
        (&Method::GET, "/items") if lists => {
            let mut b = app.lock().await;
            match b.items().await {
                Ok(items) => {
                    answer(200, json!({"items":items,"name":b.state.list.as_ref().unwrap().name}))
                }
                Err(_) => answer(503, json!({"error":"This list is unavailable."})),
            }
        }
        (&Method::POST, "/action")
            if admin
                && req.headers().get("content-type").is_some_and(|h| h == "application/json") =>
        {
            let Ok(bytes) = Limited::new(req.into_body(), 16384).collect().await else {
                return answer(413, json!({"error":"Request too large."}));
            };
            let Ok(op) = serde_json::from_slice::<Action>(&bytes.to_bytes()) else {
                return answer(400, json!({"error":"Invalid request."}));
            };
            let mut bridge = app.lock().await;
            let sync = matches!(op, Action::Connect { .. } | Action::Run | Action::Resolve { .. });
            match bridge.action(op).await {
                Ok(v) => answer(200, v),
                Err(e) => {
                    if sync {
                        bridge.error = Some(e.to_string());
                    }
                    answer(400, json!({"error":e.to_string()}))
                }
            }
        }
        _ => answer(403, json!({"error":"Access denied."})),
    }
}

pub async fn serve(app: App) -> Result<()> {
    let path = std::env::var("DARUDE_HTTP_SOCKET")?;
    let _ = fs::remove_file(&path);
    let listener = tokio::net::UnixListener::bind(path)?;
    loop {
        let (stream, _) = listener.accept().await?;
        let app = app.clone();
        tokio::task::spawn_local(async move {
            let service = hyper::service::service_fn(move |req| {
                let app = app.clone();
                async move { Ok::<_, Infallible>(route(app, req).await) }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}
