// End-to-end-ish WebSocket-upgrade proxy test.
//
// Topology:
//
//   [test client (tokio-tungstenite)] --TCP--> [platformd HTTP serve]
//                                                       │
//                                              proxy_ws_to_uds
//                                                       │
//                                                       v
//                                              [echo server on UDS]
//
// We stand up an axum router with the same `build_router` the real
// binary uses, point a fake instance's http_socket at a UDS we own,
// and run a tiny WebSocket echo server on that UDS. Then we drive a
// real WS client through the proxy and assert that text + binary
// frames + close codes round-trip byte-for-byte.

use axum::http::{HeaderValue, Request, StatusCode};
use darude_broker::{Broker, Db};
use darude_platformd_http::http::build_router;
use darude_platformd_lib::auth::create_session;
use darude_platformd_lib::handoff;
use darude_platformd_lib::owners;
use darude_platformd_lib::snapshot::{SnapshotEntry, SupervisorSnapshot};
use darude_platformd_lib::state::{AppState, AppStateInner};
use darude_platformd_lib::supervisor::InstanceStatus;
use darude_platformd_lib::users::create_user;
use futures_util::{SinkExt, StreamExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test(flavor = "current_thread")]
async fn websocket_upgrade_round_trips_through_grain_proxy() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    // 1. Set up a "fake instance" — its http_socket is a UDS path we
    //    control. We park a hyper server on that UDS that echoes WS
    //    frames; from the proxy's POV it's any old grain.
    let tmpdir = tempdir();
    let upstream_sock = tmpdir.join("grain.sock");
    let upstream_handle = spawn_echo_ws_upstream(upstream_sock.clone()).await;

    // 2. State + snapshot. The snapshot tells the grain dispatcher
    //    "host wave-XXX.localhost belongs to this instance, and its
    //    http_socket is here". Auth: a real session for alice.
    let db = Db::memory().unwrap();
    let broker = Arc::new(Broker::new(db.clone()).unwrap());
    let salt = "test-salt".to_string();
    let alice = create_user(&db, "alice", "Alice", "hunter2hunter2", true).unwrap();
    let session = create_session(&db, &alice.id, None).unwrap();
    let snapshot = SupervisorSnapshot::new();
    let instance_id = "fake-grain".to_string();
    let route_host = "wave-test".to_string();
    snapshot.upsert(SnapshotEntry {
        instance_id: instance_id.clone(),
        app_id: "wave".into(),
        name: "wave".into(),
        status: InstanceStatus::Ready,
        route_host: Some(route_host.clone()),
        http_socket: Some(upstream_sock.clone()),
        owner_id: Some(alice.id.clone()),
        http_require: vec![],
        service_worker: None,
    });
    // instance_owners has a FK on app_instances(id); make the row so
    // ownership check_app_access can find alice.
    db.with(|c| {
        c.execute(
            "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'app_instance', 'wave', 0)",
            rusqlite::params![instance_id],
        )
        .unwrap();
        c.execute(
            "INSERT INTO app_packages (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
             VALUES ('fake-pkg', 'file:///nowhere', 'local', 'local', '{}', 0)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO app_instances
                (id, package_id, name, state_path, route_path, status, created_at, route_host)
             VALUES (?1, 'fake-pkg', 'wave', '/tmp/x', '/app/x/', 'ready', 0, ?2)",
            rusqlite::params![instance_id, route_host],
        )
        .unwrap();
    });
    owners::set_owner(&broker, &instance_id, &alice.id, &["owner".into()]).unwrap();

    let state = AppState::new(AppStateInner {
        db,
        broker,
        snapshot,
        data_dir: PathBuf::from("/tmp"),
        workspace_root: PathBuf::from("/tmp"),
        server_salt: salt.clone(),
        public_host: "localhost:0".into(),
        public_scheme: "http".into(),
        supervisor_tx: None,
        events: Default::default(),
    });

    // 3. Pre-bake the grain cookie so the test doesn't need to do
    //    the full /_handoff dance. This is what /_handoff_redeem
    //    would normally set; we mint it directly.
    let grain_cookie = handoff::mint_grain_cookie(&salt, &alice.id, &instance_id);

    // 4. Stand up the axum router on a random TCP port.
    let app = build_router(state.clone());
    let owner_api = app.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    // give axum a moment to start accepting
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 5. Open a TCP connection to the axum listener, hand-craft the
    //    upgrade request (Host = the grain subdomain so the router's
    //    Host-based dispatch picks the grain path), wrap with
    //    tokio-tungstenite's client driver.
    let url = format!("ws://{route_host}.localhost:{}/ws/echo", addr.port());
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = url.into_client_request().unwrap();
    // Send the cookie axum will see; the grain dispatcher reads
    // darude_grain to authenticate.
    req.headers_mut().insert(
        "cookie",
        HeaderValue::from_str(&format!("{}={}", handoff::GRAIN_COOKIE_NAME, grain_cookie)).unwrap(),
    );
    // tungstenite needs a Host that matches the URL (the upgrade
    // succeeds because our router routes on Host).
    req.headers_mut().insert(
        "host",
        HeaderValue::from_str(&format!("{route_host}.localhost:{}", addr.port())).unwrap(),
    );
    // tokio-tungstenite::connect_async accepts a string OR a request;
    // we use the request form so the cookie tags along.
    let stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let mut guest_req = req.clone();
    let (mut ws, resp) = tokio_tungstenite::client_async(req, stream).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    // 6. Send a text frame, get it back. Then a binary frame.
    ws.send(Message::Text("hello".into())).await.unwrap();
    let echoed = ws.next().await.expect("got a frame").unwrap();
    assert_eq!(echoed, Message::Text("hello".into()));

    let bin: Vec<u8> = (0u8..=255).collect();
    ws.send(Message::Binary(bin.clone())).await.unwrap();
    let echoed = ws.next().await.expect("got bin").unwrap();
    assert_eq!(echoed, Message::Binary(bin));

    // An already-upgraded guest socket can't outlive the owner's disable
    // action. The owner's socket should still complete the normal close.
    use darude_platformd_lib::share_links::{
        create_share_link, redeem_share_token, CreateShareLinkOpts,
    };
    use tower::ServiceExt;
    let guest = darude_platformd_lib::users::create_anonymous_user(&state.db).unwrap();
    let (token, _) = create_share_link(
        &state.broker,
        &CreateShareLinkOpts {
            creator_user_id: alice.id.clone(),
            instance_id: instance_id.clone(),
            permissions: vec!["read".into()],
            allow_anonymous: true,
            ..Default::default()
        },
    )
    .unwrap();
    let grant_id = match redeem_share_token(&state.broker, &token, &guest.id).unwrap() {
        darude_platformd_lib::share_links::RedeemOutcome::Ok { capability_id, .. } => capability_id,
        _ => panic!("guest link should be usable"),
    };
    let cookie = handoff::mint_grain_cookie(&salt, &guest.id, &instance_id);
    guest_req.headers_mut().insert(
        "cookie",
        HeaderValue::from_str(&format!("{}={cookie}", handoff::GRAIN_COOKIE_NAME)).unwrap(),
    );
    let stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let (mut guest_ws, _) = tokio_tungstenite::client_async(guest_req, stream).await.unwrap();
    guest_ws.send(Message::Text("guest".into())).await.unwrap();
    assert_eq!(guest_ws.next().await.unwrap().unwrap(), Message::Text("guest".into()));
    let change = serde_json::json!({
        "rules":{"guests":"disabled","signup":"owner"},
        "previous":{"guests":"owner","signup":"owner"},
        "guestGrantIds":[grant_id]
    });
    let disable = Request::post(format!("/api/instances/{instance_id}/sharing"))
        .header(
            "cookie",
            format!("{}={}", darude_platformd_lib::auth::SESSION_COOKIE_NAME, session.id),
        )
        .header("content-type", "application/json")
        .body(axum::body::Body::from(change.to_string()))
        .unwrap();
    assert_eq!(owner_api.oneshot(disable).await.unwrap().status(), StatusCode::OK);
    let next = tokio::time::timeout(Duration::from_secs(2), guest_ws.next()).await.unwrap();
    assert!(matches!(next, None | Some(Err(_)) | Some(Ok(Message::Close(_)))));

    // 7. Clean close — the proxy must forward the close frame both
    //    ways. tungstenite handles the handshake; we just wait for
    //    the close.
    ws.send(Message::Close(None)).await.unwrap();
    while let Some(frame) = ws.next().await {
        if let Ok(Message::Close(_)) = frame {
            break;
        }
    }

    drop(ws);
    server.abort();
    upstream_handle.abort();
}

