// Basic Chat — Rust port of apps/basic-chat/src/main.ts.
//
// Authority: { secret: none, egress: false, caps: [llm.chat.v1 → enforcer] }
//
// The platform reverse-proxy authenticates the user and injects:
//   X-Darude-User-Id   opaque, per-instance, stable
//   X-Darude-Username  short handle
//   X-Darude-Display-Name  display name
//   X-Darude-Permissions   comma-separated rights, e.g. "owner,edit,view"
//   X-Darude-Share-Tag     present iff via a tagged share
//
// This app does no auth of its own. Keys conversations by the opaque
// per-instance user id (unlinkable across grains). Never persists
// names — the platform owns identity.
//
// Difference from the TS: the `withTag` server method (used by basic-
// chat to attribute calls per-user) isn't in the capnp schema port
// yet. The Rust version is currently un-tagged; tagging lands when
// LlmChatV1.with_tag is added to llm-chat-v1.capnp and the caretaker
// impl on the platform side ports the TS withTag pattern.

mod store;

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::{accept_cap, llm_chat_v1, taggable};
use darude_wire::text_writer_capnp::text_writer;
use futures::StreamExt;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::store::Store;

/// Boxed body so we can return either a buffered JSON response
/// (e2e path) or a streaming SSE body from the same handler.
type ChatBody = BoxBody<Bytes, std::convert::Infallible>;

fn full_body(b: impl Into<Bytes>) -> ChatBody {
    Full::new(b.into()).boxed()
}

/// One cap the user offered into this grain via the powerbox.
/// Stored grain-wide (basic-chat is per-user-owner; we don't try
/// to per-user the stash because the AcceptCap.accept call doesn't
/// carry user identity). On each agent() turn we package these
/// back into OpaqueCap tools for the provider's loop.
struct StashedCap {
    cap: Box<dyn ClientHook>,
    iface_id: u64,
    label: String,
    schema: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Message {
    role: String,
    content: String,
}

/// One model the upstream `llm.chat.v1` advertises (from listModels).
/// `provider` is the group label the UI buckets by.
#[derive(Debug, Clone, Serialize)]
struct Model {
    id: String,
    #[serde(rename = "displayName")]
    display_name: String,
    provider: String,
}

/// The current (latest) compaction summary for a conversation: a
/// summary of its first `covered` messages, sent to the model in
/// place of that prefix. Every version is also persisted in the store
/// for the debug UI; this is just the live one used to build context.
#[derive(Debug, Clone, Serialize)]
struct SummaryState {
    covered: usize,
    content: String,
}

/// One step of an agent turn, mirroring `llm.chat.v1`'s `Step` — a
/// model turn or a dispatched tool call with its args + result.
/// Captured from `AgentResponse.steps` and persisted so the tool
/// inputs/outputs stay inspectable in the UI.
#[derive(Debug, Clone, Serialize)]
struct Step {
    kind: String,
    #[serde(rename = "toolName")]
    tool_name: String,
    #[serde(rename = "toolArgs")]
    tool_args: String,
    content: String,
    #[serde(rename = "inputTokens")]
    input_tokens: u32,
    #[serde(rename = "outputTokens")]
    output_tokens: u32,
}

#[derive(Debug, Clone, Serialize)]
struct Conversation {
    id: String,
    title: String,
    messages: Vec<Message>,
    #[serde(rename = "createdAt")]
    created_at: u128,
    // Live compaction state — the GET handler exposes the full,
    // versioned summary history separately, so keep this out of the
    // serialized conversation to avoid two sources of truth.
    #[serde(skip)]
    summary: Option<SummaryState>,
}

#[derive(Default)]
struct UserState {
    conversations: Vec<Conversation>,
    next_id: u32,
    /// User-configurable personality prompt, sent as a leading system
    /// message on every turn. Empty = none.
    personality: String,
    /// The user's selected model id (empty = upstream default).
    selected_model: String,
    /// Recently-used model ids, most recent first.
    recent_models: Vec<String>,
}

impl UserState {
    fn fresh(&mut self, title: &str) -> Conversation {
        let id = format!("c{}", self.next_id);
        self.next_id += 1;
        Conversation {
            id,
            title: title.to_string(),
            messages: vec![],
            created_at: now_millis(),
            summary: None,
        }
    }
}

#[derive(Clone)]
struct AppCtx {
    users: Rc<RefCell<HashMap<String, UserState>>>,
    llm: Rc<RefCell<Option<llm_chat_v1::Client>>>,
    /// Cache of per-user-tagged caretakers. Stored as raw hooks
    /// because `capnp::capability::Client` isn't Clone; we
    /// reconstruct typed clients on retrieval via add_ref.
    tagged: Rc<RefCell<HashMap<String, Box<dyn capnp::private::capability::ClientHook>>>>,
    /// Caps the user has powerbox-offered into this chat. Included
    /// in every agent() turn so the LLM can dispatch on them.
    stash: Rc<RefCell<Vec<StashedCap>>>,
    /// Durable conversation store. The `users` map is a write-through
    /// in-memory cache over this; mutations land in both.
    store: Rc<Store>,
    /// Compaction: when the verbatim tail sent to the model exceeds
    /// this many estimated tokens, fold older messages into a summary.
    compact_tokens: usize,
    /// Compaction: always send at least this many of the most recent
    /// messages verbatim, never folded into a summary.
    keep_recent: usize,
    /// Cached model catalog from the upstream's listModels (grain-wide;
    /// the catalog is the same for every user). `None` until a non-empty
    /// catalog is fetched — an empty result isn't cached, so the UI
    /// keeps retrying until the upstream provider has a key.
    models: Rc<RefCell<Option<Vec<Model>>>>,
}

impl AppCtx {
    /// Ensure a user's conversations are in the in-memory cache,
    /// loading from the store on first access, and that the user has
    /// at least one conversation (minting + persisting one if not).
    fn ensure_user_loaded(&self, user_id: &str) {
        if !self.users.borrow().contains_key(user_id) {
            let (conversations, next_id) = self.store.load_user(user_id).unwrap_or_else(|e| {
                tracing::warn!("chat store: load_user({user_id}) failed: {e}");
                (Vec::new(), 1)
            });
            let personality = self.store.get_personality(user_id).unwrap_or_default();
            let (selected_model, recent_models) =
                self.store.get_model_prefs(user_id).unwrap_or_default();
            self.users.borrow_mut().insert(
                user_id.to_string(),
                UserState {
                    conversations,
                    next_id,
                    personality,
                    selected_model,
                    recent_models,
                },
            );
        }
        // Mint an initial conversation if the user has none. Done
        // outside the borrow so the store write doesn't nest.
        let created = {
            let mut users = self.users.borrow_mut();
            let state = users.get_mut(user_id).unwrap();
            if state.conversations.is_empty() {
                let c = state.fresh("new chat");
                state.conversations.push(c.clone());
                Some(c)
            } else {
                None
            }
        };
        if let Some(c) = created {
            if let Err(e) = self.store.insert_conversation(user_id, &c) {
                tracing::warn!("chat store: insert initial conversation failed: {e}");
            }
        }
    }

