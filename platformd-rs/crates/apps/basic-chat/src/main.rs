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
use capnp::capability::FromClientHook;
use darude_runtime::{connect_to_platform, llm_chat_v1};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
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

fn json_resp<T: Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
    let body = serde_json::to_vec(body).unwrap_or_default();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

fn err_resp(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    json_resp(status, &serde_json::json!({ "error": msg }))
}

const INDEX_HTML: &str = include_str!("../../../../../apps/basic-chat/public/index.html");

async fn handle(
    ctx: AppCtx,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if (method == Method::GET) && (path == "/" || path == "/index.html") {
        return Ok(Response::builder()
            .status(200)
            .header("content-type", "text/html; charset=utf-8")
            .body(Full::new(Bytes::from(INDEX_HTML)))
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
                let mut req = llm.chat_request();
                {
                    let mut req_b = req.get().init_req();
                    let mut msgs_b = req_b.reborrow().init_messages(msgs_snapshot.len() as u32);
                    for (i, m) in msgs_snapshot.iter().enumerate() {
                        let mut entry = msgs_b.reborrow().get(i as u32);
                        entry.set_role(match m.role.as_str() {
                            "system" => llm_chat_v1::Role::System,
                            "assistant" => llm_chat_v1::Role::Assistant,
                            _ => llm_chat_v1::Role::User,
                        });
                        entry.set_content(&m.content);
                    }
                }
                let reply = match req.send().promise.await {
                    Ok(r) => r,
                    Err(e) => {
                        let msg = e.to_string();
                        let mut users = ctx.users.borrow_mut();
                        let conv = &mut users.get_mut(&u.user_id).unwrap().conversations[idx];
                        conv.messages.push(Message {
                            role: "assistant".into(),
                            content: format!("[error] {msg}"),
                        });
                        return Ok(err_resp(StatusCode::BAD_GATEWAY, &msg));
                    }
                };
                let r = reply.get().unwrap();
                let inner = r.get_resp().unwrap();
                let text = inner.get_text().unwrap().to_str().unwrap_or("").to_string();
                let model = inner.get_model().unwrap().to_str().unwrap_or("").to_string();
                let inp = inner.get_input_tokens();
                let out = inner.get_output_tokens();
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
        let (requires, _handle) = connect_to_platform(vec![])
            .await
            .map_err(|e| anyhow::anyhow!("bootstrap: {e}"))?;
        let llm: llm_chat_v1::Client = requires
            .get("llm")
            .ok_or_else(|| anyhow::anyhow!("basic-chat: bootstrap missing 'llm' requires"))?;
        let ctx = AppCtx {
            users: Rc::new(RefCell::new(HashMap::new())),
            llm: Rc::new(RefCell::new(Some(llm))),
            tagged: Rc::new(RefCell::new(HashMap::new())),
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
