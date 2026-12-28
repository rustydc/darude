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
use darude_platformd_http::http::build_router;
use darude_platformd_lib::auth::{create_session, SESSION_COOKIE_NAME};
use darude_platformd_lib::handoff;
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
    let token = url.split("token=").nth(1).and_then(|s| s.split('&').next()).expect("token param");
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

mod shared {
    use super::*;
    use axum::response::Response;
    use darude_platformd_lib::share_links::{
        create_share_link, find_share_token, CreateShareLinkOpts,
    };
    use serde_json::{json, Value};

    fn invite(state: &AppState, owner: &str, guest: bool, signup: bool) -> String {
        create_share_link(
            &state.broker,
            &CreateShareLinkOpts {
                creator_user_id: owner.into(),
                instance_id: INSTANCE_ID.into(),
                permissions: vec!["read".into()],
                display_tag: Some("review".into()),
                max_uses: Some(1),
                allow_anonymous: guest,
                allow_signup: signup,
                ..Default::default()
            },
        )
        .unwrap()
        .0
    }

    async fn send(
        app: &axum::Router,
        method: &str,
        path: &str,
        cookie: &str,
        body: Value,
    ) -> Response {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost:7777")
            .header("origin", "http://localhost:7777")
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .body(if body.is_null() { Body::empty() } else { Body::from(body.to_string()) })
            .unwrap();
        app.clone().oneshot(request).await.unwrap()
    }

    async fn text(response: Response) -> String {
        String::from_utf8(to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec())
            .unwrap()
    }

    fn check_handoff(url: &str) -> String {
        let token = url
            .strip_prefix("http://wave-test.localhost:7777/_handoff_redeem?token=")
            .unwrap()
            .split('&')
            .next()
            .unwrap();
        let payload =
            handoff::verify_handoff_token(SALT, &urlencoding::decode(token).unwrap()).unwrap();
        assert_eq!(payload.tag.as_deref(), Some("review"));
        assert_eq!(payload.grain_id, INSTANCE_ID);
        payload.user_id
    }

    #[tokio::test]
    async fn notification_preferences_are_private_and_bound_to_guest_sessions() {
        let (state, session, owner) = seed_state();
        let app = build_router(state.clone());
        let admin = format!("{SESSION_COOKIE_NAME}={session}");
        let path = format!("/api/push/grains/{INSTANCE_ID}");
        let enable = json!({"enabled":true, "userId":owner});
        let preferences = "/api/push/preferences";
        let list = |cookie: String| {
            let app = app.clone();
            async move {
                let r = send(&app, "POST", preferences, &cookie, json!({})).await;
                assert_eq!(r.status(), StatusCode::OK);
                let v: Value = serde_json::from_str(&text(r).await).unwrap();
                v["grains"].clone()
            }
        };
        assert_eq!(
            send(&app, "POST", preferences, "", json!({})).await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send(&app, "PUT", &path, "", enable.clone()).await.status(),
            StatusCode::UNAUTHORIZED
        );
        // Without a notification capability even the owner can't enable alerts.
        assert_eq!(
            send(&app, "PUT", &path, &admin, enable.clone()).await.status(),
            StatusCode::FORBIDDEN
        );
        let cap = state
            .broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: INSTANCE_ID.into(),
                object_id: INSTANCE_ID.into(),
                logical: Some("alerts".into()),
                rights: vec!["notify".into()],
                parent_id: None,
                display_tag: Some("platform:notify".into()),
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let token = invite(&state, &owner, true, false);
        let response = send(&app, "POST", &format!("/shared/{token}"), "", Value::Null).await;
        let cookie = response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(list(cookie.clone()).await[0]["enabled"], false);
        for _ in 0..2 {
            assert_eq!(
                send(&app, "PUT", &path, &cookie, enable.clone()).await.status(),
                StatusCode::OK
            );
        }
        assert_eq!(
            list(cookie.clone()).await,
            json!([{"id":INSTANCE_ID, "name":"wave", "enabled":true}])
        );
        assert_eq!(list(admin.clone()).await[0]["enabled"], false);
        assert_eq!(
            send(&app, "PUT", &path, &cookie, json!({"enabled":false})).await.status(),
            StatusCode::OK
        );
        assert_eq!(list(cookie.clone()).await[0]["enabled"], false);
        assert_eq!(
            send(&app, "PUT", &path, &cookie, enable.clone()).await.status(),
            StatusCode::OK
        );

        // A successful sign-in replacing the guest cookie ends the guest session.
        let login = send(
            &app,
            "POST",
            "/login",
            &cookie,
            json!({"handle":"alice","password":"hunter2hunter2"}),
        )
        .await;
        assert_eq!(login.status(), StatusCode::OK);
        assert_eq!(
            send(&app, "POST", preferences, &cookie, json!({})).await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            state
                .db
                .with(|c| c.query_row("SELECT COUNT(*) FROM grain_notifications", [], |r| r
                    .get::<_, i64>(0)))
                .unwrap(),
            0
        );
        assert_eq!(send(&app, "PUT", &path, &admin, enable).await.status(), StatusCode::OK);
        state.broker.sever(&cap, "mute").unwrap();
        assert_eq!(list(admin).await, json!([]));
    }

