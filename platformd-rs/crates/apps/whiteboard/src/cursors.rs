//! Cursor positions live only as long as the corresponding WebSocket.
//! They never take a board revision, touch disk or fire capability watches.
use super::{error, Body};
use futures::{SinkExt, StreamExt};
use hyper::{body::Incoming, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};
use tokio::{
    sync::watch,
    time::{interval, timeout, Instant},
};
use tokio_tungstenite::{
    tungstenite::{
        handshake::server::create_response_with_body,
        protocol::{Role, WebSocketConfig},
        Message,
    },
    WebSocketStream,
};

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Point {
    x: f64,
    y: f64,
    // Only the pristine sample can be laid out differently in two windows.
    #[serde(default)]
    portrait: bool,
}

#[derive(Serialize)]
struct Editor {
    #[serde(skip)]
    tab: String,
    id: String,
    name: String,
    color: usize,
    point: Option<Point>,
}

// An editor may draw faster than a slow client can read. A watch channel
// coalesces updates to the most recent positions instead of queuing a trail.
#[derive(Clone)]
pub(super) struct Room(watch::Sender<BTreeMap<String, Editor>>);

impl Default for Room {
    fn default() -> Self {
        Self(watch::Sender::new(BTreeMap::new()))
    }
}

pub(super) fn upgrade(
    req: Request<Incoming>,
    room: Room,
    can_edit: bool,
    tab: String,
    previews: super::agent::Feed,
) -> Response<Body> {
    let header = |key: &str| req.headers().get(key).and_then(|v| v.to_str().ok());
    let (Some(host), Some(origin)) = (header("host"), header("origin")) else {
        return error(StatusCode::FORBIDDEN);
    };
    if origin != format!("https://{host}") && origin != format!("http://{host}") {
        return error(StatusCode::FORBIDDEN);
    }
    let Ok(reply) = create_response_with_body(&req, Body::default) else {
        return error(StatusCode::BAD_REQUEST);
    };
    // Only the platform proxy can supply identity. Never accept a client
    // name, color, or a target session ID in the position message.
    let name = header("x-darude-display-name")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| header("x-darude-username"))
        .unwrap_or("Guest")
        .trim()
        .chars()
        .take(36)
        .collect();
    tokio::task::spawn_local(async move {
        let Ok(io) = hyper::upgrade::on(req).await else { return };
        let config = WebSocketConfig {
            max_message_size: Some(512),
            max_frame_size: Some(512),
            ..Default::default()
        };
        let socket =
            WebSocketStream::from_raw_socket(TokioIo::new(io), Role::Server, Some(config)).await;
        room.listen(socket, can_edit.then_some(name), tab, previews).await;
    });
    reply
}

impl Room {
    async fn listen(
        &self,
        mut socket: WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
        name: Option<String>,
        tab: String,
        mut previews: super::agent::Feed,
    ) {
        let mut events = self.0.subscribe();
        let id = uuid::Uuid::new_v4().to_string();
        let editing = name.is_some();
        if let Some(name) = name {
            if self.0.borrow().len() >= 64 {
                return;
            }
            self.0.send_modify(|peers| {
                let color = (0..=peers.len())
                    .find(|c| peers.values().all(|peer| peer.color != *c))
                    .unwrap_or_default();
                peers.insert(
                    id.clone(),
                    Editor { tab: tab.clone(), id: id.clone(), name, color, point: None },
                );
            });
        } else {
            self.0.send_modify(|_| {});
        }
        events.mark_changed();
        let mut last = String::new();
        let mut heartbeat = interval(Duration::from_secs(15));
        let mut seen = Instant::now();
        let mut next_frame = Instant::now();
        loop {
            let outgoing = tokio::select! {
                _ = heartbeat.tick() => {
                    if seen.elapsed() > Duration::from_secs(35) { break }
                    Message::Ping(Vec::new())
                }
                preview = previews.changed() => {
                    if preview.is_err() { break; }
                    let frame = previews.borrow_and_update();
                    match frame.as_deref() {
                        Some(p) if p.tab == tab || p.created => Message::Text(p.json.clone()),
                        Some(_) => continue,
                        None => Message::Text(r#"{"agentDraft":null}"#.into()),
                    }
                }
                incoming = socket.next() => {
                    let Some(Ok(message)) = incoming else { break };
                    seen = Instant::now();
                    match message {
                        Message::Pong(_) => continue,
                        Message::Ping(bytes) => Message::Pong(bytes),
                        Message::Text(s) if editing => {
                            let Ok(point) = serde_json::from_str::<Option<Point>>(&s) else { break };
                            if point.as_ref().is_some_and(|p| p.x.abs() > 1e7 || p.y.abs() > 1e7) {
                                break;
                            }
                            self.0.send_if_modified(|peers| {
                                let Some(me) = peers.get_mut(&id) else { return false };
                                if me.point == point { return false }
                                me.point = point;
                                true
                            });
                            continue;
                        }
                        _ => break,
                    }
                }
                _ = async {
                    tokio::time::sleep_until(next_frame).await;
                    let _ = events.changed().await;
                } => {
                    let snapshot = {
                        let peers = events.borrow_and_update();
                        let others: Vec<_> = peers.values().filter(|p| p.id != id && p.tab == tab).collect();
                        let watching = self.0.receiver_count() > 1;
                        serde_json::json!({"editors":others,"watching":watching}).to_string()
                    };
                    next_frame = Instant::now() + Duration::from_millis(33);
                    if snapshot == last { continue }
                    last.clone_from(&snapshot);
                    Message::Text(snapshot)
                }
            };
            if !matches!(timeout(Duration::from_secs(5), socket.send(outgoing)).await, Ok(Ok(()))) {
                break;
            }
        }
        drop(events);
        self.0.send_modify(|peers| {
            peers.remove(&id);
            if self.0.receiver_count() <= 1 {
                for peer in peers.values_mut() {
                    peer.point = None;
                }
            }
        });
    }
}
