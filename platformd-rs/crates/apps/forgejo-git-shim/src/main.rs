// forgejo-git-shim — lets unmodified `git` clone/fetch/push over a
// forgejo.v1 cap.
//
// Flow:
//   1. Dial a forgejo grain's session socket and run the bootstrap
//      handshake (as the gvisor session_host spike does), pulling the
//      per-repo `forgejo.v1` cap out of `provides`.
//   2. Serve a localhost HTTP endpoint that speaks Git's smart-HTTP
//      protocol. `git` clones from http://<listen>/<anything> — since
//      one cap == one repo, the path is ignored; we route purely on the
//      smart-HTTP suffix:
//        GET  …/info/refs?service=<svc>  -> forgejo.gitInfoRefs(svc, proto)
//        POST …/<svc>                    -> forgejo.gitRpc(svc, body, proto)
//      where <svc> is git-upload-pack (fetch/clone) or git-receive-pack
//      (push). The cap's upstream status / Content-Type / body are
//      relayed back to git verbatim.
//
// No working-tree mount, no git credentials in the container: the cap is
// the authority, and the forgejo grain stamps the caller's real user +
// rights so its own ACL enforces read (clone) vs write (push).
//
// Identity note: this standalone shim dials the grain socket directly and
// self-asserts principal/rights from env. In a real deployment platformd
// mediates that grant (the cap is injected with the granted rights); here
// it's configured for direct, testable use against a forgejo-bridge.

use anyhow::{anyhow, Context, Result};
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use darude_wire::forgejo_v1_capnp::forgejo_v1;
use darude_wire::session_capnp::session_bootstrap;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

struct Config {
    session_socket: String,
    listen: String,
    principal: String,
    display_name: String,
    rights: Vec<String>,
}

impl Config {
    fn from_env_args() -> Result<Self> {
        // Session socket: first positional arg, else FORGEJO_SESSION_SOCKET.
        let session_socket = std::env::args()
            .nth(1)
            .or_else(|| std::env::var("FORGEJO_SESSION_SOCKET").ok())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow!("usage: forgejo-git-shim <session-socket> (or FORGEJO_SESSION_SOCKET)")
            })?;
        let listen =
            std::env::var("GIT_SHIM_LISTEN").unwrap_or_else(|_| "127.0.0.1:9419".to_string());
        let principal =
            std::env::var("DARUDE_PRINCIPAL").unwrap_or_else(|_| "anonymous".to_string());
        let display_name =
            std::env::var("DARUDE_PRINCIPAL_NAME").unwrap_or_else(|_| principal.clone());
        // Rights the handshake claims; "read" clones, "write" also pushes.
        let rights = std::env::var("DARUDE_RIGHTS")
            .unwrap_or_else(|_| "read".to_string())
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Ok(Self { session_socket, listen, principal, display_name, rights })
    }
}

/// The two git smart-HTTP services we relay. Whitelisted so a stray URL
/// can never drive an arbitrary `service` value into the cap.
fn valid_service(s: &str) -> bool {
    matches!(s, "git-upload-pack" | "git-receive-pack")
}

/// Dial the forgejo grain, handshake, and return the forgejo.v1 cap. The
/// returned RpcSystem driver is spawned onto the LocalSet by the caller's
/// runtime; we keep it alive for the life of the process.
async fn connect_forgejo(cfg: &Config) -> Result<forgejo_v1::Client> {
    let stream = tokio::net::UnixStream::connect(&cfg.session_socket)
        .await
        .with_context(|| format!("connect {}", cfg.session_socket))?;
    let (read, write) = stream.into_split();
    let network = twoparty::VatNetwork::new(
        futures::io::BufReader::new(read.compat()),
        futures::io::BufWriter::new(write.compat_write()),
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    );
    let mut rpc = RpcSystem::new(Box::new(network), None);
    let boot: session_bootstrap::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
    // The driver must outlive every cap call; leak it onto the LocalSet.
    tokio::task::spawn_local(async move {
        if let Err(e) = rpc.await {
            tracing::warn!("git-shim: session rpc ended: {e}");
        }
    });

    let mut req = boot.handshake_request();
    {
        let mut b = req.get();
        {
            let mut pr = b.reborrow().init_principal();
            pr.set_username(&cfg.principal);
            pr.set_display_name(&cfg.display_name);
        }
        {
            let mut r = b.reborrow().init_rights(cfg.rights.len() as u32);
            for (i, right) in cfg.rights.iter().enumerate() {
                r.set(i as u32, right.as_str());
            }
        }
        b.reborrow().init_requires(0);
    }
    let reply = req.send().promise.await.context("handshake")?;
    let provides = reply.get()?.get_provides()?;
    for i in 0..provides.len() {
        let e = provides.get(i);
        if e.get_name()?.to_str()? == "forgejo.v1" {
            return Ok(e.get_cap().get_as_capability()?);
        }
    }
    Err(anyhow!("grain did not provide forgejo.v1"))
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
    query
        .split('&')
        .find_map(|kv| kv.strip_prefix("service="))
        .map(|v| v.to_string())
}

async fn handle<B>(
    forgejo: forgejo_v1::Client,
    req: Request<B>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible>
where
    B: hyper::body::Body,
    B::Error: std::fmt::Display,
{
    let (parts, body) = req.into_parts();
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
            // No service param = the old "dumb" protocol; we only do smart.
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

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let cfg = Config::from_env_args()?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let forgejo = connect_forgejo(&cfg).await?;
        tracing::info!(
            socket = %cfg.session_socket,
            principal = %cfg.principal,
            rights = %cfg.rights.join(","),
            "git-shim: got forgejo.v1 cap"
        );

        let listener = tokio::net::TcpListener::bind(&cfg.listen)
            .await
            .with_context(|| format!("bind {}", cfg.listen))?;
        tracing::info!(listen = %cfg.listen, "git-shim: serving git smart-HTTP");
        println!("forgejo-git-shim: clone from http://{}/repo.git", cfg.listen);

        loop {
            let (stream, _) = listener.accept().await?;
            let forgejo = forgejo.clone();
            let io = TokioIo::new(stream);
            tokio::task::spawn_local(async move {
                if let Err(e) = http1::Builder::new()
                    .serve_connection(io, service_fn(move |req| handle(forgejo.clone(), req)))
                    .await
                {
                    tracing::debug!("git-shim conn: {e}");
                }
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use capnp::capability::Promise;
    use capnp_rpc::pry;
    use std::cell::RefCell;
    use std::rc::Rc;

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

    /// What the fake grain saw on its last call — lets the test assert the
    /// shim forwarded service/protocol/body correctly.
    #[derive(Default)]
    struct Seen {
        service: String,
        protocol: String,
        request: Vec<u8>,
    }

    /// Minimal forgejo.v1 grain: only the two git transport methods, each
    /// recording its inputs and returning canned smart-HTTP bytes. Every
    /// other method keeps its generated `unimplemented` default.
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
            let resp = handle(cap, req).await.unwrap();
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
            let resp = handle(cap, req).await.unwrap();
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
    fn unrelated_path_404s() {
        run(async {
            let cap: forgejo_v1::Client =
                capnp_rpc::new_client(Fake { seen: Rc::new(RefCell::new(Seen::default())) });
            let req = Request::builder()
                .method(Method::GET)
                .uri("/favicon.ico")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let resp = handle(cap, req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        });
    }
}
