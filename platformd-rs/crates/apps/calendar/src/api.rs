use crate::{calendar_v1_capnp::calendar_v1 as calendar, ical::Fields, store::Change, Shared};
use capnp::{
    capability::{FromClientHook, Promise},
    Error,
};
use capnp_rpc::pry;
use darude_runtime::{
    rights::allows,
    sessions::{serve_sessions, SessionFactory, SessionProvides},
};
use std::rc::Rc;

pub fn register(store: Shared) {
    let factory: SessionFactory = Rc::new(move |ctx| {
        let store = store.clone();
        Box::pin(async move {
            let edit = allows(&ctx.rights, "edit");
            let view = edit || allows(&ctx.rights, "view");
            let busy = view || allows(&ctx.rights, "busy");
            let client: calendar::Client = capnp_rpc::new_client(Api { store, edit, view, busy });
            Ok(SessionProvides::new().add_with_schema(
                "calendar.v1",
                client.into_client_hook(),
                <calendar::Client as capnp::traits::HasTypeId>::TYPE_ID,
                include_bytes!(concat!(env!("OUT_DIR"), "/calendar.schema.bin")).to_vec(),
            ))
        })
    });
    tokio::task::spawn_local(async move {
        if let Err(e) = serve_sessions(factory).await {
            eprintln!("Calendar registration: {e}")
        }
    });
}
struct Api {
    store: Shared,
    edit: bool,
    view: bool,
    busy: bool,
}
fn fail(e: impl ToString) -> Error {
    Error::failed(e.to_string())
}
fn text(value: capnp::Result<capnp::text::Reader<'_>>) -> capnp::Result<String> {
    Ok(value?.to_str()?.to_owned())
}
impl calendar::Server for Api {
    fn busy(
        &mut self,
        p: calendar::BusyParams,
        mut out: calendar::BusyResults,
    ) -> Promise<(), Error> {
        if !self.busy {
            return Promise::err(fail("Busy access required."));
        }
        let p = pry!(p.get());
        let s = self.store.borrow();
        let events =
            pry!(s.between(&pry!(text(p.get_from())), &pry!(text(p.get_to()))).map_err(fail));
        let page: Vec<_> = events
            .iter()
            .filter(|e| e.event.busy)
            .skip(p.get_offset() as usize)
            .take(101)
            .collect();
        out.get().set_more(page.len() > 100);
        let mut spans = out.get().init_spans(page.len().min(100) as u32);
        for (i, e) in page.iter().take(100).enumerate() {
            let mut x = spans.reborrow().get(i as u32);
            x.set_start(&e.start);
            x.set_end(&e.end);
        }
        Promise::ok(())
    }
    fn events(
        &mut self,
        p: calendar::EventsParams,
        mut out: calendar::EventsResults,
    ) -> Promise<(), Error> {
        if !self.view {
            return Promise::err(fail("View access required."));
        }
        let p = pry!(p.get());
        let s = self.store.borrow();
        let events =
            pry!(s.between(&pry!(text(p.get_from())), &pry!(text(p.get_to()))).map_err(fail));
        let page = &events[events.len().min(p.get_offset() as usize)..];
        out.get().set_more(page.len() > 100);
        let mut rows = out.get().init_events(page.len().min(100) as u32);
        for (i, e) in page.iter().take(100).enumerate() {
            let mut x = rows.reborrow().get(i as u32);
            x.set_id(e.id);
            x.set_start(&e.start);
            x.set_end(&e.end);
            x.set_title(&e.event.fields.title);
            x.set_location(&e.event.fields.location);
        }
        Promise::ok(())
    }
    fn event(
        &mut self,
        p: calendar::EventParams,
        mut out: calendar::EventResults,
    ) -> Promise<(), Error> {
        if !self.view {
            return Promise::err(fail("View access required."));
        }
        let s = self.store.borrow();
        let id = pry!(text(pry!(p.get()).get_id()));
        let Some(r) = s.files.get(&id) else { return Promise::err(fail("Event not found.")) };
        let f = &r.master.fields;
        let mut o = out.get();
        o.set_version(&r.etag);
        o.set_title(&f.title);
        o.set_start(&f.start);
        o.set_end(&f.end);
        o.set_zone(&f.zone);
        o.set_location(&f.location);
        o.set_notes(&f.notes);
        o.set_repeat(&f.repeat);
        o.set_color(&f.color);
        Promise::ok(())
    }
    fn save(
        &mut self,
        p: calendar::SaveParams,
        mut out: calendar::SaveResults,
    ) -> Promise<(), Error> {
        if !self.edit {
            return Promise::err(fail("Edit access required."));
        }
        let p = pry!(p.get());
        let change = Change::Save {
            id: pry!(text(p.get_id())),
            version: pry!(text(p.get_version())),
            fields: Fields {
                title: pry!(text(p.get_title())),
                start: pry!(text(p.get_start())),
                end: pry!(text(p.get_end())),
                zone: pry!(text(p.get_zone())),
                location: pry!(text(p.get_location())),
                notes: pry!(text(p.get_notes())),
                repeat: pry!(text(p.get_repeat())),
                color: pry!(text(p.get_color())),
            },
        };
        let mut s = self.store.borrow_mut();
        let id = pry!(s.change(change).map_err(fail));
        out.get().set_id(&id);
        out.get().set_version(&s.files[&id].etag);
        Promise::ok(())
    }
    fn remove(
        &mut self,
        p: calendar::RemoveParams,
        _: calendar::RemoveResults,
    ) -> Promise<(), Error> {
        if !self.edit {
            return Promise::err(fail("Edit access required."));
        }
        let p = pry!(p.get());
        let change =
            Change::Delete { id: pry!(text(p.get_id())), version: pry!(text(p.get_version())) };
        pry!(self.store.borrow_mut().change(change).map_err(fail));
        Promise::ok(())
    }
}
