//! Room-scoped WebRTC signaling. No session descriptions or network
//! candidates enter the message store, chat API, notifications or outbox.
pub mod media;
use crate::{bad, denied, now, App, Error, Result, User};
use hyper::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, env, path::Path};
use uuid::Uuid;

const MAX_PEERS: usize = 6;
const TIMEOUT_MS: i64 = 15_000;
const MAX_DATA: usize = 32 * 1024;

#[derive(Default)]
pub struct Calls {
    rooms: HashMap<i64, HashMap<i64, Peer>>,
    ice: Vec<Value>,
    public: Option<std::net::SocketAddr>,
}

struct Peer {
    id: String,
    seen: i64,
    mic: bool,
    camera: bool,
    presenting: bool,
    screen_audio: bool,
    inbox: Vec<Value>,
    queued: usize,
    leg: Option<media::Leg>,
    // A failed direct connection belongs to a specific pair of sessions.
    fallback: Option<String>,
    last_offer: i64,
}

#[derive(Deserialize)]
struct Signal {
    to: String,
    kind: String,
    data: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    action: String,
    room: i64,
    #[serde(default)]
    session: String,
    #[serde(default)]
    mic: bool,
    #[serde(default)]
    camera: bool,
    #[serde(default)]
    screen: bool,
    #[serde(default)]
    screen_audio: bool,
    #[serde(default)]
    signals: Vec<Signal>,
    #[serde(default)]
    fallback: Option<String>,
    #[serde(default)]
    offer: String,
    #[serde(default)]
    receivers: Vec<String>,
}

impl Calls {
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let config = match env::var("RELAY_ICE_SERVERS") {
            Ok(value) => value,
            Err(_) => match std::fs::read_to_string(dir.join("ice-servers.json")) {
                Ok(value) => value,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => "[]".into(),
                Err(e) => return Err(e.into()),
            },
        };
        let ice = serde_json::from_str(&config)
            .map_err(|_| anyhow::anyhow!("Expected a JSON array of WebRTC ICE servers"))?;
        Ok(Self { ice, ..Self::default() })
    }

    fn expire(&mut self, at: i64) -> bool {
        let mut changed = false;
        self.rooms.retain(|_, room| {
            let before = room.len();
            room.retain(|_, peer| peer.seen + TIMEOUT_MS > at);
            changed |= before != room.len();
            !room.is_empty()
        });
        changed
    }

    pub fn close_room(&mut self, room: i64) {
        self.rooms.remove(&room);
    }

    pub fn remove(&mut self, room: i64, person: i64) {
        let Some(peers) = self.rooms.get_mut(&room) else { return };
        let Some(removed) = peers.remove(&person) else { return };
        for peer in peers.values_mut() {
            peer.inbox.retain(|signal| signal["from"] != removed.id);
        }
        if peers.is_empty() {
            self.rooms.remove(&room);
        }
    }

    // Only the open conversation needs a roster. Keep the order stable
    // across updates and leave session IDs and media details in signaling.
    pub fn participants(&self, room: i64) -> Vec<i64> {
        let Some(call) = self.rooms.get(&room) else { return Vec::new() };
        let mut ids: Vec<_> = call.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn full(&self, room: i64, me: i64) -> bool {
        self.rooms
            .get(&room)
            .is_some_and(|peers| peers.len() >= MAX_PEERS && !peers.contains_key(&me))
    }

    // Project only onto rooms already authorized by the normal state query.
    pub fn counts(&self, rooms: &Value) -> (Value, Value) {
        let mut counts = json!({});
        let mut screens = json!({});
        for room in rooms.as_array().into_iter().flatten() {
            if let Some(id) = room["id"].as_i64() {
                if let Some(call) = self.rooms.get(&id) {
                    counts[id.to_string()] = call.len().into();
                    let sharing = call.values().filter(|peer| peer.presenting).count();
                    if sharing > 0 {
                        screens[id.to_string()] = sharing.into();
                    }
                }
            }
        }
        (counts, screens)
    }
}

impl App {
    pub fn expire_calls(&self) {
        if self.calls.borrow_mut().expire(now()) {
            self.update();
        }
    }

