// Cometd push: wake the watch poller when the server says something
// changed.
//
// While any watch exists, hold a Bayeux long-polling session on the
// server's /cometd (the transport Squeezer and Material use: same port,
// same Basic auth and same egress capability as JSON-RPC) with a plain
// notification subscription to the verbs that move a fingerprint. Each
// notification just pokes the poller, which re-fingerprints the watched
// players: the poll stays the source of truth, push only cuts latency
// from the steady interval to about a second. (The ha-bridge split.)
//
// A notification sent while the session is down is lost, so every
// (re)subscribe pokes once to catch up. Long-polling rather than
// streaming: each poll returns within LONG_POLL, far inside the egress
// proxy's idle cutoff, and reconnecting is the normal path rather than
// a special case.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;
use tokio::time::Instant;

use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::lms::{Config, LmsClient, SharedConfig};

/// Notification verbs that can change a player fingerprint: playlist
/// (play/pause/stop/newsong/jump/queue edits/shuffle/repeat), mixer
/// (volume, muting), power, client (connect/disconnect/forget), sync,
/// name. Elapsed time never produces a notification.
const VERBS: &[&str] = &["playlist", "mixer", "power", "client", "sync", "name"];
/// How long the server may hold a long-poll (its own default too).
const LONG_POLL: Duration = Duration::from_secs(60);
/// Pokes closer together than this coalesce into one trailing poke, so a
/// volume-slider drag costs a probe round a second, not one per step.
const POKE_THROTTLE: Duration = Duration::from_secs(1);
/// How often to re-check whether a session is wanted (watches exist,
/// server configured).
const IDLE_CHECK: Duration = Duration::from_secs(3);
const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// What one `/meta/connect` reply means for the session.
#[derive(Debug, PartialEq)]
pub enum Reply {
    /// Healthy; this many notifications arrived.
    Events(usize),
    /// The server forgot us (restart, or the client expired):
    /// handshake again.
    Rehandshake,
}

/// Classify a long-poll reply. Notifications arrive on our own response
/// channel, `/<clientId>/notify`.
pub fn classify(reply: &[Value], channel: &str) -> Reply {
    let mut events = 0;
    for m in reply {
        if m.get("channel").and_then(Value::as_str) == Some(channel) {
            events += 1;
        } else if m.get("successful") == Some(&json!(false))
            || m.pointer("/advice/reconnect").and_then(Value::as_str) == Some("handshake")
        {
            return Reply::Rehandshake;
        }
    }
    Reply::Events(events)
}

/// Pokes at most once per POKE_THROTTLE, with a trailing poke for
/// anything that arrived inside the window.
struct Throttle {
    poke: Rc<Notify>,
    last: Rc<Cell<Option<Instant>>>,
    trailing: Rc<Cell<bool>>,
}

impl Throttle {
    fn new(poke: Rc<Notify>) -> Self {
        Self { poke, last: Rc::new(Cell::new(None)), trailing: Rc::new(Cell::new(false)) }
    }

    fn fire(&self) {
        let now = Instant::now();
        let wait = self.last.get().map(|l| POKE_THROTTLE.saturating_sub(now - l));
        match wait {
            Some(w) if !w.is_zero() => {
                if self.trailing.replace(true) {
                    return; // a trailing poke is already scheduled
                }
                let (poke, last, trailing) =
                    (self.poke.clone(), self.last.clone(), self.trailing.clone());
                tokio::task::spawn_local(async move {
                    tokio::time::sleep(w).await;
                    trailing.set(false);
                    last.set(Some(Instant::now()));
                    poke.notify_one();
                });
            }
            _ => {
                self.last.set(Some(now));
                self.poke.notify_one();
            }
        }
    }
}

fn same_server(a: &Config, b: &Config) -> bool {
    a.base_url == b.base_url && a.username == b.username && a.password == b.password
}