    /// Append a message to a conversation in both the in-memory cache
    /// and the store. Returns the message's index in the conversation.
    /// Assumes the user is loaded.
    fn push_message(&self, user_id: &str, idx: usize, role: &str, content: &str) -> usize {
        let m = Message { role: role.into(), content: content.into() };
        let (conv_id, mi) = {
            let mut users = self.users.borrow_mut();
            let conv = &mut users.get_mut(user_id).unwrap().conversations[idx];
            conv.messages.push(m.clone());
            (conv.id.clone(), conv.messages.len() - 1)
        };
        if let Err(e) = self.store.append_message(user_id, &conv_id, mi, &m) {
            tracing::warn!("chat store: append_message failed: {e}");
        }
        mi
    }

    /// Persist an agent turn's step trace, attached to the assistant
    /// message at `message_idx`. Best-effort: a store error is logged,
    /// not surfaced (the reply still went out).
    fn record_steps(&self, user_id: &str, idx: usize, message_idx: usize, steps: &[Step]) {
        if steps.is_empty() {
            return;
        }
        let conv_id = {
            let users = self.users.borrow();
            users.get(user_id).unwrap().conversations[idx].id.clone()
        };
        if let Err(e) = self.store.insert_steps(user_id, &conv_id, message_idx, steps) {
            tracing::warn!("chat store: insert_steps failed: {e}");
        }
    }

    /// The user's personality prompt (empty if unset).
    fn personality(&self, user_id: &str) -> String {
        self.users
            .borrow()
            .get(user_id)
            .map(|s| s.personality.clone())
            .unwrap_or_default()
    }

    /// Persist a new personality prompt and update the in-memory cache.
    fn set_personality(&self, user_id: &str, personality: &str) {
        if let Some(state) = self.users.borrow_mut().get_mut(user_id) {
            state.personality = personality.to_string();
        }
        if let Err(e) = self.store.set_personality(user_id, personality) {
            tracing::warn!("chat store: set_personality failed: {e}");
        }
    }

    /// Prepend the user's personality prompt as a leading system
    /// message, if set. Applied to the context the model sees, not the
    /// stored transcript — same treatment as the compaction summary.
    fn prepend_personality(&self, user_id: &str, msgs: &mut Vec<Message>) {
        let p = self.personality(user_id);
        if !p.trim().is_empty() {
            msgs.insert(0, Message { role: "system".into(), content: p });
        }
    }

    /// The user's selected model id (empty = upstream default).
    fn selected_model(&self, user_id: &str) -> String {
        self.users.borrow().get(user_id).map(|s| s.selected_model.clone()).unwrap_or_default()
    }

    /// Set the user's selected model, persisting alongside its recents.
    fn set_selected_model(&self, user_id: &str, model: &str) {
        let recents = {
            let mut users = self.users.borrow_mut();
            let Some(s) = users.get_mut(user_id) else { return };
            s.selected_model = model.to_string();
            s.recent_models.clone()
        };
        if let Err(e) = self.store.set_model_prefs(user_id, model, &recents) {
            tracing::warn!("chat store: set_model_prefs failed: {e}");
        }
    }

    /// Record that `model` was just used: move it to the front of the
    /// recents list (deduped, capped), persisting with the selection.
    fn note_model_used(&self, user_id: &str, model: &str) {
        if model.is_empty() {
            return;
        }
        let (selected, recents) = {
            let mut users = self.users.borrow_mut();
            let Some(s) = users.get_mut(user_id) else { return };
            s.recent_models.retain(|m| m != model);
            s.recent_models.insert(0, model.to_string());
            s.recent_models.truncate(6);
            (s.selected_model.clone(), s.recent_models.clone())
        };
        if let Err(e) = self.store.set_model_prefs(user_id, &selected, &recents) {
            tracing::warn!("chat store: set_model_prefs failed: {e}");
        }
    }

    /// Fetch (and cache) the upstream model catalog via listModels.
    /// Best-effort: an upstream that doesn't implement listModels yields
    /// an empty catalog (the UI just shows no dropdown).
    ///
    /// Only a *non-empty* catalog is cached. An empty result means the
    /// upstream isn't ready yet (e.g. the provider has no API key), so we
    /// re-fetch on the next call rather than caching "no models" forever
    /// — that's what lets the dropdown appear once a key is added.
    async fn fetch_models(&self, llm: &llm_chat_v1::Client) -> Vec<Model> {
        if let Some(m) = self.models.borrow().as_ref() {
            return m.clone();
        }
        let mut out = Vec::new();
        if let Ok(resp) = llm.list_models_request().send().promise.await {
            if let Ok(r) = resp.get() {
                if let Ok(list) = r.get_models() {
                    for m in list.iter() {
                        let get = |r: ::capnp::Result<::capnp::text::Reader<'_>>| {
                            r.ok().and_then(|t| t.to_str().ok()).unwrap_or("").to_string()
                        };
                        out.push(Model {
                            id: get(m.get_id()),
                            display_name: get(m.get_display_name()),
                            provider: get(m.get_provider()),
                        });
                    }
                }
            }
        }
        if !out.is_empty() {
            *self.models.borrow_mut() = Some(out.clone());
        }
        out
    }

