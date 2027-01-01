//! The Relay grain is a capability provider. Caller identity comes from the
//! platform session, never a field in a message or a browser request.
use crate::{alerts, bad, relay_v1_capnp::relay_v1 as relay, store, App, User};
use capnp::{
    capability::{FromClientHook, Promise},
    Error,
};
use capnp_rpc::pry;
use darude_runtime::{
    rights::allows,
    sessions::{serve_sessions, PrincipalInfo, SessionFactory, SessionProvides},
    watch::{Hit, WatchSet},
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{cell::Cell, rc::Rc, time::Duration};

const SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/relay.schema.bin"));
const INTERFACE_ID: u64 = <relay::Client as capnp::traits::HasTypeId>::TYPE_ID;

macro_rules! attachment {
    ($app:ident,$me:ident,$id:ident,$p:ident,$results:ident) => {{
        let db = $app.db.borrow();
        let info = pry!(crate::files::info(&db, $me, $id).map_err(failure));
        let offset = $p.get_offset() as usize;
        let count = match $p.get_limit() {
            0 if info.size > 8 * 1024 * 1024 => {
                return Promise::err(failure(bad(
                    "Set offset and limit to read this file in chunks up to 4 MiB",
                )))
            }
            0 => info.size,
            n => (n as usize).min(4 * 1024 * 1024),
        };
        let data = pry!(crate::files::read(&db, $me, $id, offset, count).map_err(failure));
        $results.get().set_total_bytes(info.size as u32);
        $results.get().set_next_offset((offset + data.len()) as u32);
        let mut file = $results.get().init_file();
        // Partial images must travel as binary chunks, not model input.
        file.set_mime_type(if data.len() == info.size {
            &info.mime
        } else {
            "application/octet-stream"
        });
        file.set_file_name(&info.name);
        file.set_data(&data);
    }};
}
mod objects;
use darude_runtime::{
    objects::{Hook, Keys},
    vend_object,
};

pub fn register(app: Rc<App>, keys: Keys) {
    let watches = WatchSet::load("relay.message", darude_runtime::watch::default_run_dir());
    let source = app.clone();
    tokio::task::spawn_local(watches.clone().poll_loop(
        Duration::from_secs(1),
        move |scope, cursor| {
            let hit = next_message(&source.db.borrow(), &scope, cursor);
            async move { Ok(hit?) }
        },
    ));
    let factory: SessionFactory = Rc::new(move |mut ctx| {
        let app = app.clone();
        let watches = watches.clone();
        let keys = keys.clone();
        Box::pin(async move {
            if ctx.is_platform {
                app.notify.replace(ctx.requires.take("notify"));
                if let Some(me) = ctx.requires.take::<darude_runtime::self_::Client>("self") {
                    watches.rearm_from_self(&me).await;
                }
            }
            let restore = objects::restorer(&keys, app.clone());
            let client: relay::Client = capnp_rpc::new_client(Api {
                keys,
                app,
                watches,
                rights: ctx.rights,
                principal: ctx.principal,
            });
            Ok(SessionProvides::new().add("restorable.v1", restore).add_with_schema(
                "relay.v1",
                client.into_client_hook(),
                INTERFACE_ID,
                SCHEMA.to_vec(),
            ))
        })
    });
    tokio::task::spawn_local(async move {
        if let Err(e) = serve_sessions(factory).await {
            eprintln!("Relay registration: {e}");
        }
    });
}

struct Api {
    keys: Keys,
    app: Rc<App>,
    watches: WatchSet<Scope>,
    rights: Vec<String>,
    principal: PrincipalInfo,
}

fn failure(e: crate::Error) -> Error {
    Error::failed(e.1.into())
}

impl Api {
    fn caller(&self, write: bool) -> capnp::Result<User> {
        let edit = allows(&self.rights, "edit");
        if !edit && (write || !allows(&self.rights, "view")) {
            return Err(Error::failed(
                if write { "Edit access required" } else { "View access required" }.into(),
            ));
        }
        if self.principal.user_id.is_empty() {
            return Err(Error::failed("A Darude account ID is required".into()));
        }
        let db = self.app.db.borrow();
        let previous = db.total_changes();
        let id = store::darude_person(
            &db,
            &self.principal.user_id,
            self.principal.display(),
            self.principal.is_agent.then_some(self.principal.username.as_str()),
        )
        .map_err(failure)?;
        if db.total_changes() != previous {
            self.app.update();
        }
        Ok(User { id, edit, local: false })
    }
}

impl relay::Server for Api {
    fn open_room(
        &mut self,
        p: relay::OpenRoomParams,
        mut out: relay::OpenRoomResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let user = pry!(self.caller(p.get_writable()));
        vend_object!(
            out,
            relay::room_cap::Client,
            objects::open(self, user.id, p.get_room_id(), objects::Target::Room, p.get_writable()),
            SCHEMA
        )
    }
    fn poster(
        &mut self,
        p: relay::PosterParams,
        mut out: relay::PosterResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let user = pry!(self.caller(true));
        vend_object!(
            out,
            relay::poster::Client,
            objects::open(
                self,
                user.id,
                p.get_room_id(),
                objects::Target::Post(p.get_thread_id()),
                true
            ),
            SCHEMA
        )
    }

    fn conversations(
        &mut self,
        _: relay::ConversationsParams,
        mut results: relay::ConversationsResults,
    ) -> Promise<(), Error> {
        let me = pry!(self.caller(false)).id;
        let db = self.app.db.borrow();
        let rows = pry!(store::rooms(&db, me).map_err(failure));
        let mut out = results.get();
        out.set_me(me);
        let mut rooms = out.init_rooms(rows.len() as u32);
        for (i, r) in rows.iter().enumerate() {
            let mut room = rooms.reborrow().get(i as u32);
            room.set_room_id(r["id"].as_i64().unwrap());
            room.set_name(r["name"].as_str().unwrap_or_default());
            room.set_topic(r["topic"].as_str().unwrap_or_default());
            room.set_peer_id(r["peer"].as_i64().unwrap_or_default());
            room.set_last_message_id(r["last"].as_i64().unwrap());
            room.set_archived(r["archived"] == 1);
            room.set_group_dm(r["groupDM"] == 1);
            room.set_private_channel_creator_id(r["creator"].as_i64().unwrap_or_default());
            if let Some(ids) = r["members"].as_array() {
                let mut members = room.init_member_ids(ids.len() as u32);
                for (i, id) in ids.iter().enumerate() {
                    members.set(i as u32, id.as_i64().unwrap());
                }
            }
        }
        Promise::ok(())
    }

    fn members(
        &mut self,
        _: relay::MembersParams,
        mut results: relay::MembersResults,
    ) -> Promise<(), Error> {
        let me = pry!(self.caller(false)).id;
        let mut rows = pry!(store::people(&self.app.db.borrow(), false).map_err(failure));
        rows.retain(|p| p["bot"] == 0);
        let mut out = results.get();
        out.set_me(me);
        let mut people = out.init_people(rows.len() as u32);
        for (i, p) in rows.iter().enumerate() {
            let mut member = people.reborrow().get(i as u32);
            member.set_member_id(p["id"].as_i64().unwrap());
            member.set_name(p["name"].as_str().unwrap());
            if let Some(handle) = p["apiHandle"].as_str() {
                member.set_api_handle(handle);
            }
        }
        Promise::ok(())
    }

    fn history(
        &mut self,
        params: relay::HistoryParams,
        mut results: relay::HistoryResults,
    ) -> Promise<(), Error> {
        let me = pry!(self.caller(false)).id;
        let p = pry!(params.get());
        let room = p.get_room_id();
        let (rows, more) =
            pry!(history(&self.app, me, room, p.get_thread_id(), p.get_before_id(), p.get_limit()));
        let mut out = results.get();
        out.set_more(more);
        write_messages(out.init_messages(rows.len() as u32), &rows);
        Promise::ok(())
    }

    fn search(
        &mut self,
        params: relay::SearchParams,
        mut results: relay::SearchResults,
    ) -> Promise<(), Error> {
        let me = pry!(self.caller(false)).id;
        let p = pry!(params.get());
        let query = pry!(pry!(p.get_query()).to_str()).trim();
        if query.is_empty() {
            return Promise::err(failure(bad("Enter a search term")));
        }
        let room = p.get_room_id();
        let db = self.app.db.borrow();
        if room != 0 {
            pry!(store::room_access(&db, me, room).map_err(failure));
        }
        let limit = page_size(p.get_limit());
        let mut rows = pry!(store::messages(
            &db,
            "NOT m.deleted AND (?2=0 OR m.room=?2) AND (?3=0 OR m.id<?3)
             AND (instr(lower(m.body),lower(?4)) OR instr(lower(f.name),lower(?4)))
             ORDER BY m.id DESC LIMIT ?5",
            params![me, room, p.get_before_id(), query, (limit + 1) as i64],
        )
        .map_err(failure));
        let mut out = results.get();
        out.set_more(rows.len() > limit);
        rows.truncate(limit);
        write_messages(out.init_messages(rows.len() as u32), &rows);
        Promise::ok(())
    }

    fn direct(
        &mut self,
        params: relay::DirectParams,
        mut results: relay::DirectResults,
    ) -> Promise<(), Error> {
        let user = pry!(self.caller(true));
        let action = store::Action::Direct { person: pry!(params.get()).get_member_id() };
        let value = pry!(self.app.apply(user, action, None).map_err(failure));
        results.get().set_room_id(value["room"].as_i64().unwrap());
        Promise::ok(())
    }

    fn group(
        &mut self,
        params: relay::GroupParams,
        mut results: relay::GroupResults,
    ) -> Promise<(), Error> {
        let user = pry!(self.caller(true));
        let members = pry!(pry!(params.get()).get_member_ids()).iter().collect();
        let value =
            pry!(self.app.apply(user, store::Action::Group { members }, None).map_err(failure));
        results.get().set_room_id(value["room"].as_i64().unwrap());
        Promise::ok(())
    }

    fn post(
        &mut self,
        params: relay::PostParams,
        mut results: relay::PostResults,
    ) -> Promise<(), Error> {
        let user = pry!(self.caller(true));
        let p = pry!(params.get());
        let nonce = pry!(pry!(p.get_nonce()).to_str());
        let action = store::Action::Send {
            room: p.get_room_id(),
            parent: (p.get_parent_id() != 0).then(|| p.get_parent_id()),
            body: pry!(pry!(p.get_text()).to_str()).to_owned(),
            nonce: if nonce.is_empty() { uuid::Uuid::new_v4().to_string() } else { nonce.into() },
            file: None,
        };
        let value = pry!(self.app.apply(user, action, None).map_err(failure));
        results.get().set_message_id(value["id"].as_i64().unwrap());
        Promise::ok(())
    }

    fn attachment(
        &mut self,
        params: relay::AttachmentParams,
        mut results: relay::AttachmentResults,
    ) -> Promise<(), Error> {
        let me = pry!(self.caller(false)).id;
        let p = pry!(params.get());
        let id = p.get_message_id();
        let app = &self.app;
        attachment!(app, me, id, p, results);
        Promise::ok(())
    }

    fn watch(
        &mut self,
        params: relay::WatchParams,
        mut results: relay::WatchResults,
    ) -> Promise<(), Error> {
        let me = pry!(self.caller(false)).id;
        let p = pry!(params.get());
        let room = p.get_room_id();
        let scope = Scope {
            me,
            room,
            scanned: Default::default(),
            mention: p.get_mentions_only().then(|| self.principal.username.to_lowercase()),
        };
        let db = self.app.db.borrow();
        if room != 0 {
            pry!(store::room_access(&db, me, room).map_err(failure));
        }
        let cursor = pry!(db
            .query_row("SELECT coalesce(max(id),0) FROM messages", [], |r| r.get(0))
            .map_err(|e| failure(e.into())));
        let notify = pry!(p.get_notify_me().get_as_capability::<darude_runtime::cap_v1::Client>());
        let watches = self.watches.clone();
        Promise::from_future(async move {
            let token = watches.register(notify.into_client_hook(), scope, cursor).await?;
            results.get().set_watch(capnp_rpc::new_client(Watch { token, watches }));
            Ok(())
        })
    }
}

fn history(
    app: &App,
    me: i64,
    room: i64,
    thread: i64,
    before: i64,
    count: u32,
) -> capnp::Result<(Vec<Value>, bool)> {
    let db = app.db.borrow();
    store::room_access(&db, me, room).map_err(failure)?;
    let limit = page_size(count);
    let mut rows = store::messages(
        &db,
        "m.room=?2 AND (?3=0 OR m.id=?3 OR m.parent=?3) AND (?4=0 OR m.id<?4)
             ORDER BY m.id DESC LIMIT ?5",
        params![me, room, thread, before, (limit + 1) as i64],
    )
    .map_err(failure)?;

    let more = rows.len() > limit;
    rows.truncate(limit);
    rows.reverse();
    Ok((rows, more))
}
fn page_size(limit: u32) -> usize {
    if limit == 0 {
        30
    } else {
        (limit as usize).min(store::PAGE)
    }
}

fn write_messages(
    mut list: capnp::struct_list::Builder<'_, relay::message::Owned>,
    rows: &[Value],
) {
    for (i, m) in rows.iter().enumerate() {
        write_message(list.reborrow().get(i as u32), m);
    }
}
fn write_message(mut item: relay::message::Builder<'_>, m: &Value) {
    item.set_message_id(m["id"].as_i64().unwrap());
    item.set_room_id(m["room"].as_i64().unwrap());
    item.set_parent_id(m["parent"].as_i64().unwrap_or_default());
    item.set_author_id(m["author"].as_i64().unwrap());
    item.set_author(m["authorName"].as_str().unwrap());
    if let Some(handle) = m["apiHandle"].as_str() {
        item.set_api_handle(handle);
    }
    item.set_text(m["body"].as_str().unwrap());
    item.set_created_millis(m["created"].as_i64().unwrap());
    item.set_edited_millis(m["edited"].as_i64().unwrap_or_default());
    item.set_deleted(m["deleted"] == 1);
    item.set_pinned(m["pinned"] == 1);
    item.set_file_name(m["filename"].as_str().unwrap_or_default());
    item.set_file_bytes(m["size"].as_u64().unwrap_or_default() as u32);
    item.set_replies(m["replies"].as_u64().unwrap() as u32);
}

#[derive(Clone, Serialize, Deserialize)]
struct Scope {
    me: i64,
    room: i64,
    mention: Option<String>,
    // WatchSet persists the last delivered ID. Skip rows already ruled out
    // in this process while waiting for the next mention in a busy channel.
    #[serde(skip)]
    scanned: Rc<Cell<i64>>,
}

// A wake-up carries only IDs. Consumers fetch content through their live grant.
fn next_message(
    db: &Connection,
    scope: &Scope,
    cursor: i64,
) -> rusqlite::Result<Option<Hit<Scope>>> {
    let mut stmt = db.prepare_cached(&format!(
        "SELECT m.id,m.room,coalesce(m.parent,m.id),r.name IS NULL,m.body
         FROM messages m JOIN conversations r ON r.id=m.room
         WHERE {} AND m.id>?2 AND m.author!=?1 AND NOT m.deleted
         AND (?3=0 OR m.room=?3) ORDER BY m.id",
        store::VISIBLE
    ))?;
    let mut rows = stmt.query(params![scope.me, cursor.max(scope.scanned.get()), scope.room])?;
    while let Some(row) = rows.next()? {
        if let Some(handle) = &scope.mention {
            if !row.get::<_, bool>(3)?
                && !alerts::mentions(&row.get::<_, String>(4)?).contains(handle)
            {
                scope.scanned.set(row.get(0)?);
                continue;
            }
        }
        return Ok(Some(
            Hit::cursor(row.get(0)?)
                .with_extra("roomId", &row.get::<_, i64>(1)?.to_string())
                .with_extra("threadId", &row.get::<_, i64>(2)?.to_string()),
        ));
    }
    Ok(None)
}

struct Watch {
    token: String,
    watches: WatchSet<Scope>,
}
impl relay::watch::Server for Watch {
    fn stop(
        &mut self,
        _: relay::watch::StopParams,
        _: relay::watch::StopResults,
    ) -> Promise<(), Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
