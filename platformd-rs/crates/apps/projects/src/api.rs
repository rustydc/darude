//! Small, typed tools for planning and collaboration. The session owns identity.
use crate::{
    board::{self, Actor, Change, Fields},
    projects_v1_capnp::projects_v1 as projects,
    Shared,
};
use capnp::{
    capability::{FromClientHook, Promise},
    Error,
};
use capnp_rpc::pry;
use darude_runtime::{
    rights::allows,
    sessions::{serve_sessions, SessionFactory, SessionProvides},
    watch::{Hit, WatchSet},
};
use serde::{Deserialize, Serialize};
use std::{rc::Rc, time::Duration};

const SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/projects.schema.bin"));

fn edit_fields(field: &str, value: String) -> capnp::Result<Fields> {
    let value = Some(value);
    let mut fields = Fields::default();
    match field {
        "title" => fields.title = value,
        "notes" => fields.notes = value,
        "due" => fields.due = value,
        "assignee" => fields.assignee = value,
        "labels" => fields.labels = value,
        _ => return Err(fail("Choose title, notes, due, assignee or labels.")),
    }

    Ok(fields)
}
fn write_steps(mut steps: capnp::struct_list::Builder<'_, projects::step::Owned>, c: &board::Card) {
    for (i, s) in c.steps.iter().enumerate() {
        let mut step = steps.reborrow().get(i as u32);
        step.set_id(s.id);
        step.set_text(&s.text);
        step.set_checked(s.checked);
    }
}
macro_rules! write_card {
    ($out:ident, $c:ident, $p:ident) => {{
        let mut r = $out.get();
        summary(r.reborrow().init_card(), $c);
        r.set_notes(&$c.notes);
        write_steps(r.reborrow().init_steps($c.steps.len() as u32), $c);
        let end = $c.comments.partition_point(|m| $p.get_before() == 0 || m.id < $p.get_before());
        let start = end.saturating_sub(20);
        r.set_more(start > 0);
        let mut comments = r.init_comments((end - start) as u32);
        for (i, m) in $c.comments[start..end].iter().enumerate() {
            let mut row = comments.reborrow().get(i as u32);
            row.set_id(m.id);
            row.set_author(&m.author);
            row.set_text(&m.text);
            row.set_at_ms(m.at);
            row.set_via_api(m.via_api);
        }
    }};
}
mod objects;
use darude_runtime::{
    objects::{Hook, Keys},
    vend_object,
};

pub fn register(store: Shared, keys: Keys) {
    let watches = WatchSet::load("projects.activity", darude_runtime::watch::default_run_dir());
    let source = store.clone();
    tokio::task::spawn_local(watches.clone().poll_loop(
        Duration::from_secs(1),
        move |scope: Scope, cursor| {
            let hit = next_hit(source.borrow().board(), &scope, cursor);
            async move { Ok(hit) }
        },
    ));
    let factory: SessionFactory = Rc::new(move |mut ctx| {
        let store = store.clone();
        let watches = watches.clone();
        let keys = keys.clone();
        Box::pin(async move {
            if ctx.is_platform {
                if let Some(me) = ctx.requires.take::<darude_runtime::self_::Client>("self") {
                    watches.rearm_from_self(&me).await;
                }
            }
            let edit = allows(&ctx.rights, "edit");
            let view = edit || allows(&ctx.rights, "view");
            let actor = Actor {
                id: ctx.principal.user_id.clone(),
                name: ctx.principal.display().into(),
                via_api: true,
            };
            let restore = objects::restorer(&keys, store.clone(), watches.clone());
            let client: projects::Client =
                capnp_rpc::new_client(Api { keys, store, watches, actor, edit, view });
            Ok(SessionProvides::new().add("restorable.v1", restore).add_with_schema(
                "projects.v1",
                client.into_client_hook(),
                <projects::Client as capnp::traits::HasTypeId>::TYPE_ID,
                SCHEMA.to_vec(),
            ))
        })
    });
    tokio::task::spawn_local(async move {
        if let Err(e) = serve_sessions(factory).await {
            eprintln!("Projects registration: {e}");
        }
    });
}

