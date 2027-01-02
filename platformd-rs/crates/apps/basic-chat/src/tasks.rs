//! Controls belong to a single browser-initiated turn. Chat history is
//! shared, but decisions require the initiating user's current run right.
use super::*;
use serde_json::{json, Value as Json};
use tokio::sync::{oneshot, Notify};
use uuid::Uuid;

struct Review {
    id: String,
    name: String,
    label: String,
    args: String,
    follow_up: bool,
    decision: oneshot::Sender<bool>,
}

pub struct Task {
    pub id: String,
    owner: String,
    review_tools: bool,
    pub retry: Option<store::StepRow>,
    pub stop: Notify,
    pub stopped: Cell<bool>,
    sealed: Cell<bool>,
    updated: Cell<bool>,
    instructions: RefCell<Vec<String>>,
    reviews: RefCell<Vec<Review>>,
}

#[derive(Deserialize)]
pub struct Retry {
    pub message: usize,
    pub step: i64,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum Control {
    Stop,
    Steer { text: String },
    Approve { review: String },
    Skip { review: String },
}

impl Task {
    fn can_control(&self, u: &HeaderUser) -> bool {
        self.owner == u.user_id && u.access().run
    }

    fn invalidate_reviews(&self) {
        for r in self.reviews.take() {
            let _ = r.decision.send(false);
        }
    }

    pub fn live(&self) -> bool {
        !self.stopped.get() && !self.sealed.get()
    }
}

// Even in review mode, let selected reads through. Only the real
// interface and method identify them, never a user-controlled label.
fn known_read(interface: u64, method: &str) -> bool {
    let is = |name| {
        darude_wire::compiled_schema_for_interface(name).is_some_and(|(id, _)| id == interface)
    };
    (is("fs.v1")
        && matches!(
            method,
            "list"
                | "stat"
                | "readFile"
                | "readLines"
                | "search"
                | "glob"
                | "hash"
                | "du"
                | "quota"
                | "openDir"
                | "changesSince"
        ))
        || (is("agent_notes.v1") && method == "read")
        || (is("web.search.v1") && method == "search")
        || (is("web.fetch.v1") && method == "fetch")
}

impl AppCtx {
    pub fn tasks_changed(&self) {
        // Never put review contents or tokens on the shared stream.
        broadcast_all(&self.subscribers, "tasks", "{}");
    }

    pub fn begin_task(
        &self,
        u: &HeaderUser,
        conversation: &str,
        request: usize,
        retry: Option<store::StepRow>,
    ) -> rusqlite::Result<Rc<Task>> {
        let task = Rc::new(Task {
            id: Uuid::new_v4().to_string(),
            owner: u.user_id.clone(),
            // Freeze the sender's choice before dispatch. A settings change
            // in another tab must never release a pending approval.
            review_tools: self.store.review_tools(&u.user_id)?,
            retry,
            stop: Notify::new(),
            stopped: Cell::new(false),
            sealed: Cell::new(false),
            instructions: RefCell::new(vec![]),
            reviews: RefCell::new(vec![]),
            updated: Cell::new(false),
        });
        self.store.start_task(&task.id, &task.owner, conversation, request)?;
        self.tasks.borrow_mut().insert(conversation.into(), task.clone());
        self.tasks_changed();
        Ok(task)
    }

    pub fn finish_task(&self, conversation: &str, reply: usize, status: &str) {
        if let Some(task) = self.tasks.borrow_mut().remove(conversation) {
            task.sealed.set(true);
            task.invalidate_reviews();
            if let Err(e) = self.store.finish_task(&task.id, status, reply) {
                tracing::warn!("task status write failed: {e}");
            }
            self.tasks_changed();
        }
    }

