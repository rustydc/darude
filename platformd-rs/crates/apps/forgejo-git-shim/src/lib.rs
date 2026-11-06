// Reusable git smart-HTTP ↔ forgejo.v1 translation core, multi-repo.
//
// Speaks Git's stateless smart-HTTP protocol on a local listener and
// forwards each request to the matching repo's `forgejo.v1` cap:
//   GET  …/info/refs?service=<svc>  -> gitInfoRefs(svc, proto)
//   POST …/<svc>                    -> gitRpc(svc, body, proto)
// <svc> is git-upload-pack (fetch/clone) or git-receive-pack (push). The
// cap's upstream status / Content-Type / body are relayed to git verbatim.
//
// Multiple repos are routed by the "owner/repo" prefix of the URL (with a
// single repo the prefix is ignored — clone from anything). A discovery
// endpoint at `GET /` and `GET /_darude/repos` lists what's bound, so the
// container can find its repos. The set is held in `Repos`, populated
// asynchronously (the workspace-init sidecar fills it once the caps arrive
// via serve_sessions `requires`), read per request.

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::cell::RefCell;
use std::rc::Rc;

// forgejo.v1 is generated here (build.rs) and re-exported as the shared home
// for the interface — the provider bridge + workspace-init link it, the
// platform doesn't. The self-contained CGR is exposed so the bridge can ship it
// at handshake.
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod forgejo_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/forgejo_v1_capnp.rs"));
}
pub use forgejo_v1_capnp::forgejo_v1;
pub const FORGEJO_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/forgejo-v1.schema.bin"));

/// A repo bound into the workspace: its `forgejo.v1` cap plus the metadata
/// the container needs to find and clone it.
#[derive(Clone)]
pub struct RepoEntry {
    /// Canonical "owner/repo" (from getRepo().full_name) — the routing key.
    pub name: String,
    pub default_branch: String,
    /// Where the container's git clones from, e.g.
    /// `http://127.0.0.1:9419/owner/repo.git`.
    pub clone_url: String,
    pub cap: forgejo_v1::Client,
}

/// The set of repos bound into the workspace, shared with the HTTP server.
/// Populated by the sidecar after the caps arrive; read per request so a
/// rebind shows up without a restart.
#[derive(Clone, Default)]
pub struct Repos {
    inner: Rc<RefCell<Vec<RepoEntry>>>,
}

impl Repos {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the whole set (the sidecar rebuilds it on each bind).
    pub fn replace(&self, entries: Vec<RepoEntry>) {
        *self.inner.borrow_mut() = entries;
    }

    pub fn len(&self) -> usize {
        self.inner.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.borrow().is_empty()
    }

    /// Resolve a request path to a repo cap. With exactly one repo the
    /// path is ignored (clone from anything); with several, route on the
    /// "owner/repo" prefix.
    fn resolve(&self, path: &str) -> Option<forgejo_v1::Client> {
        let repos = self.inner.borrow();
        if repos.len() == 1 {
            return Some(repos[0].cap.clone());
        }
        let key = repo_key(path)?;
        repos.iter().find(|r| r.name == key).map(|r| r.cap.clone())
    }

    /// Machine-readable discovery: the list the container reads (HTTP
    /// `/_darude/repos`, or the file the sidecar writes).
    pub fn discovery_json(&self) -> String {
        let repos = self.inner.borrow();
        let arr: Vec<_> = repos
            .iter()
            .map(|r| {
                serde_json::json!({
                    "name": r.name,
                    "default_branch": r.default_branch,
                    "clone_url": r.clone_url,
                })
            })
            .collect();
        serde_json::to_string_pretty(&serde_json::json!({ "repos": arr }))
            .unwrap_or_else(|_| "{\"repos\":[]}".into())
    }
}

/// Fill a forgejo.v1 FileContent's contents: `text` when the bytes are a
/// text file (sniff_mime says text/plain), else `file`, typed.
pub fn set_file_contents(mut dest: forgejo_v1::file_content::Builder, name: &str, data: &[u8]) {
    let mime = sniff_mime(data);
    match (mime, std::str::from_utf8(data)) {
        ("text/plain", Ok(text)) => dest.set_text(text),
        _ => {
            let mut file = dest.init_file();
            file.set_mime_type(mime);
            file.set_file_name(name);
            file.set_data(data);
        }
    }
}