    /// Build the message list to send to the model for the next turn,
    /// compacting first if needed. Non-destructive: the stored
    /// transcript is untouched; this only chooses what the model sees
    /// — `[summary] + recent tail` once the tail grows past the token
    /// budget, otherwise the whole conversation.
    ///
    /// Compaction folds everything except the last `keep_recent`
    /// messages into the summary via one `llm.chat` call, persists the
    /// new summary version, and updates the live summary. If that call
    /// fails it logs and falls back to sending the full tail — never
    /// drops content.
    async fn build_context(
        &self,
        llm: &llm_chat_v1::Client,
        user_id: &str,
        idx: usize,
    ) -> Vec<Message> {
        // Snapshot the conversation, dropping the borrow before any await.
        let (mut covered, mut summary_text, messages, conv_id) = {
            let users = self.users.borrow();
            let conv = &users.get(user_id).unwrap().conversations[idx];
            let (cov, txt) = match &conv.summary {
                Some(s) => (s.covered.min(conv.messages.len()), s.content.clone()),
                None => (0, String::new()),
            };
            (cov, txt, conv.messages.clone(), conv.id.clone())
        };

        // Fold everything except the most recent `keep_recent`
        // messages once the verbatim tail outgrows the budget.
        let fold_end = messages.len().saturating_sub(self.keep_recent);
        if fold_end > covered {
            let tail_tokens: usize = est_tokens(&summary_text)
                + messages[covered..].iter().map(|m| est_tokens(&m.content)).sum::<usize>();
            if tail_tokens > self.compact_tokens {
                let chunk = &messages[covered..fold_end];
                match summarize(llm, &summary_text, chunk).await {
                    Ok(new_summary) if !new_summary.trim().is_empty() => {
                        covered = fold_end;
                        summary_text = new_summary;
                        if let Err(e) =
                            self.store.insert_summary(user_id, &conv_id, covered, &summary_text)
                        {
                            tracing::warn!("chat store: insert_summary failed: {e}");
                        }
                        if let Some(conv) = self
                            .users
                            .borrow_mut()
                            .get_mut(user_id)
                            .and_then(|s| s.conversations.get_mut(idx))
                        {
                            conv.summary =
                                Some(SummaryState { covered, content: summary_text.clone() });
                        }
                        tracing::info!(
                            covered, conv = %conv_id, "compaction: folded prefix into summary"
                        );
                    }
                    Ok(_) => {} // empty summary — skip, keep full tail
                    Err(e) => {
                        tracing::warn!("compaction: summarize failed; sending full tail: {e}");
                    }
                }
            }
        }

        let mut out = Vec::new();
        if !summary_text.is_empty() {
            out.push(Message {
                role: "system".into(),
                content: format!("Summary of earlier conversation:\n{summary_text}"),
            });
        }
        out.extend_from_slice(&messages[covered.min(messages.len())..]);
        out
    }

    /// Replace a conversation's "new chat" placeholder title with the
    /// first user message (truncated), in both cache and store. No-op
    /// if the title was already set.
    fn maybe_title(&self, user_id: &str, idx: usize, first_user_msg: &str) {
        let set = {
            let mut users = self.users.borrow_mut();
            let conv = &mut users.get_mut(user_id).unwrap().conversations[idx];
            if conv.title == "new chat" {
                conv.title = first_user_msg.chars().take(40).collect();
                Some((conv.id.clone(), conv.title.clone()))
            } else {
                None
            }
        };
        if let Some((conv_id, title)) = set {
            if let Err(e) = self.store.update_title(user_id, &conv_id, &title) {
                tracing::warn!("chat store: update_title failed: {e}");
            }
        }
    }
}

/// AcceptCap server. Each accept() call pushes one StashedCap onto
/// the shared stash. The chat's send-message handler reads the
/// stash on every turn and forwards it as the agent() tools list.
struct AcceptCapImpl {
    stash: Rc<RefCell<Vec<StashedCap>>>,
}

impl accept_cap::Server for AcceptCapImpl {
    fn accept(
        &mut self,
        params: accept_cap::AcceptParams,
        _: accept_cap::AcceptResults,
    ) -> Promise<(), capnp::Error> {
        let oc = pry!(pry!(params.get()).get_cap());
        let iface_id = oc.get_interface_id();
        let label = pry!(pry!(oc.get_label()).to_str()).to_string();
        let schema = pry!(oc.get_schema()).to_vec();
        // Extract the cap as a hook via any typed carrier.
        let carrier: darude_runtime::accept_cap::Client =
            pry!(oc.get_cap().get_as_capability());
        let cap_hook = carrier.into_client_hook();
        // Dedup on (label, interface_id): the platform's
        // replay-on-Ready re-delivers every auto-offer broker grant on
        // each Ready transition, which on the very first launch
        // overlaps the launch-handler's one-shot offer. The label is
        // the source grain id, stable across redeliveries; replace the
        // existing entry so the freshest hook wins.
        let mut stash = self.stash.borrow_mut();
        let dup = stash
            .iter()
            .position(|s| s.iface_id == iface_id && s.label == label);
        let entry = StashedCap { cap: cap_hook, iface_id, label, schema };
        match dup {
            Some(i) => stash[i] = entry,
            None => stash.push(entry),
        }
        Promise::ok(())
    }
}

