use super::*;
use darude_runtime::introspect::SchemaCache;
use serde_json::json;

#[test]
fn published_schema_lowers_without_a_relay_adapter() {
    let cache = SchemaCache::new();
    cache.load(SCHEMA).unwrap();
    let interface = cache.interface(INTERFACE_ID).unwrap();
    assert_eq!(interface.methods.len(), 11);
    // Boot registration must reproduce the live nested schema mapping.
    darude_wire::register_schema("relay.v1", INTERFACE_ID, SCHEMA.to_vec());
    for id in [
        <relay::room_cap::Client as capnp::traits::HasTypeId>::TYPE_ID,
        <relay::thread_cap::Client as capnp::traits::HasTypeId>::TYPE_ID,
        <relay::message_cap::Client as capnp::traits::HasTypeId>::TYPE_ID,
        <relay::poster::Client as capnp::traits::HasTypeId>::TYPE_ID,
    ] {
        let name = darude_wire::interface_name_for_id(id).unwrap();
        assert_ne!(name, "relay.v1");
        assert_eq!(darude_wire::schema_for_interface(&name), Some((id, SCHEMA)));
        for method in &cache.interface(id).unwrap().methods {
            assert!(method.doc.is_some(), "missing docs for {}", method.name);
            assert!(darude_agent_core::lower_method("object", method, &cache).unwrap().is_some());
        }
    }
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
            let app = crate::test_workspace(None);
            let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            std::fs::create_dir_all(&path).unwrap();
            let keys = Keys::open(&path).unwrap();
            let watches = WatchSet::load("relay.message", path.clone());
            let client = |id: &str, handle: &str, right: &str| -> relay::Client {
                capnp_rpc::new_client(Api {
                    keys: keys.clone(),
                    app: app.clone(),
                    watches: watches.clone(),
                    rights: vec![right.into()],
                    principal: PrincipalInfo {
                        user_id: id.into(),
                        is_agent: id == "agent-42",
                        username: handle.into(),
                        display_name: handle.to_uppercase(),
                    },
                })
            };
            for rejected in [client("", "ada", "edit"), client("456", "stranger", "other")] {
                assert!(rejected.members_request().send().promise.await.is_err());
            }
            let human = store::darude_person(&app.db.borrow(), "123", "Ada", None).unwrap();
            let view = client("agent-42", "tars", "view");
            let edit = client("agent-42", "tars", "edit");
            let own = client("123", "ada", "view");
            let other = client("456", "ada", "owner");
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

            // The account ID, not the handle or transport, selects the inbox.
            let rooms = own.conversations_request().send().promise.await.unwrap();
            assert_eq!(rooms.get().unwrap().get_me(), human);
            assert!(rooms
                .get()
                .unwrap()
                .get_rooms()
                .unwrap()
                .iter()
                .any(|r| r.get_room_id() == dm));
            assert!(post(&own, dm, 0, "read-only human").await.is_err());
            let mut req = client("123", "ada", "edit").direct_request();
            req.get().set_member_id(tars);
            assert_eq!(req.send().promise.await.unwrap().get().unwrap().get_room_id(), dm);
            let authored = post(&client("123", "ada", "edit"), dm, 0, "From Ada").await.unwrap();
            let state = store::state(
                &app.db.borrow(),
                User { id: human, edit: true, local: false },
                dm,
                None,
                None,
            )
            .unwrap();
            assert_eq!(state["people"].as_array().unwrap().len(), 2);
            assert_eq!(state["feed"][1]["id"], authored);
            assert_eq!(state["feed"][1]["author"], human);
            assert!(state["feed"][1]["apiHandle"].is_null());

            // Even a full grant under a matching label cannot access another account's DM.
            let rooms = other.conversations_request().send().promise.await.unwrap();
            let third = rooms.get().unwrap().get_me();
            assert_ne!(third, human);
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

            // A browser DM between two people stays private from the
            // service account, even with an edit grant to this grain.
            let mut open = other.direct_request();
            open.get().set_member_id(human);
            let peer_dm = open.send().promise.await.unwrap().get().unwrap().get_room_id();
            let id = post(&other, peer_dm, 0, "For Ada alone").await.unwrap();
            let mut history = own.history_request();
            history.get().set_room_id(peer_dm);
            let response = history.send().promise.await.unwrap();
            assert_eq!(response.get().unwrap().get_messages().unwrap().get(0).get_message_id(), id);
            let mut history = edit.history_request();
            history.get().set_room_id(peer_dm);
            assert!(history.send().promise.await.is_err());
            assert!(post(&edit, peer_dm, 0, "intruder").await.is_err());

            let mut req = edit.group_request();
            let mut ids = req.get().init_member_ids(2);
            ids.set(0, human);
            ids.set(1, third);
            let group = req.send().promise.await.unwrap().get().unwrap().get_room_id();
            let response = other.conversations_request().send().promise.await.unwrap();
            let row = response
                .get()
                .unwrap()
                .get_rooms()
                .unwrap()
                .iter()
                .find(|row| row.get_room_id() == group)
                .unwrap();
            assert!(row.get_group_dm());
            assert_eq!(row.get_member_ids().unwrap().len(), 3);
            assert!(view.group_request().send().promise.await.is_err());
            let owner = User { id: human, edit: true, local: false };
            let first = post(&edit, 2, 0, "before archive").await.unwrap();
            crate::channels::archive(&mut app.db.borrow_mut(), owner, true, 2, true).unwrap();
            let response = edit.conversations_request().send().promise.await.unwrap();
            let rooms = response.get().unwrap().get_rooms().unwrap();
            assert!(rooms.iter().any(|r| r.get_room_id() == 2 && r.get_archived()));
            assert!(post(&edit, 2, first, "after archive").await.is_err());
            let mut history = edit.history_request();
            history.get().set_room_id(2);
            let response = history.send().promise.await.unwrap();
            assert_eq!(
                response.get().unwrap().get_messages().unwrap().get(0).get_message_id(),
                first
            );
            let mut range = view.attachment_request();
            range.get().set_message_id(message);
            range.get().set_offset(1);
            range.get().set_limit(1);
            let response = range.send().promise.await.unwrap();
            let result = response.get().unwrap();
            assert_eq!(result.get_total_bytes(), 3);
            assert_eq!(result.get_next_offset(), 2);
            assert_eq!(result.get_file().unwrap().get_data().unwrap(), b"b");
            // A thread can only vend messages from itself and a room can
            // only vend threads it contains. No "0 means everything" escape.
            let mut req = view.open_room_request();
            req.get().set_room_id(dm);
            let room = req.send().promise.await.unwrap().get().unwrap().get_cap().unwrap();
            assert!(room.poster_request().send().promise.await.is_err());
            assert!(room.open_thread_request().send().promise.await.is_err());
            let mut req = room.open_thread_request();
            req.get().set_thread_id(message);
            req.get().set_writable(true);
            assert!(req.send().promise.await.is_err());
            let mut req = room.open_thread_request();
            req.get().set_thread_id(message);
            let t = req.send().promise.await.unwrap().get().unwrap().get_cap().unwrap();
            let mut req = t.open_message_request();
            req.get().set_message_id(authored);
            assert!(req.send().promise.await.is_err());
            let mut req = t.open_message_request();
            req.get().set_message_id(message);
            let m = req.send().promise.await.unwrap().get().unwrap().get_cap().unwrap();
            let f = m.attachment_request().send().promise.await.unwrap();
            assert_eq!(f.get().unwrap().get_file().unwrap().get_data().unwrap(), b"abc");
            let mut req = edit.open_room_request();
            req.get().set_room_id(peer_dm);
            assert!(req.send().promise.await.is_err());

            let private = store::change(
                &mut app.db.borrow_mut(),
                owner,
                store::Action::Channel {
                    name: "members".into(),
                    topic: String::new(),
                    private: true,
                    members: vec![tars],
                },
            )
            .unwrap()["room"]
                .as_i64()
                .unwrap();
            let mut req = edit.open_room_request();
            req.get().set_room_id(private);
            req.get().set_writable(true);
            let channel = req.send().promise.await.unwrap().get().unwrap().get_cap().unwrap();
            let poster = channel
                .poster_request()
                .send()
                .promise
                .await
                .unwrap()
                .get()
                .unwrap()
                .get_cap()
                .unwrap();
            let send = || {
                let mut req = poster.post_request();
                req.get().set_text("Only here");
                req.get().set_nonce("members");
                req.send().promise
            };
            let id = send().await.unwrap().get().unwrap().get_message_id();
            let mut req = channel.open_message_request();
            req.get().set_message_id(id);
            let child = req.send().promise.await.unwrap().get().unwrap().get_cap().unwrap();
            assert!(child.read_request().send().promise.await.is_ok());
            store::change(
                &mut app.db.borrow_mut(),
                owner,
                store::Action::Membership { room: private, person: tars, add: false },
            )
            .unwrap();
            assert!(child.read_request().send().promise.await.is_err());
            assert!(send().await.is_err());
            assert!(channel.history_request().send().promise.await.is_err());
            std::fs::remove_dir_all(path).unwrap();
        })
        .await;
}

