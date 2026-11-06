// static-site — serve a static website from a mounted volume.
//
// The grain holds no content: its manifest's `site` slot (fs.v1, read-only)
// is bind-mounted at /srv/site when a volume — or a subfolder of one — is
// shared into it, and this process serves that tree over the platform's
// HTTP socket. Read-only by construction: the slot asks for `read`, so the
// mount is kernel-enforced ro and the server can't change the site; edits
// go through the volume (the volumes UI, or an agent's writable share).
//
// Serving: GET/HEAD only. A directory serves its index.html (a directory
// asked for without a trailing slash redirects to one, so relative links
// resolve); a miss serves the site's own 404.html when it has one. Paths
// are percent-decoded and confined to the mount — `..` is refused and a
// symlink that resolves outside the site is a 404. Responses carry an ETag
// and `Cache-Control: no-cache`, so an edit shows on the next load while
// unchanged files revalidate as 304s. Bodies stream from disk.
//
// A native grain: it binds $DARUDE_HTTP_SOCKET itself and registers with
// the platform through serve_grain (it provides no capnp interface).

use std::convert::Infallible;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{anyhow, Result};
use darude_runtime::sessions::{
    serve_grain, GrainProfile, SessionContext, SessionFactory, SessionProvides,
};
use futures::TryStreamExt;
use http_body_util::{combinators::BoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;

type Body = BoxBody<Bytes, std::io::Error>;

/// Where the manifest mounts the `site` slot.
const DEFAULT_ROOT: &str = "/srv/site";

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let root = PathBuf::from(std::env::var("STATIC_SITE_ROOT").unwrap_or(DEFAULT_ROOT.into()));

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        // Nothing to provide or take over capnp: register so the platform
        // knows the grain is up, and serve HTTP.
        let factory: SessionFactory =
            std::rc::Rc::new(|_: SessionContext| Box::pin(async { Ok(SessionProvides::new()) }));
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_grain(factory, GrainProfile::default()).await {
                tracing::warn!("static-site: serve_grain ended: {e}");
            }
        });
        let path = std::env::var("DARUDE_HTTP_SOCKET")
            .map_err(|_| anyhow!("DARUDE_HTTP_SOCKET not set"))?;
        serve_http(&path, root).await
    })
}

async fn serve_http(path: &str, root: PathBuf) -> Result<()> {
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path).map_err(|e| anyhow!("bind {path}: {e}"))?;
    tracing::info!(socket = %path, root = %root.display(), "static-site: serving");
    loop {
        let (stream, _) = listener.accept().await?;
        let root = root.clone();
        tokio::task::spawn_local(async move {
            let svc = service_fn(move |req| handle(root.clone(), req));
            if let Err(e) = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await
            {
                tracing::debug!("static-site conn: {e}");
            }
        });
    }
}

/// What a request path names in the site.
#[derive(Debug, PartialEq)]
enum Resolved {
    /// A file to serve.
    File(PathBuf),
    /// A directory asked for without its trailing slash: redirect here.
    Redirect(String),
    /// Nothing (or something outside the site).
    Missing,
}