    // Never resume a write on process start. Preserve the evidence we
    // actually received, including unanswered method calls.
    pub fn recover_tasks(&self) -> rusqlite::Result<()> {
        for row in self.store.tasks()?.into_iter().filter(|r| r.status == "running") {
            let Some(idx) = self.conv_index(&row.conversation) else { continue };
            let events = self.store.call_log(&row.id)?;
            let existing = self.room.borrow().conversations[idx]
                .messages
                .iter()
                .enumerate()
                .skip(row.request + 1)
                .find(|(_, m)| m.role == "assistant")
                .map(|(i, _)| i);
            let reply = existing.unwrap_or_else(|| self.push_message(idx, Message::text("assistant",
                "The chat service restarted. This task was interrupted. Check any changes before continuing.", "", "")));
            if self.store.steps_in_range(ROOM_KEY, &row.conversation, reply, reply + 1)?.is_empty()
            {
                self.record_steps(idx, reply, &interrupted_steps(events));
            }
            self.store.finish_task(&row.id, "interrupted", reply)?;
        }
        Ok(())
    }

    pub fn list_tasks(&self, u: &HeaderUser) -> rusqlite::Result<Json> {
        let rows = self.store.tasks()?;
        let live = self.tasks.borrow();
        let room = self.room.borrow();
        let mut tasks = Vec::with_capacity(rows.len());
        for row in rows {
            let Some(chat) = room.conversations.iter().find(|c| c.id == row.conversation) else {
                continue;
            };
            let Some(message) = chat.messages.get(row.request) else { continue };
            let mut value = json!({
                "id": row.id, "conversation": chat.id, "title": chat.title,
                "request": row.request, "reply": row.reply, "status": row.status,
                "updatedAt": row.updated_at, "author": message.author,
                "summary": message.content.trim().chars().take(140).collect::<String>(),
                "mine": u.user_id == row.owner,
            });
            if let Some(task) = live.get(&chat.id).filter(|t| t.id == row.id) {
                let reviews = task.reviews.borrow();
                let control = task.can_control(u) && task.live();
                let streaming = self.inflight.borrow().contains_key(&chat.id);
                value["control"] = json!(control);
                value["canSteer"] = json!(control && task.retry.is_none() && streaming);
                value["directed"] = json!(task.updated.get());
                value["queued"] = json!(!task.instructions.borrow().is_empty());
                if task.stopped.get() {
                    value["status"] = json!("stopping");
                } else if let Some(first) = reviews.first() {
                    value["status"] = json!("waiting");
                    if control {
                        value["review"] = json!({
                            "id": first.id, "name": first.name, "label": first.label,
                            "args": first.args, "count": reviews.len(), "followUp": first.follow_up,
                        });
                    }
                }
            }
            tasks.push(value);
        }
        Ok(json!(tasks))
    }

    pub fn control_task(&self, u: &HeaderUser, id: &str, action: Control) -> Response<ChatBody> {
        let live = self.tasks.borrow();
        let Some((conversation, task)) = live.iter().find(|(_, t)| t.id == id && t.live()) else {
            return err_resp(StatusCode::CONFLICT, "This task is no longer active.");
        };
        if !task.can_control(u) {
            return err_resp(
                StatusCode::FORBIDDEN,
                "Only the person who started this task can control it.",
            );
        }
        let allow = matches!(action, Control::Approve { .. });
        match action {
            Control::Stop => {
                task.stopped.set(true);
                task.invalidate_reviews();
                task.stop.notify_one();
            }
            Control::Steer { text } => {
                if task.retry.is_some() || !self.inflight.borrow().contains_key(conversation) {
                    return err_resp(
                        StatusCode::CONFLICT,
                        "This task cannot take a direction right now.",
                    );
                }
                let text = text.trim();
                if text.is_empty() || text.chars().count() > 2000 {
                    return err_resp(
                        StatusCode::BAD_REQUEST,
                        "Enter a direction of up to 2,000 characters.",
                    );
                }
                let Some(idx) = self.conv_index(conversation) else {
                    return err_resp(StatusCode::NOT_FOUND, "Conversation not found");
                };
                let note = Message::text("user", text, &u.display_name, &u.user_id);
                let mi = self.push_message(idx, note.clone());
                self.broadcast_message(conversation, "", &note, mi);
                task.instructions.borrow_mut().push(text.to_string());
                task.updated.set(true);
                // A queued action was planned before the new instruction.
                task.invalidate_reviews();
            }
            Control::Approve { review } | Control::Skip { review } => {
                let mut reviews = task.reviews.borrow_mut();
                let Some(pos) = reviews.iter().position(|r| r.id == review) else {
                    return err_resp(
                        StatusCode::CONFLICT,
                        "This request is no longer waiting for approval.",
                    );
                };
                if reviews.remove(pos).decision.send(allow).is_err() {
                    return err_resp(StatusCode::CONFLICT, "The tool is no longer waiting.");
                }
            }
        }
        self.tasks_changed();
        json_resp(StatusCode::OK, &json!({"ok":true}))
    }

