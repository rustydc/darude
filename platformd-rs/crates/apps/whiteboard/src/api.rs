use super::{whiteboard_v1_capnp::whiteboard_v1 as wb, *};
use capnp::{
    capability::{FromClientHook, Promise},
    Error,
};
use capnp_rpc::pry;
use darude_runtime::{
    sessions::{serve_sessions, SessionContext, SessionFactory, SessionProvides},
    watch::{Hit, WatchSet},
};

const SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/whiteboard.schema.bin"));

pub(super) fn serve(doc: Shared) {
    let watches: WatchSet<()> =
        WatchSet::load("whiteboard.changed", darude_runtime::watch::default_run_dir());
    let board = doc.clone();
    tokio::task::spawn_local(watches.clone().poll_loop(
        std::time::Duration::from_secs(1),
        move |(), cursor| {
            let now = board.borrow().book.rev as i64;
            async move { Ok((now > cursor).then(|| Hit::cursor(now))) }
        },
    ));
    tokio::task::spawn_local(async move {
        let factory: SessionFactory = Rc::new(move |mut ctx: SessionContext| {
            let doc = doc.clone();
            let watches = watches.clone();
            Box::pin(async move {
                if ctx.is_platform {
                    if let Some(me) = ctx.requires.take::<darude_runtime::self_::Client>("self") {
                        watches.rearm_from_self(&me).await;
                    }
                }
                let edit = allows(&ctx.rights, "edit");
                let view = edit || allows(&ctx.rights, "view");
                let client: wb::Client =
                    capnp_rpc::new_client(BoardApi { doc, watches, edit, view });
                Ok(SessionProvides::new().add_with_schema(
                    "whiteboard.v1",
                    client.into_client_hook(),
                    <wb::Client as capnp::traits::HasTypeId>::TYPE_ID,
                    SCHEMA.to_vec(),
                ))
            })
        });
        if let Err(e) = serve_sessions(factory).await {
            eprintln!("whiteboard: {e}");
        }
    });
}

struct BoardApi {
    doc: Shared,
    watches: WatchSet<()>,
    view: bool,
    edit: bool,
}