/// Map a URL path onto the site under `root`, confined to it.
fn resolve(root: &Path, url_path: &str) -> Resolved {
    let Some(decoded) = percent_decode(url_path) else { return Resolved::Missing };
    let mut rel = PathBuf::new();
    for seg in decoded.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Resolved::Missing,
            s if s.contains('\0') || s.contains('\\') => return Resolved::Missing,
            s => rel.push(s),
        }
    }
    // Belt and braces: what's left must be plain names.
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Resolved::Missing;
    }
    let candidate = root.join(&rel);
    let Ok(real_root) = root.canonicalize() else { return Resolved::Missing };
    let Ok(real) = candidate.canonicalize() else { return Resolved::Missing };
    if !real.starts_with(&real_root) {
        return Resolved::Missing; // a symlink out of the site
    }
    if real.is_dir() {
        if !url_path.ends_with('/') {
            return Resolved::Redirect(format!("{url_path}/"));
        }
        let index = real.join("index.html");
        return if index.is_file() { Resolved::File(index) } else { Resolved::Missing };
    }
    if real.is_file() {
        Resolved::File(real)
    } else {
        Resolved::Missing
    }
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Content-Type by extension; unknown types are opaque bytes.
fn content_type(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" | "md" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// A weak validator from size + mtime: changes whenever the file does.
fn etag(meta: &std::fs::Metadata) -> String {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("W/\"{:x}-{:x}\"", meta.len(), mtime)
}

async fn handle(root: PathBuf, req: Request<Incoming>) -> Result<Response<Body>, Infallible> {
    Ok(respond(&root, req.method(), req.uri().path(), req.headers()).await)
}

async fn respond(
    root: &Path,
    method: &Method,
    path: &str,
    headers: &hyper::HeaderMap,
) -> Response<Body> {
    if method != Method::GET && method != Method::HEAD {
        return text(StatusCode::METHOD_NOT_ALLOWED, "a static site serves GET and HEAD only");
    }
    if !site_present(root) {
        return html(StatusCode::OK, NOT_BOUND_HTML);
    }
    match resolve(root, path) {
        Resolved::Redirect(to) => Response::builder()
            .status(StatusCode::MOVED_PERMANENTLY)
            .header(header::LOCATION, to)
            .body(empty())
            .expect("redirect"),
        Resolved::File(file) => serve_file(&file, StatusCode::OK, method, headers).await,
        Resolved::Missing => match resolve(root, "/404.html") {
            Resolved::File(file) => serve_file(&file, StatusCode::NOT_FOUND, method, headers).await,
            _ => text(StatusCode::NOT_FOUND, "not found"),
        },
    }
}

/// Whether anything is mounted: an unbound slot leaves the mount point
/// missing or empty.
fn site_present(root: &Path) -> bool {
    std::fs::read_dir(root).map(|mut d| d.next().is_some()).unwrap_or(false)
}

async fn serve_file(
    file: &Path,
    status: StatusCode,
    method: &Method,
    headers: &hyper::HeaderMap,
) -> Response<Body> {
    let Ok(meta) = tokio::fs::metadata(file).await else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    let tag = etag(&meta);
    let builder = Response::builder()
        .header(header::CONTENT_TYPE, content_type(file))
        .header(header::ETAG, &tag)
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == tag || t.trim() == "*"));
    if fresh && status == StatusCode::OK {
        return builder.status(StatusCode::NOT_MODIFIED).body(empty()).expect("304");
    }
    let builder = builder.status(status).header(header::CONTENT_LENGTH, meta.len());
    if method == Method::HEAD {
        return builder.body(empty()).expect("head");
    }
    match tokio::fs::File::open(file).await {
        Ok(f) => {
            let stream = tokio_util::io::ReaderStream::new(f).map_ok(Frame::data);
            builder.body(BodyExt::boxed(StreamBody::new(stream))).expect("file")
        }
        Err(e) => text(StatusCode::INTERNAL_SERVER_ERROR, &format!("read failed: {e}")),
    }
}

fn empty() -> Body {
    Full::new(Bytes::new()).map_err(|never| match never {}).boxed()
}

fn text(status: StatusCode, msg: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"))
        .body(Full::new(Bytes::from(msg.to_string())).map_err(|never| match never {}).boxed())
        .expect("text")
}

fn html(status: StatusCode, body: &'static str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"))
        .body(
            Full::new(Bytes::from_static(body.as_bytes())).map_err(|never| match never {}).boxed(),
        )
        .expect("html")
}

