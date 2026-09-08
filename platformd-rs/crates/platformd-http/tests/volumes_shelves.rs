// Route-level tests for the shell's volume and shelf surfaces: the
// REST shapes, the rights each route demands (owner vs editor vs
// viewer vs stranger vs admin-bit), the path confinement of the volume
// file browser, and that a share/unshare/delete cascades the way the
// capability tree says it should.
//
// Same in-memory seed as grain_handoff.rs (alice admin + a fake ready
// grain she owns) plus a second, non-admin user (bob) and a scratch
// data dir so volumes really hit the disk.

use axum::body::{to_bytes, Body};
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use darude_broker::{Broker, Db};
use darude_platformd_http::http::build_router;
use darude_platformd_lib::auth::{create_session, SESSION_COOKIE_NAME};
use darude_platformd_lib::owners;
use darude_platformd_lib::snapshot::{SnapshotEntry, SupervisorSnapshot};
use darude_platformd_lib::state::{AppState, AppStateInner};
use darude_platformd_lib::supervisor::InstanceStatus;
use darude_platformd_lib::users::create_user;
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

const INSTANCE_ID: &str = "fake-grain";

struct World {
    app: Router,
    alice: String,
    bob: String,
    carol: String,
    data_dir: PathBuf,
}

fn scratch() -> PathBuf {
    let nanos =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let d = std::env::temp_dir().join(format!("darude-http-vol-{nanos}"));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn world() -> World {
    let db = Db::memory().unwrap();
    let broker = Arc::new(Broker::new(db.clone()).unwrap());
    let alice = create_user(&db, "alice", "Alice", "hunter2hunter2", true).unwrap();
    let bob = create_user(&db, "bob", "Bob", "hunter2hunter2", false).unwrap();
    let carol = create_user(&db, "carol", "Carol", "hunter2hunter2", false).unwrap();
    let alice_session = create_session(&db, &alice.id, None).unwrap();
    let bob_session = create_session(&db, &bob.id, None).unwrap();
    let carol_session = create_session(&db, &carol.id, None).unwrap();

    let snapshot = SupervisorSnapshot::new();
    snapshot.upsert(SnapshotEntry {
        instance_id: INSTANCE_ID.into(),
        app_id: "wave".into(),
        name: "wave".into(),
        status: InstanceStatus::Ready,
        route_host: Some("wave-test".into()),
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
             VALUES (?1, 'fake-pkg', 'wave', '/tmp/x', '/app/x/', 'ready', 0, 'wave-test')",
            rusqlite::params![INSTANCE_ID],
        )
        .unwrap();
    });
    owners::set_owner(&broker, INSTANCE_ID, &alice.id, &["owner".into()]).unwrap();

    let data_dir = scratch();
    let state = AppState::new(AppStateInner {
        db,
        broker,
        snapshot,
        data_dir: data_dir.clone(),
        workspace_root: PathBuf::from("/tmp"),
        server_salt: "test-salt".into(),
        public_host: "localhost:7777".into(),
        public_scheme: "http".into(),
        supervisor_tx: None,
        events: Default::default(),
    });
    World {
        app: build_router(state),
        alice: alice_session.id,
        bob: bob_session.id,
        carol: carol_session.id,
        data_dir,
    }
}

/// One request as `who` (a session id, or "" for anonymous). JSON
/// bodies get the content-type; raw bodies are passed as-is.
async fn call(
    w: &World,
    who: &str,
    method: Method,
    uri: &str,
    body: Option<Body>,
    json_body: bool,
) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(uri);
    if !who.is_empty() {
        req = req.header("cookie", format!("{SESSION_COOKIE_NAME}={who}"));
    }
    if json_body {
        req = req.header("content-type", "application/json");
    }
    let req = req.body(body.unwrap_or_else(Body::empty)).unwrap();
    let resp = w.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
    (status, bytes)
}

async fn get(w: &World, who: &str, uri: &str) -> (StatusCode, serde_json::Value) {
    let (s, b) = call(w, who, Method::GET, uri, None, false).await;
    (s, serde_json::from_slice(&b).unwrap_or(serde_json::Value::Null))
}