impl wb::Server for BoardApi {
    fn snapshot(
        &mut self,
        params: wb::SnapshotParams,
        mut results: wb::SnapshotResults,
    ) -> Promise<(), Error> {
        if !self.view {
            return Promise::err(Error::failed("View access required".into()));
        }
        let req = pry!(params.get());
        let id = pry!(pry!(req.get_tab_id()).to_str());
        let book = &self.doc.borrow().book;
        let Some(index) = book.index(id) else {
            return Promise::err(Error::failed("Unknown tab".into()));
        };
        let board = &book.tabs[index];
        let mut out = results.get();
        out.set_title(&board.title);
        out.set_revision(book.rev);
        out.set_tab_id(&board.id);
        let mut tabs = out.reborrow().init_tabs(book.tabs.len() as u32);
        for (i, t) in book.tabs.iter().enumerate() {
            let mut tab = tabs.reborrow().get(i as u32);
            tab.set_id(&t.id);
            tab.set_title(&t.title);
            tab.set_count(t.items.len() as u32);
        }
        let mut list = out.init_items(board.items.len() as u32);
        for (i, s) in board.items.iter().enumerate() {
            let mut a = list.reborrow().get(i as u32);
            a.set_id(&s.id);
            a.set_kind(format!("{:?}", s.kind).to_lowercase());
            a.set_text(if matches!(s.kind, Kind::Sketch) { &s.art } else { &s.text });
            a.set_x(s.x);
            a.set_y(s.y);
            a.set_width(s.w);
            a.set_height(s.h);
            a.set_rotation(s.r);
            a.set_font(&s.font);
            if let Some(b) = &s.from {
                a.set_from_id(&b.id);
            }
            if let Some(b) = &s.to {
                a.set_to_id(&b.id);
            }
            a.set_route(&s.route);
            a.set_rough(s.rough);
            a.set_hatch(s.hatch);
            a.set_color(&s.color);
            a.set_fill(&s.fill);
            a.set_size(s.size);
            if s.supports_label() {
                a.set_text_align(if s.text_align.is_empty() { "center" } else { &s.text_align });
                a.set_vertical_align(if s.vertical_align.is_empty() {
                    "middle"
                } else {
                    &s.vertical_align
                });
            }
        }
        Promise::ok(())
    }
    fn add_note(
        &mut self,
        params: wb::AddNoteParams,
        mut results: wb::AddNoteResults,
    ) -> Promise<(), Error> {
        if !self.edit {
            return Promise::err(Error::failed("Edit access required".into()));
        }
        let p = pry!(params.get());
        let text = pry!(pry!(p.get_text()).to_str()).trim();
        if text.is_empty() || text.chars().count() > 500 {
            return Promise::err(Error::failed("Use 1–500 characters".into()));
        }
        let color = match pry!(pry!(p.get_color()).to_str()) {
            "mint" => "#bdefda",
            "pink" => "#ffc6dc",
            "lilac" => "#dbccff",
            "yellow" | "" => "#ffea8e",
            _ => return Promise::err(Error::failed("Choose yellow, mint, pink or lilac".into())),
        };
        let id = uuid::Uuid::new_v4().to_string();
        let tab = pry!(pry!(p.get_tab_id()).to_str());
        let mut doc = self.doc.borrow_mut();
        let Some(index) = doc.book.index(tab) else {
            return Promise::err(Error::failed("Unknown tab".into()));
        };
        let previous = doc.book.tabs[index].clone();
        let item = Item {
            id: id.clone(),
            kind: Kind::Note,
            x: p.get_x(),
            y: p.get_y(),
            w: 192.,
            h: 180.,
            r: 0.,
            color: "#232634".into(),
            fill: color.into(),
            size: 30.,
            angle: None,
            text: text.into(),
            text_align: String::new(),
            vertical_align: String::new(),
            from: None,
            to: None,
            route: String::new(),
            rough: false,
            hatch: false,
            font: "hand".into(),
            art: String::new(),
            p: vec![],
            src: String::new(),
        };
        let edit = Edit { base: doc.book.rev, tab: tab.into(), put: vec![item], ..Edit::default() };
        pry!(doc.commit(edit).map_err(|s| Error::failed(s.to_string())));
        doc.agent = Some(agent::Undo::note(previous, doc.book.rev));
        let mut out = results.get();
        out.set_id(&id);
        out.set_revision(doc.book.rev);
        Promise::ok(())
    }

    fn compose(
        &mut self,
        params: wb::ComposeParams,
        mut results: wb::ComposeResults,
    ) -> Promise<(), Error> {
        if !self.edit {
            return Promise::err(Error::failed("Edit access required".into()));
        }
        let plan = pry!(agent::Plan::read(&self.doc.borrow(), pry!(params.get()))
            .map_err(|e| Error::failed(format!("{e:#}"))));
        let doc = self.doc.clone();
        Promise::from_future(async move {
            let (revision, tab, ids) =
                plan.run(doc).await.map_err(|e| Error::failed(e.to_string()))?;
            let mut out = results.get();
            out.set_revision(revision);
            out.set_tab_id(&tab);
            let mut changed = out.init_changed_ids(ids.len() as u32);
            for (i, id) in ids.iter().enumerate() {
                changed.set(i as u32, id.as_str());
            }
            Ok(())
        })
    }