    pub fn call(&self, user: User, body: Value) -> Result<Value> {
        if !user.edit {
            return Err(denied());
        }
        let req: Request = serde_json::from_value(body).map_err(|_| bad("Invalid call request"))?;
        crate::channels::writable(&self.db.borrow(), user.id, req.room)?;
        self.expire_calls();
        let mut calls = self.calls.borrow_mut();
        let at = now();
        let public = calls.public;
        if req.action == "join" {
            if calls.full(req.room, user.id) {
                return Err(Error(StatusCode::CONFLICT, "This call is full"));
            }
            let peers = calls.rooms.entry(req.room).or_default();
            let id = Uuid::new_v4().to_string();
            // One endpoint per member per room. Moving to a new tab invalidates
            // the old tab, including any in-flight leave or signaling request.
            peers.insert(
                user.id,
                Peer {
                    id: id.clone(),
                    seen: at,
                    camera: req.camera,
                    presenting: false,
                    screen_audio: false,
                    mic: req.mic,
                    inbox: Vec::new(),
                    queued: 0,
                    leg: None,
                    fallback: None,
                    last_offer: 0,
                },
            );
            self.update();
            let mut ice = calls.ice.clone();
            if let Some(addr) = public {
                ice.push(json!({"urls":format!("stun:{addr}")}));
            }
            return Ok(json!({"session":id, "iceServers":ice, "media":public.is_some()}));
        }
        let expired = || Error(StatusCode::CONFLICT, "Call ended or opened on another device");
        let peers = calls.rooms.get_mut(&req.room).ok_or_else(expired)?;
        let caller = peers.get_mut(&user.id).filter(|p| p.id == req.session).ok_or_else(expired)?;
        if req.action == "leave" {
            calls.remove(req.room, user.id);
            self.update();
            return Ok(json!({}));
        }
        if req.action == "sync" && public.is_some() {
            if let Some(id) = req.fallback.filter(|id| id.len() == 36 && *id != req.session) {
                caller.fallback = Some(id);
            }
        }
        let sfu = public.is_some()
            && (peers.len() >= 3
                || (peers.len() == 2
                    && peers.values().any(|p| {
                        peers.values().any(|other| p.fallback.as_ref() == Some(&other.id))
                    })));
        if req.action == "sfu" {
            let mut receivers: Vec<_> =
                peers.values().filter(|p| p.id != req.session).map(|p| p.id.clone()).collect();
            receivers.sort();
            if !sfu || receivers != req.receivers {
                return Err(Error(StatusCode::CONFLICT, "Call participants changed"));
            }
            let caller = peers.get_mut(&user.id).unwrap();
            if req.offer.len() > 128 * 1024 {
                return Err(bad("Invalid media offer"));
            }
            if at - caller.last_offer < 300 {
                return Err(Error(StatusCode::CONFLICT, "Retry media negotiation"));
            }
            caller.last_offer = at;
            let (leg, answer) =
                media::Leg::answer(public.ok_or_else(expired)?, &req.offer, receivers)
                    .map_err(|_| bad("Invalid media offer"))?;
            caller.leg = Some(leg);
            caller.seen = at;
            return Ok(json!({"answer":answer}));
        }
        if req.action != "sync"
            || req.signals.len() > 64
            || req.signals.iter().any(|s| {
                !matches!(s.kind.as_str(), "offer" | "answer" | "ice") || s.data.len() > MAX_DATA
            })
        {
            return Err(bad("Invalid call signal"));
        }
        if !sfu {
            for peer in peers.values_mut() {
                peer.leg = None;
            }
        }
        // Presentation belongs to this session, independent of who is watching.
        let caller = peers.get_mut(&user.id).unwrap();
        caller.seen = at;
        if caller.presenting != req.screen {
            caller.presenting = req.screen;
            self.update();
        }
        caller.screen_audio = req.screen && req.screen_audio;
        caller.mic = req.mic;
        caller.camera = req.camera;
        caller.queued = 0;
        let inbox = std::mem::take(&mut caller.inbox);
        for signal in req.signals.into_iter().filter(|_| !sfu) {
            // Ignore a late packet to an endpoint that has left or rejoined.
            let Some(peer) = peers.values_mut().find(|p| p.id == signal.to && p.id != req.session)
            else {
                continue;
            };
            if peer.inbox.len() < 128 && peer.queued + signal.data.len() <= 256 * 1024 {
                peer.queued += signal.data.len();
                peer.inbox
                    .push(json!({"from":req.session, "kind":signal.kind, "data":signal.data}));
            }
        }
        let roster: Vec<_> = peers
            .iter()
            .filter(|(id, _)| **id != user.id)
            .map(|(id, p)| {
                json!({"id":id,"session":p.id,"mic":p.mic,"camera":p.camera,
                "screen":p.presenting,"screenAudio":p.screen_audio})
            })
            .collect();
        Ok(json!({"peers":roster,"signals":inbox,"sfu":sfu,"media":public.is_some(),
            "screen":req.screen}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missed_heartbeats_remove_only_stale_endpoints() {
        let mut calls = Calls::default();
        for id in [1, 2] {
            calls.rooms.entry(id).or_default().insert(
                id,
                Peer {
                    id: id.to_string(),
                    seen: id,
                    mic: false,
                    camera: false,
                    presenting: false,
                    screen_audio: false,
                    inbox: vec![],
                    queued: 0,
                    leg: None,
                    fallback: None,
                    last_offer: 0,
                },
            );
        }
        assert!(!calls.expire(TIMEOUT_MS));
        assert!(calls.expire(TIMEOUT_MS + 1));
        assert_eq!(calls.counts(&json!([{"id":1},{"id":2}])), (json!({"2":1}), json!({})));
        assert!(calls.expire(TIMEOUT_MS + 2));
        assert!(calls.rooms.is_empty());
    }
}