    #[tokio::test]
    async fn guest_must_accept_and_can_return_but_cannot_bypass_sign_in() {
        let (state, session, owner) = seed_state();
        let app = build_router(state.clone());
        let token = invite(&state, &owner, true, true);
        let url = format!("/shared/{token}");
        let uses = || find_share_token(&state.broker, &token).unwrap().unwrap().uses;
        let users = || {
            state
                .db
                .with(|c| c.query_row("SELECT COUNT(*) FROM users", [], |r| r.get::<_, i64>(0)))
                .unwrap()
        };

        for method in ["HEAD", "GET"] {
            let response = send(&app, method, &url, "", Value::Null).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["cache-control"], "private, no-store");
            assert!(!response.headers().contains_key("set-cookie"));
            if method == "GET" {
                let html = text(response).await;
                for expected in
                    ["wave", "read", "Open as guest", "Sign in instead", "Create an account"]
                {
                    assert!(html.contains(expected), "{expected}");
                }
            }
        }
        assert_eq!((users(), uses()), (1, 0));
        let response = send(&app, "POST", &url, "", Value::Null).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let guest = check_handoff(response.headers()["location"].to_str().unwrap());
        let cookie = response.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
        let again = send(&app, "POST", &url, cookie, Value::Null).await;
        assert_eq!(check_handoff(again.headers()["location"].to_str().unwrap()), guest);
        assert!(!again.headers().contains_key("set-cookie"));
        let full = send(&app, "POST", &url, "", Value::Null).await;
        assert!(text(full).await.contains("All places taken"));
        assert_eq!((users(), uses()), (2, 1));

        let limited = invite(&state, &owner, false, false);
        for method in ["GET", "POST"] {
            let resp = send(&app, method, &format!("/shared/{limited}"), cookie, Value::Null).await;
            let login = resp.headers()["location"].to_str().unwrap();
            assert_eq!(login, format!("/login?next=%2Fshared%2F{limited}"));
            assert_eq!(
                send(&app, "GET", login, cookie, Value::Null).await.status(),
                StatusCode::OK
            );
        }
        assert_eq!(find_share_token(&state.broker, &limited).unwrap().unwrap().uses, 0);
        let create = format!("/api/instances/{INSTANCE_ID}/share-link");
        let denied = send(&app, "POST", &create, cookie, json!({"permissions":["edit"]})).await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let direct = format!("/api/instances/{INSTANCE_ID}/share");
        let denied =
            send(&app, "POST", &direct, cookie, json!({"permissions":["edit"], "handle":"alice"}))
                .await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        let admin = format!("{SESSION_COOKIE_NAME}={session}");
        let delete =
            send(&app, "DELETE", &format!("/api/share-links/{token}"), &admin, Value::Null).await;
        assert_eq!(delete.status(), StatusCode::OK);
        let revoked = send(&app, "GET", &url, cookie, Value::Null).await;
        assert!(text(revoked).await.contains("Link revoked"));
        assert!(owners::check_app_access(&state.broker, &state.db, &guest, INSTANCE_ID)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn unavailable_grain_never_spends_the_invitation() {
        let (state, _, owner) = seed_state();
        let app = build_router(state.clone());
        let mut entry = state.snapshot.get(INSTANCE_ID).unwrap();
        entry.name = "Research <notes> & plans".into();
        state.snapshot.upsert(entry);
        let token = invite(&state, &owner, true, true);
        let url = format!("/shared/{token}");
        let signup = format!("/signup?token={token}");
        for path in [&url, &signup] {
            let html = text(send(&app, "GET", path, "", Value::Null).await).await;
            assert!(html.contains("Research &lt;notes&gt; &amp; plans"));
        }
        state.snapshot.remove(INSTANCE_ID);
        let blocked = send(&app, "POST", &url, "", Value::Null).await;
        assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!blocked.headers().contains_key("set-cookie"));
        assert!(text(blocked).await.contains("Grain unavailable"));
        assert_eq!(find_share_token(&state.broker, &token).unwrap().unwrap().uses, 0);
    }

    #[tokio::test]
    async fn signup_hands_off_the_tag_and_respects_link_limits() {
        let (state, _, owner) = seed_state();
        let app = build_router(state.clone());
        let token = invite(&state, &owner, false, true);
        let url = format!("/shared/{token}");
        let response = send(&app, "GET", &url, "", Value::Null).await;
        assert_eq!(response.headers()["location"], format!("/signup?token={token}"));
        let signup = |handle: &str| json!({"token": token, "handle":handle, "displayName":"Sam", "password":"correct horse"});
        let response = send(&app, "POST", "/signup", "", signup("sam")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let result: Value = serde_json::from_str(&text(response).await).unwrap();
        let user = check_handoff(result["routeUrl"].as_str().unwrap());
        assert_eq!(result["user"]["id"], user);
        assert_eq!(result["user"]["is_anonymous"], false);
        let attempted = send(&app, "POST", "/signup", "", signup("other")).await;
        assert_eq!(attempted.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            state
                .db
                .with(|c| c.query_row("SELECT COUNT(*) FROM users", [], |r| r.get::<_, i64>(0)))
                .unwrap(),
            2
        );
        let preview = text(send(&app, "GET", &url, &cookie, Value::Null).await).await;
        assert!(preview.contains("@sam") && !preview.contains("Open as guest"));
        let repeat = send(&app, "POST", &url, &cookie, Value::Null).await;
        assert_eq!(check_handoff(repeat.headers()["location"].to_str().unwrap()), user);
        let create = format!("/api/instances/{INSTANCE_ID}/share-link");
        let issue = |body| send(&app, "POST", &create, &cookie, body);
        assert_eq!(
            issue(json!({"permissions":["read"],"maxUses":0})).await.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            issue(json!({"permissions":["read"],"expiresInMs":-5})).await.status(),
            StatusCode::BAD_REQUEST
        );
        let grant = || {
            owners::check_app_access_full(&state.broker, &state.db, &user, INSTANCE_ID)
                .unwrap()
                .unwrap()
                .cap_id
        };
        let original = grant();
        assert_eq!(issue(json!({"permissions":[],"tag":"another"})).await.status(), StatusCode::OK);
        assert_eq!(grant(), original, "issuing a link must preserve the sender's permissions");
    }
}