    fn render(
        &mut self,
        params: wb::RenderParams,
        mut results: wb::RenderResults,
    ) -> Promise<(), Error> {
        if !self.view {
            return Promise::err(Error::failed("View access required".into()));
        }
        let req = pry!(params.get());
        let id = pry!(pry!(req.get_tab_id()).to_str());
        let book = &self.doc.borrow().book;
        let Some(index) = book.index(id) else {
            return Promise::err(Error::failed("Unknown tab".into()));
        };
        let revision = book.rev;
        let tab = book.tabs[index].clone();
        Promise::from_future(async move {
            let id = tab.id;
            let view = tokio::task::spawn_blocking(move || picture::render(&tab.items))
                .await
                .map_err(|e| Error::failed(e.to_string()))?
                .map_err(|e| Error::failed(e.to_string()))?;
            let mut out = results.get();
            out.set_revision(revision);
            out.set_tab_id(&id);
            out.set_x(view.x);
            out.set_y(view.y);
            out.set_width(view.w);
            out.set_height(view.h);
            let mut image = out.init_image();
            image.set_mime_type("image/png");
            image.set_file_name("whiteboard.png");
            image.set_data(&view.png);
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: wb::WatchParams,
        mut results: wb::WatchResults,
    ) -> Promise<(), Error> {
        if !self.view {
            return Promise::err(Error::failed("View access required".into()));
        }
        let notify = pry!(pry!(params.get())
            .get_notify_me()
            .get_as_capability::<darude_runtime::cap_v1::Client>());
        let watches = self.watches.clone();
        let cursor = self.doc.borrow().book.rev as i64;
        Promise::from_future(async move {
            let token = watches.register(notify.into_client_hook(), (), cursor).await?;
            results.get().set_watch(capnp_rpc::new_client(Watch { token, watches }));
            Ok(())
        })
    }
}
struct Watch {
    token: String,
    watches: WatchSet<()>,
}
impl wb::watch::Server for Watch {
    fn stop(&mut self, _: wb::watch::StopParams, _: wb::watch::StopResults) -> Promise<(), Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_discovers_typed_operations_and_a_shared_image_blob() {
        use darude_runtime::{introspect::SchemaCache, tool_schema::lower_struct};
        let cache = SchemaCache::new();
        cache.load(SCHEMA).unwrap();
        let id = <wb::Client as capnp::traits::HasTypeId>::TYPE_ID;
        let info = cache.interface(id).unwrap();
        let compose = info.method("compose").unwrap();
        let params = cache.struct_schema(compose.param_type_id).unwrap();
        let schema = lower_struct(params, Some(&cache)).unwrap();
        let fields = &schema["properties"]["operations"]["items"]["properties"];
        let kind = fields["kind"]["description"].as_str().unwrap();
        assert!(kind.contains("calligraphy"));
        assert_eq!(fields["points"]["type"], "array");
        let render = info.method("render").unwrap();
        let result = cache.struct_schema(render.result_type_id).unwrap();
        let schema = lower_struct(result, Some(&cache)).unwrap();
        assert_eq!(schema["properties"]["image"]["x-blob"], true);
    }

    fn session(doc: &Shared, path: &std::path::Path, edit: bool) -> wb::Client {
        capnp_rpc::new_client(BoardApi {
            doc: doc.clone(),
            watches: WatchSet::load("whiteboard.changed", path.to_owned()),
            view: true,
            edit,
        })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn diagram_is_a_single_visible_undoable_revision() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = crate::tests::Fixture::new();
                let doc = Document::open(dir.0.clone()).unwrap();
                let editor = session(&doc, &dir.0, true);
                let reader = session(&doc, &dir.0, false);
                assert!(reader.compose_request().send().promise.await.is_err());
                let mut req = editor.compose_request();
                req.get().set_new_tab("Login");
                let mut ops = req.get().init_operations(4);
                for (i, name) in ["Browser", "Server"].into_iter().enumerate() {
                    let mut op = ops.reborrow().get(i as u32);
                    op.set_id(name);
                    op.set_kind("rect");
                    op.set_text(name);
                    op.set_fill("#ffea8e");
                    op.set_x(i as f64 * 350.0);
                }
                let mut wire = ops.reborrow().get(2);
                wire.set_id("edge");
                wire.set_kind("arrow");
                wire.set_from_id("Browser");
                wire.set_to_id("Server");
                let mut pen = ops.get(3);
                pen.set_id("ink");
                pen.set_kind("calligraphy");
                let mut points = pen.init_points(2);
                points.reborrow().get(0).set_y(135.0);
                let mut last = points.get(1);
                last.set_x(260.0);
                last.set_y(145.0);
                let result = req.send().promise.await.unwrap();
                let data = result.get().unwrap();
                assert_eq!(data.get_revision(), 1);
                assert_eq!(data.get_changed_ids().unwrap().len(), 4);
                let tab = data.get_tab_id().unwrap().to_str().unwrap();
                let mut req = reader.render_request();
                req.get().set_tab_id(tab);
                let image = req.send().promise.await.unwrap();
                let response = image.get().unwrap();
                let png = response.get_image().unwrap().get_data().unwrap();
                let pixels = image::load_from_memory(png).unwrap().to_rgb8();
                assert!(pixels.pixels().any(|p| p.0 == [255, 234, 142]));
                let restored = Document::open(dir.0.clone()).unwrap();
                {
                    let book = &restored.borrow().book;
                    assert_eq!(book.tabs.len(), 2);
                    let arrow = &book.tabs[1].items[2];
                    assert!(arrow.x > 180.0 && arrow.x + arrow.w < 350.0);
                }
                let mut stale = editor.compose_request();
                stale.get().set_tab_id(tab);
                assert!(stale.send().promise.await.is_err());
                let undo = Edit {
                    base: 1,
                    tab: tab.into(),
                    action: Some(Action::UndoAgent),
                    undo_revision: Some(1),
                    ..Edit::default()
                };
                doc.borrow_mut().commit(undo).unwrap();
                assert_eq!(doc.borrow().book.tabs.len(), 1);
                assert_eq!(doc.borrow().book.rev, 2);
                assert!(doc.borrow().agent.is_none());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn arrange_existing_nodes_and_guard_undo() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = crate::tests::Fixture::new();
                let doc = Document::open(dir.0.clone()).unwrap();
                let editor = session(&doc, &dir.0, true);
                let mut req = editor.compose_request();
                let names = ["start", "check", "finish"];
                let mut ops = req.get().init_operations(3);
                for (i, name) in names.into_iter().enumerate() {
                    let mut op = ops.reborrow().get(i as u32);
                    op.set_id(name);
                    op.set_kind("diamond");
                    op.set_x(i as f64 * 200.0);
                    op.set_y(i as f64 * 100.0);
                }
                req.send().promise.await.unwrap();
                let mut req = editor.compose_request();
                req.get().set_revision(1);
                let mut ops = req.get().init_operations(5);
                let mut op = ops.reborrow().get(0);
                op.set_op("move");
                op.set_id("finish");
                op.set_x(800.0);
                let mut op = ops.reborrow().get(1);
                op.set_op("resize");
                op.set_id("check");
                op.set_width(100.0);
                op.set_height(100.0);
                let mut op = ops.reborrow().get(2);
                op.set_op("label");
                op.set_id("check");
                op.set_text("Ready?");
                for (i, action, mode) in [(3, "align", "top"), (4, "distribute", "horizontal")] {
                    let mut op = ops.reborrow().get(i);
                    op.set_op(action);
                    op.set_mode(mode);
                    let mut ids = op.init_ids(3);
                    for (j, name) in names.into_iter().enumerate() {
                        ids.set(j as u32, name);
                    }
                }
                req.send().promise.await.unwrap();
                let mut board = doc.borrow_mut();
                let check = board.book.tabs[0].items.iter().find(|s| s.id == "check").unwrap();
                assert_eq!((check.x, check.y), (440.0, 0.0));
                assert_eq!(check.text, "Ready?");
                let undo = |rev| Edit {
                    base: 2,
                    tab: "main".into(),
                    action: Some(Action::UndoAgent),
                    undo_revision: Some(rev),
                    ..Edit::default()
                };
                assert_eq!(board.commit(undo(1)), Err(StatusCode::CONFLICT));
                board.commit(undo(2)).unwrap();
                let node = board.book.tabs[0].items.iter().find(|s| s.id == "check").unwrap();
                assert_eq!((node.x, node.y, node.w), (200.0, 100.0, 180.0));
                assert!(node.text.is_empty());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_and_conflicting_drafts_never_publish() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = crate::tests::Fixture::new();
                let doc = Document::open(dir.0.clone()).unwrap();
                let editor = session(&doc, &dir.0, true);
                let mut feed = doc.borrow().previews.subscribe();
                let mut req = editor.compose_request();
                let mut ops = req.get().init_operations(2);
                for i in 0..2 {
                    let mut op = ops.reborrow().get(i);
                    op.set_id("same");
                    op.set_kind("ellipse");
                }
                assert!(req.send().promise.await.is_err());
                assert_eq!(doc.borrow().book.rev, 0);
                assert!(!feed.has_changed().unwrap());
                let mut req = editor.compose_request();
                let mut op = req.get().init_operations(1).get(0);
                op.set_kind("ellipse");
                op.set_id("draft");
                let call = req.send().promise;
                let edit = async {
                    feed.changed().await.unwrap();
                    assert!(feed.borrow().as_ref().unwrap().json.contains("draft"));
                    let e = Edit { title: Some("Human edit".into()), ..Edit::default() };
                    doc.borrow_mut().commit(e).unwrap();
                };
                let (result, ()) = tokio::join!(call, edit);
                assert!(result.is_err());
                assert!(feed.borrow().is_none());
                assert_eq!(doc.borrow().book.rev, 1);
                assert_eq!(doc.borrow().book.tabs[0].title, "Human edit");
                assert!(!doc.borrow().book.tabs[0].items.iter().any(|s| s.id == "draft"));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capability_checks_rights_and_shares_the_canvas() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = crate::tests::Fixture::new();
                let doc = Document::open(dir.0.clone()).unwrap();
                let client = |view, edit| -> wb::Client {
                    capnp_rpc::new_client(BoardApi {
                        doc: doc.clone(),
                        watches: WatchSet::load("whiteboard.changed", dir.0.clone()),
                        view,
                        edit,
                    })
                };
                let blocked = client(false, false);
                assert!(blocked.snapshot_request().send().promise.await.is_err());
                assert!(blocked.watch_request().send().promise.await.is_err());
                let viewer = client(true, false);
                let mut req = viewer.add_note_request();
                req.get().set_text("Not allowed");
                assert!(req.send().promise.await.is_err());
                let editor = client(true, true);
                let mut req = editor.add_note_request();
                req.get().set_text("Field notes");
                req.get().set_color("mint");
                req.get().set_x(55.);
                let response = req.send().promise.await.unwrap();
                let result = response.get().unwrap();
                assert_eq!(result.get_revision(), 1);
                let snapshot = viewer.snapshot_request().send().promise.await.unwrap();
                let items = snapshot.get().unwrap().get_items().unwrap();
                let note = items.get(items.len() - 1);
                assert_eq!(note.get_id().unwrap(), result.get_id().unwrap());
                assert_eq!(note.get_text().unwrap().to_str().unwrap(), "Field notes");
                assert_eq!(note.get_x(), 55.);
                assert_eq!(doc.borrow().book.tabs[0].items.last().unwrap().fill, "#bdefda");
                doc.borrow_mut()
                    .commit(Edit {
                        base: 1,
                        tab: "main".into(),
                        action: Some(Action::Create),
                        title: Some("Ideas".into()),
                        ..Edit::default()
                    })
                    .unwrap();
                let id = doc.borrow().book.tabs[1].id.clone();
                let mut note = editor.add_note_request();
                note.get().set_tab_id(&id);
                note.get().set_text("On the second tab");
                note.send().promise.await.unwrap();
                let mut req = viewer.snapshot_request();
                req.get().set_tab_id(&id);
                let snap = req.send().promise.await.unwrap();
                let data = snap.get().unwrap();
                assert_eq!(data.get_tabs().unwrap().len(), 2);
                assert_eq!(data.get_items().unwrap().len(), 1);
                assert_eq!(data.get_title().unwrap().to_str().unwrap(), "Ideas");
                assert_eq!(doc.borrow().book.tabs[0].items.last().unwrap().text, "Field notes");
                let mut req = viewer.snapshot_request();
                req.get().set_tab_id("unknown");
                assert!(req.send().promise.await.is_err());
            })
            .await;
    }
}
