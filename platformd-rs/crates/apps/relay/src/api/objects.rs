use super::*;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum Target {
    Room,
    Thread(i64),
    Message { thread: i64, id: i64 },
    Post(i64),
}
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Grant {
    me: i64,
    room: i64,
    target: Target,
    edit: bool,
}

pub(super) fn restorer(keys: &Keys, app: Rc<App>) -> Hook {
    let issuer = keys.clone();
    keys.restorer(move |grant| Object { keys: issuer.clone(), app: app.clone(), grant }.issue())
}
pub(super) fn open(
    api: &Api,
    me: i64,
    room: i64,
    target: Target,
    edit: bool,
) -> capnp::Result<Hook> {
    Object { keys: api.keys.clone(), app: api.app.clone(), grant: Grant { me, room, target, edit } }
        .issue()
}
struct Object {
    keys: Keys,
    app: Rc<App>,
    grant: Grant,
}
impl Object {
    fn issue(self) -> capnp::Result<Hook> {
        self.check()?;
        let key = self.keys.key(&self.grant, "Relay object")?;
        Ok(match self.grant.target {
            Target::Room => key.wrap(relay::room_cap::ServerDispatch { server: self }),
            Target::Thread(_) => key.wrap(relay::thread_cap::ServerDispatch { server: self }),
            Target::Message { .. } => key.wrap(relay::message_cap::ServerDispatch { server: self }),
            Target::Post(_) => key.wrap(relay::poster::ServerDispatch { server: self }),
        })
    }
    fn child(&self, target: Target, edit: bool) -> capnp::Result<Hook> {
        if edit && !self.grant.edit {
            return Err(Error::failed("Read-only conversation".into()));
        }
        Self {
            keys: self.keys.clone(),
            app: self.app.clone(),
            grant: Grant { target, edit, ..self.grant },
        }
        .issue()
    }
    fn thread(&self) -> i64 {
        match self.grant.target {
            Target::Room => 0,
            Target::Thread(id) | Target::Post(id) | Target::Message { thread: id, .. } => id,
        }
    }
    fn message(&self) -> i64 {
        let Target::Message { id, .. } = self.grant.target else { unreachable!() };
        id
    }
    // Re-run membership and containment checks on every operation, including
    // restoration. Zero is the room sentinel, never a valid thread handle.
    fn check(&self) -> capnp::Result<()> {
        let g = self.grant;
        let db = self.app.db.borrow();
        store::room_access(&db, g.me, g.room).map_err(failure)?;
        let thread = self.thread();
        if matches!(g.target, Target::Thread(_)) || thread != 0 {
            let valid = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE room=? AND id=? AND parent IS NULL
                 AND (NOT deleted OR EXISTS(SELECT 1 FROM messages WHERE parent=? AND NOT deleted)))",
                [g.room, thread, thread],|r|r.get::<_,bool>(0),
            ).map_err(|e|failure(e.into()))?;
            if !valid {
                return Err(Error::failed("Thread unavailable".into()));
            }
        }
        if let Target::Message { id, .. } = g.target {
            let valid = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages WHERE room=? AND id=? AND NOT deleted
                 AND (?=0 OR id=? OR parent=?))",
                    [g.room, id, thread, thread, thread],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(|e| failure(e.into()))?;
            if !valid {
                return Err(Error::failed("Message unavailable".into()));
            }
        }
        Ok(())
    }
    fn page(&self, before: i64, count: u32) -> capnp::Result<(Vec<Value>, bool)> {
        self.check()?;
        history(&self.app, self.grant.me, self.grant.room, self.thread(), before, count)
    }
    fn message_cap(&self, id: i64) -> capnp::Result<Hook> {
        self.child(Target::Message { thread: self.thread(), id }, false)
    }
}

macro_rules! conversation {
    ($interface:ident) => {
        fn history(
            &mut self,
            p: relay::$interface::HistoryParams,
            mut out: relay::$interface::HistoryResults,
        ) -> Promise<(), Error> {
            let p = pry!(p.get());
            let (rows, more) = pry!(self.page(p.get_before_id(), p.get_limit()));
            out.get().set_more(more);
            write_messages(out.get().init_messages(rows.len() as u32), &rows);
            Promise::ok(())
        }
        fn open_message(
            &mut self,
            p: relay::$interface::OpenMessageParams,
            mut out: relay::$interface::OpenMessageResults,
        ) -> Promise<(), Error> {
            vend_object!(
                out,
                relay::message_cap::Client,
                self.message_cap(pry!(p.get()).get_message_id()),
                SCHEMA
            )
        }
        fn poster(
            &mut self,
            _: relay::$interface::PosterParams,
            mut out: relay::$interface::PosterResults,
        ) -> Promise<(), Error> {
            vend_object!(
                out,
                relay::poster::Client,
                self.child(Target::Post(self.thread()), true),
                SCHEMA
            )
        }
    };
}
impl relay::room_cap::Server for Object {
    conversation!(room_cap);
    fn open_thread(
        &mut self,
        p: relay::room_cap::OpenThreadParams,
        mut out: relay::room_cap::OpenThreadResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        vend_object!(
            out,
            relay::thread_cap::Client,
            self.child(Target::Thread(p.get_thread_id()), p.get_writable()),
            SCHEMA
        )
    }
}
impl relay::thread_cap::Server for Object {
    conversation!(thread_cap);
}
impl relay::message_cap::Server for Object {
    fn read(
        &mut self,
        _: relay::message_cap::ReadParams,
        mut out: relay::message_cap::ReadResults,
    ) -> Promise<(), Error> {
        pry!(self.check());
        let rows = pry!(store::messages(
            &self.app.db.borrow(),
            "m.room=?2 AND m.id=?3",
            params![self.grant.me, self.grant.room, self.message()]
        )
        .map_err(failure));
        let row = pry!(rows.first().ok_or_else(|| Error::failed("Message unavailable".into())));
        write_message(out.get().init_message(), row);
        Promise::ok(())
    }
    fn attachment(
        &mut self,
        p: relay::message_cap::AttachmentParams,
        mut out: relay::message_cap::AttachmentResults,
    ) -> Promise<(), Error> {
        pry!(self.check());
        let p = pry!(p.get());
        let (app, me, id) = (&self.app, self.grant.me, self.message());
        attachment!(app, me, id, p, out);
        Promise::ok(())
    }
}
impl relay::poster::Server for Object {
    fn post(
        &mut self,
        p: relay::poster::PostParams,
        mut out: relay::poster::PostResults,
    ) -> Promise<(), Error> {
        pry!(self.check());
        let p = pry!(p.get());
        let g = self.grant;
        let user = User { id: g.me, edit: g.edit, local: false };
        let thread = self.thread();
        let nonce = pry!(pry!(p.get_nonce()).to_str());
        if nonce.is_empty() || nonce.len() > 80 {
            return Promise::err(failure(bad("Use a unique send identifier up to 80 bytes")));
        }
        // Relay deduplicates by author. A retry must stay in this destination.
        let nonce = format!("poster:{:x}", Sha256::digest(format!("{}:{thread}:{nonce}", g.room)));
        let action = store::Action::Send {
            room: g.room,
            parent: (thread != 0).then_some(thread),
            body: pry!(pry!(p.get_text()).to_str()).to_owned(),
            nonce,
            file: None,
        };
        let value = pry!(self.app.apply(user, action, None).map_err(failure));
        out.get().set_message_id(value["id"].as_i64().unwrap());
        Promise::ok(())
    }
}