/// Plain chat() — no tools. Returns (text, model, input_tokens,
/// output_tokens). Mirrors the pre-stash behavior so existing e2e
/// assertions (fake-echo shape, gpt-4o-mini-fake model name)
/// keep passing when no caps have been offered.
async fn send_chat(
    llm: &llm_chat_v1::Client,
    messages: &[Message],
    model: &str,
) -> Result<(String, String, u32, u32), String> {
    let mut req = llm.chat_request();
    {
        let mut req_b = req.get().init_req();
        req_b.set_model(model);
        let mut msgs_b = req_b.reborrow().init_messages(messages.len() as u32);
        for (i, m) in messages.iter().enumerate() {
            let mut entry = msgs_b.reborrow().get(i as u32);
            entry.set_role(role_for(m));
            entry.set_content(&m.content);
        }
    }
    let resp = req.send().promise.await.map_err(|e| e.to_string())?;
    let r = resp.get().map_err(|e| e.to_string())?;
    let inner = r.get_resp().map_err(|e| e.to_string())?;
    Ok((
        inner.get_text().map_err(|e| e.to_string())?.to_str().unwrap_or("").to_string(),
        inner.get_model().map_err(|e| e.to_string())?.to_str().unwrap_or("").to_string(),
        inner.get_input_tokens(),
        inner.get_output_tokens(),
    ))
}

/// agent() — pass the stashed caps as OpaqueCap tools. The provider's
/// loop introspects each, lowers to LLM tool definitions, dispatches
/// each tool_call dynamically. Returns (text, input_tokens,
/// output_tokens, steps) — the step trace is captured so the chat can
/// persist + show the tool inputs/outputs.
async fn send_agent(
    llm: &llm_chat_v1::Client,
    stash: &Rc<RefCell<Vec<StashedCap>>>,
    messages: &[Message],
    model: &str,
) -> Result<(String, u32, u32, Vec<Step>), String> {
    let mut req = llm.agent_request();
    {
        let mut req_b = req.get().init_req();
        req_b.set_model(model);
        // Messages.
        let mut msgs_b = req_b.reborrow().init_messages(messages.len() as u32);
        for (i, m) in messages.iter().enumerate() {
            let mut entry = msgs_b.reborrow().get(i as u32);
            entry.set_role(role_for(m));
            entry.set_content(&m.content);
        }
        // Tools: one OpaqueCap per stashed cap.
        let s = stash.borrow();
        let mut tools_b = req_b.reborrow().init_tools(s.len() as u32);
        for (i, sc) in s.iter().enumerate() {
            let mut oc = tools_b.reborrow().get(i as u32);
            oc.set_interface_id(sc.iface_id);
            oc.set_label(&sc.label);
            oc.set_schema(&sc.schema);
            oc.reborrow().init_cap().set_as_capability(sc.cap.add_ref());
        }
        // Default model + leave temperature/maxSteps unset (provider
        // applies its defaults).
        req_b.set_temperature(f32::NAN);
    }
    let resp = req.send().promise.await.map_err(|e| e.to_string())?;
    let r = resp.get().map_err(|e| e.to_string())?;
    let inner = r.get_resp().map_err(|e| e.to_string())?;
    let text = inner.get_text().map_err(|e| e.to_string())?.to_str().unwrap_or("").to_string();
    let err = inner.get_error().map_err(|e| e.to_string())?.to_str().unwrap_or("");
    if !err.is_empty() && text.is_empty() {
        return Err(err.to_string());
    }
    let (steps, input_tokens, output_tokens) = collect_steps(inner)?;
    Ok((text, input_tokens, output_tokens, steps))
}

/// A capnp Text field as an owned String, empty on any error.
fn text_of(r: ::capnp::Result<::capnp::text::Reader<'_>>) -> String {
    r.ok().and_then(|t| t.to_str().ok()).unwrap_or("").to_string()
}

/// Extract the per-step trace and token totals from an AgentResponse.
/// Shared by the buffered (`send_agent`) and streaming send paths.
fn collect_steps(
    inner: llm_chat_v1::agent_response::Reader<'_>,
) -> Result<(Vec<Step>, u32, u32), String> {
    let mut steps = Vec::new();
    let mut input_tokens: u32 = 0;
    let mut output_tokens: u32 = 0;
    for s in inner.get_steps().map_err(|e| e.to_string())?.iter() {
        let kind = match s.get_kind() {
            Ok(llm_chat_v1::StepKind::ModelTurn) => "modelTurn",
            Ok(llm_chat_v1::StepKind::ToolResult) => "toolResult",
            Err(_) => "unknown",
        }
        .to_string();
        let it = s.get_input_tokens();
        let ot = s.get_output_tokens();
        input_tokens = input_tokens.saturating_add(it);
        output_tokens = output_tokens.saturating_add(ot);
        steps.push(Step {
            kind,
            tool_name: text_of(s.get_tool_name()),
            tool_args: text_of(s.get_tool_args()),
            content: text_of(s.get_text()),
            input_tokens: it,
            output_tokens: ot,
        });
    }
    Ok((steps, input_tokens, output_tokens))
}

/// Cheap token estimate (~4 chars/token) for the compaction trigger.
/// Deliberately approximate — it only decides *when* to summarize, and
/// the model's real context window has slack.
fn est_tokens(s: &str) -> usize {
    s.len() / 4 + 1
}

/// Fold a prior summary plus a chunk of messages into one updated
/// summary via a plain `chat()` call. Used by `build_context` when a
/// conversation outgrows the token budget.
async fn summarize(
    llm: &llm_chat_v1::Client,
    prior: &str,
    chunk: &[Message],
) -> Result<String, String> {
    let mut rendered = String::new();
    for m in chunk {
        rendered.push_str(&m.role);
        rendered.push_str(": ");
        rendered.push_str(&m.content);
        rendered.push('\n');
    }
    let prior_disp = if prior.trim().is_empty() { "(none)" } else { prior };
    let sys = "You compress chat history. Merge the prior summary and the new \
               messages into a single concise summary that preserves facts, \
               decisions, names, identifiers, and unresolved questions, so the \
               assistant can continue the conversation seamlessly. Output only \
               the summary, no preamble.";
    let user = format!("Prior summary:\n{prior_disp}\n\nNew messages:\n{rendered}");
    let msgs = vec![
        Message { role: "system".into(), content: sys.into() },
        Message { role: "user".into(), content: user },
    ];
    // Summarization uses the upstream default model (cheap, and
    // independent of the user's chat model choice).
    let (text, _model, _inp, _out) = send_chat(llm, &msgs, "").await?;
    Ok(text)
}