    pub fn can_retry(&self, u: &HeaderUser, id: &str, s: &store::StepRow) -> bool {
        if !u.access().run || s.kind != "toolResult" || s.tool_label.is_empty() {
            return false;
        }
        let Ok(v) = serde_json::from_str::<Json>(&s.content) else { return false };
        if !agent_core::result_is_error(&v)
            || v["outcomeUnknown"] == true
            || v["skipped"] == true
            || v["notRun"] == true
        {
            return false;
        }
        // References from another run may no longer resolve or could
        // refer to a different resource. Never replay them as defaults.
        let Ok(args @ Json::Object(_)) = serde_json::from_str(&s.tool_args) else { return false };
        let input = args.to_string();
        !input.contains("blob://")
            && !input.contains("cap://")
            && self.store.owns_reply(&u.user_id, id, s.message_idx as usize)
    }

    pub fn retry_step(&self, u: &HeaderUser, id: &str, retry: Retry) -> Option<store::StepRow> {
        self.store
            .steps_in_range(ROOM_KEY, id, retry.message, retry.message.checked_add(1)?)
            .ok()?
            .into_iter()
            .find(|s| s.step_idx == retry.step && self.can_retry(u, id, s))
    }
}

impl StreamSink {
    pub fn checkpoint_task(&self, final_reply: bool) -> capnp::Result<String> {
        let task = self.controller()?;
        let note = task.instructions.take().join("\n");
        if note.is_empty() {
            if final_reply {
                task.sealed.set(true);
            }
        } else {
            self.ctx.tasks_changed();
        }
        Ok(note)
    }

    fn controller(&self) -> capnp::Result<&Task> {
        self.task
            .as_deref()
            .filter(|t| self.active.upgrade().is_some() && t.live())
            .ok_or_else(|| capnp::Error::failed("Task is no longer active".into()))
    }

