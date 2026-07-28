// Agent Chat (package id `basic-chat`) — Rust port of apps/basic-chat/src/main.ts.
//
// Authority: { secret: none, egress: false, caps: [llm.chat.v1 → whatever
// fills the `llm` slot: the agent package's router, a raw provider, or an
// interposed enforcer] }
//
// The platform reverse-proxy authenticates the user and injects:
//   X-Darude-User-Id   the stable platform user id
//   X-Darude-Username  short handle
//   X-Darude-Display-Name  display name
//   X-Darude-Permissions   comma-separated rights, e.g. "owner,edit,view"
//   X-Darude-Share-Tag     present iff via a tagged share
//
// This app does no auth of its own. It is multi-user: every
// collaborator on a grain shares one conversation space (stored under a
// single ROOM_KEY), so a thread reads as a group chat. Each user
// message records the sender's display name for attribution — in the
// UI, in the model context (the wire Message has no name field, so the
// name is prefixed into the content), and in compaction summaries. New
// collaborator messages are pushed to connected clients over SSE so the
// view live-updates without a reload. Per-user settings (personality,
// model choice) stay keyed by the stable `X-Darude-User-Id`. The
// platform owns identity; display names are only labels, not persisted
// as identity.
//
// Difference from the TS: the `withTag` server method (used by basic-
// chat to attribute calls per-user) isn't in the capnp schema port
// yet. The Rust version is currently un-tagged; tagging lands when
// LlmChatV1.with_tag is added to llm-chat-v1.capnp and the caretaker
// impl on the platform side ports the TS withTag pattern.

mod notify;
mod store;

use anyhow::Result;
use base64::prelude::*;
use capnp::capability::{FromClientHook, Promise};
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use darude_agent_core as agent_core;
use darude_runtime::introspect::{SchemaCache, Value};
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::tool_names::{interface_label, sanitize_handle, HandleAllocator};
use darude_runtime::{accept_cap, llm_chat_v1, subagent_mgr, subagent_v1, taggable};
use darude_wire::restorable_capnp::restorable;
use darude_wire::spawn_capnp::spawn;
use darude_wire::self_notify_v1_capnp::self_notify;
use darude_wire::text_writer_capnp::text_writer;
use darude_wire::user_notify_v1_capnp::user_notify_v1;
use futures::StreamExt;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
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

/// One binary attachment on a user message: an image or a PDF the
/// sender added in the composer. `data` is base64 (it rides JSON to and
/// from the browser and the store); the capnp send paths decode it into
/// a raw blob part.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Attachment {
    #[serde(rename = "mimeType")]
    mime_type: String,
    #[serde(rename = "fileName", default)]
    file_name: String,
    data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Message {
    role: String,
    content: String,
    /// Images/PDFs attached to a user message. Rendered in the UI and
    /// sent to the model as blob parts alongside the text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<Attachment>,
    /// Display name of the author for a user message (empty for
    /// assistant/system). basic-chat is multi-user: a single shared
    /// conversation can carry messages from several collaborators, so
    /// each user message records who sent it. The platform owns
    /// identity — this is the display name as seen at send time, kept
    /// only to label the message in the UI and to the model.
    #[serde(default)]
    author: String,
    /// Opaque per-instance `X-Darude-User-Id` of a user message's author,
    /// empty for assistant/system. Kept purely so the UI can show the
    /// author's avatar via `/_darude/avatar/{author_id}.webp` (the platform
    /// resolves that id and serves the image; see the README). Like
    /// `author`, this is display-only attribution — the platform owns
    /// identity. It's the per-instance id, so it's safe to persist and hand
    /// to the client.
    #[serde(rename = "authorId", default, skip_serializing_if = "String::is_empty")]
    author_id: String,
    /// For assistant messages: the model id the provider reported
    /// actually using — reply provenance (the request's model is often
    /// empty and a router picks). Empty for user/system messages and
    /// for providers that don't report one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    model: String,
    /// Millisecond timestamp stamped at creation, 0 for rows stored
    /// before this field existed. An assistant reply is constructed
    /// when its agent turn completes, so for agent turns this IS the
    /// completed-at. Display-only (the message header's time in the
    /// UI); never sent to the model.
    #[serde(rename = "createdAt", default)]
    created_at: u64,
    /// For assistant replies: how long the agent turn took, in
    /// milliseconds (context build + model loop + tools). 0 for
    /// user/system messages and legacy rows. Display-only.
    #[serde(rename = "durationMs", default)]
    duration_ms: u64,
}

impl Message {
    /// An assistant reply stamped with the provider-reported model
    /// (empty when the provider didn't say) and the turn's wall-clock
    /// duration. Constructed at turn completion, so `created_at` is
    /// the completed-at.
    fn assistant(
        content: impl Into<String>,
        model: impl Into<String>,
        turn_start: std::time::Instant,
    ) -> Self {
        let mut m = Message::text("assistant", content, "", "");
        m.model = model.into();
        m.duration_ms = turn_start.elapsed().as_millis() as u64;
        m
    }

    /// A plain text message with no attachments, stamped with now.
    fn text(role: &str, content: impl Into<String>, author: &str, author_id: &str) -> Self {
        Message {
            role: role.into(),
            content: content.into(),
            attachments: Vec::new(),
            author: author.into(),
            author_id: author_id.into(),
            model: String::new(),
            created_at: now_millis() as u64,
            duration_ms: 0,
        }
    }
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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// Binary payloads a tool result carried (base64, like message
    /// attachments) — what the model saw, rendered in the tool badge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    blobs: Vec<Attachment>,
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

/// The grain-wide shared conversation space. basic-chat is multi-user:
/// every collaborator on a grain reads and writes the *same*
/// conversations (keyed under [`ROOM_KEY`] in the store), so this state
/// is shared rather than per-user. Per-user settings live in
/// [`UserPrefs`].
#[derive(Default)]
struct RoomState {
    conversations: Vec<Conversation>,
    next_id: u32,
}

impl RoomState {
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

/// Per-user settings, keyed by the stable `X-Darude-User-Id`. Unlike
/// conversations (shared grain-wide), these stay private to each user.
#[derive(Default)]
struct UserPrefs {
    /// User-configurable personality prompt, sent as a leading system
    /// message on every turn. Empty = none.
    personality: String,
    /// The user's selected model id (empty = upstream default).
    selected_model: String,
    /// Recently-used model ids, most recent first.
    recent_models: Vec<String>,
}

/// Store key for the shared conversation space. All conversations,
/// messages, summaries, and steps are stored under this single key so
/// every collaborator on the grain sees the same thread. (Personality
/// and model prefs are still keyed by the real per-user id.)
const ROOM_KEY: &str = "__room__";

/// One live SSE subscriber to a conversation's message stream. Used to
/// push collaborator messages to every connected client so the view
/// live-updates without a reload.
struct Subscriber {
    /// Whether the tab is foregrounded (Page Visibility, reported at
    /// subscribe time and on visibilitychange). A hidden tab keeps its
    /// stream but does not count as "someone saw the reply".
    visible: bool,
    /// The conversation the client is watching.
    conv_id: String,
    /// The originating browser tab's id. Broadcasts carry the sender's
    /// client id; we skip delivering a message back to the tab that
    /// produced it (it already rendered it optimistically / via its own
    /// send response), which also keeps multi-tab dedup correct.
    client_id: String,
    tx: tokio::sync::mpsc::UnboundedSender<Bytes>,
}

#[derive(Clone)]
struct AppCtx {
    /// The shared conversation space (grain-wide; see [`RoomState`]).
    room: Rc<RefCell<RoomState>>,
    /// Per-user settings (personality, model prefs), keyed by user id.
    prefs: Rc<RefCell<HashMap<String, UserPrefs>>>,
    /// Live message-stream subscribers, for collaborator live updates.
    subscribers: Rc<RefCell<Vec<Subscriber>>>,
    llm: Rc<RefCell<Option<llm_chat_v1::Client>>>,
    /// The spawn.v1 cap from the `spawner` require, when the manifest
    /// declares one. Held for the subagent manager tool — the model
    /// never touches it directly.
    spawner: Rc<RefCell<Option<spawn::Client>>>,
    /// The platform's user-notify.v1 (the `notify` require) — the
    /// attention channel to the grain owner's devices. Mirrored into
    /// the stash so the model gets it as a tool; held here for the
    /// app-level unattended-turn pings and viewed-acknowledgements.
    notify_cap: Rc<RefCell<Option<user_notify_v1::Client>>>,
    /// Latched when an unattended-turn ping went out; the next viewer
    /// attach clears it and retracts the card on every device.
    notified: Rc<Cell<bool>>,
    /// This grain's depth in a subagent tree: 0 for a launched chat,
    /// parent depth + 1 for a spawned one (read from init.dat). Gates
    /// the manager tool so recursion bottoms out.
    depth: u32,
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
    /// Pre-expansion: a capability handle the model expanded (or whose
    /// tools it called) within this window stays expanded on later
    /// turns — sent as AgentRequest.expandHandles so the model skips
    /// the per-turn expand round trip while it's actively using a cap.
    expand_ttl_ms: u64,
    /// Cached model catalog from the upstream's listModels (grain-wide;
    /// the catalog is the same for every user). `None` until a non-empty
    /// catalog is fetched — an empty result isn't cached, so the UI
    /// keeps retrying until the upstream provider has a key.
    models: Rc<RefCell<Option<Vec<Model>>>>,
}

impl AppCtx {
    /// Ensure the shared conversation space is in the in-memory cache,
    /// loading from the store on first access, and that there's at
    /// least one conversation (minting + persisting one if not). Shared
    /// across every collaborator on the grain.
    fn ensure_room_loaded(&self) {
        // Load once: an empty room with next_id 0 means "not yet
        // loaded" (load_user returns next_id >= 1 for a real user).
        if self.room.borrow().next_id == 0 {
            let (conversations, next_id) = self.store.load_user(ROOM_KEY).unwrap_or_else(|e| {
                tracing::warn!("chat store: load_user(room) failed: {e}");
                (Vec::new(), 1)
            });
            let mut room = self.room.borrow_mut();
            room.conversations = conversations;
            room.next_id = next_id;
        }
        // Mint an initial conversation if there are none. Done outside
        // the borrow so the store write doesn't nest.
        let created = {
            let mut room = self.room.borrow_mut();
            if room.conversations.is_empty() {
                let c = room.fresh("new chat");
                room.conversations.push(c.clone());
                Some(c)
            } else {
                None
            }
        };
        if let Some(c) = created {
            if let Err(e) = self.store.insert_conversation(ROOM_KEY, &c) {
                tracing::warn!("chat store: insert initial conversation failed: {e}");
            }
        }
    }

    /// Ensure a user's private settings are loaded into the cache.
    fn ensure_prefs_loaded(&self, user_id: &str) {
        if self.prefs.borrow().contains_key(user_id) {
            return;
        }
        let personality = self.store.get_personality(user_id).unwrap_or_default();
        let (selected_model, recent_models) =
            self.store.get_model_prefs(user_id).unwrap_or_default();
        self.prefs.borrow_mut().insert(
            user_id.to_string(),
            UserPrefs { personality, selected_model, recent_models },
        );
    }

    /// Fan a server-sent event out to every client watching `conv_id`,
    /// except the originating tab (`origin_client`). Dead subscribers
    /// (closed receivers) for this conversation are pruned in passing.
    fn broadcast(&self, conv_id: &str, origin_client: &str, event: &str, data: &str) {
        let frame = sse_event(event, data);
        self.subscribers.borrow_mut().retain(|s| {
            if s.conv_id != conv_id {
                return true;
            }
            if s.client_id == origin_client {
                return true; // don't echo a message back to its sender
            }
            s.tx.send(frame.clone()).is_ok()
        });
    }