/// TextWriter::Server bound to an mpsc Sender. Each .append() pushes
/// one chunk of model output into the channel; the HTTP body
/// drains it.
struct StreamSink {
    tx: tokio::sync::mpsc::UnboundedSender<String>,
}

impl text_writer::Server for StreamSink {
    fn append(
        &mut self,
        params: text_writer::AppendParams,
        _results: text_writer::AppendResults,
    ) -> Promise<(), capnp::Error> {
        let text = pry!(pry!(pry!(params.get()).get_text()).to_str()).to_string();
        // If the receiver was dropped (client disconnected) we
        // ignore the error — the upstream LLM call will eventually
        // return; we drop chunks for a closed connection.
        let _ = self.tx.send(text);
        Promise::ok(())
    }
}

/// Encode an SSE event with no event name. The chat HTML's reader
/// splits on "\n\n" and reads `data:` lines.
fn sse_chunk(data: &str) -> Bytes {
    let mut s = String::new();
    for line in data.split('\n') {
        s.push_str("data: ");
        s.push_str(line);
        s.push('\n');
    }
    s.push('\n');
    Bytes::from(s)
}

fn sse_event(event: &str, data: &str) -> Bytes {
    let mut s = String::new();
    s.push_str("event: ");
    s.push_str(event);
    s.push('\n');
    for line in data.split('\n') {
        s.push_str("data: ");
        s.push_str(line);
        s.push('\n');
    }
    s.push('\n');
    Bytes::from(s)
}

/// Build a Response<ChatBody> with SSE content type, backed by a
/// streaming body that drains the chunk channel. The agent_stream
/// call runs on the LocalSet; chunks land in `rx`; we map each
/// chunk to a Frame::data and pipe into a StreamBody.
fn start_streaming_send(
    ctx: AppCtx,
    user_id: String,
    idx: usize,
    user_content: String,
    llm: llm_chat_v1::Client,
    stash: Rc<RefCell<Vec<StashedCap>>>,
    messages: Vec<Message>,
    model: String,
) -> Response<ChatBody> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
    let tx_chunks = tx.clone();
    let chunk_sink_tx = {
        // Separate channel for raw text chunks → we transform each
        // into an SSE frame before pushing to `tx`. Keeps the body
        // stream's type uniform (Bytes only).
        let (text_tx, mut text_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let chunks_tx = tx_chunks.clone();
        tokio::task::spawn_local(async move {
            while let Some(chunk) = text_rx.recv().await {
                if chunks_tx.send(sse_chunk(&chunk)).is_err() {
                    break;
                }
            }
        });
        text_tx
    };

    // Spawn the agent_stream call. Built-in retries / errors land
    // as SSE error events; the channel drops trigger the body to
    // close.
    let agent_done_tx = tx.clone();
    let ctx_done = ctx.clone();
    let user_id_done = user_id.clone();
    let user_content_done = user_content.clone();
    tokio::task::spawn_local(async move {
        let sink_impl = StreamSink { tx: chunk_sink_tx };
        let sink: text_writer::Client = capnp_rpc::new_client(sink_impl);

        // Build the agent_stream request.
        let mut req = llm.agent_stream_request();
        {
            let mut req_b = req.get().init_req();
            req_b.set_model(&model);
            let mut msgs_b = req_b.reborrow().init_messages(messages.len() as u32);
            for (i, m) in messages.iter().enumerate() {
                let mut entry = msgs_b.reborrow().get(i as u32);
                entry.set_role(role_for(m));
                entry.set_content(&m.content);
            }
            // Tools from the stash, same as send_agent.
            let s = stash.borrow();
            let mut tools_b = req_b.reborrow().init_tools(s.len() as u32);
            for (i, sc) in s.iter().enumerate() {
                let mut oc = tools_b.reborrow().get(i as u32);
                oc.set_interface_id(sc.iface_id);
                oc.set_label(&sc.label);
                oc.set_schema(&sc.schema);
                oc.reborrow().init_cap().set_as_capability(sc.cap.add_ref());
            }
            req_b.set_temperature(f32::NAN);
        }
        req.get().set_sink(sink);

        match req.send().promise.await {
            Ok(resp) => {
                let r = resp.get().ok();
                let inner = r.as_ref().and_then(|r| r.get_resp().ok());
                let mut text = String::new();
                let mut err_text = String::new();
                let mut in_tok = 0u32;
                let mut out_tok = 0u32;
                let mut steps: Vec<Step> = Vec::new();
                if let Some(inner) = inner {
                    text = inner
                        .get_text()
                        .ok()
                        .and_then(|t| t.to_str().ok())
                        .map(|s| s.to_string())
                        .unwrap_or_default();
                    err_text = inner
                        .get_error()
                        .ok()
                        .and_then(|t| t.to_str().ok())
                        .map(|s| s.to_string())
                        .unwrap_or_default();
                    if let Ok((s, i, o)) = collect_steps(inner) {
                        steps = s;
                        in_tok = i;
                        out_tok = o;
                    }
                }
                // Empty-text + error means the agent loop returned an
                // error (OpenAI 4xx, exceeded maxSteps, schema lowering
                // failed). Surface it as an SSE error so the chat UI
                // renders "[error: ...]" inline instead of leaving the
                // assistant placeholder empty. Don't persist a blank
                // assistant message either — a reload would then show
                // the empty box forever.
                if text.is_empty() {
                    let surfaced = if !err_text.is_empty() {
                        err_text
                    } else {
                        "(empty response from model)".to_string()
                    };
                    let _ = agent_done_tx.send(sse_event("error", &surfaced));
                } else {
                    let mi = ctx_done.push_message(&user_id_done, idx, "assistant", &text);
                    ctx_done.maybe_title(&user_id_done, idx, &user_content_done);
                    ctx_done.record_steps(&user_id_done, idx, mi, &steps);
                    ctx_done.note_model_used(&user_id_done, &model);
                    let meta = serde_json::json!({
                        "reply": text,
                        "inputTokens": in_tok,
                        "outputTokens": out_tok,
                    });
                    let _ = agent_done_tx.send(sse_event("done", &meta.to_string()));
                }
            }
            Err(e) => {
                let _ = agent_done_tx.send(sse_event("error", &e.to_string()));
            }
        }
        // Drop the sender so the body stream sees EOF.
        drop(agent_done_tx);
    });

    let rx_stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx)
        .map(|b| Ok::<_, std::convert::Infallible>(Frame::data(b)));
    let stream_body: StreamBody<_> = StreamBody::new(rx_stream);
    let body: ChatBody = BodyExt::boxed(stream_body);
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
        .unwrap()
}