/// Run forever: hold a push session whenever `wanted()` (some watch
/// exists) and the server is configured; back off on failures.
pub async fn run(
    client: Rc<LmsClient>,
    cfg: SharedConfig,
    wanted: impl Fn() -> bool,
    poke: Rc<Notify>,
) {
    let throttle = Throttle::new(poke);
    let mut backoff = BACKOFF_MIN;
    loop {
        if !wanted() || !cfg.borrow().configured() {
            tokio::time::sleep(IDLE_CHECK).await;
            continue;
        }
        match session(&client, &cfg, &wanted, &throttle).await {
            Ok(()) => backoff = BACKOFF_MIN,
            Err(e) => {
                tracing::warn!("rms-bridge: push session: {e}; retrying in {backoff:?}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
        }
    }
}

/// One Bayeux session, from handshake until it is no longer wanted, the
/// config changes, or the server asks for a new handshake (Ok), or a
/// transport error (Err).
async fn session(
    client: &LmsClient,
    cfg: &SharedConfig,
    wanted: &impl Fn() -> bool,
    throttle: &Throttle,
) -> Result<(), String> {
    let started_with = cfg.borrow().clone();
    let quick = Duration::from_secs(20);
    let hs = client
        .cometd(
            &json!([{"channel": "/meta/handshake", "version": "1.0",
                     "supportedConnectionTypes": ["long-polling"]}]),
            quick,
        )
        .await?;
    let id = hs
        .iter()
        .find(|m| m.get("channel").and_then(Value::as_str) == Some("/meta/handshake"))
        .filter(|m| m.get("successful") == Some(&json!(true)))
        .and_then(|m| m.get("clientId").and_then(Value::as_str))
        .ok_or("handshake refused")?
        .to_string();
    let channel = format!("/{id}/notify");
    let connect = |timeout_ms: u64| {
        json!({"channel": "/meta/connect", "clientId": id,
               "connectionType": "long-polling", "advice": {"timeout": timeout_ms}})
    };
    // Subscribe, with a zero-timeout connect so the reply is immediate.
    let sub = client
        .cometd(
            &json!([connect(0), {"channel": "/slim/subscribe", "clientId": id, "id": 1,
                                 "data": {"request": ["", VERBS], "response": channel}}]),
            quick,
        )
        .await?;
    if !sub.iter().any(|m| {
        m.get("channel").and_then(Value::as_str) == Some("/slim/subscribe")
            && m.get("successful") == Some(&json!(true))
    }) {
        return Err("subscribe refused".into());
    }
    tracing::info!("rms-bridge: push session up");
    // Anything that changed while we weren't listening.
    throttle.fire();
    loop {
        if !wanted() || !same_server(&started_with, &cfg.borrow()) {
            let _ = client
                .cometd(&json!([{"channel": "/meta/disconnect", "clientId": id}]), quick)
                .await;
            return Ok(());
        }
        let reply = client
            .cometd(&json!([connect(LONG_POLL.as_millis() as u64)]), LONG_POLL + quick)
            .await?;
        match classify(&reply, &channel) {
            Reply::Events(0) => {}
            Reply::Events(_) => throttle.fire(),
            Reply::Rehandshake => {
                tracing::info!("rms-bridge: push session expired; re-handshaking");
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Replies captured from RMS.
    #[test]
    fn classify_replies() {
        let ch = "/14c889f9/notify";
        let quiet = json!([{"id": "", "channel": "/meta/connect", "clientId": "14c889f9",
                            "successful": true, "advice": {"interval": 0}}]);
        assert_eq!(classify(quiet.as_array().unwrap(), ch), Reply::Events(0));
        let ev = json!([
            {"id": "", "channel": "/meta/connect", "clientId": "14c889f9", "successful": true},
            {"channel": "/14c889f9/notify", "id": 1, "data": ["mixer", "volume", "33"]},
            {"channel": "/14c889f9/notify", "id": 1, "data": ["playlist", "newsong", "x", "0"]}
        ]);
        assert_eq!(classify(ev.as_array().unwrap(), ch), Reply::Events(2));
        let gone = json!([{"id": "", "channel": "/meta/connect", "clientId": null,
                           "successful": false, "error": "invalid clientId",
                           "advice": {"reconnect": "handshake", "interval": 0}}]);
        assert_eq!(classify(gone.as_array().unwrap(), ch), Reply::Rehandshake);
    }

    #[test]
    fn throttle_coalesces() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async {
            let poke = Rc::new(Notify::new());
            let t = Throttle::new(poke.clone());
            let count = Rc::new(Cell::new(0));
            {
                let (poke, count) = (poke.clone(), count.clone());
                tokio::task::spawn_local(async move {
                    loop {
                        poke.notified().await;
                        count.set(count.get() + 1);
                    }
                });
            }
            t.fire(); // immediate
            tokio::task::yield_now().await;
            assert_eq!(count.get(), 1);
            for _ in 0..5 {
                t.fire(); // inside the window: one trailing poke
            }
            tokio::time::sleep(POKE_THROTTLE * 2).await;
            assert_eq!(count.get(), 2);
            t.fire(); // window passed: immediate again
            tokio::task::yield_now().await;
            assert_eq!(count.get(), 3);
        });
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use std::cell::RefCell;

    /// Against a real server (RMS_TEST_URL, with a connected player): a
    /// volume change pokes within a couple of seconds. Skipped when unset.
    #[test]
    fn live_push() {
        let Ok(url) = std::env::var("RMS_TEST_URL") else {
            eprintln!("RMS_TEST_URL unset; skipping");
            return;
        };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async move {
            let cfg = Rc::new(RefCell::new(Config {
                base_url: url,
                username: std::env::var("RMS_TEST_USER").unwrap_or_default(),
                password: std::env::var("RMS_TEST_PASSWORD").unwrap_or_default(),
            }));
            let client = Rc::new(LmsClient::new(cfg.clone()).unwrap());
            let poke = Rc::new(Notify::new());
            tokio::task::spawn_local(run(client.clone(), cfg, || true, poke.clone()));
            // the catch-up poke when the session comes up
            tokio::time::timeout(Duration::from_secs(10), poke.notified())
                .await
                .expect("no catch-up poke: session never came up");
            let players = client.request("", &["players", "0", "1"]).await.unwrap();
            let pid = players["players_loop"][0]["playerid"].as_str().unwrap().to_string();
            // let the session settle into its long-poll, then change something
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let started = Instant::now();
            client.request(&pid, &["mixer", "volume", "+1"]).await.unwrap();
            tokio::time::timeout(Duration::from_secs(3), poke.notified())
                .await
                .expect("volume change did not poke");
            eprintln!("poked {:?} after the change", started.elapsed());
        });
    }
}
