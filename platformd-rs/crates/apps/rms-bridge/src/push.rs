// Event-stream push: wake the watch poller when the server says a player
// changed.
//
// While any watch exists, hold the server's Server-Sent Events stream
// (GET /api/v1/events: same port, Basic auth and egress cap as every
// other call). RMS sends a `snapshot` first, then a `player` event with
// the complete player whenever anything about it changes (never for the
// position ticking along), `player_removed` when one is forgotten, and a
// keep-alive comment every 15 s. Each player event just pokes the
// poller, which re-fingerprints the watched players: the poll stays the
// source of truth, push only cuts latency from the steady interval to
// about a second. (The ha-bridge split.)
//
// The stream's own first `snapshot` is the catch-up after a reconnect —
// anything that changed while it was down gets compared then. Silence
// longer than STALL (the server keeps-alive every 15 s) means a dead
// connection: drop it and reconnect.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::api::{ApiClient, Config, SharedConfig};

/// Pokes closer together than this coalesce into one trailing poke, so a
/// volume-slider drag costs a probe round a second, not one per step.
const POKE_THROTTLE: Duration = Duration::from_secs(1);
/// No bytes for this long (three missed keep-alives): the stream is dead.
const STALL: Duration = Duration::from_secs(45);
/// How often to re-check whether a session is wanted (watches exist,
/// server configured) and whether the config changed under it.
const IDLE_CHECK: Duration = Duration::from_secs(3);
const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Incremental Server-Sent Events parser: feed it bytes, get back the
/// names of the events completed so far (comments and data ignored —
/// the bridge only needs to know *that* something happened).
#[derive(Default)]
pub struct SseParser {
    buf: String,
}

impl SseParser {
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.push_str(&String::from_utf8_lossy(chunk));
        // normalize line endings so events split on one blank-line form
        if self.buf.contains('\r') {
            self.buf = self.buf.replace("\r\n", "\n").replace('\r', "\n");
        }
        let mut out = Vec::new();
        while let Some(end) = self.buf.find("\n\n") {
            let block: String = self.buf.drain(..end + 2).collect();
            let mut name: Option<String> = None;
            let mut has_data = false;
            for line in block.lines() {
                if let Some(v) = line.strip_prefix("event:") {
                    name = Some(v.trim().to_string());
                } else if line.starts_with("data:") {
                    has_data = true;
                }
            }
            // a block of only comments (keep-alives) is no event
            if name.is_some() || has_data {
                out.push(name.unwrap_or_else(|| "message".into()));
            }
        }
        out
    }
}

/// Events that can change a player fingerprint.
fn pokes(event: &str) -> bool {
    matches!(event, "snapshot" | "player" | "player_removed")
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

/// Run forever: hold the event stream whenever `wanted()` (some watch
/// exists) and the server is configured; back off on failures.
pub async fn run(
    client: Rc<ApiClient>,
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
                tracing::warn!("rms-bridge: event stream: {e}; retrying in {backoff:?}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
        }
    }
}

/// One stream, from connect until it is no longer wanted or the config
/// changes (Ok), or it fails or stalls (Err).
async fn session(
    client: &ApiClient,
    cfg: &SharedConfig,
    wanted: &impl Fn() -> bool,
    throttle: &Throttle,
) -> Result<(), String> {
    let started_with: Config = cfg.borrow().clone();
    let mut resp = client
        .builder(reqwest::Method::GET, "/api/v1/events")
        .map_err(|e| e.to_string())?
        .header("accept", "text/event-stream")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(match resp.status().as_u16() {
            401 => "the server refused the credentials".into(),
            404 => "the server has no event stream (it needs a newer RMS)".into(),
            s => format!("HTTP {s}"),
        });
    }
    tracing::info!("rms-bridge: event stream up");
    let mut parser = SseParser::default();
    let mut last_bytes = Instant::now();
    loop {
        if !wanted() || *cfg.borrow() != started_with {
            return Ok(());
        }
        match tokio::time::timeout(IDLE_CHECK, resp.chunk()).await {
            Err(_) => {
                if last_bytes.elapsed() > STALL {
                    return Err("stalled (no keep-alive)".into());
                }
            }
            Ok(Err(e)) => return Err(e.to_string()),
            Ok(Ok(None)) => return Err("closed by the server".into()),
            Ok(Ok(Some(bytes))) => {
                last_bytes = Instant::now();
                if parser.feed(&bytes).iter().any(|e| pokes(e)) {
                    throttle.fire();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_events() {
        let mut p = SseParser::default();
        // a snapshot split across chunks, then a keep-alive, then two events
        assert!(p.feed(b"event: snapshot\ndata: {\"server\":").is_empty());
        assert_eq!(p.feed(b"{}}\n\n"), ["snapshot"]);
        assert!(p.feed(b":\n\n").is_empty());
        assert_eq!(
            p.feed(b"event: player\ndata: {}\n\nevent: server\r\ndata: {}\r\n\r\n"),
            ["player", "server"]
        );
        assert_eq!(p.feed(b"data: x\n\n"), ["message"]);
        assert!(pokes("player") && pokes("snapshot") && pokes("player_removed"));
        assert!(!pokes("server"));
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

    /// Against a real server (RMS_TEST_URL, with a connected player): the
    /// stream's snapshot pokes, then a volume change pokes within a couple
    /// of seconds. Skipped when unset.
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
            let client = Rc::new(ApiClient::new(cfg.clone()).unwrap());
            let poke = Rc::new(Notify::new());
            tokio::task::spawn_local(run(client.clone(), cfg, || true, poke.clone()));
            tokio::time::timeout(Duration::from_secs(10), poke.notified())
                .await
                .expect("no snapshot poke: the stream never came up");
            let players = client.players().await.unwrap();
            let pid = players.first().expect("no players").id.clone();
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let started = Instant::now();
            let v = (players[0].volume + 1).min(100);
            client
                .command(&pid, serde_json::json!({"command": "volume", "value": v}))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), poke.notified())
                .await
                .expect("volume change did not poke");
            eprintln!("poked {:?} after the change", started.elapsed());
        });
    }
}
