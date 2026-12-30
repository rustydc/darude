mod volume;

use darude_runtime::{
    rights::allows,
    self_,
    sessions::{serve_sessions, SessionFactory, SessionProvides},
};
use futures::{channel::mpsc, SinkExt};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, Limited, StreamBody};
use hyper::{
    body::{Bytes, Frame, Incoming},
    Method, Request, Response,
};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::{cell::RefCell, collections::HashMap, convert::Infallible, env, io, rc::Rc};
use tokio::net::UnixListener;
use volume::Volume;

const CHUNK: usize = 4 * 1024 * 1024;
type Reply = Response<UnsyncBoxBody<Bytes, io::Error>>;
type Result<T> = std::result::Result<T, Error>;
type App = Rc<RefCell<Option<self_::Client>>>;

#[derive(Debug)]
enum Error {
    Denied,
    Invalid,
    NotFound,
    Unavailable,
    Large,
    Conflict,
    Changed,
    Storage,
}

impl From<capnp::Error> for Error {
    fn from(_: capnp::Error) -> Self {
        Self::Storage
    }
}
impl From<std::str::Utf8Error> for Error {
    fn from(_: std::str::Utf8Error) -> Self {
        Self::Invalid
    }
}

impl Error {
    fn response(self) -> Reply {
        let (code, msg) = match self {
            Self::Denied => (403, "You need edit access to Drive and write access on this volume."),
            Self::Invalid => (400, "Invalid request or file name."),
            Self::NotFound => (404, "This volume or file is no longer available."),
            Self::Unavailable => (503, "Connecting to Darude. Try refreshing in a moment."),
            Self::Large => (413, "Upload chunk too large."),
            Self::Conflict => {
                (409, "Could not save. Check for an existing name or choose another location.")
            }
            Self::Changed => (409, "The file changed during transfer. Try again."),
            Self::Storage => (502, "Could not access this item. Check the path and volume access."),
        };
        respond(code, "application/json", json!({"error":msg}).to_string())
    }
}

fn headers(code: u16, mime: &str) -> hyper::http::response::Builder {
    Response::builder()
        .status(code)
        .header("content-type", mime)
        .header("cache-control", "private, no-store")
        .header("x-content-type-options", "nosniff")
        .header("referrer-policy", "no-referrer")
}

fn respond(code: u16, mime: &str, data: impl Into<Bytes>) -> Reply {
    const POLICY: &str = "default-src 'self'; font-src 'self' data: blob:; \
        img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; \
        object-src 'none'; base-uri 'none'; form-action 'none'";
    headers(code, mime)
        .header("content-security-policy", POLICY)
        .body(Full::new(data.into()).map_err(|e| match e {}).boxed_unsync())
        .unwrap()
}

fn json_reply(value: Value) -> Reply {
    respond(200, "application/json", value.to_string())
}

fn mime(file: &str) -> &'static str {
    match file.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

// Single HTTP byte range, represented as a half-open interval.
fn range(s: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = s.strip_prefix("bytes=")?.split_once('-')?;
    let (a, b) = if start.is_empty() {
        (size.saturating_sub(end.parse().ok()?), size)
    } else {
        (
            start.parse().ok()?,
            if end.is_empty() {
                size
            } else {
                size.min(end.parse::<u64>().ok()?.saturating_add(1))
            },
        )
    };
    (a < b).then_some((a, b))
}

async fn download(v: Volume, file: String, inline: bool, requested: &str) -> Result<Reply> {
    let info = v.stat(&file).await?;
    if info["kind"] != "file" {
        return Err(Error::Invalid);
    }
    let size = info["size"].as_u64().ok_or(Error::Invalid)?;
    let mime = if inline { mime(&file) } else { "application/octet-stream" };
    let builder;
    let (mut offset, end) = if requested.is_empty() {
        builder = headers(200, mime);
        (0, size)
    } else if let Some((a, b)) = range(requested, size) {
        builder = headers(206, mime).header("content-range", format!("bytes {a}-{}/{size}", b - 1));
        (a, b)
    } else {
        let mut reply = respond(416, "text/plain", "");
        reply.headers_mut().insert("content-range", format!("bytes */{size}").parse().unwrap());
        return Ok(reply);
    };
    let name = file.rsplit('/').next().unwrap_or("file");
    let encoded =
        form_urlencoded::byte_serialize(name.as_bytes()).collect::<String>().replace('+', "%20");
    let disposition = if mime == "application/octet-stream" { "attachment" } else { "inline" };
    let (mut tx, rx) = mpsc::channel(1);
    let reply = builder
        .header("content-length", end - offset)
        .header("accept-ranges", "bytes")
        .header(
            "content-security-policy",
            "default-src 'none'; object-src 'self'; base-uri 'none'; form-action 'none'",
        )
        .header("content-disposition", format!("{disposition}; filename*=UTF-8''{encoded}"))
        .body(StreamBody::new(rx).boxed_unsync())
        .unwrap();
    tokio::task::spawn_local(async move {
        while offset < end {
            let count = (end - offset).min(CHUNK as u64) as u32;
            let Ok(bytes) = v.read(&file, offset, count).await else {
                let _ = tx.send(Err(io::Error::other("read interrupted"))).await;
                break;
            };
            if tx.send(Ok(Frame::data(Bytes::from(bytes)))).await.is_err() {
                break;
            }
            offset += count as u64;
        }
    });
    Ok(reply)
}