    /// Broadcast one message to a conversation's live watchers. `idx`
    /// is the message's index in the conversation — clients use it to
    /// dedup (a tab that already rendered message N skips a second
    /// delivery of it), which is what lets assistant replies go to
    /// EVERY tab including the sender's: if the sender's send-stream
    /// died (backgrounded tab), this broadcast is how it still learns
    /// the turn finished.
    fn broadcast_message(&self, conv_id: &str, origin_client: &str, m: &Message, idx: usize) {
        let data = serde_json::json!({
            "role": m.role, "author": m.author, "authorId": m.author_id, "content": m.content,
            "model": m.model, "idx": idx, "createdAt": m.created_at,
            "durationMs": m.duration_ms,
        });
        self.broadcast(conv_id, origin_client, "message", &data.to_string());
    }

    /// Open a long-lived SSE stream for a conversation: register a
    /// Ping the grain owner's devices about a completed agent turn
    /// they likely didn't see: always for trigger-fired turns
    /// (`forced` — the owner was absent by definition), otherwise only
    /// when no live client is attached at completion (they sent, then
    /// closed the tab). Fire-and-forget: a failed or rate-limited ping
    /// never fails the turn. Uses the grain's default tag (empty), so
    /// repeated unattended replies coalesce to one card per grain, and
    /// arms the latch the viewer-attach acknowledgement keys on.
    fn notify_unattended(&self, forced: bool, reply: &str) {
        if !forced {
            // Prune dead connections BEFORE deciding "attended": a
            // closed tab's subscriber row lingers until a send to it
            // fails, so probe with an SSE comment frame (invisible to
            // EventSource clients) and drop whoever it bounces off.
            let mut subs = self.subscribers.borrow_mut();
            subs.retain(|s| s.tx.send(Bytes::from(": ping\n\n")).is_ok());
            // Attended means a FOREGROUND tab is watching — a backgrounded
            // tab keeps its stream but nobody is looking at it.
            if subs.iter().any(|s| s.visible) {
                return;
            }
        }
        let Some(cap) = self.notify_cap.borrow().clone() else { return };
        let title = if forced { "Agent update" } else { "Agent finished" };
        let body: String = reply.chars().take(200).collect();
        self.notified.set(true);
        tokio::task::spawn_local(async move {
            let mut req = cap.notify_request();
            req.get().set_title(title);
            req.get().set_body(&body);
            if let Err(e) = req.send().promise.await {
                tracing::debug!("notify_unattended ping failed: {e}");
            }
        });
    }

    /// Viewer-attach acknowledgement: if an unattended-turn ping went
    /// out since the last view, retract the card on EVERY device (the
    /// platform pushes a dismiss; each service worker closes by tag).
    /// The latch bounds dismiss traffic to at most one per ping, so
    /// SSE reconnect churn can't drain the notify rate budget.
    fn dismiss_notified(&self) {
        if !self.notified.replace(false) {
            return;
        }
        let Some(cap) = self.notify_cap.borrow().clone() else { return };
        tokio::task::spawn_local(async move {
            if let Err(e) = cap.dismiss_request().send().promise.await {
                tracing::debug!("notify dismiss failed: {e}");
            }
        });
    }

    /// Page Visibility report from a tab: mark that client's
    /// subscriber rows, and treat a hidden->visible flip as a viewing
    /// (the user brought the chat back to the foreground) — the moment
    /// the cross-device acknowledgement should fire.
    fn set_visibility(&self, client_id: &str, visible: bool) {
        let mut became_visible = false;
        for sub in self.subscribers.borrow_mut().iter_mut() {
            if sub.client_id == client_id {
                became_visible |= visible && !sub.visible;
                sub.visible = visible;
            }
        }
        if became_visible {
            self.dismiss_notified();
        }
    }

    /// subscriber and return a streaming response whose body drains the
    /// subscriber's channel. Each collaborator message broadcast to
    /// `conv_id` arrives as a `message` event. The subscriber is pruned
    /// when the client disconnects (the next broadcast finds a closed
    /// channel).
    fn subscribe_events(&self, conv_id: &str, client_id: &str, visible: bool) -> Response<ChatBody> {
        // A FOREGROUND viewer just attached: acknowledge any
        // outstanding unattended-turn notification across all devices.
        // A background tab's auto-reconnect is not a viewing — its ack
        // waits for the visibility flip (set_visibility).
        if visible {
            self.dismiss_notified();
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
        // A leading comment opens the stream so the browser's
        // EventSource fires `onopen` promptly.
        let _ = tx.send(Bytes::from_static(b": connected\n\n"));
        self.subscribers.borrow_mut().push(Subscriber {
            visible,
            conv_id: conv_id.to_string(),
            client_id: client_id.to_string(),
            tx,
        });
        let rx_stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx)
            .map(|b| Ok::<_, std::convert::Infallible>(Frame::data(b)));
        let body: ChatBody = BodyExt::boxed(StreamBody::new(rx_stream));
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache")
            .header("x-accel-buffering", "no")
            .body(body)
            .unwrap()
    }

    /// Append a message to a shared conversation in both the in-memory
    /// cache and the store. Returns the message's index in the
    /// conversation. Assumes the room is loaded.
    fn push_message(&self, idx: usize, m: Message) -> usize {
        let (conv_id, mi) = {
            let mut room = self.room.borrow_mut();
            let conv = &mut room.conversations[idx];
            conv.messages.push(m.clone());
            (conv.id.clone(), conv.messages.len() - 1)
        };
        if let Err(e) = self.store.append_message(ROOM_KEY, &conv_id, mi, &m) {
            tracing::warn!("chat store: append_message failed: {e}");
        }
        mi
    }

    /// Persist an agent turn's step trace, attached to the assistant
    /// message at `message_idx`. Best-effort: a store error is logged,
    /// not surfaced (the reply still went out).
    fn record_steps(&self, idx: usize, message_idx: usize, steps: &[Step]) {
        if steps.is_empty() {
            return;
        }
        let conv_id = self.room.borrow().conversations[idx].id.clone();
        if let Err(e) = self.store.insert_steps(ROOM_KEY, &conv_id, message_idx, steps) {
            tracing::warn!("chat store: insert_steps failed: {e}");
        }
    }

    /// Persist an agent turn's prompt snapshot (see `context_snapshot`),
    /// attached to the assistant message at `message_idx`. Best-effort,
    /// like `record_steps`.
    fn record_context(&self, idx: usize, message_idx: usize, data: &str) {
        let conv_id = self.room.borrow().conversations[idx].id.clone();
        if let Err(e) = self.store.insert_context(ROOM_KEY, &conv_id, message_idx, data) {
            tracing::warn!("chat store: insert_context failed: {e}");
        }
    }

    /// Handles to ask the provider to pre-expand this turn: everything
    /// the model expanded or used within the TTL window.
    fn recent_expansions(&self, conv_id: &str) -> Vec<String> {
        self.store
            .recent_expansions(ROOM_KEY, conv_id, self.expand_ttl_ms)
            .unwrap_or_default()
    }

    /// After a turn: refresh the expansion window from its step trace.
    /// A handle counts as used when the model called `expand` on it or
    /// called any tool under its prefix (`<handle>_<method>`), so a
    /// capability in active use stays expanded past the original TTL.
    fn note_expansions(&self, conv_id: &str, steps: &[Step], known_handles: &[String]) {
        let mut used: Vec<String> = Vec::new();
        for s in steps.iter().filter(|s| s.kind == "toolResult") {
            if s.tool_name == "expand" {
                if let Some(h) = serde_json::from_str::<serde_json::Value>(&s.tool_args)
                    .ok()
                    .and_then(|v| v.get("handle").and_then(|x| x.as_str()).map(String::from))
                {
                    used.push(h);
                }
            } else if let Some(h) = known_handles
                .iter()
                .find(|h| s.tool_name.starts_with(&format!("{h}_")))
            {
                used.push(h.clone());
            }
        }
        used.sort();
        used.dedup();
        if used.is_empty() {
            return;
        }
        if let Err(e) = self.store.touch_expansions(ROOM_KEY, conv_id, &used) {
            tracing::warn!("chat store: touch_expansions failed: {e}");
        }
    }

    /// Build the per-turn `self_notify` mint tool, bound to the conversation
    /// + user a fired reminder should replay into. Vended as an OpaqueCap tool
    /// alongside the user's stashed caps (see the send handler).
    fn self_notify_tool(&self, conv_id: &str, u: &HeaderUser) -> StashedCap {
        let fire: Rc<dyn notify::SelfFire> = Rc::new(ChatFire { app: self.clone() });
        let sn = notify::SelfNotifyImpl {
            store: self.store.clone(),
            fire,
            conversation_id: conv_id.to_string(),
            user_id: u.user_id.clone(),
            user_name: u.display_name.clone(),
        };
        let client: self_notify::Client = capnp_rpc::new_client(sn);
        let (iface_id, schema) = darude_wire::compiled_schema_for_interface("self_notify.v1")
            .expect("self_notify.v1 schema is compiled into darude_wire");
        StashedCap {
            cap: client.into_client_hook(),
            iface_id,
            label: "self_notify".into(),
            schema: schema.to_vec(),
        }
    }

    /// Build the per-turn subagent manager tool, or None when this
    /// grain can't spawn (no `spawner` require bound) or sits at the
    /// recursion depth limit. Vended alongside the stashed caps the
    /// same way as self_notify — an in-process cap the provider's
    /// loop introspects and dispatches like any other tool.
    fn subagent_mgr_tool(&self) -> Option<StashedCap> {
        if self.spawner.borrow().is_none() {
            return None;
        }
        let max_depth = env_usize("DARUDE_SUBAGENT_MAX_DEPTH", 3) as u32;
        if self.depth >= max_depth {
            return None;
        }
        let mgr = SubagentMgrImpl { app: self.clone() };
        let client: subagent_mgr::Client = capnp_rpc::new_client(mgr);
        let (iface_id, schema) = darude_wire::compiled_schema_for_interface("subagent_mgr.v1")
            .expect("subagent_mgr.v1 schema is compiled into darude_wire");
        Some(StashedCap {
            cap: client.into_client_hook(),
            iface_id,
            label: "subagent".into(),
            schema: schema.to_vec(),
        })
    }

    /// One subagent task, run in THIS grain: a task turn, one agent
    /// turn over the grain's own llm require + tool stash, transcript
    /// persisted like any chat. Shared by the capnp `subagent.v1.run`
    /// server (the child side of a spawn) — a human can open this
    /// grain's UI afterwards and read exactly what the subagent did.
    ///
    /// `continue_conv` empty = a fresh conversation (one run() = one
    /// thread in the UI); a prior run's returned id = append the task
    /// to that thread, so a re-driven child keeps its context. An
    /// unknown id is an error, never a silent fresh start.
    /// `attachments` land on the task turn like composer attachments.
    /// Returns (final text, step count, conversation id).
    async fn run_subagent_task(
        &self,
        task: &str,
        model: &str,
        continue_conv: &str,
        attachments: Vec<Attachment>,
    ) -> Result<(String, u32, String), String> {
        let conv_id = self.begin_subagent_task(task, continue_conv, attachments)?;
        let (text, steps) = self.finish_subagent_task(&conv_id, model).await?;
        Ok((text, steps, conv_id))
    }

