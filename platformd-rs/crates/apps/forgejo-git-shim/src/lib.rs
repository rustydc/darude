// Reusable git smart-HTTP ↔ forgejo.v1 translation core.
//
// Speaks Git's stateless smart-HTTP protocol on a local listener and
// forwards each request to a `forgejo.v1` cap's gitInfoRefs / gitRpc:
//   GET  …/info/refs?service=<svc>  -> gitInfoRefs(svc, proto)
//   POST …/<svc>                    -> gitRpc(svc, body, proto)
// <svc> is git-upload-pack (fetch/clone) or git-receive-pack (push).
// Since one cap == one repo, the URL path is ignored; routing keys on the
// smart-HTTP suffix. The cap's upstream status / Content-Type / body are
// relayed to git verbatim.
//
// The cap is held behind a `SharedCap` (an `Option`) so a consumer that
// receives it asynchronously — the workspace-init sidecar, which gets it
// via `serve_sessions` `requires` — can start serving before it arrives
// (requests 503 until bound). The standalone dial tool sets it up front.

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::cell::RefCell;
use std::rc::Rc;

pub use darude_wire::forgejo_v1_capnp::forgejo_v1;

/// A `forgejo.v1` cap that may not be bound yet. Read per request, so a
/// late-bound cap (sidecar) starts working as soon as it arrives.
pub type SharedCap = Rc<RefCell<Option<forgejo_v1::Client>>>;

/// Accept git smart-HTTP connections on `listener` and translate each to
/// the current cap. Runs on the caller's `LocalSet` (capnp caps are
/// `!Send`). Loops until `listener.accept()` errors.
pub async fn serve(listener: tokio::net::TcpListener, cap: SharedCap) -> anyhow::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let cap = cap.clone();
        let io = TokioIo::new(stream);
        tokio::task::spawn_local(async move {
            let svc = service_fn(move |req| {
                // Latest cap per request: 503 until the sidecar binds it.
                let cur = cap.borrow().clone();
                handle(cur, req)
            });
            if let Err(e) = http1::Builder::new().serve_connection(io, svc).await {
                tracing::debug!("git-shim conn: {e}");
            }
        });
    }
}

/// The two git smart-HTTP services we relay. Whitelisted so a stray URL
/// can never drive an arbitrary `service` value into the cap.
fn valid_service(s: &str) -> bool {
    matches!(s, "git-upload-pack" | "git-receive-pack")
}

fn full(b: impl Into<Bytes>) -> Full<Bytes> {
    Full::new(b.into())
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
/// `None` until the cap is bound, in which case we 503 (git surfaces it
/// as a normal transient remote error).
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
    // git's protocol-version request header (e.g. "version=2"); forwarded
    // so protocol v2 negotiation passes through.
    let protocol = parts
        .headers
        .get("Git-Protocol")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    // GET …/info/refs?service=<svc> — ref advertisement.
    if parts.method == Method::GET && path.ends_with("/info/refs") {
        let Some(service) = service_from_query(query) else {
            return Ok(err_resp(StatusCode::BAD_REQUEST, "git-shim: smart HTTP only (missing ?service=)"));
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
        let service = if path.ends_with("/git-upload-pack") {
            "git-upload-pack"
        } else {
            "git-receive-pack"
        };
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
            Err(e) => return Ok(err_resp(StatusCode::BAD_GATEWAY, &format!("git-shim gitRpc: {e}"))),
        };
        let out = reply.get().and_then(|r| r.get_resp()).and_then(extract);
        return Ok(respond(out, "gitRpc"));
    }

    Ok(err_resp(StatusCode::NOT_FOUND, "git-shim: not a smart-HTTP git endpoint"))
}

/// Pull (status, contentType, body) out of a GitResponse reader.
fn extract(resp: forgejo_v1::git_response::Reader<'_>) -> capnp::Result<(u16, String, Vec<u8>)> {
    Ok((resp.get_status(), resp.get_content_type()?.to_str()?.to_string(), resp.get_body()?.to_vec()))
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
    use super::*;
    use capnp::capability::Promise;
    use capnp_rpc::pry;

    #[test]
    fn service_parsing() {
        assert_eq!(service_from_query("service=git-upload-pack").as_deref(), Some("git-upload-pack"));
        assert_eq!(
            service_from_query("foo=1&service=git-receive-pack").as_deref(),
            Some("git-receive-pack")
        );
        assert_eq!(service_from_query("nope=1"), None);
        assert!(valid_service("git-upload-pack"));
        assert!(valid_service("git-receive-pack"));
        assert!(!valid_service("git-evil"));
    }

    /// What the fake grain saw on its last call.
    #[derive(Default)]
    struct Seen {
        service: String,
        protocol: String,
        request: Vec<u8>,
    }

    /// Minimal forgejo.v1 grain: only the two git transport methods, each
    /// recording its inputs and returning canned smart-HTTP bytes.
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
                .uri("/repo.git/info/refs?service=git-upload-pack")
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
                .uri("/repo.git/git-upload-pack")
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
                .uri("/repo.git/info/refs?service=git-upload-pack")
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
