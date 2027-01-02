use crate::{
    jot_v1_capnp::jot_v1 as jot,
    note::{Author, Change, Section},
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

mod objects;
use darude_runtime::{
    objects::{Hook, Keys},
    vend_object,
};

pub fn register(store: Shared, keys: Keys) {
    let factory: SessionFactory = Rc::new(move |ctx| {
        let store = store.clone();
        let keys = keys.clone();
        Box::pin(async move {
            let edit = allows(&ctx.rights, "edit");
            let view = edit || allows(&ctx.rights, "view");
            let author = Author { name: ctx.principal.display().into(), id: ctx.principal.user_id };
            let restore = objects::restorer(&keys, store.clone());
            let client: jot::Client =
                capnp_rpc::new_client(Api { keys, store, edit, view, author });
            Ok(SessionProvides::new().add("restorable.v1", restore).add_with_schema(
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
    keys: Keys,
    store: Shared,
    author: Author,
    edit: bool,
    view: bool,
}

impl Api {
    fn commit(&self, change: Change) -> capnp::Result<Option<String>> {
        if let Some(e) = deny_if_readonly("Jot", "edit", self.edit) {
            return Err(e);
        }
        self.store
            .borrow_mut()
            .commit(change, None, &self.author)
            .map_err(|e| Error::failed(e.message().into()))
    }
}

fn text(value: capnp::Result<capnp::text::Reader<'_>>) -> capnp::Result<String> {
    Ok(value?.to_str()?.to_owned())
}

fn write_item(mut row: jot::item::Builder<'_>, item: &crate::note::Item) {
    row.set_id(&item.id);
    row.set_text(&item.text);
    row.set_checked(item.checked);
    row.set_section_id(&item.section);
    row.set_parent_id(&item.parent);
    if let Some(author) = &item.added_by {
        row.set_added_by(&author.id);
        row.set_added_by_name(&author.name);
    }
}

impl jot::Server for Api {
    fn open_section(
        &mut self,
        p: jot::OpenSectionParams,
        mut out: jot::OpenSectionResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        vend_object!(
            out,
            jot::section_cap::Client,
            self.object(
                objects::Target::Section(pry!(self.section_ref(pry!(text(p.get_section_id()))))),
                p.get_writable()
            ),
            SCHEMA
        )
    }
    fn open_item(
        &mut self,
        p: jot::OpenItemParams,
        mut out: jot::OpenItemResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        vend_object!(
            out,
            jot::item_cap::Client,
            self.object(
                objects::Target::Item { id: pry!(text(p.get_id())), section: None },
                p.get_writable()
            ),
            SCHEMA
        )
    }
    fn appender(
        &mut self,
        p: jot::AppenderParams,
        mut out: jot::AppenderResults,
    ) -> Promise<(), Error> {
        vend_object!(
            out,
            jot::appender::Client,
            self.object(
                objects::Target::Append(pry!(
                    self.section_ref(pry!(text(pry!(p.get()).get_section_id())))
                )),
                true
            ),
            SCHEMA
        )
    }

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
        r.set_checklist(true);
        let mut sections = r.reborrow().init_sections(note.sections.len() as u32);
        for (i, section) in note.sections.iter().enumerate() {
            let mut entry = sections.reborrow().get(i as u32);
            entry.set_id(&section.id);
            entry.set_text(&section.text);
        }
        let mut rows = r.init_items(note.items.len() as u32);
        for (i, item) in note.items.iter().enumerate() {
            write_item(rows.reborrow().get(i as u32), item);
        }
        Promise::ok(())
    }

    fn add_item(
        &mut self,
        p: jot::AddItemParams,
        mut out: jot::AddItemResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let line = pry!(text(p.get_text()));
        let section = pry!(text(p.get_section_id()));
        let parent = pry!(text(p.get_parent_id()));
        let id = pry!(self.commit(Change::Add { lines: vec![line], section, parent }));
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
        pry!(self.commit(Change::Remove {
            id: pry!(text(p.get_id())),
            text: pry!(text(p.get_current_text())),
            checked: p.get_checked()
        }));
        Promise::ok(())
    }

    fn add_section(
        &mut self,
        p: jot::AddSectionParams,
        mut out: jot::AddSectionResults,
    ) -> Promise<(), Error> {
        let id = uuid::Uuid::new_v4().to_string();
        pry!(self.commit(Change::Section {
            section: Section {
                generation: 0,
                id: id.clone(),
                text: pry!(text(pry!(p.get()).get_text()))
            },
            include: Default::default()
        }));
        out.get().set_id(&id);
        Promise::ok(())
    }

    fn rename_section(
        &mut self,
        p: jot::RenameSectionParams,
        _: jot::RenameSectionResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.commit(Change::Relabel {
            id: pry!(text(p.get_id())),
            was: pry!(text(p.get_current_text())),
            text: pry!(text(p.get_text()))
        }));
        Promise::ok(())
    }

    fn move_item(&mut self, p: jot::MoveItemParams, _: jot::MoveItemResults) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.commit(Change::Move {
            id: pry!(text(p.get_id())),
            section: pry!(text(p.get_section_id())),
            parent: pry!(text(p.get_parent_id())),
            before: None
        }));
        Promise::ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::note::Store;
    use std::cell::RefCell;

    #[tokio::test(flavor = "current_thread")]
    async fn section_and_author_follow_the_capability() -> anyhow::Result<()> {
        tokio::task::LocalSet::new()
            .run_until(async {
                let path =
                    std::env::temp_dir().join(format!("jot-api-{}.json", uuid::Uuid::new_v4()));
                let store = Rc::new(RefCell::new(Store::open(path.clone())?));
                let dir = path.with_extension("keys");
                std::fs::create_dir(&dir)?;
                let keys = Keys::open(&dir)?;
                let client = |edit| -> jot::Client {
                    capnp_rpc::new_client(Api {
                        keys: keys.clone(),
                        store: store.clone(),
                        edit,
                        view: true,
                        author: Author { id: "agent-1".into(), name: "TARS".into() },
                    })
                };
                let editor = client(true);
                let viewer = client(false);
                let mut section = editor.add_section_request();
                section.get().set_text("Market");
                let result = section.send().promise.await?;
                let id = text(result.get()?.get_id())?;
                let mut add = editor.add_item_request();
                add.get().set_text("Figs");
                add.get().set_section_id(&id);
                add.send().promise.await?;
                let mut blocked = viewer.add_section_request();
                blocked.get().set_text("Kitchen");
                assert!(blocked.send().promise.await.is_err());
                let snapshot = viewer.snapshot_request().send().promise.await?;
                let data = snapshot.get()?;
                assert!(data.get_checklist());
                let sections = data.get_sections()?;
                assert_eq!(sections.len(), 1);
                assert_eq!(text(sections.get(0).get_text())?, "Market");
                let item = data.get_items()?.get(0);
                assert_eq!(text(item.get_section_id())?, id);
                assert_eq!(text(item.get_added_by())?, "agent-1");
                assert_eq!(text(item.get_added_by_name())?, "TARS");
                let mut req = editor.open_section_request();
                req.get().set_section_id(&id);
                req.get().set_writable(true);
                let section = req.send().promise.await?.get()?.get_cap()?;
                let appender = section.appender_request().send().promise.await?.get()?.get_cap()?;
                let mut req = section.open_item_request();
                let item_id = text(item.get_id())?;
                req.get().set_id(&item_id);
                let handle = req.send().promise.await?.get()?.get_cap()?;
                let mut add = editor.add_item_request();
                add.get().set_section_id(&id);
                add.get().set_parent_id(&item_id);
                add.get().set_text("Fresh");
                let child_id = text(add.send().promise.await?.get()?.get_id())?;
                let contents = section.read_request().send().promise.await?;
                assert_eq!(text(contents.get()?.get_items()?.get(1).get_parent_id())?, item_id);
                // A single-item grant cannot check the whole group.
                let mut req = editor.open_item_request();
                req.get().set_id(&item_id);
                req.get().set_writable(true);
                let one = req.send().promise.await?.get()?.get_cap()?;
                let mut check = one.set_checked_request();
                check.get().set_checked(true);
                assert!(check.send().promise.await.is_err());
                assert!(store.borrow().note().items.iter().all(|i| !i.checked));
                let mut check = editor.set_checked_request();
                check.get().set_id(&item_id);
                check.get().set_checked(true);
                check.send().promise.await?;
                assert!(store.borrow().note().items.iter().all(|i| i.checked));
                let mut detach = editor.move_item_request();
                detach.get().set_id(&child_id);
                detach.send().promise.await?;
                assert!(store.borrow().note().items[1].parent.is_empty());
                let user = Author { id: "a".into(), name: "A".into() };
                {
                    let mut store = store.borrow_mut();
                    store
                        .commit(
                            Change::Unsection { id: id.clone(), was: "Market".into() },
                            None,
                            &user,
                        )
                        .unwrap();
                    store
                        .commit(
                            Change::Section {
                                section: Section { id, text: "Market".into(), generation: 1 },
                                include: [item_id].into(),
                            },
                            None,
                            &user,
                        )
                        .unwrap();
                }
                assert!(section.read_request().send().promise.await.is_err());
                assert!(section.appender_request().send().promise.await.is_err());
                assert!(handle.read_request().send().promise.await.is_err());
                let mut append = appender.append_request();
                append.get().set_text("Bread");
                assert!(append.send().promise.await.is_err());
                std::fs::remove_dir_all(dir)?;
                std::fs::remove_file(path)?;
                Ok(())
            })
            .await
    }
}