async fn send_json(
    w: &World,
    who: &str,
    method: Method,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let (s, b) = call(w, who, method, uri, Some(Body::from(body.to_string())), true).await;
    (s, serde_json::from_slice(&b).unwrap_or(serde_json::Value::Null))
}

fn text(v: &serde_json::Value) -> String {
    v.to_string()
}

// --- volumes ---------------------------------------------------------------

#[tokio::test]
async fn volume_lifecycle_rights_and_file_browser() {
    let w = world();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());

    // Anonymous callers get nothing.
    assert_eq!(get(&w, "", "/api/volumes").await.0, StatusCode::UNAUTHORIZED);
    let (s, _) =
        send_json(&w, "", Method::POST, "/api/volumes", serde_json::json!({"name": "x"})).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Create: the caller is the owner; an empty name is refused.
    let (s, v) =
        send_json(&w, &alice, Method::POST, "/api/volumes", serde_json::json!({"name": "  "}))
            .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) =
        send_json(&w, &alice, Method::POST, "/api/volumes", serde_json::json!({"name": "docs"}))
            .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let vol = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["role"], "owner");
    assert_eq!(v["ownerHandle"], "alice");
    assert!(v["shares"].as_array().unwrap().is_empty(), "owner sees the (empty) share list");
    assert!(w.data_dir.join("volumes").join(&vol).is_dir(), "backing dir created");

    // Listing is per-holder: alice has it, bob has nothing.
    let (_, v) = get(&w, &alice, "/api/volumes").await;
    assert_eq!(v["volumes"].as_array().unwrap().len(), 1);
    let (_, v) = get(&w, &bob, "/api/volumes").await;
    assert!(v["volumes"].as_array().unwrap().is_empty());

    // A stranger can neither browse nor modify; a missing volume is 404.
    let (s, v) = get(&w, &bob, &format!("/api/volumes/{vol}/fs")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, _) = send_json(
        &w,
        &bob,
        Method::PATCH,
        &format!("/api/volumes/{vol}"),
        serde_json::json!({"name": "mine"}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = get(&w, &alice, "/api/volumes/vol-nope/fs").await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Upload creates parents; the listing and the download see it.
    let (s, b) = call(
        &w,
        &alice,
        Method::PUT,
        &format!("/api/volumes/{vol}/fs/file?path=notes/a.txt"),
        Some(Body::from("hello volume")),
        false,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    let (s, v) = get(&w, &alice, &format!("/api/volumes/{vol}/fs?path=notes")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let entries = v["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], "a.txt");
    assert_eq!(entries[0]["kind"], "file");
    assert_eq!(entries[0]["sizeBytes"], 12);
    let req = Request::builder()
        .uri(format!("/api/volumes/{vol}/fs/file?path=notes/a.txt"))
        .header("cookie", format!("{SESSION_COOKIE_NAME}={alice}"))
        .body(Body::empty())
        .unwrap();
    let resp = w.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()["content-disposition"].to_str().unwrap(),
        "attachment; filename=\"a.txt\""
    );
    assert_eq!(resp.headers()["cache-control"].to_str().unwrap(), "private, no-store");
    assert_eq!(to_bytes(resp.into_body(), usize::MAX).await.unwrap().as_ref(), b"hello volume");

    // Confinement: nothing above the volume root, no absolute paths.
    for bad in ["../../etc/passwd", "/etc/passwd", "notes/../../x"] {
        let (s, v) = get(&w, &alice, &format!("/api/volumes/{vol}/fs?path={bad}")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }
    // A directory is not downloadable; an upload needs a path.
    let (s, _) = get(&w, &alice, &format!("/api/volumes/{vol}/fs/file?path=notes")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(
        &w,
        &alice,
        Method::PUT,
        &format!("/api/volumes/{vol}/fs/file"),
        Some(Body::from("x")),
        false,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // mkdir; deleting a non-empty dir needs recursive.
    let (s, _) = send_json(
        &w,
        &alice,
        Method::POST,
        &format!("/api/volumes/{vol}/fs/mkdir"),
        serde_json::json!({"path": "notes/sub"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send_json(
        &w,
        &alice,
        Method::POST,
        &format!("/api/volumes/{vol}/fs/mkdir"),
        serde_json::json!({"path": "notes/a.txt"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "mkdir over a file");
    let (s, _) =
        call(&w, &alice, Method::DELETE, &format!("/api/volumes/{vol}/fs?path=notes"), None, false)
            .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "non-empty dir without recursive");
    let (s, _) = call(
        &w,
        &alice,
        Method::DELETE,
        &format!("/api/volumes/{vol}/fs?path=notes/sub&recursive=true"),
        None,
        false,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Share read-only with bob: he can browse and download, not write.
    let (s, v) = send_json(
        &w,
        &alice,
        Method::POST,
        &format!("/api/volumes/{vol}/share"),
        serde_json::json!({"handle": "bob", "rights": ["read"]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, v) = get(&w, &bob, "/api/volumes").await;
    let mine = &v["volumes"].as_array().unwrap()[0];
    assert_eq!(mine["role"], "read");
    assert!(mine["shares"].is_null(), "a viewer does not see the share list");
    let (s, v) = get(&w, &bob, &format!("/api/volumes/{vol}/fs?path=notes")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = call(
        &w,
        &bob,
        Method::PUT,
        &format!("/api/volumes/{vol}/fs/file?path=notes/b.txt"),
        Some(Body::from("nope")),
        false,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{}", String::from_utf8_lossy(&v));
    let (s, _) = call(
        &w,
        &bob,
        Method::DELETE,
        &format!("/api/volumes/{vol}/fs?path=notes/a.txt"),
        None,
        false,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Only the owner may revoke; a bogus cap id is not on this volume.
    let (_, v) = get(&w, &alice, "/api/volumes").await;
    let cap = v["volumes"][0]["shares"][0]["capId"].as_str().unwrap().to_string();
    assert_eq!(v["volumes"][0]["shares"][0]["handle"], "bob");
    let (s, _) =
        call(&w, &bob, Method::DELETE, &format!("/api/volumes/{vol}/shares/{cap}"), None, false)
            .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(
        &w,
        &alice,
        Method::DELETE,
        &format!("/api/volumes/{vol}/shares/cap-nope"),
        None,
        false,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) =
        call(&w, &alice, Method::DELETE, &format!("/api/volumes/{vol}/shares/{cap}"), None, false)
            .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = get(&w, &bob, &format!("/api/volumes/{vol}/fs?path=notes")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "unshared");

    // Rename + quota by the owner; then delete removes the directory.
    let (s, _) = send_json(
        &w,
        &alice,
        Method::PATCH,
        &format!("/api/volumes/{vol}"),
        serde_json::json!({"name": "renamed", "quotaBytes": 4096}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = get(&w, &alice, "/api/volumes").await;
    assert_eq!(v["volumes"][0]["name"], "renamed");
    assert_eq!(v["volumes"][0]["quotaBytes"], 4096);
    let (s, _) =
        call(&w, &alice, Method::DELETE, &format!("/api/volumes/{vol}"), None, false).await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = get(&w, &alice, "/api/volumes").await;
    assert!(v["volumes"].as_array().unwrap().is_empty());
    assert!(!w.data_dir.join("volumes").join(&vol).exists(), "backing dir removed");
    let _ = std::fs::remove_dir_all(&w.data_dir);
}

#[tokio::test]
async fn admin_bit_manages_volumes_but_does_not_read_them() {
    let w = world();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    // bob (non-admin) owns a volume with a file in it.
    let (_, v) =
        send_json(&w, &bob, Method::POST, "/api/volumes", serde_json::json!({"name": "bobs"}))
            .await;
    let vol = v["id"].as_str().unwrap().to_string();
    let (s, _) = call(
        &w,
        &bob,
        Method::PUT,
        &format!("/api/volumes/{vol}/fs/file?path=secret.txt"),
        Some(Body::from("private")),
        false,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    // alice (admin, no grant) may rename and delete…
    let (s, _) = send_json(
        &w,
        &alice,
        Method::PATCH,
        &format!("/api/volumes/{vol}"),
        serde_json::json!({"name": "managed"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "admin may manage");
    // …but the file browser takes a real grant, not the admin bit.
    let (s, v) = get(&w, &alice, &format!("/api/volumes/{vol}/fs")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, _) = get(&w, &alice, &format!("/api/volumes/{vol}/fs/file?path=secret.txt")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // And it is not in her list: /api/volumes is what she holds, not everything.
    let (_, v) = get(&w, &alice, "/api/volumes").await;
    assert!(v["volumes"].as_array().unwrap().is_empty());
    let (s, _) =
        call(&w, &alice, Method::DELETE, &format!("/api/volumes/{vol}"), None, false).await;
    assert_eq!(s, StatusCode::OK);
    let _ = std::fs::remove_dir_all(&w.data_dir);
}

// --- shelves ---------------------------------------------------------------

#[tokio::test]
async fn shelf_lifecycle_items_shares_and_rights() {
    let w = world();
    let (alice, bob, carol) = (w.alice.clone(), w.bob.clone(), w.carol.clone());

    assert_eq!(get(&w, "", "/api/shelves").await.0, StatusCode::UNAUTHORIZED);
    let (s, v) =
        send_json(&w, &alice, Method::POST, "/api/shelves", serde_json::json!({"name": ""})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) =
        send_json(&w, &alice, Method::POST, "/api/shelves", serde_json::json!({"name": "Team"}))
            .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let shelf = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["role"], "owner", "{v}");

    // Strangers see nothing and can do nothing; missing shelf is 404.
    let (_, v) = get(&w, &bob, "/api/shelves").await;
    assert!(v["shelves"].as_array().unwrap().is_empty());
    let (s, _) = send_json(
        &w,
        &bob,
        Method::PATCH,
        &format!("/api/shelves/{shelf}"),
        serde_json::json!({"name": "hijacked"}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send_json(
        &w,
        &alice,
        Method::PATCH,
        "/api/shelves/shelf-nope",
        serde_json::json!({"name": "x"}),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // The owner adds her grain; the item carries her (non-owner) rights.
    let (s, v) = send_json(
        &w,
        &alice,
        Method::POST,
        &format!("/api/shelves/{shelf}/items"),
        serde_json::json!({"instanceId": INSTANCE_ID, "label": "our wave"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let item = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["label"], "our wave");
    assert!(
        !v["rights"].as_array().unwrap().iter().any(|r| r == "owner"),
        "the item never conveys 'owner': {v}"
    );
    // A grain the adder holds no grant on cannot be shelved.
    let (s, _) = send_json(
        &w,
        &alice,
        Method::POST,
        &format!("/api/shelves/{shelf}/items"),
        serde_json::json!({"instanceId": "no-such-grain"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Share view-only with bob: the shelf (and its item) appear for him,
    // but every edit route refuses him.
    let (s, v) = send_json(
        &w,
        &alice,
        Method::POST,
        &format!("/api/shelves/{shelf}/share"),
        serde_json::json!({"handle": "bob", "rights": ["view"]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, v) = get(&w, &bob, "/api/shelves").await;
    let his = &v["shelves"].as_array().unwrap()[0];
    assert_eq!(his["id"], shelf.as_str());
    assert_eq!(his["role"], "view", "{}", text(his));
    let items = his["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{}", text(his));
    assert_eq!(items[0]["instanceId"], INSTANCE_ID);
    assert_eq!(items[0]["label"], "our wave");
    for (method, uri, body) in [
        (Method::PATCH, format!("/api/shelves/{shelf}"), serde_json::json!({"name": "x"})),
        (
            Method::POST,
            format!("/api/shelves/{shelf}/items"),
            serde_json::json!({"instanceId": INSTANCE_ID}),
        ),
        (
            Method::PATCH,
            format!("/api/shelves/{shelf}/items/{item}"),
            serde_json::json!({"label": "x"}),
        ),
        (
            Method::POST,
            format!("/api/shelves/{shelf}/reorder"),
            serde_json::json!({"itemIds": [item]}),
        ),
    ] {
        let (s, v) = send_json(&w, &bob, method.clone(), &uri, body).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{method} {uri}: {v}");
    }
    let (s, _) =
        call(&w, &bob, Method::DELETE, &format!("/api/shelves/{shelf}/items/{item}"), None, false)
            .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) =
        call(&w, &bob, Method::DELETE, &format!("/api/shelves/{shelf}"), None, false).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Onward delegation is a holder's right (capability model), but it
    // can only attenuate: bob asking to hand carol 'edit' he does not
    // hold leaves carol a viewer at most. Whether the request is capped
    // or refused, carol must not be able to curate.
    let (s, v) = send_json(
        &w,
        &bob,
        Method::POST,
        &format!("/api/shelves/{shelf}/share"),
        serde_json::json!({"handle": "carol", "rights": ["view", "edit"]}),
    )
    .await;
    assert!(s == StatusCode::OK || s == StatusCode::FORBIDDEN, "{s} {v}");
    let (s, v) = send_json(
        &w,
        &carol,
        Method::PATCH,
        &format!("/api/shelves/{shelf}/items/{item}"),
        serde_json::json!({"label": "carol was here"}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "no amplification through onward shares: {v}");
    let (_, v) = get(&w, &carol, "/api/shelves").await;
    for sh in v["shelves"].as_array().unwrap() {
        assert_eq!(sh["role"], "view", "{}", text(sh));
    }

    // Editor rights let bob curate but not rename or delete.
    let (_, v) = get(&w, &alice, "/api/shelves").await;
    let cap = v["shelves"][0]["shares"][0]["capId"].as_str().unwrap().to_string();
    let (s, _) = call(
        &w,
        &alice,
        Method::DELETE,
        &format!("/api/shelves/{shelf}/shares/{cap}"),
        None,
        false,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = get(&w, &bob, "/api/shelves").await;
    assert!(v["shelves"].as_array().unwrap().is_empty(), "unshared");
    let (s, _) = send_json(
        &w,
        &alice,
        Method::POST,
        &format!("/api/shelves/{shelf}/share"),
        serde_json::json!({"handle": "bob", "rights": ["view", "edit"]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send_json(
        &w,
        &bob,
        Method::PATCH,
        &format!("/api/shelves/{shelf}/items/{item}"),
        serde_json::json!({"label": "relabelled by bob"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send_json(
        &w,
        &bob,
        Method::POST,
        &format!("/api/shelves/{shelf}/reorder"),
        serde_json::json!({"itemIds": [item]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send_json(
        &w,
        &bob,
        Method::PATCH,
        &format!("/api/shelves/{shelf}"),
        serde_json::json!({"name": "x"}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "rename is the owner's");
    let (s, _) =
        call(&w, &bob, Method::DELETE, &format!("/api/shelves/{shelf}"), None, false).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "delete is the owner's");
    let (_, v) = get(&w, &alice, "/api/shelves").await;
    assert_eq!(v["shelves"][0]["items"][0]["label"], "relabelled by bob");

    // Remove the item; the owner renames and deletes; bob's view is gone.
    let (s, _) =
        call(&w, &bob, Method::DELETE, &format!("/api/shelves/{shelf}/items/{item}"), None, false)
            .await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = get(&w, &alice, "/api/shelves").await;
    assert!(v["shelves"][0]["items"].as_array().unwrap().is_empty());
    let (s, _) = send_json(
        &w,
        &alice,
        Method::PATCH,
        &format!("/api/shelves/{shelf}"),
        serde_json::json!({"name": "Team (archived)"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) =
        call(&w, &alice, Method::DELETE, &format!("/api/shelves/{shelf}"), None, false).await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = get(&w, &bob, "/api/shelves").await;
    assert!(v["shelves"].as_array().unwrap().is_empty(), "delete cascades to shares");
    let (_, v) = get(&w, &alice, "/api/shelves").await;
    assert!(v["shelves"].as_array().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&w.data_dir);
}