/// A forgejo.v1 PutFileRequest's new contents, as bytes.
pub fn put_file_bytes(req: forgejo_v1::put_file_request::Reader) -> capnp::Result<Vec<u8>> {
    use forgejo_v1::put_file_request::Which;
    Ok(match req.which()? {
        Which::Text(t) => t?.as_bytes().to_vec(),
        Which::File(f) => f?.get_data()?.to_vec(),
    })
}

/// The MIME type for a repository file's bytes (forgejo.v1 FileContent).
/// Neither forge reports one, and an agent handles a blob by its type —
/// an image is shown, text is read — so sniff: the common image formats
/// and PDF by their magic bytes, valid UTF-8 without NULs as text, the
/// rest as opaque bytes.
pub fn sniff_mime(data: &[u8]) -> &'static str {
    const MAGIC: &[(&[u8], &str)] = &[
        (b"\x89PNG\r\n\x1a\n", "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF87a", "image/gif"),
        (b"GIF89a", "image/gif"),
        (b"%PDF-", "application/pdf"),
    ];
    if let Some((_, m)) = MAGIC.iter().find(|(sig, _)| data.starts_with(sig)) {
        return m;
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return "image/webp";
    }
    if !data.contains(&0) && std::str::from_utf8(data).is_ok() {
        return "text/plain";
    }
    "application/octet-stream"
}

/// Extract the "owner/repo" routing key from a git smart-HTTP path:
/// `/owner/repo.git/info/refs` or `/owner/repo/git-upload-pack` →
/// "owner/repo".
pub fn repo_key(path: &str) -> Option<String> {
    let p = path.strip_prefix('/').unwrap_or(path);
    let base = p
        .strip_suffix("/info/refs")
        .or_else(|| p.strip_suffix("/git-upload-pack"))
        .or_else(|| p.strip_suffix("/git-receive-pack"))?;
    let base = base.strip_suffix(".git").unwrap_or(base);
    if base.is_empty() {
        None
    } else {
        Some(base.to_string())
    }
}

/// Serve git smart-HTTP for a set of repos, plus discovery at `GET /` and
/// `GET /_darude/repos`. Runs on the caller's `LocalSet` (capnp caps are
/// `!Send`).
pub async fn serve(listener: tokio::net::TcpListener, repos: Repos) -> anyhow::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let repos = repos.clone();
        let io = TokioIo::new(stream);
        tokio::task::spawn_local(async move {
            let svc = service_fn(move |req| route(repos.clone(), req));
            if let Err(e) = http1::Builder::new().serve_connection(io, svc).await {
                tracing::debug!("git-shim conn: {e}");
            }
        });
    }
}

async fn route(
    repos: Repos,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let path = req.uri().path().to_string();
    if req.method() == Method::GET && (path == "/" || path == "/_darude/repos") {
        return Ok(json_resp(repos.discovery_json()));
    }
    let cap = repos.resolve(&path);
    if cap.is_none() && !repos.is_empty() {
        return Ok(err_resp(
            StatusCode::NOT_FOUND,
            "no such repo; GET /_darude/repos for the list",
        ));
    }
    // None only when nothing is bound yet → handle() 503s.
    handle(cap, req).await
}

/// The two git smart-HTTP services we relay. Whitelisted so a stray URL
/// can never drive an arbitrary `service` value into the cap.
fn valid_service(s: &str) -> bool {
    matches!(s, "git-upload-pack" | "git-receive-pack")
}

fn full(b: impl Into<Bytes>) -> Full<Bytes> {
    Full::new(b.into())
}

fn json_resp(body: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(full(body))
        .expect("build json response")
}