fn role_for(m: &Message) -> llm_chat_v1::Role {
    match m.role.as_str() {
        "system" => llm_chat_v1::Role::System,
        "assistant" => llm_chat_v1::Role::Assistant,
        _ => llm_chat_v1::Role::User,
    }
}

async fn llm_for(
    ctx: &AppCtx,
    u: &HeaderUser,
    root: &llm_chat_v1::Client,
) -> anyhow::Result<llm_chat_v1::Client> {
    let tag = match (&u.share_tag, u.username.as_str()) {
        // No identity yet — guest / anonymous-no-share. Use the
        // untagged root cap; audit rows for those calls have no
        // display_tag, matching the TS behaviour.
        (_, "guest") => return Ok(FromClientHook::new(root.clone().into_client_hook())),
        (Some(share), name) => format!("{} [{}]", name, share),
        (None, name) => name.to_string(),
    };
    if let Some(hook) = ctx.tagged.borrow().get(&tag) {
        return Ok(FromClientHook::new(hook.add_ref()));
    }
    // Delegation tagging moved to the generic Taggable interface.
    // Cast the llm cap to Taggable (the platform caretaker handles
    // withTag for any wrapped interface) and call it; the returned
    // opaque Capability is the same llm cap under a tagged grant.
    let taggable: taggable::Client = FromClientHook::new(root.clone().into_client_hook());
    let mut req = taggable.with_tag_request();
    req.get().set_tag(&tag);
    let resp = req.send().promise.await?;
    let child: llm_chat_v1::Client = resp.get()?.get_cap().get_as_capability()?;
    let hook = child.into_client_hook();
    ctx.tagged.borrow_mut().insert(tag, hook.add_ref());
    Ok(FromClientHook::new(hook))
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Read a usize from an env var, falling back to `default` if unset or
/// unparseable.
fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

#[derive(Debug, Clone)]
struct HeaderUser {
    user_id: String,
    username: String,
    display_name: String,
    permissions: Vec<String>,
    share_tag: Option<String>,
}

impl HeaderUser {
    fn from_headers(req: &Request<Incoming>) -> Self {
        let h = req.headers();
        let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(|s| s.to_string());
        let permissions = get("x-darude-permissions")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            user_id: get("x-darude-user-id").unwrap_or_else(|| "anonymous".into()),
            username: get("x-darude-username").unwrap_or_else(|| "guest".into()),
            display_name: get("x-darude-display-name").unwrap_or_else(|| "guest".into()),
            permissions,
            share_tag: get("x-darude-share-tag"),
        }
    }

    fn has_write(&self) -> bool {
        self.permissions
            .iter()
            .any(|p| p == "owner" || p == "edit" || p == "admin")
    }
}

fn json_resp<T: Serialize>(status: StatusCode, body: &T) -> Response<ChatBody> {
    let body = serde_json::to_vec(body).unwrap_or_default();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full_body(body))
        .unwrap()
}

fn err_resp(status: StatusCode, msg: &str) -> Response<ChatBody> {
    json_resp(status, &serde_json::json!({ "error": msg }))
}

const INDEX_HTML: &str = include_str!("../assets/index.html");