    /// The synchronous half of a subagent run: resolve (or create) the
    /// conversation and commit the task turn. Split out so `start()` can
    /// do this BEFORE returning — the returned conversationId is
    /// immediately valid — and then detach the agent turn.
    fn begin_subagent_task(
        &self,
        task: &str,
        continue_conv: &str,
        mut attachments: Vec<Attachment>,
    ) -> Result<String, String> {
        self.ensure_room_loaded();
        if self.llm.borrow().is_none() {
            return Err("llm not bound (spawned without an llm grant?)".to_string());
        }
        validate_attachments(&mut attachments)?;
        let conv_id = if continue_conv.is_empty() {
            let (conv_id, conv) = {
                let mut room = self.room.borrow_mut();
                let title: String = task.chars().take(40).collect();
                let c = room.fresh(&title);
                room.conversations.insert(0, c.clone());
                (c.id.clone(), c)
            };
            if let Err(e) = self.store.insert_conversation(ROOM_KEY, &conv) {
                tracing::warn!("chat store: insert subagent conversation failed: {e}");
            }
            conv_id
        } else {
            let room = self.room.borrow();
            room.conversations
                .iter()
                .find(|c| c.id == continue_conv)
                .map(|c| c.id.clone())
                .ok_or_else(|| format!("no conversation {continue_conv:?} in this grain"))?
        };
        let idx = self
            .room
            .borrow()
            .conversations
            .iter()
            .position(|c| c.id == conv_id)
            .ok_or_else(|| "subagent conversation vanished".to_string())?;
        let mut task_msg = Message::text("user", task, "", "");
        task_msg.attachments = attachments;
        let mi = self.push_message(idx, task_msg.clone());
        self.broadcast_message(&conv_id, "", &task_msg, mi);
        Ok(conv_id)
    }

    /// The agent-turn half of a subagent run: build context over the
    /// committed task turn, run one agent turn, persist + broadcast the
    /// reply (or the error). Returns (final text, step count).
    async fn finish_subagent_task(
        &self,
        conv_id: &str,
        model: &str,
    ) -> Result<(String, u32), String> {
        let turn_start = std::time::Instant::now();
        let llm = self
            .llm
            .borrow()
            .clone()
            .ok_or_else(|| "llm not bound (spawned without an llm grant?)".to_string())?;
        // Indices are re-resolved by id around every await —
        // concurrent run()s (or a collaborator's /new) shift
        // positions under us.
        let idx_of = |id: &str| -> Result<usize, String> {
            self.room
                .borrow()
                .conversations
                .iter()
                .position(|c| c.id == id)
                .ok_or_else(|| "subagent conversation vanished".to_string())
        };
        let context_msgs = self.build_context(&llm, idx_of(conv_id)?).await;
        // The child may recurse if the platform granted it a spawner
        // of its own (depth-gated in subagent_mgr_tool).
        let extra: Vec<StashedCap> = self.subagent_mgr_tool().into_iter().collect();
        let expand = self.recent_expansions(conv_id);
        let known = cap_handles(&self.stash, &extra);
        let snapshot = context_snapshot(&self.stash, &extra, &context_msgs, model, &expand);
        match send_agent(&llm, &self.stash, &extra, &context_msgs, model, &expand).await {
            Ok((text, reported_model, _inp, _out, steps)) => {
                let idx = idx_of(conv_id)?;
                let reply = Message::assistant(text.as_str(), reported_model, turn_start);
                let mi = self.push_message(idx, reply.clone());
                self.record_steps(idx, mi, &steps);
                self.record_context(idx, mi, &snapshot);
                self.note_expansions(conv_id, &steps, &known);
                self.broadcast_message(conv_id, "", &reply, mi);
                Ok((text, steps.len() as u32))
            }
            Err(e) => {
                self.push_message(
                    idx_of(conv_id)?,
                    Message::text("assistant", format!("[error] {e}"), "", ""),
                );
                Err(e)
            }
        }
    }

    /// Re-enter the chat when a durable callback fires: inject the reminder's
    /// memo + the firer's payload as a turn (shown live), then run an agent
    /// turn and post the reply. Best-effort — a missing reminder/LLM just
    /// leaves the notification in the thread. This is `notify::SelfFire`,
    /// reached via the re-vended/ restored SelfTrigger.
    async fn run_fired_turn(&self, memo_id: &str, payloads: &[Value]) {
        self.ensure_room_loaded();
        let Some(rem) = self.store.get_reminder(memo_id).ok().flatten() else {
            tracing::warn!(memo_id, "fired trigger: no reminder row");
            return;
        };
        self.ensure_prefs_loaded(&rem.user_id);
        if self.room.borrow().conversations.is_empty() {
            return;
        }
        let idx = self
            .room
            .borrow()
            .conversations
            .iter()
            .position(|c| c.id == rem.conversation_id)
            .unwrap_or(0);
        let prompt = format!("[notification] {}\n{}", rem.memo, describe_payloads(payloads));
        let umi = self.push_message(
            idx,
            Message::text("user", prompt.as_str(), &rem.user_name, &rem.user_id),
        );
        let conv_id = self.room.borrow().conversations[idx].id.clone();
        self.broadcast_message(
            &conv_id,
            "",
            &Message::text("user", prompt, &rem.user_name, &rem.user_id),
            umi,
        );
        let Some(llm) = self.llm.borrow().clone() else {
            tracing::warn!("fired trigger: llm not bound; left the notification in the thread");
            return;
        };
        let turn_start = std::time::Instant::now();
        let mut context_msgs = self.build_context(&llm, idx).await;
        self.prepend_personality(&rem.user_id, &mut context_msgs);
        let model = self.selected_model(&rem.user_id);
        let expand = self.recent_expansions(&conv_id);
        let known = cap_handles(&self.stash, &[]);
        let snapshot = context_snapshot(&self.stash, &[], &context_msgs, &model, &expand);
        match send_agent(&llm, &self.stash, &[], &context_msgs, &model, &expand).await {
            Ok((text, reported_model, _inp, _out, steps)) => {
                let reply = Message::assistant(text.as_str(), reported_model, turn_start);
                let mi = self.push_message(idx, reply.clone());
                self.record_steps(idx, mi, &steps);
                self.record_context(idx, mi, &snapshot);
                self.note_expansions(&conv_id, &steps, &known);
                // A trigger-fired turn is unattended by definition —
                // this is exactly the "agent replied while you were
                // away" moment the phone should hear about.
                self.notify_unattended(true, text.as_str());
                self.broadcast_message(&conv_id, "", &reply, mi);
            }
            Err(e) => tracing::warn!(memo_id, "fired turn agent() failed: {e}"),
        }
    }

    /// The user's personality prompt (empty if unset).
    fn personality(&self, user_id: &str) -> String {
        self.prefs
            .borrow()
            .get(user_id)
            .map(|s| s.personality.clone())
            .unwrap_or_default()
    }

    /// Persist a new personality prompt and update the in-memory cache.
    fn set_personality(&self, user_id: &str, personality: &str) {
        if let Some(state) = self.prefs.borrow_mut().get_mut(user_id) {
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
            msgs.insert(0, Message::text("system", p, "", ""));
        }
    }

    /// The user's selected model id (empty = upstream default).
    fn selected_model(&self, user_id: &str) -> String {
        self.prefs.borrow().get(user_id).map(|s| s.selected_model.clone()).unwrap_or_default()
    }

