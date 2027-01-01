use super::*;
#[derive(Copy, Clone, Serialize, Deserialize)]
pub(super) struct Card {
    pub id: u64,
    // A card opened through a list stays constrained to that list.
    pub list: Option<u64>,
}
#[derive(Copy, Clone, Serialize, Deserialize)]
pub(super) enum Target {
    List(u64),
    Card(Card),
    Checklist(Card),
    Create(u64),
}
#[derive(Serialize, Deserialize)]
struct Grant {
    target: Target,
    actor: Actor,
    edit: bool,
}

pub(super) fn restorer(keys: &Keys, store: Shared, watches: WatchSet<Scope>) -> Hook {
    let issuer = keys.clone();
    keys.restorer(move |g: Grant| {
        let api = Api {
            store: store.clone(),
            keys: issuer.clone(),
            watches: watches.clone(),
            actor: g.actor,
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
    pub(super) fn object(&self, target: Target, edit: bool) -> capnp::Result<Hook> {
        self.check()?;
        if edit && !self.edit {
            return Err(fail("Edit access required."));
        }
        let grant = Grant { target, edit, actor: self.actor.clone() };
        let key = self.keys.key(&grant, "Projects object")?;
        let api = Api {
            store: self.store.clone(),
            keys: self.keys.clone(),
            watches: self.watches.clone(),
            actor: grant.actor,
            edit,
            view: true,
        };
        let server = Object { api, target };
        server.check()?;
        Ok(match target {
            Target::List(_) => key.wrap(projects::list_cap::ServerDispatch { server }),
            Target::Card(_) => key.wrap(projects::card_cap::ServerDispatch { server }),
            Target::Checklist(_) => key.wrap(projects::checklist::ServerDispatch { server }),
            Target::Create(_) => key.wrap(projects::card_creator::ServerDispatch { server }),
        })
    }
}
impl Object {
    fn list(&self) -> u64 {
        match self.target {
            Target::List(id) | Target::Create(id) => id,
            _ => unreachable!(),
        }
    }
    fn card(&self) -> Card {
        match self.target {
            Target::Card(c) | Target::Checklist(c) => c,
            _ => unreachable!(),
        }
    }
    fn find<'a>(&self, b: &'a board::Board) -> capnp::Result<&'a board::Card> {
        let card = self.card();
        b.cards
            .iter()
            .find(|c| c.id == card.id && card.list.is_none_or(|id| c.list == id && !c.archived))
            .ok_or_else(|| fail("Card unavailable."))
    }
    fn check(&self) -> capnp::Result<()> {
        let store = self.api.store.borrow();
        let b = store.board();
        match self.target {
            Target::Card(_) | Target::Checklist(_) => self.find(b).map(|_| ()),
            Target::List(id) | Target::Create(id) => b
                .lists
                .iter()
                .any(|l| l.id == id)
                .then_some(())
                .ok_or_else(|| fail("List unavailable.")),
        }
    }
    fn commit(&self, change: Change, nonce: Option<String>) -> capnp::Result<u64> {
        self.check()?;
        self.api.commit(change, nonce)
    }
}

impl projects::list_cap::Server for Object {
    fn cards(
        &mut self,
        p: projects::list_cap::CardsParams,
        mut out: projects::list_cap::CardsResults,
    ) -> Promise<(), Error> {
        let store = self.api.store.borrow();
        let b = store.board();
        let list = pry!(b
            .lists
            .iter()
            .find(|l| l.id == self.list())
            .ok_or_else(|| fail("List unavailable.")));
        let cards: Vec<_> = b
            .cards
            .iter()
            .filter(|c| c.list == list.id && !c.archived)
            .skip(pry!(p.get()).get_offset() as usize)
            .take(51)
            .collect();
        out.get().set_title(&list.title);
        out.get().set_more(cards.len() > 50);
        let mut entries = out.get().init_cards(cards.len().min(50) as u32);
        for (idx, c) in cards.into_iter().take(50).enumerate() {
            summary(entries.reborrow().get(idx as u32), c);
        }
        Promise::ok(())
    }
    fn open_card(
        &mut self,
        p: projects::list_cap::OpenCardParams,
        mut out: projects::list_cap::OpenCardResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let card = Card { id: p.get_id(), list: Some(self.list()) };
        vend_object!(
            out,
            projects::card_cap::Client,
            self.api.object(Target::Card(card), p.get_writable()),
            SCHEMA
        )
    }
    fn card_creator(
        &mut self,
        _: projects::list_cap::CardCreatorParams,
        mut out: projects::list_cap::CardCreatorResults,
    ) -> Promise<(), Error> {
        vend_object!(
            out,
            projects::card_creator::Client,
            self.api.object(Target::Create(self.list()), true),
            SCHEMA
        )
    }
}
impl projects::card_creator::Server for Object {
    fn create(
        &mut self,
        p: projects::card_creator::CreateParams,
        mut out: projects::card_creator::CreateResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let fields = Fields {
            title: Some(pry!(text(p.get_title()))),
            notes: Some(pry!(text(p.get_notes()))),
            due: Some(pry!(text(p.get_due()))),
            labels: Some(pry!(text(p.get_labels()))),
            assignee: None,
        };
        let id = pry!(
            self.commit(Change::Add { list: self.list(), fields }, Some(pry!(text(p.get_nonce()))))
        );
        out.get().set_id(id);
        Promise::ok(())
    }
}
impl projects::card_cap::Server for Object {
    fn read(
        &mut self,
        p: projects::card_cap::ReadParams,
        mut out: projects::card_cap::ReadResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let store = self.api.store.borrow();
        let c = pry!(self.find(store.board()));
        write_card!(out, c, p);
        Promise::ok(())
    }
    fn edit(
        &mut self,
        p: projects::card_cap::EditParams,
        _: projects::card_cap::EditResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let fields = pry!(edit_fields(&pry!(text(p.get_field())), pry!(text(p.get_value()))));
        pry!(self
            .commit(Change::Update { id: self.card().id, version: p.get_version(), fields }, None));
        Promise::ok(())
    }
    fn comment(
        &mut self,
        p: projects::card_cap::CommentParams,
        mut out: projects::card_cap::CommentResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let id = pry!(self.commit(
            Change::Comment { id: self.card().id, text: pry!(text(p.get_text())) },
            Some(pry!(text(p.get_nonce())))
        ));
        out.get().set_comment_id(id);
        Promise::ok(())
    }
    fn checklist(
        &mut self,
        p: projects::card_cap::ChecklistParams,
        mut out: projects::card_cap::ChecklistResults,
    ) -> Promise<(), Error> {
        vend_object!(
            out,
            projects::checklist::Client,
            self.api.object(Target::Checklist(self.card()), pry!(p.get()).get_writable()),
            SCHEMA
        )
    }
}
impl projects::checklist::Server for Object {
    fn read(
        &mut self,
        _: projects::checklist::ReadParams,
        mut out: projects::checklist::ReadResults,
    ) -> Promise<(), Error> {
        let store = self.api.store.borrow();
        let c = pry!(self.find(store.board()));
        write_steps(out.get().init_steps(c.steps.len() as u32), c);
        Promise::ok(())
    }
    fn add(
        &mut self,
        p: projects::checklist::AddParams,
        mut out: projects::checklist::AddResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let id = pry!(self.commit(
            Change::AddStep { id: self.card().id, text: pry!(text(p.get_text())) },
            Some(pry!(text(p.get_nonce())))
        ));
        out.get().set_step_id(id);
        Promise::ok(())
    }
    fn set(
        &mut self,
        p: projects::checklist::SetParams,
        _: projects::checklist::SetResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.commit(
            Change::SetStep { id: self.card().id, step: p.get_step_id(), checked: p.get_checked() },
            None
        ));
        Promise::ok(())
    }
}