#[test]
fn mention_watch_skips_own_posts_and_other_peoples_dms() {
    let app = crate::test_workspace(None);
    let db = &mut *app.db.borrow_mut();
    let user = |name: &str| User {
        id: store::person(db, name, Some(name)).unwrap().unwrap(),
        edit: true,
        local: false,
    };
    let (me, ada, bob) = (user("darude:42"), user("ada"), user("bob"));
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
    let group = store::change(db, ada, store::Action::Group { members: vec![bob.id, me.id] })
        .unwrap()["room"]
        .as_i64()
        .unwrap();
    let last = send(db, bob, group, "group hello");
    assert_eq!(next_message(db, &scope, direct).unwrap().unwrap().next_cursor, last);
    let room = store::change(
        db,
        ada,
        store::Action::Channel {
            name: "private".into(),
            topic: String::new(),
            private: true,
            members: vec![me.id],
        },
    )
    .unwrap()["room"]
        .as_i64()
        .unwrap();
    let private = Scope { me: me.id, room, mention: None, scanned: Default::default() };
    send(db, ada, room, "@tars update");
    assert!(next_message(db, &private, last).unwrap().is_some());
    store::change(db, ada, store::Action::Membership { room, person: me.id, add: false }).unwrap();
    assert!(next_message(db, &private, last).unwrap().is_none());
    assert!(next_message(db, &scope, last).unwrap().is_none());
}