async fn handle(
    ctx: AppCtx,
    req: Request<Incoming>,
) -> Result<Response<ChatBody>, std::convert::Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if (method == Method::GET) && (path == "/" || path == "/index.html") {
        return Ok(Response::builder()
            .status(200)
            .header("content-type", "text/html; charset=utf-8")
            .body(full_body(INDEX_HTML))
            .unwrap());
    }

    let u = HeaderUser::from_headers(&req);
    if method == Method::GET && path == "/api/whoami" {
        return Ok(json_resp(StatusCode::OK, &serde_json::json!({
            "userId": u.user_id, "username": u.username,
            "displayName": u.display_name, "permissions": u.permissions,
            "shareTag": u.share_tag,
        })));
    }

    ctx.ensure_user_loaded(&u.user_id);

    // User-configurable personality prompt. GET is open; PUT needs
    // write access (it's a per-user setting, but viewers can't chat
    // anyway). Handled before the `users` borrow since the AppCtx
    // helpers take their own borrows.
    if method == Method::GET && path == "/api/settings" {
        return Ok(json_resp(
            StatusCode::OK,
            &serde_json::json!({ "personality": ctx.personality(&u.user_id) }),
        ));
    }
    if method == Method::PUT && path == "/api/settings" {
        if !u.has_write() {
            return Ok(err_resp(StatusCode::FORBIDDEN, "read-only access"));
        }
        let body_bytes = match req.collect().await {
            Ok(b) => b.to_bytes(),
            Err(e) => return Ok(err_resp(StatusCode::BAD_REQUEST, &format!("body: {e}"))),
        };
        #[derive(Deserialize)]
        struct SettingsBody {
            personality: Option<String>,
        }
        let personality = serde_json::from_slice::<SettingsBody>(&body_bytes)
            .ok()
            .and_then(|s| s.personality)
            .unwrap_or_default();
        ctx.set_personality(&u.user_id, &personality);
        return Ok(json_resp(
            StatusCode::OK,
            &serde_json::json!({ "personality": personality }),
        ));
    }

    // Model catalog (from the upstream's listModels) + the user's
    // selection and recents — what the UI's model dropdown is built
    // from.
    if method == Method::GET && path == "/api/models" {
        let models = match ctx.llm.borrow().clone() {
            Some(llm) => ctx.fetch_models(&llm).await,
            None => Vec::new(),
        };
        let (selected, recents) = {
            let users = ctx.users.borrow();
            let s = users.get(&u.user_id).unwrap();
            (s.selected_model.clone(), s.recent_models.clone())
        };
        return Ok(json_resp(
            StatusCode::OK,
            &serde_json::json!({ "models": models, "selected": selected, "recents": recents }),
        ));
    }
    if method == Method::PUT && path == "/api/models/select" {
        if !u.has_write() {
            return Ok(err_resp(StatusCode::FORBIDDEN, "read-only access"));
        }
        let body_bytes = match req.collect().await {
            Ok(b) => b.to_bytes(),
            Err(e) => return Ok(err_resp(StatusCode::BAD_REQUEST, &format!("body: {e}"))),
        };
        #[derive(Deserialize)]
        struct SelectBody {
            model: Option<String>,
        }
        let model = serde_json::from_slice::<SelectBody>(&body_bytes)
            .ok()
            .and_then(|s| s.model)
            .unwrap_or_default();
        ctx.set_selected_model(&u.user_id, &model);
        return Ok(json_resp(StatusCode::OK, &serde_json::json!({ "selected": model })));
    }

    let mut users = ctx.users.borrow_mut();
    let state = users.get_mut(&u.user_id).unwrap();

    if method == Method::GET && path == "/api/conversations" {
        let summary: Vec<_> = state
            .conversations
            .iter()
            .map(|c| {
                serde_json::json!({
                    "id": c.id, "title": c.title,
                    "messageCount": c.messages.len(), "createdAt": c.created_at,
                })
            })
            .collect();
        return Ok(json_resp(StatusCode::OK, &summary));
    }

    // /api/conversations/<id> — the conversation plus its full,
    // non-destructive debug record: every summary version and the
    // agent step trace (tool inputs/outputs).
    if method == Method::GET {
        if let Some(id) = path.strip_prefix("/api/conversations/") {
            if !id.is_empty() && !id.contains('/') {
                return Ok(match state.conversations.iter().find(|c| c.id == id) {
                    Some(c) => {
                        let mut v = serde_json::to_value(c).unwrap_or_default();
                        let summaries = ctx.store.all_summaries(&u.user_id, id).unwrap_or_default();
                        let steps = ctx.store.all_steps(&u.user_id, id).unwrap_or_default();
                        if let serde_json::Value::Object(ref mut m) = v {
                            m.insert(
                                "summaries".into(),
                                serde_json::to_value(summaries).unwrap_or_default(),
                            );
                            m.insert(
                                "steps".into(),
                                serde_json::to_value(steps).unwrap_or_default(),
                            );
                        }
                        json_resp(StatusCode::OK, &v)
                    }
                    None => err_resp(StatusCode::NOT_FOUND, "not found"),
                });
            }
        }
    }

    // /api/conversations/<id>/send
    if method == Method::POST {
        if let Some(rest) = path.strip_prefix("/api/conversations/") {
            if let Some(id) = rest.strip_suffix("/send") {
                if !u.has_write() {
                    return Ok(err_resp(StatusCode::FORBIDDEN, "read-only access"));
                }
                // Get the conversation, drop the borrow before awaiting.
                let conv_idx = state.conversations.iter().position(|c| c.id == id);
                let Some(idx) = conv_idx else {
                    return Ok(err_resp(StatusCode::NOT_FOUND, "not found"));
                };
                drop(users);

                // Read Accept header before consuming req for the
                // body — controls whether we'll stream via SSE or
                // return a one-shot JSON reply.
                let wants_stream = req
                    .headers()
                    .get("accept")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.contains("text/event-stream"))
                    .unwrap_or(false);
                // Read body and parse.
                let body_bytes = match req.collect().await {
                    Ok(b) => b.to_bytes(),
                    Err(e) => return Ok(err_resp(StatusCode::BAD_REQUEST, &format!("body: {e}"))),
                };
                #[derive(Deserialize)]
                struct SendBody { content: Option<String> }
                let content = serde_json::from_slice::<SendBody>(&body_bytes)
                    .ok()
                    .and_then(|s| s.content)
                    .unwrap_or_default();
                if content.trim().is_empty() {
                    return Ok(err_resp(StatusCode::BAD_REQUEST, "empty"));
                }

                // Push user message (cache + store).
                ctx.push_message(&u.user_id, idx, "user", &content);
                let Some(root_llm) = ctx.llm.borrow().clone() else {
                    return Ok(err_resp(StatusCode::INTERNAL_SERVER_ERROR, "llm not bound"));
                };
                let llm = match llm_for(&ctx, &u, &root_llm).await {
                    Ok(c) => c,
                    Err(e) => {
                        return Ok(err_resp(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
                    }
                };
                // Compact if the conversation has outgrown the budget,
                // then build the (possibly summarized) message list the
                // model actually sees. The stored transcript is
                // untouched — this only chooses context.
                let mut context_msgs = ctx.build_context(&llm, &u.user_id, idx).await;
                // Lead with the user's personality prompt, if any.
                ctx.prepend_personality(&u.user_id, &mut context_msgs);
                // The user's chosen model (empty = upstream default);
                // the router picks the provider from it.
                let req_model = ctx.selected_model(&u.user_id);
                // Streaming branch: when the caller set
                // `Accept: text/event-stream` (read above before the
                // body was consumed), switch from JSON to SSE. The
                // chat HTML opts in; e2e doesn't.
                if wants_stream {
                    return Ok(start_streaming_send(
                        ctx.clone(),
                        u.user_id.clone(),
                        idx,
                        content.clone(),
                        llm,
                        ctx.stash.clone(),
                        context_msgs,
                        req_model,
                    ));
                }
                // Branch: if the user has offered any caps into this
                // chat (via powerbox), use the agent() loop so the
                // LLM can dispatch them as tools. Otherwise fall
                // back to plain chat() — same wire shape, lower
                // overhead, preserves the existing e2e behavior.
                let has_tools = !ctx.stash.borrow().is_empty();
                let (text, model, inp, out, steps) = if has_tools {
                    match send_agent(&llm, &ctx.stash, &context_msgs, &req_model).await {
                        Ok((text, inp, out, steps)) => (text, String::new(), inp, out, steps),
                        Err(msg) => {
                            let mut users = ctx.users.borrow_mut();
                            let conv =
                                &mut users.get_mut(&u.user_id).unwrap().conversations[idx];
                            conv.messages.push(Message {
                                role: "assistant".into(),
                                content: format!("[error] {msg}"),
                            });
                            return Ok(err_resp(StatusCode::BAD_GATEWAY, &msg));
                        }
                    }
                } else {
                    match send_chat(&llm, &context_msgs, &req_model).await {
                        Ok((text, model, inp, out)) => (text, model, inp, out, Vec::new()),
                        Err(msg) => {
                            let mut users = ctx.users.borrow_mut();
                            let conv =
                                &mut users.get_mut(&u.user_id).unwrap().conversations[idx];
                            conv.messages.push(Message {
                                role: "assistant".into(),
                                content: format!("[error] {msg}"),
                            });
                            return Ok(err_resp(StatusCode::BAD_GATEWAY, &msg));
                        }
                    }
                };
                let mi = ctx.push_message(&u.user_id, idx, "assistant", &text);
                ctx.maybe_title(&u.user_id, idx, &content);
                ctx.record_steps(&u.user_id, idx, mi, &steps);
                ctx.note_model_used(&u.user_id, &req_model);
                return Ok(json_resp(
                    StatusCode::OK,
                    &serde_json::json!({
                        "reply": text, "model": model,
                        "inputTokens": inp, "outputTokens": out,
                    }),
                ));
            }
        }
    }

    if method == Method::POST && path == "/api/conversations/new" {
        if !u.has_write() {
            return Ok(err_resp(StatusCode::FORBIDDEN, "read-only access"));
        }
        let new = state.fresh("new chat");
        let id = new.id.clone();
        if let Err(e) = ctx.store.insert_conversation(&u.user_id, &new) {
            tracing::warn!("chat store: insert conversation failed: {e}");
        }
        state.conversations.insert(0, new);
        return Ok(json_resp(StatusCode::OK, &serde_json::json!({ "id": id })));
    }

    Ok(err_resp(StatusCode::NOT_FOUND, "not found"))
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let socket_path = std::env::var("DARUDE_HTTP_SOCKET")
            .map_err(|_| anyhow::anyhow!("DARUDE_HTTP_SOCKET not set"))?;

        // Shared AppCtx: HTTP handlers, the AcceptCap, and the
        // session factory all read from / write to the same Rcs.
        // `llm` starts None and is filled in by the first session
        // that carries an `llm` cap (typically the owner session
        // the supervisor opens at mark_ready); HTTP requests that
        // arrive in the window before that error out cleanly.
        // Durable conversation store in the grain's private state dir.
        // No state dir (standalone/test) → in-memory db: still works,
        // just doesn't survive a restart. A store-open failure is
        // fatal — better to refuse to start than silently lose every
        // conversation on each request.
        let state_dir = std::env::var("DARUDE_STATE_DIR").ok().map(std::path::PathBuf::from);
        let store = Rc::new(Store::open(state_dir.as_deref())?);

        // Compaction knobs (env-overridable). The defaults bound the
        // context modestly so long threads don't grow unbounded while
        // keeping recent turns verbatim.
        let compact_tokens = env_usize("DARUDE_CHAT_COMPACT_TOKENS", 3000);
        let keep_recent = env_usize("DARUDE_CHAT_KEEP_RECENT", 6);

        let stash: Rc<RefCell<Vec<StashedCap>>> = Rc::new(RefCell::new(Vec::new()));
        let ctx = AppCtx {
            users: Rc::new(RefCell::new(HashMap::new())),
            llm: Rc::new(RefCell::new(None)),
            tagged: Rc::new(RefCell::new(HashMap::new())),
            stash: stash.clone(),
            store,
            compact_tokens,
            keep_recent,
            models: Rc::new(RefCell::new(None)),
        };

        // SessionBootstrap server: every session gets a fresh
        // AcceptCapImpl bound to the shared stash, and any
        // requires.llm offered on the session lands in ctx.llm so
        // HTTP handlers can use it.
        let ctx_for_factory = ctx.clone();
        let stash_for_factory = stash.clone();
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |sctx: SessionContext| {
                let ctx_for_factory = ctx_for_factory.clone();
                let stash_for_factory = stash_for_factory.clone();
                Box::pin(async move {
                    let mut requires = sctx.requires;
                    if let Some(llm) = requires.take::<llm_chat_v1::Client>("llm") {
                        // Last writer wins — fine while there's only
                        // one owner session today. When per-user
                        // sessions arrive the HTTP layer will pick
                        // the right one rather than reading from
                        // this single holder.
                        *ctx_for_factory.llm.borrow_mut() = Some(llm);
                    }
                    let accept = AcceptCapImpl { stash: stash_for_factory };
                    let cap: accept_cap::Client = capnp_rpc::new_client(accept);
                    Ok(SessionProvides::new()
                        .add("accept_cap.v1", cap.into_client_hook()))
                })
            });
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("basic-chat: serve_sessions ended: {e}");
            }
        });

        let _ = std::fs::remove_file(&socket_path);
        let listener = tokio::net::UnixListener::bind(Path::new(&socket_path))?;
        println!("basic-chat: serving on {socket_path}");

        loop {
            let (stream, _) = listener.accept().await?;
            let ctx = ctx.clone();
            let io = TokioIo::new(stream);
            tokio::task::spawn_local(async move {
                if let Err(e) = http1::Builder::new()
                    .serve_connection(io, service_fn(move |req| handle(ctx.clone(), req)))
                    .await
                {
                    tracing::debug!("basic-chat conn: {e}");
                }
            });
        }
    })
}