    pub fn check_call(
        &self,
        params: llm_chat_v1::agent_event_sink::AuthorizeParams,
        mut results: llm_chat_v1::agent_event_sink::AuthorizeResults,
    ) -> Promise<(), capnp::Error> {
        let task = pry!(self.controller());
        let p = pry!(params.get());
        let ev = pry!(p.get_ev());
        let name = text_of(ev.get_tool_name());
        let args = text_of(ev.get_args());
        let label = text_of(ev.get_tool_label());
        if !task.instructions.borrow().is_empty() {
            return Promise::ok(());
        }
        if let Some(expected) = &task.retry {
            if expected.tool_name != name
                || expected.tool_args != args
                || expected.tool_label != label
            {
                return Promise::err(capnp::Error::failed("The original tool has changed.".into()));
            }
        }
        // Keep the provider's control channel in both modes. Steering, stop
        // and exact retry validation apply even when no human review is needed.
        if !task.review_tools
            || (task.retry.is_none() && known_read(p.get_interface_id(), &text_of(p.get_method())))
        {
            results.get().set_allow(true);
            return Promise::ok(());
        }
        // Render what the dispatch parser saw, including full 64-bit
        // integer values that would lose precision in browser JSON.parse.
        let args = serde_json::from_str::<Json>(&args)
            .and_then(|v| serde_json::to_string_pretty(&v))
            .unwrap_or(args);
        let (decision, rx) = oneshot::channel();
        let follow_up = ["subagent.v1", "subagent_mgr.v1", "self_notify.v1"].iter().any(|name| {
            darude_wire::compiled_schema_for_interface(name)
                .is_some_and(|(id, _)| id == p.get_interface_id())
        });
        task.reviews.borrow_mut().push(Review {
            follow_up,
            id: Uuid::new_v4().to_string(),
            name,
            label,
            args,
            decision,
        });
        self.ctx.tasks_changed();
        Promise::from_future(async move {
            results.get().set_allow(rx.await.unwrap_or(false));
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{ModelClient, ModelTurn, StepParams, ToolCall, Turn};
    use std::time::{Duration, Instant};

    // This local model requests two real in-memory tool calls. It can
    // only see steering delivered through the provider's control channel.
    #[derive(Default, Clone)]
    struct Local {
        pause: Option<(Rc<Notify>, Rc<Notify>)>,
    }
    impl ModelClient for Local {
        fn step<'a>(
            &'a self,
            p: StepParams<'a>,
        ) -> futures::future::LocalBoxFuture<'a, anyhow::Result<ModelTurn>> {
            Box::pin(async move {
                if p.conv.iter().any(|t| {
                    matches!(t, Turn::User(parts) if Turn::user_joined_text(parts) == "Draft only")
                }) {
                    return Ok(ModelTurn { text: "Changed course.".into(), ..Default::default() });
                }
                if p.conv.iter().any(|t| matches!(t, Turn::Tool { .. })) {
                    return Ok(ModelTurn { text: "Done.".into(), ..Default::default() });
                }
                if let Some((started, resume)) = &self.pause {
                    started.notify_one();
                    resume.notified().await;
                }
                Ok(ModelTurn {
                    input_tokens: 37,
                    tool_calls: ["a", "b"]
                        .iter()
                        .map(|s| ToolCall {
                            id: s.to_string(),
                            name: "self_notify_notifyMe".into(),
                            args_json: json!({"memo":s,"wake":"immediate"}).to_string(),
                        })
                        .collect(),
                    ..Default::default()
                })
            })
        }
    }
    impl llm_chat_v1::Server for Local {
        fn agent_stream(
            &mut self,
            params: llm_chat_v1::AgentStreamParams,
            mut results: llm_chat_v1::AgentStreamResults,
        ) -> Promise<(), capnp::Error> {
            let req = pry!(pry!(params.get()).get_req());
            assert!(!req.has_tools() && req.has_controlled_tools());
            let input = pry!(agent_core::read_agent_request(req));
            let model = self.clone();
            let events = pry!(pry!(params.get()).get_events());
            Promise::from_future(async move {
                let out = agent_core::run_agent(&model, input, None, Some(events)).await;
                agent_core::write_agent_response(results.get().init_resp(), out);
                Ok(())
            })
        }
    }
    fn session() -> (AppCtx, HeaderUser) {
        let app = AppCtx::new(Rc::new(Store::open(None).unwrap()), 0, 60_000, 6);
        app.ensure_room_loaded();
        app.ensure_prefs_loaded("user");
        *app.llm.borrow_mut() = Some(capnp_rpc::new_client(Local::default()));
        (
            app,
            HeaderUser {
                user_id: "user".into(),
                username: "guest".into(),
                display_name: "Sam".into(),
                permissions: vec!["view".into(), "run".into()],
                share_tag: None,
            },
        )
    }
    async fn wait_until(check: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("task did not reach its expected state");
    }
    async fn launch(app: &AppCtx, user: &HeaderUser, retry: Option<store::StepRow>) -> Rc<Task> {
        let i = app.push_message(0, Message::text("user", "Run a test", "Sam", "user"));
        let task = app.begin_task(user, "c1", i, retry).unwrap();
        // Drop the HTTP stream immediately. The task and its decisions
        // must be available when another tab returns to the conversation.
        let response = run_send_turn(
            app.clone(),
            user.clone(),
            0,
            "c1".into(),
            true,
            Instant::now(),
            Some(task.clone()),
        )
        .await;
        assert_eq!(response.status(), 200);
        drop(response);
        task
    }

    async fn start_for_review(app: &AppCtx, user: &HeaderUser) -> Rc<Task> {
        app.store.set_review_tools(&user.user_id, true).unwrap();
        let task = launch(app, user, None).await;
        wait_until(|| task.reviews.borrow().len() == 2).await;
        task
    }

    #[test]
    fn review_is_personal_and_does_not_require_editing_other_settings() {
        let (app, u) = session();
        let id = &u.user_id;
        let update = |user: &HeaderUser, body: &[u8]| update_settings(&app, user, body).status();
        assert!(!app.store.review_tools(id).unwrap());
        let enable = br#"{"reviewTools":true}"#;
        for right in ["view", "edit", "run"] {
            let other = HeaderUser { permissions: vec![right.into()], ..u.clone() };
            assert_eq!(update(&other, enable), 403);
        }
        assert_eq!(update(&u, br#"{"reviewTools":true,"maxSteps":2}"#), 403);
        assert_eq!(update(&u, br#"{"reviewTools":true,"personality":"test"}"#), 403);
        assert_eq!(update(&u, br#"{"reviewTools":"yes"}"#), 400);
        assert!(!app.store.review_tools(id).unwrap());
        assert_eq!(update(&u, enable), 200);
        assert!(app.store.review_tools(id).unwrap());
        assert!(!app.store.review_tools("another-user").unwrap());

        let editor = HeaderUser { permissions: vec!["edit".into()], ..u.clone() };
        assert_eq!(update(&editor, br#"{"personality":"Brief","maxSteps":8}"#), 200);
        assert!(app.store.review_tools(id).unwrap());
        assert_eq!(update(&u, br#"{"reviewTools":false}"#), 200);
        assert!(!app.store.review_tools(id).unwrap());
        assert_eq!(app.personality(id), "Brief");
        assert_eq!(app.max_steps(id), 8);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn granted_actions_run_by_default_even_after_disconnect() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (app, u) = session();
                let task = launch(&app, &u, None).await;
                wait_until(|| app.tasks.borrow().is_empty()).await;
                assert!(task.reviews.borrow().is_empty());
                let trace = app.store.all_steps(ROOM_KEY, "c1").unwrap();
                let calls: Vec<_> = trace.iter().filter(|s| s.kind == "toolResult").collect();
                assert_eq!(calls.len(), 2);
                assert!(calls.iter().all(|s| !s.content.contains("error")));
                assert_eq!(app.list_tasks(&u).unwrap()[0]["status"], "completed");
            })
            .await
    }

    #[test]
    fn review_exemptions_check_the_interface_and_method() {
        let (fs, _) = darude_wire::compiled_schema_for_interface("fs.v1").unwrap();
        assert!(known_read(fs, "readFile"));
        assert!(!known_read(fs, "writeFile"));
        assert!(!known_read(0, "readFile"));
    }

    async fn pause_during_generation(app: &AppCtx, u: &HeaderUser) -> (Rc<Task>, Rc<Notify>) {
        let started = Rc::new(Notify::new());
        let resume = Rc::new(Notify::new());
        *app.llm.borrow_mut() =
            Some(capnp_rpc::new_client(Local { pause: Some((started.clone(), resume.clone())) }));
        let task = launch(app, u, None).await;
        tokio::time::timeout(Duration::from_secs(3), started.notified()).await.unwrap();
        (task, resume)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stop_prevents_automatic_dispatch() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (app, u) = session();
                let (task, resume) = pause_during_generation(&app, &u).await;
                assert_eq!(app.control_task(&u, &task.id, Control::Stop).status(), 200);
                resume.notify_one();
                wait_until(|| app.tasks.borrow().is_empty()).await;
                assert_eq!(app.list_tasks(&u).unwrap()[0]["status"], "stopped");
                assert!(app.store.call_log(&task.id).unwrap().is_empty());
            })
            .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn direction_during_generation_supersedes_calls_and_keeps_usage() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (app, u) = session();
                let (task, resume) = pause_during_generation(&app, &u).await;
                let steer = Control::Steer { text: "Draft only".into() };
                assert_eq!(app.control_task(&u, &task.id, steer).status(), 200);
                resume.notify_one();
                wait_until(|| app.tasks.borrow().is_empty()).await;
                let trace = app.store.all_steps(ROOM_KEY, "c1").unwrap();
                assert!(trace.iter().all(|s| s.kind == "modelTurn"));
                assert_eq!(trace[0].input_tokens, 37);
                assert_eq!(trace[1].content, "Changed course.");
            })
            .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn approvals_are_owned_single_use_and_bound_to_one_call() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (app, u) = session();
                app.store.set_review_tools(&u.user_id, true).unwrap();
                let (task, resume) = pause_during_generation(&app, &u).await;
                // Changing the setting before the model replies only affects future tasks.
                app.store.set_review_tools(&u.user_id, false).unwrap();
                resume.notify_one();
                wait_until(|| task.reviews.borrow().len() == 2).await;
                assert!(app.store.call_log(&task.id).unwrap().is_empty());
                let pending = app.list_tasks(&u).unwrap();
                assert_eq!(pending[0]["status"], "waiting");
                assert_eq!(pending[0]["review"]["count"], 2);
                assert_eq!(pending[0]["review"]["followUp"], true);
                let review = pending[0]["review"]["id"].as_str().unwrap().to_string();
                let approve = || Control::Approve { review: review.clone() };
                for bystander in [
                    HeaderUser { user_id: "other".into(), ..u.clone() },
                    HeaderUser { permissions: vec!["view".into()], ..u.clone() },
                    HeaderUser { permissions: vec!["edit".into()], ..u.clone() },
                ] {
                    assert!(app.list_tasks(&bystander).unwrap()[0].get("review").is_none());
                    assert_eq!(app.control_task(&bystander, &task.id, approve()).status(), 403);
                    assert_eq!(app.control_task(&bystander, &task.id, Control::Stop).status(), 403);
                }
                assert_eq!(app.control_task(&u, &task.id, approve()).status(), 200);
                assert_eq!(app.control_task(&u, &task.id, approve()).status(), 409);
                let review = task.reviews.borrow()[0].id.clone();
                assert_eq!(app.control_task(&u, &task.id, Control::Skip { review }).status(), 200);
                wait_until(|| app.tasks.borrow().is_empty()).await;
                let trace = app.store.all_steps(ROOM_KEY, "c1").unwrap();
                assert_eq!(trace.len(), 4);
                assert!(!trace[1].content.contains("error"));
                assert!(trace[2].content.contains("skipped"));
                assert!(app.retry_step(&u, "c1", Retry { message: 1, step: 1 }).is_none());
                assert!(app.retry_step(&u, "c1", Retry { message: 1, step: 2 }).is_none());
                assert_eq!(app.control_task(&u, &task.id, Control::Stop).status(), 409);
            })
            .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn steering_invalidates_pending_consent_and_reaches_the_model() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (app, u) = session();
                let task = start_for_review(&app, &u).await;
                let review = task.reviews.borrow()[0].id.clone();
                assert_eq!(
                    app.control_task(&u, &task.id, Control::Steer { text: "Draft only".into() })
                        .status(),
                    200
                );
                assert_eq!(
                    app.control_task(&u, &task.id, Control::Approve { review }).status(),
                    409
                );
                wait_until(|| app.tasks.borrow().is_empty()).await;
                let stored = app.store.load_user(ROOM_KEY).unwrap().0;
                assert_eq!(stored[0].messages[1].content, "Draft only");
                assert_eq!(stored[0].messages[2].content, "Changed course.");
            })
            .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stop_revokes_all_pending_decisions() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (app, u) = session();
                let task = start_for_review(&app, &u).await;
                assert_eq!(app.control_task(&u, &task.id, Control::Stop).status(), 200);
                wait_until(|| app.tasks.borrow().is_empty()).await;
                assert_eq!(app.list_tasks(&u).unwrap()[0]["status"], "stopped");
                assert!(app.store.all_steps(ROOM_KEY, "c1").unwrap().is_empty());
                assert!(app.inflight.borrow().is_empty());
                assert!(task.reviews.borrow().is_empty());
            })
            .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retry_uses_one_stored_failure_even_if_the_model_would_call_two_tools() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (app, u) = session();
                let task = app.begin_task(&u, "c1", 0, None).unwrap();
                app.push_message(0, Message::text("user", "Try this", "Sam", "user"));
                app.push_message(0, Message::text("assistant", "Partial", "", ""));
                let failure = Step {
                    kind: "toolResult".into(),
                    tool_name: "self_notify_notifyMe".into(),
                    tool_label: "self_notify".into(),
                    tool_args: r#"{"memo":"retry","wake":"immediate"}"#.into(),
                    content: r#"{"error":"Unavailable"}"#.into(),
                    ..Default::default()
                };
                let mut success = failure.clone();
                success.content = "{}".into();
                app.record_steps(0, 1, &[success, failure.clone()]);
                app.finish_task("c1", 1, "issues");
                assert!(!task.live());
                assert!(app.retry_step(&u, "c1", Retry { message: 1, step: 0 }).is_none());
                let mut retry = app.retry_step(&u, "c1", Retry { message: 1, step: 1 }).unwrap();
                let other = HeaderUser { user_id: "other".into(), ..u.clone() };
                assert!(!app.can_retry(&other, "c1", &retry));
                retry.tool_args = r#"{"memo":"blob://expired"}"#.into();
                assert!(!app.can_retry(&u, "c1", &retry));
                for (review, reply) in [(true, 3), (false, 5)] {
                    app.store.set_review_tools(&u.user_id, review).unwrap();
                    let retry = app.retry_step(&u, "c1", Retry { message: 1, step: 1 }).unwrap();
                    let task = launch(&app, &u, Some(retry)).await;
                    if review {
                        wait_until(|| task.reviews.borrow().len() == 1).await;
                        let review = task.reviews.borrow()[0].id.clone();
                        assert_eq!(
                            app.control_task(&u, &task.id, Control::Approve { review }).status(),
                            200
                        );
                    }
                    wait_until(|| app.tasks.borrow().is_empty()).await;
                    let trace = app.store.steps_in_range(ROOM_KEY, "c1", reply, reply + 1).unwrap();
                    let calls: Vec<_> = trace.iter().filter(|s| s.kind == "toolResult").collect();
                    assert_eq!(calls.len(), 1);
                    assert_eq!(calls[0].tool_args, failure.tool_args);
                    assert!(!calls[0].content.contains("error"));
                }
            })
            .await
    }

    #[test]
    fn recovery_never_automatically_retries_a_write() {
        let (app, u) = session();
        app.push_message(0, Message::text("user", "Write it", "Sam", "user"));
        let task = app.begin_task(&u, "c1", 0, None).unwrap();
        app.store.log_call(&task.id,&json!({"phase":"started","toolIndex":1,"toolName":"notes_write","toolLabel":"notes","args":"{}"})).unwrap();
        let restarted = AppCtx::new(app.store.clone(), 0, 60_000, 6);
        restarted.ensure_room_loaded();
        assert_eq!(restarted.list_tasks(&u).unwrap()[0]["status"], "interrupted");
        assert!(restarted.store.all_steps(ROOM_KEY, "c1").unwrap()[0]
            .content
            .contains("outcomeUnknown"));
        assert!(restarted.retry_step(&u, "c1", Retry { message: 1, step: 0 }).is_none());
    }
}