struct Api {
    keys: Keys,
    store: Shared,
    actor: Actor,
    edit: bool,
    view: bool,
    watches: WatchSet<Scope>,
}
fn fail(s: &str) -> Error {
    Error::failed(s.into())
}
fn text(value: capnp::Result<capnp::text::Reader<'_>>) -> capnp::Result<String> {
    Ok(value?.to_str()?.to_owned())
}
impl Api {
    fn check(&self) -> capnp::Result<()> {
        if !self.view || self.actor.id.is_empty() {
            return Err(fail("View access and a Darude identity required."));
        }
        if self.edit {
            self.store.borrow_mut().visit(&self.actor);
        }
        Ok(())
    }

    fn commit(&self, change: Change, nonce: Option<String>) -> capnp::Result<u64> {
        self.check()?;
        if !self.edit {
            return Err(fail("Edit access required."));
        }
        self.store
            .borrow_mut()
            .commit(change, nonce.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()), &self.actor)
            .map_err(|e| fail(e.message()))
    }
}

fn summary(mut out: projects::summary::Builder<'_>, c: &board::Card) {
    out.set_id(c.id);
    out.set_version(c.version);
    out.set_list_id(c.list);
    out.set_title(&c.title);
    out.set_due(&c.due);
    out.set_labels(&c.labels);
    out.set_assignee(&c.assignee);
    out.set_archived(c.archived);
    out.set_steps(c.steps.len() as u32);
    out.set_checked(c.steps.iter().filter(|s| s.checked).count() as u32);
    out.set_comments(c.comments.len() as u32);
    out.set_creator(&c.creator);
}

impl projects::Server for Api {
    fn open_list(
        &mut self,
        p: projects::OpenListParams,
        mut out: projects::OpenListResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        vend_object!(
            out,
            projects::list_cap::Client,
            self.object(objects::Target::List(p.get_list_id()), p.get_writable()),
            SCHEMA
        )
    }
    fn open_card(
        &mut self,
        p: projects::OpenCardParams,
        mut out: projects::OpenCardResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        vend_object!(
            out,
            projects::card_cap::Client,
            self.object(
                objects::Target::Card(objects::Card { id: p.get_id(), list: None }),
                p.get_writable()
            ),
            SCHEMA
        )
    }
    fn card_creator(
        &mut self,
        p: projects::CardCreatorParams,
        mut out: projects::CardCreatorResults,
    ) -> Promise<(), Error> {
        vend_object!(
            out,
            projects::card_creator::Client,
            self.object(objects::Target::Create(pry!(p.get()).get_list_id()), true),
            SCHEMA
        )
    }

    fn board(
        &mut self,
        _: projects::BoardParams,
        mut out: projects::BoardResults,
    ) -> Promise<(), Error> {
        pry!(self.check());
        let store = self.store.borrow();
        let b = store.board();
        let mut r = out.get();
        r.set_title(&b.title);
        r.set_me(&self.actor.id);
        r.set_revision(b.revision);
        let mut lists = r.reborrow().init_lists(b.lists.len() as u32);
        for (i, list) in b.lists.iter().enumerate() {
            let mut l = lists.reborrow().get(i as u32);
            l.set_id(list.id);
            l.set_title(&list.title);
            l.set_done(list.done);
            l.set_count(b.cards.iter().filter(|c| c.list == list.id && !c.archived).count() as u32);
        }
        let people = store.people();
        let mut members = r.init_people(people.len() as u32);
        for (i, (id, name)) in people.iter().enumerate() {
            let mut m = members.reborrow().get(i as u32);
            m.set_id(id);
            m.set_name(name);
        }
        Promise::ok(())
    }

