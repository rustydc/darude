use super::*;
use darude_runtime::rights::owner;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    HeaderMap, Method, Request, Response,
};
use hyper_util::rt::TokioIo;
use std::convert::Infallible;

#[derive(Deserialize)]
struct Start {
    client_id: String,
    #[serde(default)]
    secret: String,
    modes: auth::Modes,
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum Action {
    Calendars,
    Cancel,
    Pin { service: String, id: String },
    Disconnect,
}
fn status(b: &Bridge) -> Value {
    json!({"connected": b.state.credentials.is_some(),
        "account": b.state.account.as_ref().map(|a|&a.email),
        "client": b.state.credentials.as_ref().map(|c|&c.client_id),
        "modes":b.modes(),"calendar":b.state.calendar,"drive":b.state.drive,"sheets":b.state.sheets})
}
fn header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .context("Update Darude to a version with OAuth callbacks.")
}

async fn action(b: &mut Bridge, path: &str, h: &HeaderMap, data: &[u8]) -> Result<Value> {
    match path {
        "/_oauth/config" => {
            let mut info = status(b);
            info["redirect"] = json!(header(h, "x-darude-oauth-redirect")?);
            return Ok(info);
        }
        "/_oauth/begin" => {
            let s: Start = serde_json::from_slice(data).context("Invalid client settings.")?;
            let url = b.begin(
                header(h, "x-darude-oauth-state")?,
                header(h, "x-darude-oauth-redirect")?,
                s.client_id.trim(),
                s.secret.trim(),
                s.modes,
            )?;
            return Ok(json!({"url":url}));
        }
        "/_oauth/poll" => {
            if h.contains_key("x-darude-oauth-denied") {
                b.login = None;
                bail!("Google sign-in was declined. Your previous settings are unchanged.");
            }
            let state = header(h, "x-darude-oauth-state")?;
            if !h.contains_key("x-darude-oauth-code") {
                return Ok(json!({"waiting":true}));
            }
            b.finish(state, header(h, "x-darude-oauth-code")?).await?;
        }
        "/action" => match serde_json::from_slice(data).context("Invalid request.")? {
            Action::Calendars => return b.calendars().await,
            Action::Pin { service, id } => b.pin(&service, id.trim()).await?,
            Action::Cancel => b.login = None,
            Action::Disconnect => b.disconnect()?,
        },
        _ => bail!("Invalid request."),
    }
    Ok(status(b))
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
            "default-src 'self'; base-uri 'none'; object-src 'none'; form-action 'none'",
        )
        .body(Full::new(body.into()))
        .unwrap()
}
fn json_reply(code: u16, v: Value) -> Response<Full<Bytes>> {
    reply(code, "application/json", v.to_string())
}

async fn route(app: App, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let (p, body) = req.into_parts();
    let rights = header(&p.headers, "x-darude-permissions")
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .collect::<Vec<_>>();
    if !owner(&rights) {
        return reply(
            403,
            "text/plain; charset=utf-8",
            "Only the owner can configure Google Bridge. Use your grant through the API.",
        );
    }
    match (&p.method, p.uri.path()) {
        (&Method::GET, "/" | "/index.html") => {
            reply(200, "text/html; charset=utf-8", include_str!("../assets/index.html"))
        }
        (&Method::GET, "/app.css") => reply(200, "text/css", include_str!("../assets/app.css")),
        (&Method::GET, "/app.js") => {
            reply(200, "text/javascript", include_str!("../assets/app.js"))
        }
        (&Method::GET, "/icon.svg") => reply(200, "image/svg+xml", include_str!("../icon.svg")),
        (&Method::POST, path)
            if header(&p.headers, "content-type").ok() == Some("application/json")
                && p.headers.get("x-oauth-flow").is_some_and(|v| v == "1") =>
        {
            let Ok(bytes) = Limited::new(body, 16384).collect().await else {
                return json_reply(413, json!({"error":"Request too large."}));
            };
            let mut b = app.lock().await;
            match action(&mut b, path, &p.headers, &bytes.to_bytes()).await {
                Ok(v) => json_reply(200, v),
                Err(e) => json_reply(400, json!({"error":e.to_string()})),
            }
        }
        _ => json_reply(403, json!({"error":"Access denied."})),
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
