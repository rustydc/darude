use super::*;
use darude_runtime::introspect::SchemaCache;
use serde_json::json;
use std::{cell::RefCell, path::Path};

#[test]
fn published_schema_lowers_without_a_relay_adapter() {
    let cache = SchemaCache::new();
    cache.load(SCHEMA).unwrap();
    let interface = cache.interface(INTERFACE_ID).unwrap();
    assert_eq!(interface.methods.len(), 8);
    for method in &interface.methods {
        assert!(method.doc.is_some(), "missing docs for {}", method.name);
        let tool = darude_agent_core::lower_method("chat", method, &cache).unwrap().unwrap();
        assert_eq!(tool.name, format!("chat_{}", method.name));
        if method.name == "post" {
            let args = tool.parameters["properties"].as_object().unwrap();
            assert_eq!(args.len(), 4);
            for arg in ["roomId", "parentId", "text", "nonce"] {
                assert!(args.contains_key(arg));
            }
        }
    }
}

fn workspace() -> Rc<App> {
    Rc::new(App {
        workspace: "Team".into(),
        mode: crate::Mode::Grain,
        db: RefCell::new(store::open(Path::new(":memory:")).unwrap()),
        vapid: None,
        notify: Default::default(),
        client: reqwest::Client::new(),
        changed: tokio::sync::watch::channel(String::new()).0,
        calls: Default::default(),
        here: Default::default(),
    })
}

async fn post(client: &relay::Client, room: i64, parent: i64, text: &str) -> capnp::Result<i64> {
    let mut req = client.post_request();
    let mut p = req.get();
    p.set_room_id(room);
    p.set_parent_id(parent);
    p.set_text(text);
    p.set_nonce(text);
    Ok(req.send().promise.await?.get()?.get_message_id())
}

#[tokio::test(flavor = "current_thread")]
async fn delegated_access() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let app = workspace();
            let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let watches = WatchSet::load("relay.message", path.clone());
            let client = |handle: &str, right: &str| -> relay::Client {
                capnp_rpc::new_client(Api {
                    app: app.clone(),
                    watches: watches.clone(),
                    rights: vec![right.into()],
                    principal: PrincipalInfo {
                        username: handle.into(),
                        display_name: handle.to_uppercase(),
                    },
                })
            };
            for rejected in [client("", "edit"), client("stranger", "other")] {
                assert!(rejected.members_request().send().promise.await.is_err());
            }
            let human =
                store::person(&app.db.borrow(), "darude:123", Some("Ada")).unwrap().unwrap();
            let view = client("tars", "view");
            let edit = client("tars", "edit");
            let other = client("ada", "owner");
            let tars = view.members_request().send().promise.await.unwrap().get().unwrap().get_me();
            assert_eq!(
                tars,
                edit.members_request().send().promise.await.unwrap().get().unwrap().get_me()
            );
            assert!(post(&view, 1, 0, "read-only").await.is_err());
            let mut req = view.direct_request();
            req.get().set_member_id(human);
            assert!(req.send().promise.await.is_err());
            let mut req = edit.direct_request();
            req.get().set_member_id(human);
            let dm = req.send().promise.await.unwrap().get().unwrap().get_room_id();
            let message = app
                .apply(
                    User { id: human, edit: true, local: false },
                    serde_json::from_value(
                        json!({"op":"send","room":dm,"body":"private","nonce":"file",
                 "file":{"name":"report.txt","data":"YWJj"}}),
                    )
                    .unwrap(),
                    None,
                )
                .unwrap()["id"]
                .as_i64()
                .unwrap();
            let reply = post(&edit, dm, message, "thanks").await.unwrap();
            assert_eq!(reply, post(&edit, dm, message, "thanks").await.unwrap());
            assert!(post(&edit, 1, message, "wrong thread").await.is_err());
            let mut req = view.history_request();
            req.get().set_room_id(dm);
            req.get().set_thread_id(message);
            let response = req.send().promise.await.unwrap();
            let thread = response.get().unwrap().get_messages().unwrap();
            assert_eq!(thread.len(), 2);
            assert_eq!(thread.get(1).get_author_id(), tars);
            assert_eq!(thread.get(1).get_api_handle().unwrap().to_str().unwrap(), "tars");
            let mut file = view.attachment_request();
            file.get().set_message_id(message);
            assert_eq!(
                file.send()
                    .promise
                    .await
                    .unwrap()
                    .get()
                    .unwrap()
                    .get_file()
                    .unwrap()
                    .get_data()
                    .unwrap(),
                b"abc"
            );

            // An API grant even under the human's own handle has a separate inbox.
            let rooms = other.conversations_request().send().promise.await.unwrap();
            assert_ne!(rooms.get().unwrap().get_me(), human);
            assert!(rooms
                .get()
                .unwrap()
                .get_rooms()
                .unwrap()
                .iter()
                .all(|r| r.get_room_id() != dm));
            assert!(post(&other, dm, 0, "intruder").await.is_err());
            let mut history = other.history_request();
            history.get().set_room_id(dm);
            assert!(history.send().promise.await.is_err());
            let mut search = other.search_request();
            search.get().set_query("report");
            assert!(search
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_messages()
                .unwrap()
                .is_empty());
            let mut file = other.attachment_request();
            file.get().set_message_id(message);
            assert!(file.send().promise.await.is_err());
            std::fs::remove_dir(path).unwrap();
        })
        .await;
}

#[test]
fn mention_watch_skips_own_posts_and_other_peoples_dms() {
    let app = workspace();
    let db = &mut *app.db.borrow_mut();
    let user = |name: &str| User {
        id: store::person(db, name, Some(name)).unwrap().unwrap(),
        edit: true,
        local: false,
    };
    let (me, ada, bob) = (user("api:tars"), user("ada"), user("bob"));
    let scope =
        Scope { me: me.id, room: 0, mention: Some("tars".into()), scanned: Default::default() };
    let send = |db: &mut Connection, user, room, body: &str| {
        let msg = store::Action::Send {
            room,
            body: body.into(),
            nonce: body.into(),
            parent: None,
            file: None,
        };
        store::change(db, user, msg).unwrap()["id"].as_i64().unwrap()
    };
    let dm = store::change(db, ada, store::Action::Direct { person: bob.id }).unwrap()["room"]
        .as_i64()
        .unwrap();
    send(db, ada, dm, "@tars private");
    send(db, me, 1, "@tars self");
    send(db, ada, 1, "@tars2");
    assert!(next_message(db, &scope, 0).unwrap().is_none());
    let id = send(db, ada, 1, "Hi @TARS!");
    assert_eq!(next_message(db, &scope, 0).unwrap().unwrap().next_cursor, id);
    let dm = store::change(db, ada, store::Action::Direct { person: me.id }).unwrap()["room"]
        .as_i64()
        .unwrap();
    let direct = send(db, ada, dm, "Hello");
    let hit = next_message(db, &scope, id).unwrap().unwrap();
    assert_eq!(hit.next_cursor, direct);
    assert_eq!(
        hit.extras,
        [("roomId".into(), dm.to_string()), ("threadId".into(), direct.to_string())]
    );
    assert!(next_message(db, &scope, direct).unwrap().is_none());
}
