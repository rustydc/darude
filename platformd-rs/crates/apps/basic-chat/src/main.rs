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

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use darude_runtime::{accept_cap, connect_to_platform, llm_chat_v1};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full};
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

/// Body that pulls SSE-formatted frames from a tokio mpsc receiver.
/// Dropping the body closes the receiver; the sending task observes
/// the resulting send error and tears down the in-flight agent_stream
/// call — that path is what lets a closed browser tab abort the
/// agent loop instead of letting it run on.
struct ChannelBody {
    rx: tokio::sync::mpsc::UnboundedReceiver<Bytes>,
}

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

type RespBody = UnsyncBoxBody<Bytes, std::convert::Infallible>;

fn full_body(b: impl Into<Bytes>) -> RespBody {
    Full::new(b.into()).boxed_unsync()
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

#[derive(Debug, Clone, Serialize)]
struct Conversation {
    id: String,
    title: String,
    messages: Vec<Message>,
    #[serde(rename = "createdAt")]
    created_at: u128,
}

#[derive(Default)]
struct UserState {
    conversations: Vec<Conversation>,
    next_id: u32,
}

impl UserState {
    fn ensure(&mut self) {
        if self.conversations.is_empty() {
            self.next_id = 1;
            let c = self.fresh("new chat");
            self.conversations.push(c);
        }
    }
    fn fresh(&mut self, title: &str) -> Conversation {
        let id = format!("c{}", self.next_id);
        self.next_id += 1;
        Conversation {
            id,
            title: title.to_string(),
            messages: vec![],
            created_at: now_millis(),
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
        let carrier: darude_runtime::bootstrap_api::Client =
            pry!(oc.get_cap().get_as_capability());
        let cap_hook = carrier.into_client_hook();
        self.stash.borrow_mut().push(StashedCap {
            cap: cap_hook,
            iface_id,
            label,
            schema,
        });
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
) -> Result<(String, String, u32, u32), String> {
    let mut req = llm.chat_request();
    {
        let mut req_b = req.get().init_req();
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

/// agent_events::Server impl. The provider invokes `step(step)` once
/// per agent-loop step (in order); we format each as an SSE frame and
/// push it to the response body's channel. A closed channel (browser
/// gone) bubbles back to the provider as a capnp error on the next
/// step(), which the provider treats as a request to abort the loop.
struct AgentEventsImpl {
    tx: tokio::sync::mpsc::UnboundedSender<Bytes>,
}

impl llm_chat_v1::agent_events::Server for AgentEventsImpl {
    fn step(
        &mut self,
        params: llm_chat_v1::agent_events::StepParams,
        _: llm_chat_v1::agent_events::StepResults,
    ) -> Promise<(), capnp::Error> {
        let step = pry!(pry!(params.get()).get_step());
        let kind = match step.get_kind() {
            Ok(llm_chat_v1::StepKind::ModelTurn) => "modelTurn",
            Ok(llm_chat_v1::StepKind::ToolResult) => "toolResult",
            Err(_) => "unknown",
        };
        let text = pry!(pry!(step.get_text()).to_str()).to_string();
        let tool_name = pry!(pry!(step.get_tool_name()).to_str()).to_string();
        let tool_args = pry!(pry!(step.get_tool_args()).to_str()).to_string();
        let payload = serde_json::json!({
            "kind": kind,
            "text": text,
            "toolName": tool_name,
            "toolArgs": tool_args,
            "inputTokens": step.get_input_tokens(),
            "outputTokens": step.get_output_tokens(),
        });
        let frame = format!("event: step\ndata: {payload}\n\n");
        if self.tx.send(Bytes::from(frame)).is_err() {
            return Promise::err(capnp::Error::failed("client disconnected".into()));
        }
        Promise::ok(())
    }
}

/// Streaming counterpart to send_agent. Same agent loop, but emits an
/// SSE frame to `tx` for each step as it happens, plus a final `done`
/// frame with the resolved AgentResponse fields. Returns the resolved
/// final text so the caller can append it to the conversation.
async fn send_agent_stream(
    llm: &llm_chat_v1::Client,
    stash: &Rc<RefCell<Vec<StashedCap>>>,
    messages: &[Message],
    tx: tokio::sync::mpsc::UnboundedSender<Bytes>,
) -> Result<(String, u32, u32), String> {
    let events_impl = AgentEventsImpl { tx: tx.clone() };
    let events_client: llm_chat_v1::agent_events::Client = capnp_rpc::new_client(events_impl);

    let mut req = llm.agent_stream_request();
    {
        let mut p = req.get();
        {
            let mut req_b = p.reborrow().init_req();
            let mut msgs_b = req_b.reborrow().init_messages(messages.len() as u32);
            for (i, m) in messages.iter().enumerate() {
                let mut entry = msgs_b.reborrow().get(i as u32);
                entry.set_role(role_for(m));
                entry.set_content(&m.content);
            }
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
        p.set_events(events_client);
    }
    let resp = req.send().promise.await.map_err(|e| e.to_string())?;
    let r = resp.get().map_err(|e| e.to_string())?;
    let inner = r.get_resp().map_err(|e| e.to_string())?;
    let text = inner.get_text().map_err(|e| e.to_string())?.to_str().unwrap_or("").to_string();
    let err = inner.get_error().map_err(|e| e.to_string())?.to_str().unwrap_or("");
    if !err.is_empty() && text.is_empty() {
        return Err(err.to_string());
    }
    let mut input_tokens: u32 = 0;
    let mut output_tokens: u32 = 0;
    for s in inner.get_steps().map_err(|e| e.to_string())?.iter() {
        input_tokens = input_tokens.saturating_add(s.get_input_tokens());
        output_tokens = output_tokens.saturating_add(s.get_output_tokens());
    }
    Ok((text, input_tokens, output_tokens))
}

/// agent() — pass the stashed caps as OpaqueCap tools. The provider's
/// loop introspects each, lowers to LLM tool definitions, dispatches
/// each tool_call dynamically. Returns the same shape send_chat does
/// so callers don't branch on the response.
async fn send_agent(
    llm: &llm_chat_v1::Client,
    stash: &Rc<RefCell<Vec<StashedCap>>>,
    messages: &[Message],
) -> Result<(String, String, u32, u32), String> {
    let mut req = llm.agent_request();
    {
        let mut req_b = req.get().init_req();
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
    // Sum token usage across the loop's steps.
    let mut input_tokens: u32 = 0;
    let mut output_tokens: u32 = 0;
    for s in inner.get_steps().map_err(|e| e.to_string())?.iter() {
        input_tokens = input_tokens.saturating_add(s.get_input_tokens());
        output_tokens = output_tokens.saturating_add(s.get_output_tokens());
    }
    Ok((text, String::new(), input_tokens, output_tokens))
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
    let mut req = root.with_tag_request();
    req.get().set_tag(&tag);
    let resp = req.send().promise.await?;
    let child: llm_chat_v1::Client = resp.get()?.get_cap()?;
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

fn json_resp<T: Serialize>(status: StatusCode, body: &T) -> Response<RespBody> {
    let body = serde_json::to_vec(body).unwrap_or_default();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full_body(body))
        .unwrap()
}

fn err_resp(status: StatusCode, msg: &str) -> Response<RespBody> {
    json_resp(status, &serde_json::json!({ "error": msg }))
}

const INDEX_HTML: &str = include_str!("../assets/index.html");

async fn handle(
    ctx: AppCtx,
    req: Request<Incoming>,
) -> Result<Response<RespBody>, std::convert::Infallible> {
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

    let mut users = ctx.users.borrow_mut();
    let state = users.entry(u.user_id.clone()).or_default();
    state.ensure();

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

    // /api/conversations/<id>
    if method == Method::GET {
        if let Some(id) = path.strip_prefix("/api/conversations/") {
            if !id.is_empty() && !id.contains('/') {
                return Ok(match state.conversations.iter().find(|c| c.id == id) {
                    Some(c) => json_resp(StatusCode::OK, c),
                    None => err_resp(StatusCode::NOT_FOUND, "not found"),
                });
            }
        }
    }

    // /api/conversations/<id>/send-stream — SSE-streamed agent loop.
    // Same body as /send but the response is text/event-stream: one
    // `step` event per provider step (model turn / tool result) and a
    // terminal `done` event with the final text + token totals. The
    // browser closes the body by navigating away; the dropped channel
    // bubbles into a capnp error on the next step push, which the
    // provider treats as an abort signal.
    if method == Method::POST {
        if let Some(rest) = path.strip_prefix("/api/conversations/") {
            if let Some(id) = rest.strip_suffix("/send-stream") {
                if !u.has_write() {
                    return Ok(err_resp(StatusCode::FORBIDDEN, "read-only access"));
                }
                let conv_idx = state.conversations.iter().position(|c| c.id == id);
                let Some(idx) = conv_idx else {
                    return Ok(err_resp(StatusCode::NOT_FOUND, "not found"));
                };
                let id = id.to_string();
                drop(users);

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

                {
                    let mut users = ctx.users.borrow_mut();
                    let state = users.get_mut(&u.user_id).unwrap();
                    state.conversations[idx]
                        .messages
                        .push(Message { role: "user".into(), content: content.clone() });
                }
                let msgs_snapshot = {
                    let users = ctx.users.borrow();
                    users.get(&u.user_id).unwrap().conversations[idx].messages.clone()
                };
                let Some(root_llm) = ctx.llm.borrow().clone() else {
                    return Ok(err_resp(StatusCode::INTERNAL_SERVER_ERROR, "llm not bound"));
                };
                let llm = match llm_for(&ctx, &u, &root_llm).await {
                    Ok(c) => c,
                    Err(e) => {
                        return Ok(err_resp(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
                    }
                };

                // Wire up the SSE body. The sender lives on the
                // local task driving agent_stream; the receiver is
                // owned by ChannelBody, which hyper drives.
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
                let body = ChannelBody { rx }.boxed_unsync();

                let ctx_task = ctx.clone();
                let user_id = u.user_id.clone();
                let stash = ctx.stash.clone();
                let conv_title_seed = content.clone();
                tokio::task::spawn_local(async move {
                    let result =
                        send_agent_stream(&llm, &stash, &msgs_snapshot, tx.clone()).await;
                    let (final_text, err_text, inp, out) = match result {
                        Ok((text, inp, out)) => (text, String::new(), inp, out),
                        Err(msg) => (String::new(), msg, 0, 0),
                    };
                    // Append the final assistant message + title.
                    // Matches the /send handler's bookkeeping so a
                    // GET /api/conversations/<id> reload reflects
                    // exactly what was streamed.
                    {
                        let mut users = ctx_task.users.borrow_mut();
                        if let Some(state) = users.get_mut(&user_id) {
                            if let Some(c) = state.conversations.iter_mut().find(|c| c.id == id) {
                                let text = if err_text.is_empty() {
                                    final_text.clone()
                                } else {
                                    format!("[error] {err_text}")
                                };
                                c.messages.push(Message {
                                    role: "assistant".into(),
                                    content: text,
                                });
                                if c.title == "new chat" {
                                    c.title = conv_title_seed.chars().take(40).collect();
                                }
                            }
                        }
                    }
                    let done = serde_json::json!({
                        "text": final_text,
                        "error": err_text,
                        "inputTokens": inp,
                        "outputTokens": out,
                    });
                    let _ = tx.send(Bytes::from(format!("event: done\ndata: {done}\n\n")));
                    // Sender dropped at end-of-scope → body completes.
                });

                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .header("cache-control", "no-cache")
                    .header("x-accel-buffering", "no")
                    .body(body)
                    .unwrap());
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

                // Push user message + build llm request.
                {
                    let mut users = ctx.users.borrow_mut();
                    let state = users.get_mut(&u.user_id).unwrap();
                    state.conversations[idx]
                        .messages
                        .push(Message { role: "user".into(), content: content.clone() });
                }
                let msgs_snapshot = {
                    let users = ctx.users.borrow();
                    users.get(&u.user_id).unwrap().conversations[idx].messages.clone()
                };
                let Some(root_llm) = ctx.llm.borrow().clone() else {
                    return Ok(err_resp(StatusCode::INTERNAL_SERVER_ERROR, "llm not bound"));
                };
                let llm = match llm_for(&ctx, &u, &root_llm).await {
                    Ok(c) => c,
                    Err(e) => {
                        return Ok(err_resp(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
                    }
                };
                // Branch: if the user has offered any caps into this
                // chat (via powerbox), use the agent() loop so the
                // LLM can dispatch them as tools. Otherwise fall
                // back to plain chat() — same wire shape, lower
                // overhead, preserves the existing e2e behavior.
                let has_tools = !ctx.stash.borrow().is_empty();
                let (text, model, inp, out) = if has_tools {
                    match send_agent(&llm, &ctx.stash, &msgs_snapshot).await {
                        Ok(v) => v,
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
                    match send_chat(&llm, &msgs_snapshot).await {
                        Ok(v) => v,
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
                {
                    let mut users = ctx.users.borrow_mut();
                    let conv = &mut users.get_mut(&u.user_id).unwrap().conversations[idx];
                    conv.messages.push(Message {
                        role: "assistant".into(),
                        content: text.clone(),
                    });
                    if conv.title == "new chat" {
                        conv.title = content.chars().take(40).collect();
                    }
                }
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

        // Build the AcceptCap impl + shared stash up-front so we
        // can hand the platform a real cap to register in our
        // provides set. The stash is shared with AppCtx so the
        // send-message handler can read it.
        let stash: Rc<RefCell<Vec<StashedCap>>> = Rc::new(RefCell::new(Vec::new()));
        let accept_impl = AcceptCapImpl { stash: stash.clone() };
        let accept_client: accept_cap::Client = capnp_rpc::new_client(accept_impl);
        let provides = vec![(
            "accept_cap.v1".to_string(),
            accept_client.into_client_hook(),
        )];

        let (requires, _handle) = connect_to_platform(provides)
            .await
            .map_err(|e| anyhow::anyhow!("bootstrap: {e}"))?;
        let llm: llm_chat_v1::Client = requires
            .get("llm")
            .ok_or_else(|| anyhow::anyhow!("basic-chat: bootstrap missing 'llm' requires"))?;
        let ctx = AppCtx {
            users: Rc::new(RefCell::new(HashMap::new())),
            llm: Rc::new(RefCell::new(Some(llm))),
            tagged: Rc::new(RefCell::new(HashMap::new())),
            stash,
        };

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