/// Build a smart-HTTP response: upstream status + Content-Type + body,
/// plus the no-cache headers git's own http-backend sets.
fn git_resp(status: u16, content_type: &str, body: Vec<u8>) -> Response<Full<Bytes>> {
    let mut b = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
        .header("Expires", "Fri, 01 Jan 1980 00:00:00 GMT")
        .header("Pragma", "no-cache")
        .header("Cache-Control", "no-cache, max-age=0, must-revalidate");
    if !content_type.is_empty() {
        b = b.header(hyper::header::CONTENT_TYPE, content_type);
    }
    b.body(full(body)).expect("build response")
}

fn err_resp(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    Response::builder().status(status).body(full(msg.to_owned())).expect("build error response")
}

/// `?service=git-upload-pack` -> "git-upload-pack".
fn service_from_query(query: &str) -> Option<String> {
    query.split('&').find_map(|kv| kv.strip_prefix("service=")).map(|v| v.to_string())
}

/// Translate one git smart-HTTP request to a cap call. `forgejo` is
/// `None` when nothing is bound yet, in which case we 503 (git surfaces
/// it as a normal transient remote error). The repo prefix in the path is
/// ignored here — routing already picked the cap.
pub async fn handle<B>(
    forgejo: Option<forgejo_v1::Client>,
    req: Request<B>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible>
where
    B: hyper::body::Body,
    B::Error: std::fmt::Display,
{
    let (parts, body) = req.into_parts();
    let Some(forgejo) = forgejo else {
        return Ok(err_resp(StatusCode::SERVICE_UNAVAILABLE, "git: repo cap not bound yet"));
    };
    let path = parts.uri.path();
    let query = parts.uri.query().unwrap_or("");
    let protocol =
        parts.headers.get("Git-Protocol").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();

    // GET …/info/refs?service=<svc> — ref advertisement.
    if parts.method == Method::GET && path.ends_with("/info/refs") {
        let Some(service) = service_from_query(query) else {
            return Ok(err_resp(
                StatusCode::BAD_REQUEST,
                "git-shim: smart HTTP only (missing ?service=)",
            ));
        };
        if !valid_service(&service) {
            return Ok(err_resp(StatusCode::BAD_REQUEST, "git-shim: unsupported service"));
        }
        let mut rq = forgejo.git_info_refs_request();
        {
            let mut p = rq.get();
            p.set_service(&service);
            p.set_protocol(&protocol);
        }
        let reply = match rq.send().promise.await {
            Ok(r) => r,
            Err(e) => {
                return Ok(err_resp(StatusCode::BAD_GATEWAY, &format!("git-shim gitInfoRefs: {e}")))
            }
        };
        let out = reply.get().and_then(|r| r.get_resp()).and_then(extract);
        return Ok(respond(out, "gitInfoRefs"));
    }

    // POST …/<svc> — stateless-rpc turn (negotiation / packfile).
    if parts.method == Method::POST
        && (path.ends_with("/git-upload-pack") || path.ends_with("/git-receive-pack"))
    {
        let service =
            if path.ends_with("/git-upload-pack") { "git-upload-pack" } else { "git-receive-pack" };
        let body = match body.collect().await {
            Ok(b) => b.to_bytes(),
            Err(e) => return Ok(err_resp(StatusCode::BAD_REQUEST, &format!("git-shim body: {e}"))),
        };
        let mut rq = forgejo.git_rpc_request();
        {
            let mut p = rq.get();
            p.set_service(service);
            p.set_request(&body);
            p.set_protocol(&protocol);
        }
        let reply = match rq.send().promise.await {
            Ok(r) => r,
            Err(e) => {
                return Ok(err_resp(StatusCode::BAD_GATEWAY, &format!("git-shim gitRpc: {e}")))
            }
        };
        let out = reply.get().and_then(|r| r.get_resp()).and_then(extract);
        return Ok(respond(out, "gitRpc"));
    }

    Ok(err_resp(StatusCode::NOT_FOUND, "git-shim: not a smart-HTTP git endpoint"))
}

/// Pull (status, contentType, body) out of a GitResponse reader.
fn extract(resp: forgejo_v1::git_response::Reader<'_>) -> capnp::Result<(u16, String, Vec<u8>)> {
    Ok((
        resp.get_status(),
        resp.get_content_type()?.to_str()?.to_string(),
        resp.get_body()?.to_vec(),
    ))
}

/// Turn an extracted cap result into a git smart-HTTP response, mapping a
/// cap/parse error to a 502.
fn respond(out: capnp::Result<(u16, String, Vec<u8>)>, ctx: &str) -> Response<Full<Bytes>> {
    match out {
        Ok((status, ct, body)) => git_resp(status, &ct, body),
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, &format!("git-shim {ctx}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn text_files_come_back_as_text_and_the_rest_as_typed_files() {
        use super::forgejo_v1::file_content;
        let mut msg = capnp::message::Builder::new_default();
        let mut fc = msg.init_root::<file_content::Builder>();
        super::set_file_contents(fc.reborrow(), "main.rs", b"fn main() {}\n");
        match fc.reborrow_as_reader().which().unwrap() {
            file_content::Which::Text(t) => assert_eq!(t.unwrap(), "fn main() {}\n"),
            file_content::Which::File(_) => panic!("text file came back as a blob"),
        }
        super::set_file_contents(fc.reborrow(), "p.png", b"\x89PNG\r\n\x1a\nIHDR");
        match fc.reborrow_as_reader().which().unwrap() {
            file_content::Which::File(f) => {
                let f = f.unwrap();
                assert_eq!(f.get_mime_type().unwrap(), "image/png");
                assert_eq!(f.get_file_name().unwrap(), "p.png");
            }
            file_content::Which::Text(_) => panic!("image came back as text"),
        }
    }

    #[test]
    fn put_file_takes_text_or_a_file() {
        use super::forgejo_v1::put_file_request;
        let mut msg = capnp::message::Builder::new_default();
        let mut req = msg.init_root::<put_file_request::Builder>();
        req.set_text("hello");
        assert_eq!(super::put_file_bytes(req.reborrow_as_reader()).unwrap(), b"hello");
        req.reborrow().init_file().set_data(b"\x00\x01");
        assert_eq!(super::put_file_bytes(req.reborrow_as_reader()).unwrap(), b"\x00\x01");
    }

    #[test]
    fn sniff_mime_tells_images_text_and_binary_apart() {
        assert_eq!(super::sniff_mime(b"\x89PNG\r\n\x1a\nrest"), "image/png");
        assert_eq!(super::sniff_mime(b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(super::sniff_mime(b"RIFF\x00\x00\x00\x00WEBPVP8 "), "image/webp");
        assert_eq!(super::sniff_mime(b"%PDF-1.7"), "application/pdf");
        assert_eq!(super::sniff_mime("fn main() {}\n// \u{e9}".as_bytes()), "text/plain");
        assert_eq!(super::sniff_mime(b""), "text/plain");
        assert_eq!(super::sniff_mime(b"\x00\x01\x02"), "application/octet-stream");
    }

    use super::*;
    use capnp::capability::Promise;
    use capnp_rpc::pry;

    #[test]
    fn service_parsing() {
        assert_eq!(
            service_from_query("service=git-upload-pack").as_deref(),
            Some("git-upload-pack")
        );
        assert_eq!(
            service_from_query("foo=1&service=git-receive-pack").as_deref(),
            Some("git-receive-pack")
        );
        assert_eq!(service_from_query("nope=1"), None);
        assert!(valid_service("git-upload-pack"));
        assert!(valid_service("git-receive-pack"));
        assert!(!valid_service("git-evil"));
    }

    #[test]
    fn repo_key_routing() {
        assert_eq!(repo_key("/acme/web.git/info/refs").as_deref(), Some("acme/web"));
        assert_eq!(repo_key("/acme/web/git-upload-pack").as_deref(), Some("acme/web"));
        assert_eq!(repo_key("/x/y.git/git-receive-pack").as_deref(), Some("x/y"));
        assert_eq!(repo_key("/_darude/repos"), None);
        assert_eq!(repo_key("/"), None);
    }

    /// What the fake grain saw on its last call.
    #[derive(Default)]
    struct Seen {
        service: String,
        protocol: String,
        request: Vec<u8>,
    }

    /// Minimal forgejo.v1 grain: only the two git transport methods.
    struct Fake {
        seen: Rc<RefCell<Seen>>,
    }

    impl forgejo_v1::Server for Fake {
        fn git_info_refs(
            &mut self,
            params: forgejo_v1::GitInfoRefsParams,
            mut results: forgejo_v1::GitInfoRefsResults,
        ) -> Promise<(), capnp::Error> {
            let p = pry!(params.get());
            {
                let mut s = self.seen.borrow_mut();
                s.service = pry!(pry!(p.get_service()).to_str()).to_string();
                s.protocol = pry!(pry!(p.get_protocol()).to_str()).to_string();
            }
            let mut d = results.get().init_resp();
            d.set_status(200);
            d.set_content_type("application/x-git-upload-pack-advertisement");
            d.set_body(b"001e# service=git-upload-pack\n0000");
            Promise::ok(())
        }

        fn git_rpc(
            &mut self,
            params: forgejo_v1::GitRpcParams,
            mut results: forgejo_v1::GitRpcResults,
        ) -> Promise<(), capnp::Error> {
            let p = pry!(params.get());
            {
                let mut s = self.seen.borrow_mut();
                s.service = pry!(pry!(p.get_service()).to_str()).to_string();
                s.request = pry!(p.get_request()).to_vec();
            }
            let mut d = results.get().init_resp();
            d.set_status(200);
            d.set_content_type("application/x-git-upload-pack-result");
            d.set_body(b"PACK");
            Promise::ok(())
        }
    }

    async fn body_bytes(resp: Response<Full<Bytes>>) -> (StatusCode, String, Vec<u8>) {
        let status = resp.status();
        let ct = resp
            .headers()
            .get(hyper::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
        (status, ct, body)
    }

    fn run<F: std::future::Future>(fut: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, fut)
    }

    #[test]
    fn info_refs_round_trips_and_forwards_protocol() {
        let seen = Rc::new(RefCell::new(Seen::default()));
        run(async {
            let cap: forgejo_v1::Client = capnp_rpc::new_client(Fake { seen: seen.clone() });
            let req = Request::builder()
                .method(Method::GET)
                .uri("/acme/web.git/info/refs?service=git-upload-pack")
                .header("Git-Protocol", "version=2")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = handle(Some(cap), req).await.unwrap();
            let (status, ct, body) = body_bytes(resp).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(ct, "application/x-git-upload-pack-advertisement");
            assert_eq!(body, b"001e# service=git-upload-pack\n0000");
        });
        let s = seen.borrow();
        assert_eq!(s.service, "git-upload-pack");
        assert_eq!(s.protocol, "version=2", "Git-Protocol header must be forwarded");
    }

    #[test]
    fn rpc_forwards_service_and_body() {
        let seen = Rc::new(RefCell::new(Seen::default()));
        run(async {
            let cap: forgejo_v1::Client = capnp_rpc::new_client(Fake { seen: seen.clone() });
            let req = Request::builder()
                .method(Method::POST)
                .uri("/acme/web.git/git-upload-pack")
                .body(Full::new(Bytes::from_static(b"0011command=fetch")))
                .unwrap();
            let resp = handle(Some(cap), req).await.unwrap();
            let (status, ct, body) = body_bytes(resp).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(ct, "application/x-git-upload-pack-result");
            assert_eq!(body, b"PACK");
        });
        let s = seen.borrow();
        assert_eq!(s.service, "git-upload-pack");
        assert_eq!(s.request, b"0011command=fetch");
    }

    #[test]
    fn unbound_cap_503s() {
        run(async {
            let req = Request::builder()
                .method(Method::GET)
                .uri("/acme/web.git/info/refs?service=git-upload-pack")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = handle(None, req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        });
    }

    #[test]
    fn unrelated_path_404s() {
        run(async {
            let cap: forgejo_v1::Client =
                capnp_rpc::new_client(Fake { seen: Rc::new(RefCell::new(Seen::default())) });
            let req = Request::builder()
                .method(Method::GET)
                .uri("/favicon.ico")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = handle(Some(cap), req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        });
    }
}
