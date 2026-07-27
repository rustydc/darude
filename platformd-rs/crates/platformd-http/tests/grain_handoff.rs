// Regression test for the embedded-grain handoff endpoint.
//
// The shell frames grains on a different (cross-site) origin, so it can't
// rely on the session cookie reaching the grain's /_handoff inside the
// iframe. Instead it calls GET /api/grain-handoff from its own first-party
// origin (session present) to mint the redeem URL, then points the iframe
// straight at the grain's /_handoff_redeem?token=...
//
// This asserts the endpoint mints a valid, authorized redeem URL and
// rejects unauthenticated callers.

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use darude_broker::{Broker, Db};
use darude_platformd_lib::auth::{create_session, SESSION_COOKIE_NAME};
use darude_platformd_lib::handoff;
use darude_platformd_http::http::build_router;
use darude_platformd_lib::owners;
use darude_platformd_lib::snapshot::{SnapshotEntry, SupervisorSnapshot};
use darude_platformd_lib::state::{AppState, AppStateInner};
use darude_platformd_lib::supervisor::InstanceStatus;
use darude_platformd_lib::users::create_user;
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

const ROUTE_HOST: &str = "wave-test";
const INSTANCE_ID: &str = "fake-grain";
const SALT: &str = "test-salt";

fn seed_state() -> (AppState, String, String) {
    let db = Db::memory().unwrap();
    let broker = Arc::new(Broker::new(db.clone()).unwrap());
    let alice = create_user(&db, "alice", "Alice", "hunter2hunter2", true).unwrap();
    let session = create_session(&db, &alice.id, None).unwrap();

    let snapshot = SupervisorSnapshot::new();
    snapshot.upsert(SnapshotEntry {
        instance_id: INSTANCE_ID.into(),
        app_id: "wave".into(),
        name: "wave".into(),
        status: InstanceStatus::Ready,
        route_host: Some(ROUTE_HOST.into()),
        http_socket: None,
        owner_id: Some(alice.id.clone()),
        http_require: vec![],
        service_worker: None,
    });
    db.with(|c| {
        c.execute(
            "INSERT INTO objects (id, type, name, created_at) VALUES (?1, 'app_instance', 'wave', 0)",
            rusqlite::params![INSTANCE_ID],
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
            rusqlite::params![INSTANCE_ID, ROUTE_HOST],
        )
        .unwrap();
    });
    owners::set_owner(&broker, INSTANCE_ID, &alice.id, &["owner".into()]).unwrap();

    let state = AppState::new(AppStateInner {
        db,
        broker,
        snapshot,
        data_dir: PathBuf::from("/tmp"),
        workspace_root: PathBuf::from("/tmp"),
        server_salt: SALT.into(),
        public_host: "localhost:7777".into(),
        public_scheme: "http".into(),
        trust_proxy: false,
        supervisor_tx: None,
            events: Default::default(),
    });
    (state, session.id, alice.id)
}

#[tokio::test]
async fn grain_handoff_mints_redeem_url_for_authorized_user() {
    let (state, session_id, alice_id) = seed_state();
    let app = build_router(state);

    let req = Request::builder()
        .uri(format!("/api/grain-handoff?grain={ROUTE_HOST}"))
        .header("cookie", format!("{SESSION_COOKIE_NAME}={session_id}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let url = v["url"].as_str().expect("url in response");

    assert!(
        url.starts_with(&format!("http://{ROUTE_HOST}.localhost:7777/_handoff_redeem?token=")),
        "redeem url points at the grain subdomain: {url}"
    );

    // The token in the URL must verify and bind alice → this grain.
    let token = url
        .split("token=")
        .nth(1)
        .and_then(|s| s.split('&').next())
        .expect("token param");
    let token = urlencoding::decode(token).unwrap().into_owned();
    let payload = handoff::verify_handoff_token(SALT, &token).expect("token verifies");
    assert_eq!(payload.user_id, alice_id);
    assert_eq!(payload.grain_id, INSTANCE_ID);
}

#[tokio::test]
async fn grain_handoff_requires_session() {
    let (state, _session_id, _alice_id) = seed_state();
    let app = build_router(state);

    let req = Request::builder()
        .uri(format!("/api/grain-handoff?grain={ROUTE_HOST}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}