    fn cards(
        &mut self,
        p: projects::CardsParams,
        mut out: projects::CardsResults,
    ) -> Promise<(), Error> {
        pry!(self.check());
        let p = pry!(p.get());
        let query = pry!(text(p.get_query())).trim().to_lowercase();
        let label = pry!(text(p.get_label()));
        let person = pry!(text(p.get_assignee()));
        let due = pry!(text(p.get_due_through()));
        pry!(board::date(&due).map_err(|e| fail(e.message())));
        let n = match p.get_limit() {
            0 => 25,
            n => n.min(50),
        } as usize;
        let store = self.store.borrow();
        let b = store.board();
        let cards: Vec<_> = b
            .lists
            .iter()
            .filter(|l| {
                (!l.done || !p.get_open_only()) && (p.get_list_id() == 0 || l.id == p.get_list_id())
            })
            .flat_map(|l| b.cards.iter().filter(move |c| c.list == l.id))
            .filter(|c| {
                c.archived == p.get_archived()
                    && (person.is_empty() || person == c.assignee)
                    && (label.is_empty()
                        || c.labels.split(", ").any(|s| s.eq_ignore_ascii_case(&label)))
                    && (due.is_empty() || (!c.due.is_empty() && c.due <= due))
                    && c.matches(&query)
            })
            .skip(p.get_offset() as usize)
            .take(n + 1)
            .collect();
        let mut r = out.get();
        r.set_more(cards.len() > n);
        let mut rows = r.init_cards(cards.len().min(n) as u32);
        for (i, c) in cards.into_iter().take(n).enumerate() {
            summary(rows.reborrow().get(i as u32), c)
        }
        Promise::ok(())
    }

    fn card(
        &mut self,
        p: projects::CardParams,
        mut out: projects::CardResults,
    ) -> Promise<(), Error> {
        pry!(self.check());
        let p = pry!(p.get());
        let store = self.store.borrow();
        let Some(c) = store.board().cards.iter().find(|c| c.id == p.get_id()) else {
            return Promise::err(fail("Card not found."));
        };
        write_card!(out, c, p);
        Promise::ok(())
    }

    fn activity(
        &mut self,
        p: projects::ActivityParams,
        mut out: projects::ActivityResults,
    ) -> Promise<(), Error> {
        pry!(self.check());
        let after = pry!(p.get()).get_after();
        let store = self.store.borrow();
        let b = store.board();
        let mut r = out.get();
        let items: Vec<_> = b.activity.iter().filter(|e| e.revision > after).take(50).collect();
        let next = items.last().map_or(b.revision, |e| e.revision);
        r.set_next(next);
        r.set_more(next < b.revision);
        r.set_truncated(b.activity.front().is_some_and(|e| after < e.revision - 1));
        let mut events = r.init_events(items.len() as u32);
        for (i, e) in items.iter().enumerate() {
            let mut row = events.reborrow().get(i as u32);
            row.set_revision(e.revision);
            row.set_author(&e.author);
            row.set_at_ms(e.at);
            row.set_card_id(e.card);
            row.set_action(&e.action);
            row.set_title(&e.title);
            row.set_assigned_to(&e.assigned_to);
            row.set_via_api(e.via_api);
        }
        Promise::ok(())
    }

    fn add_card(
        &mut self,
        p: projects::AddCardParams,
        mut out: projects::AddCardResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let fields = Fields {
            title: Some(pry!(text(p.get_title()))),
            notes: Some(pry!(text(p.get_notes()))),
            due: Some(pry!(text(p.get_due()))),
            labels: Some(pry!(text(p.get_labels()))),
            assignee: Some(pry!(text(p.get_assignee()))),
        };
        let id = pry!(self.commit(
            Change::Add { list: p.get_list_id(), fields },
            Some(pry!(text(p.get_nonce())))
        ));
        out.get().set_id(id);
        Promise::ok(())
    }

    fn edit_card(
        &mut self,
        p: projects::EditCardParams,
        _: projects::EditCardResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let fields = pry!(edit_fields(&pry!(text(p.get_field())), pry!(text(p.get_value()))));
        pry!(self.commit(Change::Update { id: p.get_id(), version: p.get_version(), fields }, None));
        Promise::ok(())
    }

