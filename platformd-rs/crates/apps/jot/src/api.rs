use crate::{
    jot_v1_capnp::jot_v1 as jot,
    note::{Change, Item},
    Shared,
};
use capnp::{
    capability::{FromClientHook, Promise},
    Error,
};
use capnp_rpc::pry;
use darude_runtime::{
    rights::{allows, deny_if_readonly},
    sessions::{serve_sessions, SessionFactory, SessionProvides},
};
use std::rc::Rc;

const SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/jot.schema.bin"));

pub fn register(store: Shared) {
    let factory: SessionFactory = Rc::new(move |ctx| {
        let store = store.clone();
        Box::pin(async move {
            let edit = allows(&ctx.rights, "edit");
            let view = edit || allows(&ctx.rights, "view");
            let client: jot::Client = capnp_rpc::new_client(Api { store, edit, view });
            Ok(SessionProvides::new().add_with_schema(
                "jot.v1",
                client.into_client_hook(),
                <jot::Client as capnp::traits::HasTypeId>::TYPE_ID,
                SCHEMA.to_vec(),
            ))
        })
    });
    tokio::task::spawn_local(async move {
        if let Err(e) = serve_sessions(factory).await {
            eprintln!("Jot registration: {e}");
        }
    });
}

struct Api {
    store: Shared,
    edit: bool,
    view: bool,
}

impl Api {
    fn commit(&self, change: Change) -> capnp::Result<Option<String>> {
        if let Some(e) = deny_if_readonly("Jot", "edit", self.edit) {
            return Err(e);
        }
        self.store.borrow_mut().commit(change, None).map_err(|e| Error::failed(e.message().into()))
    }
}

fn text(value: capnp::Result<capnp::text::Reader<'_>>) -> capnp::Result<String> {
    Ok(value?.to_str()?.to_owned())
}

impl jot::Server for Api {
    fn snapshot(
        &mut self,
        _: jot::SnapshotParams,
        mut out: jot::SnapshotResults,
    ) -> Promise<(), Error> {
        if !self.view {
            return Promise::err(Error::failed("View access required".into()));
        }
        let store = self.store.borrow();
        let note = store.note();
        let mut r = out.get();
        r.set_revision(note.revision);
        r.set_title(&note.title);
        r.set_body(&note.body);
        r.set_checklist(note.checklist);
        let mut rows = r.init_items(note.items.len() as u32);
        for (i, item) in note.items.iter().enumerate() {
            let mut row = rows.reborrow().get(i as u32);
            row.set_id(&item.id);
            row.set_text(&item.text);
            row.set_checked(item.checked);
        }
        Promise::ok(())
    }

    fn add_item(
        &mut self,
        p: jot::AddItemParams,
        mut out: jot::AddItemResults,
    ) -> Promise<(), Error> {
        let line = pry!(text(pry!(p.get()).get_text()));
        let id = pry!(self.commit(Change::Add { lines: vec![line] }));
        out.get().set_id(id.unwrap());
        Promise::ok(())
    }

    fn set_checked(
        &mut self,
        p: jot::SetCheckedParams,
        _: jot::SetCheckedResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.commit(Change::Check { id: pry!(text(p.get_id())), checked: p.get_checked() }));
        Promise::ok(())
    }

    fn rename_item(
        &mut self,
        p: jot::RenameItemParams,
        _: jot::RenameItemResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.commit(Change::Rename {
            id: pry!(text(p.get_id())),
            was: pry!(text(p.get_current_text())),
            text: pry!(text(p.get_text()))
        }));
        Promise::ok(())
    }

    fn edit_note(&mut self, p: jot::EditNoteParams, _: jot::EditNoteResults) -> Promise<(), Error> {
        let p = pry!(p.get());
        let was = pry!(text(p.get_current_text()));
        let text_value = pry!(text(p.get_text()));
        let change = match pry!(text(p.get_field())).as_str() {
            "title" => Change::Title { was, text: text_value },
            "body" => Change::Body { was, text: text_value },
            _ => return Promise::err(Error::failed("Choose title or body".into())),
        };
        pry!(self.commit(change));
        Promise::ok(())
    }

    fn remove_item(
        &mut self,
        p: jot::RemoveItemParams,
        _: jot::RemoveItemResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.commit(Change::Remove(Item {
            id: pry!(text(p.get_id())),
            text: pry!(text(p.get_current_text())),
            checked: p.get_checked()
        })));
        Promise::ok(())
    }
}
