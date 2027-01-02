use super::*;
use crate::note::{Item, Note};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct SectionRef {
    id: String,
    generation: u64,
}

impl SectionRef {
    fn valid(&self, note: &Note) -> bool {
        self.id.is_empty()
            || note.sections.iter().any(|s| s.id == self.id && s.generation == self.generation)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Target {
    Section(SectionRef),
    Item { id: String, section: Option<SectionRef> },
    Append(SectionRef),
}
#[derive(Serialize, Deserialize)]
struct Grant {
    target: Target,
    author: Author,
    edit: bool,
}

pub(super) fn restorer(keys: &Keys, store: Shared) -> Hook {
    let issuer = keys.clone();
    keys.restorer(move |g: Grant| {
        let api = Api {
            store: store.clone(),
            keys: issuer.clone(),
            author: g.author,
            edit: g.edit,
            view: true,
        };
        api.object(g.target, g.edit)
    })
}

struct Object {
    api: Api,
    target: Target,
}
impl Api {
    pub(super) fn section_ref(&self, id: String) -> capnp::Result<SectionRef> {
        if !self.view {
            return Err(Error::failed("Insufficient Jot access".into()));
        }
        let store = self.store.borrow();
        let generation = if id.is_empty() {
            0
        } else {
            store
                .note()
                .sections
                .iter()
                .find(|s| s.id == id)
                .ok_or_else(|| Error::failed("Section unavailable".into()))?
                .generation
        };
        Ok(SectionRef { id, generation })
    }

    pub(super) fn object(&self, target: Target, edit: bool) -> capnp::Result<Hook> {
        if !self.view || (edit && !self.edit) {
            return Err(Error::failed("Insufficient Jot access".into()));
        }
        let grant = Grant { target, edit, author: self.author.clone() };
        let key = self.keys.key(&grant, "Jot object")?;
        let api = Api {
            store: self.store.clone(),
            keys: self.keys.clone(),
            author: grant.author,
            edit,
            view: true,
        };
        let server = Object { api, target: grant.target };
        server.check(self.store.borrow().note())?;
        Ok(match server.target {
            Target::Section(_) => key.wrap(jot::section_cap::ServerDispatch { server }),
            Target::Item { .. } => key.wrap(jot::item_cap::ServerDispatch { server }),
            Target::Append(_) => key.wrap(jot::appender::ServerDispatch { server }),
        })
    }
}

impl Object {
    fn section(&self) -> &SectionRef {
        match &self.target {
            Target::Section(id) | Target::Append(id) => id,
            _ => unreachable!(),
        }
    }
    fn item<'a>(&self, note: &'a Note) -> capnp::Result<&'a Item> {
        let Target::Item { id, section } = &self.target else { unreachable!() };
        note.items
            .iter()
            .find(|i| {
                &i.id == id && section.as_ref().is_none_or(|s| s.id == i.section && s.valid(note))
            })
            .ok_or_else(|| Error::failed("Item unavailable".into()))
    }
    fn check(&self, note: &Note) -> capnp::Result<()> {
        match &self.target {
            Target::Item { .. } => self.item(note).map(|_| ()),
            Target::Section(id) | Target::Append(id) if !id.valid(note) => {
                Err(Error::failed("Section unavailable".into()))
            }
            _ => Ok(()),
        }
    }
    fn item_id(&self) -> capnp::Result<String> {
        Ok(self.item(self.api.store.borrow().note())?.id.clone())
    }
}
impl jot::section_cap::Server for Object {
    fn read(
        &mut self,
        _: jot::section_cap::ReadParams,
        mut out: jot::section_cap::ReadResults,
    ) -> Promise<(), Error> {
        let store = self.api.store.borrow();
        let n = store.note();
        pry!(self.check(n));
        if let Some(s) = n.sections.iter().find(|s| s.id == self.section().id) {
            out.get().set_text(&s.text)
        }
        let items: Vec<_> = n.items.iter().filter(|i| i.section == self.section().id).collect();
        let mut rows = out.get().init_items(items.len() as u32);
        for (idx, item) in items.into_iter().enumerate() {
            write_item(rows.reborrow().get(idx as u32), item);
        }
        Promise::ok(())
    }
    fn open_item(
        &mut self,
        p: jot::section_cap::OpenItemParams,
        mut out: jot::section_cap::OpenItemResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let target =
            Target::Item { id: pry!(text(p.get_id())), section: Some(self.section().clone()) };
        vend_object!(out, jot::item_cap::Client, self.api.object(target, p.get_writable()), SCHEMA)
    }
    fn appender(
        &mut self,
        _: jot::section_cap::AppenderParams,
        mut out: jot::section_cap::AppenderResults,
    ) -> Promise<(), Error> {
        vend_object!(
            out,
            jot::appender::Client,
            self.api.object(Target::Append(self.section().clone()), true),
            SCHEMA
        )
    }
}
impl jot::item_cap::Server for Object {
    fn read(
        &mut self,
        _: jot::item_cap::ReadParams,
        mut out: jot::item_cap::ReadResults,
    ) -> Promise<(), Error> {
        let store = self.api.store.borrow();
        write_item(out.get().init_item(), pry!(self.item(store.note())));
        Promise::ok(())
    }
    fn set_checked(
        &mut self,
        p: jot::item_cap::SetCheckedParams,
        _: jot::item_cap::SetCheckedResults,
    ) -> Promise<(), Error> {
        pry!(self.api.commit(Change::CheckOne {
            id: pry!(self.item_id()),
            checked: pry!(p.get()).get_checked()
        }));
        Promise::ok(())
    }
    fn rename(
        &mut self,
        p: jot::item_cap::RenameParams,
        _: jot::item_cap::RenameResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.api.commit(Change::Rename {
            id: pry!(self.item_id()),
            was: pry!(text(p.get_current_text())),
            text: pry!(text(p.get_text()))
        }));
        Promise::ok(())
    }
}
impl jot::appender::Server for Object {
    fn append(
        &mut self,
        p: jot::appender::AppendParams,
        _: jot::appender::AppendResults,
    ) -> Promise<(), Error> {
        pry!(self.check(self.api.store.borrow().note()));
        pry!(self.api.commit(Change::Append {
            text: pry!(text(pry!(p.get()).get_text())),
            section: self.section().id.clone()
        }));
        Promise::ok(())
    }
}