async fn route(app: App, req: Request<Incoming>) -> Result<Reply> {
    let header = |name: &str| req.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    let user = header("x-darude-user-id");
    let rights: Vec<_> = header("x-darude-permissions").split(',').map(str::trim).collect();
    let edit = allows(&rights, "edit");
    if user.is_empty() || !(edit || allows(&rights, "view")) {
        return Err(Error::Denied);
    }
    let op = req.uri().path();
    let get = req.method() == Method::GET;
    if get && !op.starts_with("/api/") {
        if op == "/pdf.worker.mjs" {
            // Only the isolated PDF worker needs WebAssembly for its local image codecs.
            let mut worker =
                respond(200, "text/javascript", &include_bytes!("../assets/pdf.worker.mjs")[..]);
            worker.headers_mut().insert(
                "content-security-policy",
                "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'"
                    .parse()
                    .unwrap(),
            );
            return Ok(worker);
        }
        let (mime, data): (&str, &[u8]) = match op {
            "/" | "/index.html" => {
                ("text/html; charset=utf-8", include_bytes!("../assets/index.html"))
            }
            "/drive.js" => ("text/javascript", include_bytes!("../assets/drive.js")),
            "/reader.mjs" => ("text/javascript", include_bytes!("../assets/reader.mjs")),
            "/reader.css" => ("text/css", include_bytes!("../assets/reader.css")),
            "/openjpeg.wasm" => ("application/wasm", include_bytes!("../assets/openjpeg.wasm")),
            "/jbig2.wasm" => ("application/wasm", include_bytes!("../assets/jbig2.wasm")),
            "/qcms_bg.wasm" => ("application/wasm", include_bytes!("../assets/qcms_bg.wasm")),
            "/drive.css" => ("text/css", include_bytes!("../assets/drive.css")),
            "/icon.svg" => ("image/svg+xml", include_bytes!("../icon.svg")),
            "/inter.woff2" => ("font/woff2", include_bytes!("../../whiteboard/assets/inter.woff2")),
            "/licenses.txt" => {
                ("text/plain; charset=utf-8", include_bytes!("../assets/licenses.txt"))
            }
            _ => return Err(Error::NotFound),
        };
        return Ok(respond(200, mime, data));
    }
    if !get
        && (req.method() != Method::POST
            || !edit
            || header("content-type").split(';').next() != Some("application/octet-stream")
            || matches!(header("sec-fetch-site"), "same-site" | "cross-site"))
    {
        return Err(Error::Denied);
    }
    let me = app.borrow().clone().ok_or(Error::Unavailable)?;
    let volumes = volume::volumes(me, edit).await?;
    if get && op == "/api/volumes" {
        let drives: Vec<_> =
            volumes.iter().map(|v| json!({"id":v.id,"name":v.name,"write":v.write})).collect();
        return Ok(json_reply(json!({"volumes":drives,"user":user,"edit":edit})));
    }
    let args: HashMap<_, _> =
        form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let arg = |k: &str| args.get(k).map(String::as_str).unwrap_or("");
    let v = volumes.into_iter().find(|v| v.id == arg("id")).ok_or(Error::NotFound)?;
    let path = arg("path");
    if get {
        return Ok(json_reply(match op {
            "/api/list" => v.list(path, arg("token")).await?,
            "/api/stat" => v.stat(path).await?,
            "/api/search" => v.search(arg("query")).await?,
            "/api/usage" => v.usage().await?,
            "/api/file" => {
                return download(v, path.to_string(), arg("inline") == "1", header("range")).await
            }
            _ => return Err(Error::NotFound),
        }));
    }
    if !v.write {
        return Err(Error::Denied);
    }
    match op {
        "/api/mkdir" => v.mkdir(path).await?,
        "/api/remove" => v.remove(path, arg("recursive") == "1").await?,
        "/api/rename" => v.rename(path, arg("to")).await?,
        "/api/upload" => {
            let transfer = arg("transfer").parse().map_err(|_| Error::Invalid)?;
            let offset = arg("offset").parse().map_err(|_| Error::Invalid)?;
            let bytes = Limited::new(req.into_body(), CHUNK)
                .collect()
                .await
                .map_err(|_| Error::Large)?
                .to_bytes();
            v.upload(path, transfer, offset, arg("last") == "1", &bytes).await?;
        }
        _ => return Err(Error::NotFound),
    }
    Ok(json_reply(json!({"ok":true})))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tokio::task::LocalSet::new().run_until(run()).await
}

async fn run() -> anyhow::Result<()> {
    let app: App = Rc::new(RefCell::new(None));
    let session = app.clone();
    let factory: SessionFactory = Rc::new(move |mut ctx| {
        if ctx.is_platform {
            session.replace(ctx.requires.take("self"));
        }
        Box::pin(async { Ok(SessionProvides::new()) })
    });
    tokio::task::spawn_local(async move {
        if let Err(e) = serve_sessions(factory).await {
            eprintln!("Drive registration failed: {e}");
        }
    });
    let socket = env::var("DARUDE_HTTP_SOCKET")?;
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(socket)?;
    loop {
        let (stream, _) = listener.accept().await?;
        let app = app.clone();
        tokio::task::spawn_local(async move {
            let service = hyper::service::service_fn(move |req| {
                let app = app.clone();
                async move { Ok::<_, Infallible>(route(app, req).await.unwrap_or_else(Error::response)) }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_reads() {
        assert_eq!(range("bytes=3-5", 10), Some((3, 6)));
        assert_eq!(range("bytes=3-", 10), Some((3, 10)));
        assert_eq!(range("bytes=-4", 10), Some((6, 10)));
        assert_eq!(range("bytes=3-55", 10), Some((3, 10)));
        for s in ["bytes=-0", "bytes=4-3", "bytes=10-", "bytes=1-2,4-5"] {
            assert_eq!(range(s, 10), None);
        }
    }

    #[test]
    fn active_content_is_attachment_only() {
        for ext in ["html", "svg", "js", "xml", "xhtml"] {
            assert_eq!(mime(&format!("x.{ext}")), "application/octet-stream");
        }
    }
}