    /// Set the user's selected model, persisting alongside its recents.
    fn set_selected_model(&self, user_id: &str, model: &str) {
        let recents = {
            let mut prefs = self.prefs.borrow_mut();
            let Some(s) = prefs.get_mut(user_id) else { return };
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
            let mut prefs = self.prefs.borrow_mut();
            let Some(s) = prefs.get_mut(user_id) else { return };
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
    async fn build_context(&self, llm: &llm_chat_v1::Client, idx: usize) -> Vec<Message> {
        // Snapshot the conversation, dropping the borrow before any await.
        let (mut covered, mut summary_text, messages, conv_id) = {
            let room = self.room.borrow();
            let conv = &room.conversations[idx];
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
                + messages[covered..].iter().map(est_msg_tokens).sum::<usize>();
            if tail_tokens > self.compact_tokens {
                let chunk = &messages[covered..fold_end];
                match summarize(llm, &summary_text, chunk).await {
                    Ok(new_summary) if !new_summary.trim().is_empty() => {
                        covered = fold_end;
                        summary_text = new_summary;
                        if let Err(e) =
                            self.store.insert_summary(ROOM_KEY, &conv_id, covered, &summary_text)
                        {
                            tracing::warn!("chat store: insert_summary failed: {e}");
                        }
                        if let Some(conv) = self.room.borrow_mut().conversations.get_mut(idx) {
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

        let tail = &messages[covered.min(messages.len())..];

        let mut out = Vec::new();
        // Tell the model how to read the shared, multi-user transcript:
        // user turns are prefixed with the sender's display name (the
        // wire Message carries no name field), so it can attribute and
        // address people correctly.
        if tail.iter().any(|m| m.role == "user" && !m.author.trim().is_empty()) {
            out.push(sys_msg(
                "You are the assistant in a shared, multi-user chat. Each user \
                 message is prefixed with the sender's display name as \"Name: \
                 message\". Use the names to tell participants apart and address \
                 them directly when it helps. Your replies are visible to everyone.",
            ));
        }
        if !summary_text.is_empty() {
            out.push(sys_msg(&format!("Summary of earlier conversation:\n{summary_text}")));
        }
        // Bake the author prefix into the content the model sees; the
        // stored transcript (and the `author` field) stay untouched.
        out.extend(tail.iter().map(|m| Message {
            role: m.role.clone(),
            content: wire_content(m),
            attachments: m.attachments.clone(),
            author: m.author.clone(),
            author_id: m.author_id.clone(),
            model: m.model.clone(),
            created_at: m.created_at,
            duration_ms: m.duration_ms,
        }));
        out
    }

    /// Replace a conversation's "new chat" placeholder title with the
    /// first user message (truncated), in both cache and store. No-op
    /// if the title was already set.
    fn maybe_title(&self, idx: usize, first_user_msg: &str) {
        let set = {
            let mut room = self.room.borrow_mut();
            let conv = &mut room.conversations[idx];
            if conv.title == "new chat" {
                conv.title = if first_user_msg.trim().is_empty() {
                    "(attachment)".to_string()
                } else {
                    first_user_msg.chars().take(40).collect()
                };
                Some((conv.id.clone(), conv.title.clone()))
            } else {
                None
            }
        };
        if let Some((conv_id, title)) = set {
            if let Err(e) = self.store.update_title(ROOM_KEY, &conv_id, &title) {
                tracing::warn!("chat store: update_title failed: {e}");
            }
        }
    }
}

/// Lower the stashed caps to the flat tool list the agent provider
/// will mint from them, for the UI's "available tools" panel. This
/// mirrors agent-core's `register_cap` exactly — same handle
/// allocation (`HandleAllocator::assign` in stash order), same
/// per-method lowering (`lower_method`, which skips methods the
/// JSON-Schema lowering can't express) — so the panel shows precisely
/// the tool names the model will see on the next turn.
fn stash_tools_json(stash: &Rc<RefCell<Vec<StashedCap>>>) -> serde_json::Value {
    tools_json_from(stash.borrow().iter())
}

/// The same lowering over an arbitrary cap sequence — used by
/// `stash_tools_json` (the live panel: stash only) and by the per-turn
/// prompt snapshot (stash + that turn's extra tools, in the same order
/// `send_agent` offers them, so handle allocation matches).
fn tools_json_from<'a>(caps_in: impl Iterator<Item = &'a StashedCap>) -> serde_json::Value {
    let cache = SchemaCache::new();
    let mut handles = HandleAllocator::new();
    let mut caps = Vec::new();
    for sc in caps_in {
        if let Err(e) = cache.load(&sc.schema) {
            tracing::warn!("tools panel: load schema for {} failed: {e}", sc.label);
            continue;
        }
        let prefix =
            handles.assign((!sc.label.is_empty()).then_some(sc.label.as_str()), &cache, sc.iface_id);
        let mut tools = Vec::new();
        if let Ok(info) = cache.interface(sc.iface_id) {
            for m in &info.methods {
                let (Some(param), Some(result)) = (
                    cache.struct_schema(m.param_type_id),
                    cache.struct_schema(m.result_type_id),
                ) else {
                    continue;
                };
                if let Ok(Some(def)) = darude_agent_core::lower_method(&prefix, &m.name, param, result)
                {
                    tools.push(serde_json::json!({
                        "name": def.name,
                        "description": def.description,
                    }));
                }
            }
        }
        caps.push(serde_json::json!({
            "label": sc.label,
            "interface": interface_label(&cache, sc.iface_id),
            "handle": prefix,
            "tools": tools,
        }));
    }
    serde_json::json!({ "caps": caps })
}

/// Serialize the prompt for one agent turn — what the diagnostics UI
/// shows as "the entire prompt sent to the agent". `messages` is the
/// exact context this grain sends over the wire (personality, the
/// multi-user briefing, the live compaction summary, the verbatim
/// tail, author prefixes baked in). `base_prompt` is reconstructed:
/// the provider's agent loop prepends its own operating manual
/// (agent-core's base system prompt) plus a cap-ref briefing derived
/// from the offered tools; we record our copy of that manual and the
/// lowered tool set so the UI can show the full picture.
/// The tool handles (in provider allocation order) for the stash plus
/// a turn's extra tools — what `note_expansions` matches tool-call
/// names against, and the namespace `expandHandles` speaks.
fn cap_handles(stash: &Rc<RefCell<Vec<StashedCap>>>, extra: &[StashedCap]) -> Vec<String> {
    let v = {
        let s = stash.borrow();
        tools_json_from(s.iter().chain(extra.iter()))
    };
    v["caps"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|c| c["handle"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn context_snapshot(
    stash: &Rc<RefCell<Vec<StashedCap>>>,
    extra: &[StashedCap],
    messages: &[Message],
    model: &str,
    expand_handles: &[String],
) -> String {
    let msgs: Vec<serde_json::Value> = messages
        .iter()
        .map(|m| {
            let atts: Vec<serde_json::Value> = m
                .attachments
                .iter()
                .map(|a| serde_json::json!({ "fileName": a.file_name, "mimeType": a.mime_type }))
                .collect();
            serde_json::json!({ "role": m.role, "content": m.content, "attachments": atts })
        })
        .collect();
    let tools = {
        let s = stash.borrow();
        tools_json_from(s.iter().chain(extra.iter()))
    };
    serde_json::json!({
        "model": model,
        "basePrompt": agent_core::base_system_prompt(),
        "messages": msgs,
        "tools": tools["caps"],
        "expanded": expand_handles,
    })
    .to_string()
}

/// Fan an SSE event out to every live subscriber, regardless of which
/// conversation it watches or which tab it is. Used for grain-wide
/// state (the available-tools set), which isn't scoped to a
/// conversation and has no originating tab to skip.
fn broadcast_all(subscribers: &Rc<RefCell<Vec<Subscriber>>>, event: &str, data: &str) {
    let frame = sse_event(event, data);
    subscribers.borrow_mut().retain(|s| s.tx.send(frame.clone()).is_ok());
}

/// AcceptCap server. Each accept() call pushes one StashedCap onto
/// the shared stash. The chat's send-message handler reads the
/// stash on every turn and forwards it as the agent() tools list.
struct AcceptCapImpl {
    stash: Rc<RefCell<Vec<StashedCap>>>,
    /// Live SSE subscribers — every stash change is pushed to all
    /// connected clients as a `tools` event so the UI's tools panel
    /// live-updates.
    subscribers: Rc<RefCell<Vec<Subscriber>>>,
}

impl accept_cap::Server for AcceptCapImpl {
    fn accept(
        &mut self,
        params: accept_cap::AcceptParams,
        _: accept_cap::AcceptResults,
    ) -> Promise<(), capnp::Error> {
        let oc = pry!(pry!(params.get()).get_cap());
        let iface_id = oc.get_interface_id();
        // Refuse llm.chat.v1: this grain consumes its model backend
        // through the `llm` require, and stashing a provider as a tool
        // would hand the model the provider's own chat/agent surface —
        // confusing at best, recursion-capable at worst. The error
        // surfaces in the powerbox so the user is redirected, not
        // silently mis-wired.
        if let Some((llm_id, _)) = darude_wire::compiled_schema_for_interface("llm.chat.v1") {
            if iface_id == llm_id {
                return Promise::err(capnp::Error::failed(
                    "this app takes its model backend via its `llm` require, not as a \
                     tool; offer the provider into an llm router's `providers` slot \
                     instead"
                        .into(),
                ));
            }
        }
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
        {
            let mut stash = self.stash.borrow_mut();
            let dup = stash
                .iter()
                .position(|s| s.iface_id == iface_id && s.label == label);
            let entry = StashedCap { cap: cap_hook, iface_id, label, schema };
            match dup {
                Some(i) => stash[i] = entry,
                None => stash.push(entry),
            }
        }
        // Push the new tool set to every connected client so the UI's
        // tools panel live-updates. (The borrow_mut above must be
        // dropped first: lowering re-borrows the stash.)
        let tools = stash_tools_json(&self.stash);
        broadcast_all(&self.subscribers, "tools", &tools.to_string());
        Promise::ok(())
    }
}

/// subagent.v1 server — the CHILD side of a spawn. The parent holds
/// the spawn-returned caretaker typed against this interface and
/// calls run() to assign work; the transcript lands in this grain's
/// ordinary conversation store (visible in its UI).
struct SubagentRunImpl {
    app: AppCtx,
}

impl subagent_v1::Server for SubagentRunImpl {
    fn run(
        &mut self,
        params: subagent_v1::RunParams,
        mut results: subagent_v1::RunResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let task = pry!(pry!(p.get_task()).to_str()).to_string();
        let model = pry!(pry!(p.get_model()).to_str()).to_string();
        let continue_conv = pry!(pry!(p.get_conversation_id()).to_str()).to_string();
        let attachments = pry!(read_blob_attachments(pry!(p.get_blobs())));
        if task.trim().is_empty() {
            return Promise::err(capnp::Error::failed("subagent run: empty task".into()));
        }
        let app = self.app.clone();
        Promise::from_future(async move {
            let mut r = results.get();
            match app.run_subagent_task(&task, &model, &continue_conv, attachments).await {
                Ok((text, steps, conv_id)) => {
                    r.set_result(&text);
                    r.set_error("");
                    r.set_steps(steps);
                    r.set_conversation_id(&conv_id);
                }
                Err(e) => {
                    r.set_result("");
                    r.set_error(&e);
                    r.set_steps(0);
                    r.set_conversation_id("");
                }
            }
            Ok(())
        })
    }

    /// start() — the detached sibling of run(). Saves the caller's
    /// `done` Trigger (making the completion durable — a trigger that
    /// can't be saved fails the call, because a detached run whose
    /// completion dies with a nap is silent loss), commits the task
    /// turn, then returns (runId, conversationId) immediately and runs
    /// the agent turn on this grain's own clock. On completion the
    /// trigger fires with `{runId, conversationId, ok, result|error}`;
    /// the platform's saved-cap delivery wakes the parent if it's
    /// hibernating.
    fn start(
        &mut self,
        params: subagent_v1::StartParams,
        mut results: subagent_v1::StartResults,
    ) -> Promise<(), capnp::Error> {
        use darude_wire::persistent_capnp::persistent;
        let p = pry!(params.get());
        let task = pry!(pry!(p.get_task()).to_str()).to_string();
        let model = pry!(pry!(p.get_model()).to_str()).to_string();
        let continue_conv = pry!(pry!(p.get_conversation_id()).to_str()).to_string();
        let attachments = pry!(read_blob_attachments(pry!(p.get_blobs())));
        let done: darude_wire::trigger_v1_capnp::trigger::Client = pry!(p.get_done());
        if task.trim().is_empty() {
            return Promise::err(capnp::Error::failed("subagent start: empty task".into()));
        }
        let app = self.app.clone();
        Promise::from_future(async move {
            // Durability first: save() flips the platform-side wrapper so
            // fires survive both grains' hibernation. Failing save fails
            // the whole call — better a loud rejection than a completion
            // ping that silently dies with the parent's session.
            let pers: persistent::Client =
                capnp::capability::FromClientHook::new(done.client.hook.add_ref());
            pers.save_request().send().promise.await.map_err(|e| {
                capnp::Error::failed(format!(
                    "subagent start: the done trigger is not durable (save failed: {e}); \
                     mint it from a durable callback (e.g. self_notify's notifyMe)"
                ))
            })?;
            let conv_id = app
                .begin_subagent_task(&task, &continue_conv, attachments)
                .map_err(|e| capnp::Error::failed(format!("subagent start: {e}")))?;
            let run_id = uuid::Uuid::new_v4().to_string();
            {
                let app = app.clone();
                let conv_id = conv_id.clone();
                let run_id = run_id.clone();
                tokio::task::spawn_local(async move {
                    let outcome = app.finish_subagent_task(&conv_id, &model).await;
                    fire_done(&done, &run_id, &conv_id, outcome).await;
                });
            }
            let mut r = results.get();
            r.set_run_id(&run_id);
            r.set_conversation_id(&conv_id);
            Ok(())
        })
    }
}

/// Fire a detached run's `done` Trigger with the
/// `{runId, conversationId, ok, result|error}` completion payload.
/// Best-effort: a delivery failure is logged, and the child's own
/// transcript remains the durable record of the run either way.
async fn fire_done(
    done: &darude_wire::trigger_v1_capnp::trigger::Client,
    run_id: &str,
    conv_id: &str,
    outcome: Result<(String, u32), String>,
) {
    let (ok, key, mut text) = match outcome {
        Ok((text, _steps)) => (true, "result", text),
        Err(e) => (false, "error", e),
    };
    // The payload is completion metadata, not the deliverable: durable
    // delivery persists it in platform rows, so keep it bounded. The
    // full answer lives in the child's conversation (`conversationId`).
    const MAX_CHARS: usize = 2000;
    if text.chars().count() > MAX_CHARS {
        text = text.chars().take(MAX_CHARS).collect::<String>() + " …[truncated]";
    }
    let payload = Value::Struct(vec![
        ("runId".into(), Value::Text(run_id.into())),
        ("conversationId".into(), Value::Text(conv_id.into())),
        ("ok".into(), Value::Bool(ok)),
        (key.into(), Value::Text(text)),
    ]);
    let mut req = done.trigger_request();
    if let Err(e) = darude_runtime::trigger::build_trigger_value(
        req.get().init_payloads(1).get(0),
        &payload,
    ) {
        tracing::warn!("subagent start: building the done payload failed: {e}");
        return;
    }
    if let Err(e) = req.send().promise.await {
        tracing::warn!("subagent start: firing the done trigger failed: {e}");
    }
}

/// Lower a wire `List(Blob)` into the store-side Attachment shape
/// (base64 data). Size/type policing happens in validate_attachments
/// on the run path, same as composer attachments.
fn read_blob_attachments(
    list: capnp::struct_list::Reader<'_, darude_runtime::blob::Owned>,
) -> capnp::Result<Vec<Attachment>> {
    let mut out = Vec::with_capacity(list.len() as usize);
    for b in list.iter() {
        out.push(Attachment {
            mime_type: b.get_mime_type()?.to_str()?.to_string(),
            file_name: b.get_file_name()?.to_str()?.to_string(),
            data: BASE64_STANDARD.encode(b.get_data()?),
        });
    }
    Ok(out)
}

/// The inverse: write Attachments into a wire `List(Blob)` builder.
/// An undecodable base64 payload fails the call — it means our own
/// store handed us garbage, not a caller error to paper over.
fn write_blob_list(
    mut list: capnp::struct_list::Builder<'_, darude_runtime::blob::Owned>,
    attachments: &[Attachment],
) -> Result<(), String> {
    for (i, a) in attachments.iter().enumerate() {
        let bytes = BASE64_STANDARD
            .decode(&a.data)
            .map_err(|e| format!("attachment {} is not valid base64: {e}", a.file_name))?;
        let mut b = list.reborrow().get(i as u32);
        b.set_mime_type(&a.mime_type);
        b.set_file_name(&a.file_name);
        b.set_data(&bytes);
    }
    Ok(())
}

/// subagent_mgr.v1 server — the PARENT side. Vended per-turn as an
/// in-process tool cap (see subagent_mgr_tool); when the model calls
/// `subagent_spawn`, the dispatch lands here: spawn a sibling chat
/// grain, delegate the selected stash caps + the llm backend to it
/// as birth authority (SpawnGrants), run the task through the
/// returned subagent.v1 caretaker, hand the child's answer back.
struct SubagentMgrImpl {
    app: AppCtx,
}

impl subagent_mgr::Server for SubagentMgrImpl {
    fn spawn(
        &mut self,
        params: subagent_mgr::SpawnParams,
        mut results: subagent_mgr::SpawnResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let task = pry!(pry!(p.get_task()).to_str()).to_string();
        let name = pry!(pry!(p.get_name()).to_str()).to_string();
        let budget_tokens = p.get_budget_tokens();
        let keep = p.get_keep();
        let attachments = pry!(read_blob_attachments(pry!(p.get_blobs())));
        let mut want_tools: Vec<String> = Vec::new();
        for t in pry!(p.get_tools()).iter() {
            want_tools.push(pry!(pry!(t).to_str()).to_string());
        }
        if task.trim().is_empty() {
            return Promise::err(capnp::Error::failed("subagent spawn: empty task".into()));
        }
        if keep && name.trim().is_empty() {
            return Promise::err(capnp::Error::failed(
                "subagent spawn: keep needs a name — it becomes the tool handle \
                 the kept child answers to"
                    .into(),
            ));
        }
        let app = self.app.clone();
        Promise::from_future(async move {
            let mut r = results.get();
            match spawn_and_run(&app, &task, &want_tools, &name, budget_tokens, keep, attachments)
                .await
            {
                Ok((text, instance_id, steps)) => {
                    r.set_result(&text);
                    r.set_instance_id(&instance_id);
                    r.set_error("");
                    r.set_steps(steps);
                }
                Err(e) => {
                    r.set_result("");
                    r.set_instance_id("");
                    r.set_error(&e);
                    r.set_steps(0);
                }
            }
            Ok(())
        })
    }
}

/// The parent-side spawn round trip. Tool selection is by handle:
/// each requested name must match a stashed cap's label (exact or
/// sanitized — the model sees sanitized handles), and an unknown
/// handle fails the call rather than silently under-provisioning
/// the child.
async fn spawn_and_run(
    app: &AppCtx,
    task: &str,
    want_tools: &[String],
    name: &str,
    budget_tokens: u64,
    keep: bool,
    attachments: Vec<Attachment>,
) -> Result<(String, String, u32), String> {
    let spawner = app
        .spawner
        .borrow()
        .clone()
        .ok_or_else(|| "no spawner bound".to_string())?;
    let llm = app.llm.borrow().clone().ok_or_else(|| "llm not bound".to_string())?;

    // Per-child budget: spawn a fresh enforcer for the child, wired
    // under OUR llm cap, and point the child's llm at it. The child
    // then runs `child chat → child enforcer(budget) → our llm`: it
    // can't exceed its budget, nor through it drain ours. Needs a
    // sibling `enforcer` grain in our package (grain-addressed spawn)
    // — the e2e budget fixture ships one; the default agent package
    // does NOT (the enforcer left its wiring — unfinished design), so
    // a budgeted spawn there fails loudly right here. Budget 0 skips
    // all of this and shares our llm cap directly. The enforcer cap is
    // held by us (spawn returns a caretaker whose subject is this
    // grain), so it's delegatable into the child at the next spawn.
    let child_llm: Box<dyn ClientHook> = if budget_tokens > 0 {
        let mut ereq = spawner.spawn_request();
        {
            let mut b = ereq.get();
            b.set_package_id("");
            b.set_interface("llm.chat.v1");
            b.set_grain_id("enforcer");
            b.set_name(&format!("{name} (budget)"));
            let init = serde_json::json!({ "budgetTokens": budget_tokens }).to_string();
            b.set_params(init.as_bytes());
            let mut grants = b.init_grants(1);
            let mut g = grants.reborrow().get(0);
            g.set_slot("llm");
            g.set_label("llm");
            g.reborrow().init_cap().set_as_capability(llm.clone().into_client_hook());
        }
        let eresp = ereq.send().promise.await.map_err(|e| format!("spawn enforcer: {e}"))?;
        let ecap: llm_chat_v1::Client = eresp
            .get()
            .map_err(|e| format!("spawn enforcer: {e}"))?
            .get_cap()
            .get_as_capability()
            .map_err(|e| format!("spawn enforcer returned no cap: {e}"))?;
        ecap.into_client_hook()
    } else {
        llm.clone().into_client_hook()
    };

    // Resolve the requested handles against the stash.
    struct Picked {
        cap: Box<dyn ClientHook>,
        label: String,
    }
    let mut picked: Vec<Picked> = Vec::new();
    {
        let stash = app.stash.borrow();
        for want in want_tools {
            let hit = stash.iter().find(|sc| {
                sc.label == *want
                    || sanitize_handle(&sc.label).is_some_and(|h| h == *want)
            });
            match hit {
                Some(sc) => picked.push(Picked { cap: sc.cap.add_ref(), label: sc.label.clone() }),
                None => {
                    let known: Vec<String> =
                        stash.iter().map(|s| s.label.clone()).collect();
                    return Err(format!(
                        "no stashed tool matches {want:?} (available: {known:?})"
                    ));
                }
            }
        }
    }

    let mut req = spawner.spawn_request();
    {
        let mut b = req.get();
        // Empty packageId = "my own package" (sibling-only allowlist).
        b.set_package_id("");
        b.set_interface("subagent.v1");
        b.set_name(name);
        // The child learns its tree depth from init.dat, which is how
        // the recursion limit holds without any platform bookkeeping.
        let init = serde_json::json!({ "depth": app.depth + 1 }).to_string();
        b.set_params(init.as_bytes());
        // keep: the platform offers the child's subagent.v1 back into
        // OUR stash (durable row + replay-on-ready), so the model gets
        // a `<name>_run` tool for follow-up tasks.
        b.set_keep(keep);
        let mut grants = b.init_grants(1 + picked.len() as u32);
        {
            // The llm backend fills the child's `llm` require, so a
            // spawned chat is wired exactly like a launched one — and
            // its model access is a severable delegation of ours (or,
            // with a budget, of the child enforcer we just spawned).
            let mut g = grants.reborrow().get(0);
            g.set_slot("llm");
            g.set_label("llm");
            // The llm slot declares [complete]; grant exactly that (the
            // enforcer ownership cap also carries `owner`, which the
            // child's llm binding has no use for).
            let mut rights = g.reborrow().init_rights(1);
            rights.set(0, "complete");
            g.reborrow().init_cap().set_as_capability(child_llm.add_ref());
        }
        for (i, pick) in picked.iter().enumerate() {
            let mut g = grants.reborrow().get(1 + i as u32);
            g.set_slot("");
            g.set_label(&pick.label);
            g.reborrow().init_cap().set_as_capability(pick.cap.add_ref());
        }
    }
    let resp = req.send().promise.await.map_err(|e| format!("spawn: {e}"))?;
    let resp = resp.get().map_err(|e| format!("spawn: {e}"))?;
    let instance_id = resp
        .get_instance_id()
        .ok()
        .and_then(|t| t.to_str().ok())
        .unwrap_or("")
        .to_string();
    let child: subagent_v1::Client = resp
        .get_cap()
        .get_as_capability()
        .map_err(|e| format!("spawn returned no cap: {e}"))?;

    let mut run = child.run_request();
    {
        let mut b = run.get();
        b.set_task(task);
        b.set_model("");
        write_blob_list(b.init_blobs(attachments.len() as u32), &attachments)?;
    }
    let out = run.send().promise.await.map_err(|e| format!("subagent run: {e}"))?;
    let out = out.get().map_err(|e| format!("subagent run: {e}"))?;
    let err = out.get_error().ok().and_then(|t| t.to_str().ok()).unwrap_or("");
    if !err.is_empty() {
        return Err(format!("subagent: {err}"));
    }
    let text = out
        .get_result()
        .ok()
        .and_then(|t| t.to_str().ok())
        .unwrap_or("")
        .to_string();
    Ok((text, instance_id, out.get_steps()))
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
        let msgs_b = req_b.reborrow().init_messages(messages.len() as u32);
        write_wire_messages(msgs_b, messages);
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
/// Returns (text, reported model, input tokens, output tokens, steps).
/// The reported model is the provider's own statement of what ran —
/// distinct from the `model` argument, the caller's request (often
/// empty = router/provider default).
async fn send_agent(
    llm: &llm_chat_v1::Client,
    stash: &Rc<RefCell<Vec<StashedCap>>>,
    extra: &[StashedCap],
    messages: &[Message],
    model: &str,
    expand_handles: &[String],
) -> Result<(String, String, u32, u32, Vec<Step>), String> {
    // Prior turns' attachments replay by reference (SeedBlob); only the
    // newest message's ride inline.
    let mut messages = messages.to_vec();
    let seeds = seed_prior_attachments(&mut messages);
    let mut req = llm.agent_request();
    {
        let mut req_b = req.get().init_req();
        req_b.set_model(model);
        // Messages.
        let msgs_b = req_b.reborrow().init_messages(messages.len() as u32);
        write_wire_messages(msgs_b, &messages);
        write_seed_blobs(req_b.reborrow().init_blobs(seeds.len() as u32), &seeds);
        // Tools: one OpaqueCap per stashed cap, plus any per-turn `extra`
        // tools (e.g. the self_notify mint tool — see the send handler).
        let s = stash.borrow();
        let mut tools_b = req_b.reborrow().init_tools((s.len() + extra.len()) as u32);
        for (i, sc) in s.iter().chain(extra.iter()).enumerate() {
            let mut oc = tools_b.reborrow().get(i as u32);
            oc.set_interface_id(sc.iface_id);
            oc.set_label(&sc.label);
            oc.set_schema(&sc.schema);
            oc.reborrow().init_cap().set_as_capability(sc.cap.add_ref());
        }
        // Handles recent turns expanded/used: pre-expanded provider-side
        // so the model doesn't re-pay an expand round trip per turn.
        let mut ex = req_b.reborrow().init_expand_handles(expand_handles.len() as u32);
        for (i, h) in expand_handles.iter().enumerate() {
            ex.set(i as u32, h.as_str());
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
    let reported_model = text_of(inner.get_model());
    let (steps, input_tokens, output_tokens) = collect_steps(inner)?;
    Ok((text, reported_model, input_tokens, output_tokens, steps))
}

/// Adapts the grain's `run_fired_turn` to the `notify::SelfFire` seam so the
/// self-notify cap machinery stays decoupled from the HTTP/LLM stack.
#[derive(Clone)]
struct ChatFire {
    app: AppCtx,
}
impl notify::SelfFire for ChatFire {
    fn fire(
        &self,
        memo_id: String,
        payloads: Vec<Value>,
    ) -> futures::future::LocalBoxFuture<'static, ()> {
        let app = self.app.clone();
        Box::pin(async move { app.run_fired_turn(&memo_id, &payloads).await })
    }
}

/// Render a batch of coalesced pokes to a short block for the re-entered turn:
/// one line per poke (deduped), or empty when they carry no metadata. A single
/// inbox drain hands the whole batch in; the agent drains specifics itself.
fn describe_payloads(vs: &[Value]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for v in vs {
        let line = describe_payload(v);
        if !line.is_empty() && !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines.join("\n")
}

/// Render a trigger payload to a short human/LLM-readable line for the
/// re-entered turn. The payload is edge-triggered metadata (e.g. a cursor),
/// not the change itself — the agent drains specifics via the sink's own read.
fn describe_payload(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Text(s) => s.clone(),
        Value::Struct(fields) => fields
            .iter()
            .map(|(k, val)| format!("{k}={}", scalar_str(val)))
            .collect::<Vec<_>>()
            .join(", "),
        other => scalar_str(other),
    }
}

/// A scalar `Value` as a compact string (non-scalars get a debug-ish form).
fn scalar_str(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::UInt(u) => u.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Text(s) => s.clone(),
        Value::Enum(s) => s.clone(),
        Value::Data(d) => format!("<{} bytes>", d.len()),
        Value::List(items) => format!("[{} items]", items.len()),
        Value::Struct(_) => "{…}".into(),
        Value::Cap(_) => "<cap>".into(),
    }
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
        let blobs = s
            .get_blobs()
            .ok()
            .map(|list| {
                agent_core::read_blob_list(list)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(part_to_attachment)
                    .collect()
            })
            .unwrap_or_default();
        steps.push(Step {
            kind,
            tool_name: text_of(s.get_tool_name()),
            tool_args: text_of(s.get_tool_args()),
            content: text_of(s.get_text()),
            input_tokens: it,
            output_tokens: ot,
            blobs,
        });
    }
    Ok((steps, input_tokens, output_tokens))
}

/// A blob Part as the base64 Attachment the UI/store side uses.
fn part_to_attachment(p: &agent_core::Part) -> Option<Attachment> {
    match p {
        agent_core::Part::Blob { mime_type, file_name, data } => Some(Attachment {
            mime_type: mime_type.clone(),
            file_name: file_name.clone(),
            data: BASE64_STANDARD.encode(data),
        }),
        agent_core::Part::Text(_) => None,
    }
}

/// Cheap token estimate (~4 chars/token) for the compaction trigger.
/// Deliberately approximate — it only decides *when* to summarize, and
/// the model's real context window has slack.
fn est_tokens(s: &str) -> usize {
    s.len() / 4 + 1
}

/// A message's estimated tokens: its text plus a flat per-attachment
/// charge (a vision block costs on the order of a thousand tokens).
fn est_msg_tokens(m: &Message) -> usize {
    est_tokens(&m.content) + m.attachments.len() * 1500
}

/// A system message (no author).
fn sys_msg(content: &str) -> Message {
    Message::text("system", content, "", "")
}

/// The content as the model should see it. In the shared, multi-user
/// thread a user turn is prefixed with its author's display name — the
/// wire `Message` has no name field, so this is how the model learns
/// who said what. Assistant/system turns and unattributed user turns
/// pass through unchanged.
fn wire_content(m: &Message) -> String {
    if m.role == "user" && !m.author.trim().is_empty() {
        format!("{}: {}", m.author, m.content)
    } else {
        m.content.clone()
    }
}

/// The wire parts for one message: its text (already model-ready —
/// `build_context` bakes the author prefix in), then each attachment
/// decoded from its base64 transport form into a raw blob part.
/// Undecodable attachments are dropped with a warning (validation on
/// the send path should have rejected them already).
fn wire_parts(m: &Message) -> Vec<agent_core::Part> {
    let mut parts = Vec::new();
    let text = m.content.clone();
    if !text.is_empty() || m.attachments.is_empty() {
        parts.push(agent_core::Part::Text(text));
    }
    for a in &m.attachments {
        match BASE64_STANDARD.decode(&a.data) {
            Ok(data) => parts.push(agent_core::Part::Blob {
                mime_type: a.mime_type.clone(),
                file_name: a.file_name.clone(),
                data,
            }),
            Err(e) => tracing::warn!("attachment {} dropped: bad base64: {e}", a.file_name),
        }
    }
    parts
}

/// Write a message list into a capnp messages builder. Shared by the
/// chat(), agent(), and agentStream() send paths.
fn write_wire_messages(
    mut list: capnp::struct_list::Builder<'_, llm_chat_v1::message::Owned>,
    messages: &[Message],
) {
    for (i, m) in messages.iter().enumerate() {
        agent_core::write_message(list.reborrow().get(i as u32), role_for(m), &wire_parts(m));
    }
}

/// Rewrite prior turns' attachments into blob references: the bytes go
/// into AgentRequest.blobs (one SeedBlob each) instead of being
/// re-inlined into `messages` on every turn, and the message text gains
/// a note naming the id where the attachment sat. Only the newest
/// message keeps its attachments inline — agent-core registers those
/// itself and shows them to the model eagerly.
///
/// Ids are content-addressed (FNV-1a of the payload), so the same file
/// keeps the same id across turns — the model's earlier replies that
/// mention an id stay coherent — and identical attachments dedupe into
/// one seed. Agent paths only: plain chat() has no blob registry, so
/// there the attachments stay inline.
fn seed_prior_attachments(messages: &mut [Message]) -> Vec<(String, Attachment)> {
    let mut seeds: Vec<(String, Attachment)> = Vec::new();
    let last = messages.len().saturating_sub(1);
    for m in messages.iter_mut().take(last) {
        if m.attachments.is_empty() {
            continue;
        }
        let mut notes = Vec::new();
        for a in m.attachments.drain(..) {
            let id = format!("blob://f{:016x}", fnv1a(a.data.as_bytes()));
            notes.push(format!(
                "[attached file {} ({}) is {id} — call blob_view(\"{id}\") to see it, or \
                 pass the id where a tool parameter takes a blob]",
                if a.file_name.is_empty() { "unnamed" } else { &a.file_name },
                a.mime_type,
            ));
            if !seeds.iter().any(|(sid, _)| sid == &id) {
                seeds.push((id, a));
            }
        }
        if !m.content.is_empty() {
            m.content.push('\n');
        }
        m.content.push_str(&notes.join("\n"));
    }
    seeds
}

/// FNV-1a 64-bit — cheap, dependency-free content hash for blob ids.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Write seeded attachments into an AgentRequest's `blobs` list.
fn write_seed_blobs(
    mut list: capnp::struct_list::Builder<'_, llm_chat_v1::agent_request::seed_blob::Owned>,
    seeds: &[(String, Attachment)],
) {
    for (i, (id, a)) in seeds.iter().enumerate() {
        let mut sb = list.reborrow().get(i as u32);
        sb.set_id(id);
        let mut b = sb.init_blob();
        b.set_mime_type(&a.mime_type);
        b.set_file_name(&a.file_name);
        b.set_data(&BASE64_STANDARD.decode(&a.data).unwrap_or_default());
    }
}

/// Per-attachment size cap (decoded bytes). Providers cap harder for
/// tool results; this just keeps someone from posting a 100 MB file
/// into the room store.
const MAX_ATTACHMENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_ATTACHMENTS: usize = 8;

/// Reject unsupported/oversized/undecodable attachments in-band so the
/// sender gets a clear 400 instead of a provider error mid-turn. Also
/// normalizes types: browsers report empty/`application/octet-stream`
/// for half of real text files, so those are sniffed for UTF-8 and
/// relabeled `text/plain` (which is why this takes `&mut`).
fn validate_attachments(attachments: &mut [Attachment]) -> Result<(), String> {
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(format!("too many attachments (max {MAX_ATTACHMENTS})"));
    }
    for a in attachments {
        let bytes = BASE64_STANDARD
            .decode(&a.data)
            .map_err(|e| format!("attachment data is not valid base64: {e}"))?;
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "attachment {} is {} bytes (max {MAX_ATTACHMENT_BYTES})",
                if a.file_name.is_empty() { "(unnamed)" } else { &a.file_name },
                bytes.len(),
            ));
        }
        if (a.mime_type.is_empty() || a.mime_type == "application/octet-stream")
            && std::str::from_utf8(&bytes).is_ok()
        {
            a.mime_type = "text/plain".into();
        }
        if !agent_core::Part::is_supported_blob(&a.mime_type) {
            return Err(format!(
                "unsupported attachment type {} ({}): images, PDFs, and text files only",
                a.mime_type,
                if a.file_name.is_empty() { "unnamed" } else { &a.file_name },
            ));
        }
        if agent_core::Part::is_texty(&a.mime_type) && std::str::from_utf8(&bytes).is_err() {
            return Err(format!(
                "attachment {} claims {} but is not valid UTF-8",
                if a.file_name.is_empty() { "(unnamed)" } else { &a.file_name },
                a.mime_type,
            ));
        }
    }
    Ok(())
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
        // Label user turns by display name (assistant/system by role)
        // so multi-user attribution survives into the summary.
        if m.role == "user" && !m.author.trim().is_empty() {
            rendered.push_str(&m.author);
        } else {
            rendered.push_str(&m.role);
        }
        rendered.push_str(": ");
        rendered.push_str(&m.content);
        for a in &m.attachments {
            rendered.push_str(&format!(
                " [attached: {} ({})]",
                if a.file_name.is_empty() { "file" } else { &a.file_name },
                a.mime_type,
            ));
        }
        rendered.push('\n');
    }
    let prior_disp = if prior.trim().is_empty() { "(none)" } else { prior };
    let sys = "You compress chat history. Merge the prior summary and the new \
               messages into a single concise summary that preserves facts, \
               decisions, names, identifiers, and unresolved questions, so the \
               assistant can continue the conversation seamlessly. Output only \
               the summary, no preamble.";
    let user = format!("Prior summary:\n{prior_disp}\n\nNew messages:\n{rendered}");
    let msgs = vec![sys_msg(sys), Message::text("user", user, "", "")];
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

/// AgentEventSink::Server bound to the SSE byte channel. The provider's
/// agent loop calls toolEvent() as each tool call starts/finishes; we
/// relay each as an `event: tool` SSE frame so the chat UI can show a
/// live status badge per call (multiple may be in flight at once —
/// the UI correlates on callId).
struct ToolEventSink {
    tx: tokio::sync::mpsc::UnboundedSender<Bytes>,
}

impl llm_chat_v1::agent_event_sink::Server for ToolEventSink {
    fn tool_event(
        &mut self,
        params: llm_chat_v1::agent_event_sink::ToolEventParams,
        _results: llm_chat_v1::agent_event_sink::ToolEventResults,
    ) -> Promise<(), capnp::Error> {
        let ev = pry!(pry!(params.get()).get_ev());
        let phase = match ev.get_phase() {
            Ok(llm_chat_v1::ToolEventPhase::Started) => "started",
            Ok(llm_chat_v1::ToolEventPhase::Finished) => "finished",
            Err(_) => "unknown",
        };
        let blobs: Vec<Attachment> = ev
            .get_blobs()
            .ok()
            .map(|list| {
                agent_core::read_blob_list(list)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(part_to_attachment)
                    .collect()
            })
            .unwrap_or_default();
        let data = serde_json::json!({
            "callId": text_of(ev.get_call_id()),
            "toolName": text_of(ev.get_tool_name()),
            "phase": phase,
            "args": text_of(ev.get_args()),
            "result": text_of(ev.get_result()),
            "isError": ev.get_is_error(),
            "blobs": blobs,
        });
        // Closed receiver (client disconnected) is fine — drop the event.
        let _ = self.tx.send(sse_event("tool", &data.to_string()));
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

/// Parse a URL query string into (key, value) pairs, percent-decoding
/// each. Just enough for reading `?clientId=...` — no external dep.
fn url_decode_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

/// Minimal percent-decoder (`%XX` and `+` → space) for query values.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        i += 2;
                    }
                    None => out.push(bytes[i]),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
#[allow(clippy::too_many_arguments)]
fn start_streaming_send(
    ctx: AppCtx,
    user_id: String,
    idx: usize,
    conv_id: String,
    user_content: String,
    llm: llm_chat_v1::Client,
    stash: Rc<RefCell<Vec<StashedCap>>>,
    extra: Vec<StashedCap>,
    messages: Vec<Message>,
    model: String,
    prompt_snapshot: String,
    turn_start: std::time::Instant,
    expand_handles: Vec<String>,
    known_handles: Vec<String>,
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
    let conv_id_done = conv_id.clone();
    let tool_event_tx = tx.clone();
    tokio::task::spawn_local(async move {
        let sink_impl = StreamSink { tx: chunk_sink_tx };
        let sink: text_writer::Client = capnp_rpc::new_client(sink_impl);
        // Live per-tool-call status events, relayed as `event: tool`
        // SSE frames for the badge UI.
        let events: llm_chat_v1::agent_event_sink::Client =
            capnp_rpc::new_client(ToolEventSink { tx: tool_event_tx });

        // Build the agent_stream request. Prior turns' attachments
        // replay by reference (SeedBlob); only the newest message's
        // ride inline.
        let mut messages = messages;
        let seeds = seed_prior_attachments(&mut messages);
        let mut req = llm.agent_stream_request();
        {
            let mut req_b = req.get().init_req();
            req_b.set_model(&model);
            let msgs_b = req_b.reborrow().init_messages(messages.len() as u32);
            write_wire_messages(msgs_b, &messages);
            write_seed_blobs(req_b.reborrow().init_blobs(seeds.len() as u32), &seeds);
            // Tools from the stash plus per-turn extras (the subagent
            // manager), same as send_agent.
            let s = stash.borrow();
            let mut tools_b = req_b.reborrow().init_tools((s.len() + extra.len()) as u32);
            for (i, sc) in s.iter().chain(extra.iter()).enumerate() {
                let mut oc = tools_b.reborrow().get(i as u32);
                oc.set_interface_id(sc.iface_id);
                oc.set_label(&sc.label);
                oc.set_schema(&sc.schema);
                oc.reborrow().init_cap().set_as_capability(sc.cap.add_ref());
            }
            // Same pre-expansion as send_agent.
            let mut ex = req_b.reborrow().init_expand_handles(expand_handles.len() as u32);
            for (i, h) in expand_handles.iter().enumerate() {
                ex.set(i as u32, h.as_str());
            }
            req_b.set_temperature(f32::NAN);
        }
        req.get().set_sink(sink);
        req.get().set_events(events);

        match req.send().promise.await {
            Ok(resp) => {
                let r = resp.get().ok();
                let inner = r.as_ref().and_then(|r| r.get_resp().ok());
                let mut text = String::new();
                let mut err_text = String::new();
                let mut reported_model = String::new();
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
                    reported_model = text_of(inner.get_model());
                    if let Ok((s, i, o)) = collect_steps(inner) {
                        steps = s;
                        in_tok = i;
                        out_tok = o;
                    }
                }
                // Empty-text + error means the agent loop returned an
                // error (OpenAI 4xx, exceeded maxSteps, schema lowering
                // failed). Persist the failed turn as an "[error] ..."
                // assistant message — with its steps and prompt
                // snapshot — so the record survives the post-turn
                // refresh and stays inspectable in diagnostics, then
                // surface it as an SSE error so the sender's tab also
                // renders it inline immediately.
                // Either way the turn ran: refresh the pre-expansion
                // window from whatever tools it expanded or called.
                ctx_done.note_expansions(&conv_id_done, &steps, &known_handles);
                if text.is_empty() {
                    let surfaced = if !err_text.is_empty() {
                        err_text
                    } else {
                        "(empty response from model)".to_string()
                    };
                    let reply = Message::assistant(
                        format!("[error] {surfaced}"),
                        reported_model.as_str(),
                        turn_start,
                    );
                    let mi = ctx_done.push_message(idx, reply.clone());
                    ctx_done.record_steps(idx, mi, &steps);
                    ctx_done.record_context(idx, mi, &prompt_snapshot);
                    ctx_done.broadcast_message(&conv_id_done, "", &reply, mi);
                    let _ = agent_done_tx.send(sse_event("error", &surfaced));
                } else {
                    let reply =
                        Message::assistant(text.as_str(), reported_model.as_str(), turn_start);
                    let mi = ctx_done.push_message(idx, reply.clone());
                    ctx_done.maybe_title(idx, &user_content_done);
                    ctx_done.record_steps(idx, mi, &steps);
                    ctx_done.record_context(idx, mi, &prompt_snapshot);
                    ctx_done.note_model_used(&user_id_done, &model);
                    // Fan the completed reply out to EVERY watcher,
                    // the sender's tab included: its send-stream may
                    // have died (backgrounded/killed fetch), and this
                    // broadcast is then its only completion signal.
                    // Tabs that already streamed the reply dedup on
                    // the message index.
                    ctx_done.broadcast_message(&conv_id_done, "", &reply, mi);
                    // Same unattended rule as the non-streaming path.
                    ctx_done.notify_unattended(false, &text);
                    let meta = serde_json::json!({
                        "reply": text,
                        "model": reported_model,
                        "messageIdx": mi,
                        "inputTokens": in_tok,
                        "outputTokens": out_tok,
                    });
                    let _ = agent_done_tx.send(sse_event("done", &meta.to_string()));
                }
            }
            Err(e) => {
                // Transport-level failure (the agentStream call itself
                // died). Same treatment: persist the record, then tell
                // the streaming tab.
                let reply =
                    Message::assistant(format!("[error] {e}"), "", turn_start);
                let mi = ctx_done.push_message(idx, reply.clone());
                ctx_done.record_context(idx, mi, &prompt_snapshot);
                ctx_done.broadcast_message(&conv_id_done, "", &reply, mi);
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
// Vendored, dependency-free UMD builds (no frontend build step):
// marked renders markdown, DOMPurify sanitizes the resulting HTML
// before it touches innerHTML (model output is untrusted).
const MARKED_JS: &str = include_str!("../assets/marked.min.js");
const PURIFY_JS: &str = include_str!("../assets/purify.min.js");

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
    if method == Method::GET {
        let js = match path.as_str() {
            "/assets/marked.min.js" => Some(MARKED_JS),
            "/assets/purify.min.js" => Some(PURIFY_JS),
            _ => None,
        };
        if let Some(js) = js {
            return Ok(Response::builder()
                .status(200)
                .header("content-type", "text/javascript; charset=utf-8")
                .body(full_body(js))
                .unwrap());
        }
    }

    let u = HeaderUser::from_headers(&req);
    if method == Method::GET && path == "/api/whoami" {
        // The grain's persona: when this chat is bound to an agent, the
        // platform proxy injects X-Darude-Acts-As(-Name) on every request
        // (dropped the moment the embodiment is severed). The UI wears it
        // on assistant bubbles — name + by-handle avatar.
        let get = |k: &str| {
            req.headers()
                .get(k)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
        };
        return Ok(json_resp(StatusCode::OK, &serde_json::json!({
            "userId": u.user_id, "username": u.username,
            "displayName": u.display_name, "permissions": u.permissions,
            "shareTag": u.share_tag,
            "actsAs": get("x-darude-acts-as"),
            "actsAsName": get("x-darude-acts-as-name"),
        })));
    }

    ctx.ensure_room_loaded();
    ctx.ensure_prefs_loaded(&u.user_id);

    // User-configurable personality prompt. GET is open; PUT needs
    // write access (it's a per-user setting, but viewers can't chat
    // anyway). Handled before the `room` borrow since the AppCtx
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

    // Snapshot of the agent's available tools: the stashed caps,
    // lowered to the exact tool names the model will see (same rule as
    // the provider's agent loop). The UI fetches this on load; changes
    // are pushed live as `tools` SSE events.
    if method == Method::GET && path == "/api/tools" {
        return Ok(json_resp(StatusCode::OK, &stash_tools_json(&ctx.stash)));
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
            let prefs = ctx.prefs.borrow();
            let s = prefs.get(&u.user_id).unwrap();
            (s.selected_model.clone(), s.recent_models.clone())
        };
        return Ok(json_resp(
            StatusCode::OK,
            &serde_json::json!({ "models": models, "selected": selected, "recents": recents }),
        ));
    }
    // Page Visibility report: {clientId, visible}. Flipping a tab to
    // visible counts as viewing (cross-device ack); read-tier like the
    // event stream itself.
    if method == Method::POST && path == "/api/visibility" {
        let body_bytes = match req.collect().await {
            Ok(b) => b.to_bytes(),
            Err(e) => return Ok(err_resp(StatusCode::BAD_REQUEST, &format!("body: {e}"))),
        };
        #[derive(Deserialize)]
        struct VisBody {
            #[serde(rename = "clientId")]
            client_id: String,
            visible: bool,
        }
        let Some(v) = serde_json::from_slice::<VisBody>(&body_bytes).ok() else {
            return Ok(err_resp(StatusCode::BAD_REQUEST, "expected {clientId, visible}"));
        };
        ctx.set_visibility(&v.client_id, v.visible);
        return Ok(json_resp(StatusCode::OK, &serde_json::json!({ "ok": true })));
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

    // Live message stream: a client subscribes to a conversation and
    // receives `message` SSE events for every collaborator turn, so the
    // view updates without a reload. `clientId` (query param) is the
    // sender's browser tab; we use it to avoid echoing a message back
    // to the tab that produced it.
    if method == Method::GET {
        if let Some(rest) = path.strip_prefix("/api/conversations/") {
            if let Some(conv_id) = rest.strip_suffix("/events") {
                let q = req.uri().query().map(url_decode_query).unwrap_or_default();
                let client_id = q
                    .iter()
                    .find(|(k, _)| k == "clientId")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                // Absent = visible: old clients and curl behave as before.
                let visible = q
                    .iter()
                    .find(|(k, _)| k == "visible")
                    .map(|(_, v)| v != "0" && v != "false")
                    .unwrap_or(true);
                return Ok(ctx.subscribe_events(conv_id, &client_id, visible));
            }
        }
    }

    let mut room = ctx.room.borrow_mut();

    if method == Method::GET && path == "/api/conversations" {
        let summary: Vec<_> = room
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
    // non-destructive debug record: every summary version, the agent
    // step trace (tool inputs/outputs), and the per-turn prompt
    // snapshots. With `?limit=N` (and optionally `?before=IDX`) the
    // response is a WINDOW instead: the N messages before `before`
    // (default: the end), their absolute start index, the total count,
    // and only that range's steps — what the lazy-loading chat log
    // fetches so old attachments/blobs stay off the wire.
    if method == Method::GET {
        if let Some(id) = path.strip_prefix("/api/conversations/") {
            if !id.is_empty() && !id.contains('/') {
                let q = req.uri().query().map(url_decode_query).unwrap_or_default();
                let qnum = |k: &str| {
                    q.iter().find(|(qk, _)| qk == k).and_then(|(_, v)| v.parse::<usize>().ok())
                };
                let (before, limit) = (qnum("before"), qnum("limit"));
                if before.is_some() || limit.is_some() {
                    return Ok(match room.conversations.iter().find(|c| c.id == id) {
                        Some(c) => {
                            let total = c.messages.len();
                            let end = before.unwrap_or(total).min(total);
                            let limit = limit.unwrap_or(50).clamp(1, 500);
                            let start = end.saturating_sub(limit);
                            let steps = ctx
                                .store
                                .steps_in_range(ROOM_KEY, id, start, end)
                                .unwrap_or_default();
                            json_resp(StatusCode::OK, &serde_json::json!({
                                "id": c.id, "title": c.title, "total": total, "start": start,
                                "messages": &c.messages[start..end], "steps": steps,
                            }))
                        }
                        None => err_resp(StatusCode::NOT_FOUND, "not found"),
                    });
                }
                return Ok(match room.conversations.iter().find(|c| c.id == id) {
                    Some(c) => {
                        let mut v = serde_json::to_value(c).unwrap_or_default();
                        let summaries = ctx.store.all_summaries(ROOM_KEY, id).unwrap_or_default();
                        let steps = ctx.store.all_steps(ROOM_KEY, id).unwrap_or_default();
                        let contexts = ctx.store.all_contexts(ROOM_KEY, id).unwrap_or_default();
                        if let serde_json::Value::Object(ref mut m) = v {
                            m.insert(
                                "summaries".into(),
                                serde_json::to_value(summaries).unwrap_or_default(),
                            );
                            m.insert(
                                "steps".into(),
                                serde_json::to_value(steps).unwrap_or_default(),
                            );
                            m.insert(
                                "contexts".into(),
                                serde_json::to_value(contexts).unwrap_or_default(),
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
                let conv_idx = room.conversations.iter().position(|c| c.id == id);
                let Some(idx) = conv_idx else {
                    return Ok(err_resp(StatusCode::NOT_FOUND, "not found"));
                };
                drop(room);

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
                struct SendBody {
                    content: Option<String>,
                    #[serde(rename = "clientId")]
                    client_id: Option<String>,
                    #[serde(default)]
                    attachments: Vec<Attachment>,
                }
                let body = serde_json::from_slice::<SendBody>(&body_bytes).ok();
                let content = body
                    .as_ref()
                    .and_then(|s| s.content.clone())
                    .unwrap_or_default();
                // Originating browser tab, so we don't echo its own
                // message back to it over the live stream.
                let client_id = body
                    .as_ref()
                    .and_then(|s| s.client_id.clone())
                    .unwrap_or_default();
                let mut attachments = body.map(|s| s.attachments).unwrap_or_default();
                if content.trim().is_empty() && attachments.is_empty() {
                    return Ok(err_resp(StatusCode::BAD_REQUEST, "empty"));
                }
                if let Err(msg) = validate_attachments(&mut attachments) {
                    return Ok(err_resp(StatusCode::BAD_REQUEST, &msg));
                }

                // Push user message (cache + store), attributed to the
                // sender's display name, and fan it out to the other
                // collaborators watching this conversation.
                let user_msg = Message {
                    role: "user".into(),
                    content: content.clone(),
                    attachments,
                    author: u.display_name.clone(),
                    author_id: u.user_id.clone(),
                    model: String::new(),
                    created_at: now_millis() as u64,
                    duration_ms: 0,
                };
                let umi = ctx.push_message(idx, user_msg.clone());
                ctx.broadcast_message(id, &client_id, &user_msg, umi);
                // Turn timing starts here: everything from context
                // build (compaction included) through the model loop
                // counts toward the reply's durationMs.
                let turn_start = std::time::Instant::now();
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
                let mut context_msgs = ctx.build_context(&llm, idx).await;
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
                    let extra_tools: Vec<StashedCap> =
                        ctx.subagent_mgr_tool().into_iter().collect();
                    let expand = ctx.recent_expansions(id);
                    let known = cap_handles(&ctx.stash, &extra_tools);
                    let snapshot = context_snapshot(
                        &ctx.stash, &extra_tools, &context_msgs, &req_model, &expand,
                    );
                    return Ok(start_streaming_send(
                        ctx.clone(),
                        u.user_id.clone(),
                        idx,
                        id.to_string(),
                        content.clone(),
                        llm,
                        ctx.stash.clone(),
                        extra_tools,
                        context_msgs,
                        req_model,
                        snapshot,
                        turn_start,
                        expand,
                        known,
                    ));
                }
                // Branch: if the user has offered any caps into this
                // chat (via powerbox), use the agent() loop so the
                // LLM can dispatch them as tools. This is always the
                // agent() path: the platform notify tool is stashed at
                // every handshake, so the plain chat() fallback was
                // unreachable — it survives only as summarize()'s
                // deliberate tool-free call.
                //
                // Per-turn extras: the self_notify mint tool, bound to
                // THIS conversation + user (the model can mint a durable
                // callback and hand it to any sink, e.g. outline.watch),
                // and the subagent manager when the grain holds a
                // spawner.
                let mut extra_tools = vec![ctx.self_notify_tool(id, &u)];
                if let Some(mgr) = ctx.subagent_mgr_tool() {
                    extra_tools.push(mgr);
                }
                let expand = ctx.recent_expansions(id);
                let known = cap_handles(&ctx.stash, &extra_tools);
                let snapshot =
                    context_snapshot(&ctx.stash, &extra_tools, &context_msgs, &req_model, &expand);
                let (text, model, inp, out, steps) =
                    match send_agent(&llm, &ctx.stash, &extra_tools, &context_msgs, &req_model, &expand).await {
                        Ok(r) => r,
                        Err(msg) => {
                            // Persist the failed turn through push_message
                            // (NOT a bare in-memory push: that desyncs
                            // message indices from the store, and a later
                            // append can then overwrite a stored row after
                            // a restart), keep its prompt snapshot for
                            // diagnostics, and fan it out to watchers.
                            let reply = Message::assistant(
                                format!("[error] {msg}"),
                                "",
                                turn_start,
                            );
                            let mi = ctx.push_message(idx, reply.clone());
                            ctx.record_context(idx, mi, &snapshot);
                            ctx.broadcast_message(id, "", &reply, mi);
                            return Ok(err_resp(StatusCode::BAD_GATEWAY, &msg));
                        }
                    };
                let reply_msg = Message::assistant(text.as_str(), model.as_str(), turn_start);
                let mi = ctx.push_message(idx, reply_msg.clone());
                ctx.maybe_title(idx, &content);
                ctx.record_steps(idx, mi, &steps);
                ctx.record_context(idx, mi, &snapshot);
                ctx.note_expansions(id, &steps, &known);
                ctx.note_model_used(&u.user_id, &req_model);
                // The sender may have closed the tab mid-turn; ping
                // only if nobody is attached anymore.
                ctx.notify_unattended(false, &text);
                // Fan the assistant reply out to every watcher (the
                // sender's tab dedups on the message index).
                ctx.broadcast_message(id, "", &reply_msg, mi);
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
        let new = room.fresh("new chat");
        let id = new.id.clone();
        if let Err(e) = ctx.store.insert_conversation(ROOM_KEY, &new) {
            tracing::warn!("chat store: insert conversation failed: {e}");
        }
        room.conversations.insert(0, new);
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
        // How long an expanded capability stays pre-expanded after the
        // model last used it (see AppCtx.expand_ttl_ms).
        let expand_ttl_ms = env_usize("DARUDE_CHAT_EXPAND_TTL_SECS", 3600) as u64 * 1000;

        // Subagent tree depth: a spawned chat reads it from the
        // init.dat its parent wrote at spawn time; a launched chat
        // has no init.dat and sits at depth 0.
        let depth = state_dir
            .as_deref()
            .and_then(|d| std::fs::read(d.join("init.dat")).ok())
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v.get("depth").and_then(|d| d.as_u64()))
            .unwrap_or(0) as u32;

        let stash: Rc<RefCell<Vec<StashedCap>>> = Rc::new(RefCell::new(Vec::new()));
        let ctx = AppCtx {
            room: Rc::new(RefCell::new(RoomState::default())),
            prefs: Rc::new(RefCell::new(HashMap::new())),
            subscribers: Rc::new(RefCell::new(Vec::new())),
            llm: Rc::new(RefCell::new(None)),
            spawner: Rc::new(RefCell::new(None)),
            notify_cap: Rc::new(RefCell::new(None)),
            notified: Rc::new(Cell::new(false)),
            depth,
            tagged: Rc::new(RefCell::new(HashMap::new())),
            stash: stash.clone(),
            store,
            compact_tokens,
            keep_recent,
            expand_ttl_ms,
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
                        // Delivered on the PLATFORM CHANNEL only (user
                        // sessions carry no requires), so this single
                        // holder is written once per boot — background
                        // work attributes as the grain, the honest
                        // actor. No more last-session-wins races.
                        *ctx_for_factory.llm.borrow_mut() = Some(llm);
                    }
                    if let Some(sp) = requires.take::<spawn::Client>("spawner") {
                        *ctx_for_factory.spawner.borrow_mut() = Some(sp);
                    }
                    // The platform's user-notify.v1 (the `notify`
                    // require) goes straight into the tool stash: the
                    // model sees an ordinary `notify` tool — "ping my
                    // owner's devices" — and can forward it into
                    // code-exec like any stashed cap. Dedup like the
                    // accept path: re-handshakes replace, not stack.
                    if let Some(nc) = requires
                        .take::<darude_wire::user_notify_v1_capnp::user_notify_v1::Client>("notify")
                    {
                        *ctx_for_factory.notify_cap.borrow_mut() = Some(nc.clone());
                        if let Some((iface_id, schema)) =
                            darude_wire::compiled_schema_for_interface("user-notify.v1")
                        {
                            let mut stash = stash_for_factory.borrow_mut();
                            let entry = StashedCap {
                                cap: nc.into_client_hook(),
                                iface_id,
                                label: "notify".to_string(),
                                schema: schema.to_vec(),
                            };
                            match stash
                                .iter()
                                .position(|s| s.iface_id == iface_id && s.label == "notify")
                            {
                                Some(i) => stash[i] = entry,
                                None => stash.push(entry),
                            }
                        }
                    }
                    let accept = AcceptCapImpl {
                        stash: stash_for_factory,
                        subscribers: ctx_for_factory.subscribers.clone(),
                    };
                    let cap: accept_cap::Client = capnp_rpc::new_client(accept);
                    // restorable.v1: lets the platform rebuild a durable
                    // self-callback (SelfTrigger) on wake, keyed by the
                    // reminder's memo_id (the SturdyRef objectId).
                    let restorer: restorable::Client = capnp_rpc::new_client(notify::Restorer {
                        store: ctx_for_factory.store.clone(),
                        fire: Rc::new(ChatFire { app: ctx_for_factory.clone() }),
                    });
                    // subagent.v1: the capnp drive surface — what makes a
                    // spawned copy of this grain assignable work, and a
                    // shared chat usable as a tool by another agent.
                    let runner: subagent_v1::Client =
                        capnp_rpc::new_client(SubagentRunImpl { app: ctx_for_factory.clone() });
                    Ok(SessionProvides::new()
                        .add("accept_cap.v1", cap.into_client_hook())
                        .add("restorable.v1", restorer.into_client_hook())
                        .add("subagent.v1", runner.into_client_hook()))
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