/// Tiny hyper server on a UDS that accepts a WebSocket upgrade and
/// echoes every frame back. Lives only for the duration of a test.
async fn spawn_echo_ws_upstream(socket_path: PathBuf) -> tokio::task::JoinHandle<()> {
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;

    let _ = std::fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(p) => p,
                Err(_) => return,
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(echo_ws_handler);
                let _ = http1::Builder::new().serve_connection(io, svc).with_upgrades().await;
            });
        }
    })
}

async fn echo_ws_handler(
    req: Request<hyper::body::Incoming>,
) -> Result<axum::http::Response<axum::body::Body>, std::convert::Infallible> {
    use base64::Engine;
    use sha1::{Digest, Sha1};
    let key = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    // RFC 6455 server-side handshake: SHA-1("$key" + GUID) base64.
    let mut h = Sha1::new();
    h.update(key.as_bytes());
    h.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let accept = base64::engine::general_purpose::STANDARD.encode(h.finalize());

    let on_upgrade = hyper::upgrade::on(req);
    tokio::spawn(async move {
        let upgraded = match on_upgrade.await {
            Ok(u) => u,
            Err(_) => return,
        };
        let stream = hyper_util::rt::TokioIo::new(upgraded);
        // Use tokio-tungstenite's server-side driver to parse frames.
        let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            stream,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        while let Some(frame) = ws.next().await {
            let Ok(msg) = frame else { break };
            if msg.is_close() {
                let _ = ws.send(msg).await;
                break;
            }
            if ws.send(msg).await.is_err() {
                break;
            }
        }
    });
    let resp = axum::http::Response::builder()
        .status(axum::http::StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-accept", accept)
        .body(axum::body::Body::empty())
        .unwrap();
    Ok(resp)
}

fn tempdir() -> PathBuf {
    let p = std::env::temp_dir().join(format!("darude-ws-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&p).unwrap();
    p
}
