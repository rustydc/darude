use super::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(super) enum Grant {
    Event { id: String, generation: u64, edit: bool },
    Busy,
    Create,
}
pub(super) fn restorer(keys: &Keys, store: Shared) -> Hook {
    let issuer = keys.clone();
    keys.restorer(move |grant| issue(&issuer, store.clone(), grant))
}
pub(super) fn issue(keys: &Keys, store: Shared, grant: Grant) -> capnp::Result<Hook> {
    let key = keys.key(&grant, "Calendar object")?;
    Ok(match grant {
        Grant::Busy => {
            key.wrap(calendar::availability::ServerDispatch { server: Availability(store) })
        }
        Grant::Create => key.wrap(calendar::creator::ServerDispatch { server: Creator(store) }),
        Grant::Event { id, generation, edit } => {
            let server = Event { store, id, generation, edit };
            server.check(false)?;
            key.wrap(calendar::event_cap::ServerDispatch { server })
        }
    })
}
struct Availability(Shared);
impl calendar::availability::Server for Availability {
    fn busy(
        &mut self,
        p: calendar::availability::BusyParams,
        mut out: calendar::availability::BusyResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let s = self.0.borrow();
        write_busy!(s, p, out);
        Promise::ok(())
    }
}
struct Creator(Shared);
impl calendar::creator::Server for Creator {
    fn create(
        &mut self,
        p: calendar::creator::CreateParams,
        mut out: calendar::creator::CreateResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let change = Change::Save {
            id: uuid::Uuid::new_v4().to_string(),
            version: String::new(),
            fields: read_fields!(p),
        };
        let id = pry!(self.0.borrow_mut().change(change).map_err(fail));
        out.get().set_id(&id);
        Promise::ok(())
    }
}
struct Event {
    store: Shared,
    id: String,
    generation: u64,
    edit: bool,
}
impl Event {
    fn check(&self, write: bool) -> capnp::Result<()> {
        if write && !self.edit {
            return Err(fail("Event is read-only."));
        }
        if self.store.borrow().generations.get(&self.id) != Some(&self.generation) {
            return Err(fail("Event unavailable."));
        }
        Ok(())
    }
}
impl calendar::event_cap::Server for Event {
    fn read(
        &mut self,
        _: calendar::event_cap::ReadParams,
        mut out: calendar::event_cap::ReadResults,
    ) -> Promise<(), Error> {
        pry!(self.check(false));
        let store = self.store.borrow();
        let r = &store.files[&self.id];
        write_event!(r, out);
        Promise::ok(())
    }
    fn update(
        &mut self,
        p: calendar::event_cap::UpdateParams,
        mut out: calendar::event_cap::UpdateResults,
    ) -> Promise<(), Error> {
        pry!(self.check(true));
        let p = pry!(p.get());
        let change = Change::Save {
            id: self.id.clone(),
            version: pry!(text(p.get_version())),
            fields: read_fields!(p),
        };
        let mut s = self.store.borrow_mut();
        pry!(s.change(change).map_err(fail));
        out.get().set_version(&s.files[&self.id].etag);
        Promise::ok(())
    }
    fn remove(
        &mut self,
        p: calendar::event_cap::RemoveParams,
        _: calendar::event_cap::RemoveResults,
    ) -> Promise<(), Error> {
        pry!(self.check(true));
        let change = Change::Delete {
            id: self.id.clone(),
            version: pry!(text(pry!(p.get()).get_version())),
        };
        pry!(self.store.borrow_mut().change(change).map_err(fail));
        Promise::ok(())
    }
}