    fn move_card(
        &mut self,
        p: projects::MoveCardParams,
        _: projects::MoveCardResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.commit(
            Change::Move {
                id: p.get_id(),
                version: p.get_version(),
                list: p.get_list_id(),
                before: p.get_before()
            },
            None
        ));
        Promise::ok(())
    }

    fn archive_card(
        &mut self,
        p: projects::ArchiveCardParams,
        _: projects::ArchiveCardResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.commit(
            Change::Archive {
                id: p.get_id(),
                version: p.get_version(),
                archived: p.get_archived()
            },
            None
        ));
        Promise::ok(())
    }

    fn add_step(
        &mut self,
        p: projects::AddStepParams,
        mut out: projects::AddStepResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let id = pry!(self.commit(
            Change::AddStep { id: p.get_id(), text: pry!(text(p.get_text())) },
            Some(pry!(text(p.get_nonce())))
        ));
        out.get().set_step_id(id);
        Promise::ok(())
    }

    fn set_step(
        &mut self,
        p: projects::SetStepParams,
        _: projects::SetStepResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.commit(
            Change::SetStep { id: p.get_id(), step: p.get_step_id(), checked: p.get_checked() },
            None
        ));
        Promise::ok(())
    }

    fn comment(
        &mut self,
        p: projects::CommentParams,
        mut out: projects::CommentResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let id = pry!(self.commit(
            Change::Comment { id: p.get_id(), text: pry!(text(p.get_text())) },
            Some(pry!(text(p.get_nonce())))
        ));
        out.get().set_comment_id(id);
        Promise::ok(())
    }

    fn add_list(
        &mut self,
        p: projects::AddListParams,
        mut out: projects::AddListResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        let id = pry!(self.commit(
            Change::AddList { title: pry!(text(p.get_title())) },
            Some(pry!(text(p.get_nonce())))
        ));
        out.get().set_list_id(id);
        Promise::ok(())
    }

    fn rename(
        &mut self,
        p: projects::RenameParams,
        _: projects::RenameResults,
    ) -> Promise<(), Error> {
        let p = pry!(p.get());
        pry!(self.commit(
            Change::Rename {
                list: p.get_list_id(),
                current: pry!(text(p.get_current())),
                title: pry!(text(p.get_title()))
            },
            None
        ));
        Promise::ok(())
    }

    fn watch(
        &mut self,
        p: projects::WatchParams,
        mut out: projects::WatchResults,
    ) -> Promise<(), Error> {
        pry!(self.check());
        let p = pry!(p.get());
        let scope = Scope { me: self.actor.id.clone(), assignments: p.get_assignments_only() };
        let cursor = self.store.borrow().board().revision as i64;
        let notify = pry!(p.get_notify_me().get_as_capability::<darude_runtime::cap_v1::Client>());
        let watches = self.watches.clone();
        Promise::from_future(async move {
            let token = watches.register(notify.into_client_hook(), scope, cursor).await?;
            out.get().set_watch(capnp_rpc::new_client(Watch { token, watches }));
            Ok(())
        })
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Scope {
    me: String,
    assignments: bool,
}

fn next_hit(board: &board::Board, scope: &Scope, cursor: i64) -> Option<Hit<Scope>> {
    // Only wake on other principals' activity. No project data in the trigger.
    board
        .activity
        .iter()
        .rev()
        .take_while(|e| e.revision as i64 > cursor)
        .find(|e| e.author != scope.me && (!scope.assignments || e.assigned_to == scope.me))
        .map(|e| Hit::cursor(e.revision as i64))
}

struct Watch {
    token: String,
    watches: WatchSet<Scope>,
}
impl projects::watch::Server for Watch {
    fn stop(
        &mut self,
        _: projects::watch::StopParams,
        _: projects::watch::StopResults,
    ) -> Promise<(), Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}