const NOT_BOUND_HTML: &str = r#"<!doctype html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Static Site</title>
<style>body{font:16px/1.5 system-ui,sans-serif;max-width:40rem;margin:3rem auto;padding:0 1rem;color:#222}
code{background:#f2f2f2;padding:.1em .3em;border-radius:3px}</style></head>
<body><h1>No site yet</h1>
<p>This grain serves a static website from a volume, and none is shared into it (or the one
shared is empty).</p>
<ol><li>Create a volume (or pick one) and put your site's files in it — an <code>index.html</code>
at the top, plus whatever it links to.</li>
<li>Share the volume — or just the folder holding the site — into this grain's
<code>site</code> slot. Read access is enough.</li>
<li>Restart this grain. The volume is mounted when it starts.</li></ol>
<p>After that, edits to the files show on the next page load; no restart needed.</p>
</body></html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh scratch site: index.html, about/index.html, docs/ (no
    /// index), a.css, and a symlink pointing out of the site.
    fn site() -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "static-site-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("site");
        std::fs::create_dir_all(root.join("about")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("index.html"), "home").unwrap();
        std::fs::write(root.join("about/index.html"), "about").unwrap();
        std::fs::write(root.join("a b.css"), "body{}").unwrap();
        std::fs::write(base.join("secret.txt"), "outside").unwrap();
        std::os::unix::fs::symlink(base.join("secret.txt"), root.join("leak.txt")).unwrap();
        root
    }

    #[test]
    fn paths_resolve_inside_the_site_only() {
        let root = site();
        let real = |p: &str| root.canonicalize().unwrap().join(p);
        assert_eq!(resolve(&root, "/"), Resolved::File(real("index.html")));
        assert_eq!(resolve(&root, "/about/"), Resolved::File(real("about/index.html")));
        assert_eq!(resolve(&root, "/about"), Resolved::Redirect("/about/".into()));
        assert_eq!(resolve(&root, "/a%20b.css"), Resolved::File(real("a b.css")));
        // A directory without an index, a miss, traversal, a symlink out.
        assert_eq!(resolve(&root, "/docs/"), Resolved::Missing);
        assert_eq!(resolve(&root, "/nope.html"), Resolved::Missing);
        assert_eq!(resolve(&root, "/../secret.txt"), Resolved::Missing);
        assert_eq!(resolve(&root, "/%2e%2e/secret.txt"), Resolved::Missing);
        assert_eq!(resolve(&root, "/leak.txt"), Resolved::Missing);
    }

    #[test]
    fn types_follow_extensions() {
        assert_eq!(content_type(Path::new("x/index.HTML")), "text/html; charset=utf-8");
        assert_eq!(content_type(Path::new("p.jpeg")), "image/jpeg");
        assert_eq!(content_type(Path::new("noext")), "application/octet-stream");
    }

    #[tokio::test]
    async fn serving_revalidates_falls_back_to_404_html_and_explains_an_empty_mount() {
        let root = site();
        let none = hyper::HeaderMap::new();
        let r = respond(&root, &Method::GET, "/", &none).await;
        assert_eq!(r.status(), StatusCode::OK);
        let tag = r.headers()[header::ETAG].clone();
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-cache");
        let body = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"home");

        let mut cond = hyper::HeaderMap::new();
        cond.insert(header::IF_NONE_MATCH, tag);
        assert_eq!(
            respond(&root, &Method::GET, "/", &cond).await.status(),
            StatusCode::NOT_MODIFIED
        );

        assert_eq!(respond(&root, &Method::GET, "/x", &none).await.status(), StatusCode::NOT_FOUND);
        std::fs::write(root.join("404.html"), "custom miss").unwrap();
        let r = respond(&root, &Method::GET, "/x", &none).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(&r.into_body().collect().await.unwrap().to_bytes()[..], b"custom miss");

        assert_eq!(
            respond(&root, &Method::POST, "/", &none).await.status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        let empty = root.parent().unwrap().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let r = respond(&empty, &Method::GET, "/", &none).await;
        let body = r.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("No site yet"));
    }
}
