// Wave bridge — capnp-rpc <-> Wave HTTP. Runs as a sibling process
// inside the wave grain (start.sh launches us next to the JVM and
// socat). We connect to /darude/run/cap.sock, register wave.v1 in
// the bootstrap handshake, and translate every method call into HTTP
// against 127.0.0.1:9898 over the grain's loopback.
//
// Authority: { secret: none, egress: false, caps: [] }. Network
// access is limited to the grain netns (only `lo` is up — same as
// Wave itself), so we can reach Wave but nothing else.
//
// Identity. Every wave.v1 call carries a participant id (see the
// withParticipant() idiom in the schema, mirroring llm.chat.v1's
// withTag). The bridge attaches X-Darude-Username on outbound HTTP;
// Wave's DarudeAuthFilter (apps/wave/bridge-java) auto-creates the
// account if missing and stamps the HttpSession's `user` field, so
// each request is properly attributed in Wave's audit trail.

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::connect_to_platform;
use darude_runtime::sessions::{serve_sessions, PrincipalInfo, SessionProvides};
use darude_wire::personable_capnp::personable;
use darude_wire::wave_v1_capnp::wave_v1;
use futures::StreamExt;
use serde::Deserialize;
use std::rc::Rc;

const WAVE_BASE: &str = "http://127.0.0.1:9898";
const DEFAULT_PARTICIPANT: &str = "__darude_bridge__";
const DEFAULT_LIMIT: u32 = 10;

struct Inner {
    http: reqwest::Client,
}

impl Inner {
    fn new() -> Result<Self> {
        // No system proxies — we're inside an empty netns, only lo
        // is up; let's not waste a DNS lookup on $http_proxy.
        //
        // No cookie store either. Wave's session attributes (`user`,
        // most importantly) are keyed by JSESSIONID. If we persisted
        // the cookie across calls, two participants going through
        // the same wave.v1 cap would share a session — last writer
        // of `user` wins, and reads race. By dropping the cookie
        // each call hits a fresh Wave session that DarudeAuthFilter
        // stamps with the right participant. Wave's Jetty GCs unused
        // sessions; the bridge throughput isn't high enough for the
        // session-table growth to matter.
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self { http })
    }
}

/// One wave.v1 capability. `participant` is the participant id every
/// call through this cap will be attributed to. The bridge starts
/// with a sentinel value the auto-login filter will refuse to do
/// anything dangerous with; real callers should always go through
/// withParticipant() first.
struct WaveBridge {
    inner: Rc<Inner>,
    participant: String,
}

// wave_v1 extends Personable; the Server impl below covers
// withIdentity by delegating to the same shape as withParticipant.
// (Implementing the parent's Server trait is required for any
// extending interface — capnp-rpc dispatches Personable methods
// against this impl when the cap is called through a personable
// client view.) Returns the bound child as an untyped Capability
// since Personable's signature is interface-agnostic; callers cast.
impl personable::Server for WaveBridge {
    fn with_identity(
        &mut self,
        params: personable::WithIdentityParams,
        mut results: personable::WithIdentityResults,
    ) -> Promise<(), capnp::Error> {
        use capnp::capability::FromClientHook;
        let pid = pry!(pry!(pry!(params.get()).get_user_id()).to_str()).to_string();
        let child = WaveBridge {
            inner: self.inner.clone(),
            participant: pid,
        };
        let client: wave_v1::Client = capnp_rpc::new_client(child);
        results.get().get_cap().set_as_capability(client.into_client_hook());
        Promise::ok(())
    }
}

impl wave_v1::Server for WaveBridge {
    fn with_participant(
        &mut self,
        params: wave_v1::WithParticipantParams,
        mut results: wave_v1::WithParticipantResults,
    ) -> Promise<(), capnp::Error> {
        let pid = pry!(pry!(pry!(params.get()).get_participant_id()).to_str()).to_string();
        let child = WaveBridge {
            inner: self.inner.clone(),
            participant: pid,
        };
        let client: wave_v1::Client = capnp_rpc::new_client(child);
        results.get().set_cap(client);
        Promise::ok(())
    }

    fn search(
        &mut self,
        params: wave_v1::SearchParams,
        mut results: wave_v1::SearchResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let query = pry!(pry!(req.get_query()).to_str()).to_string();
        let offset = req.get_offset();
        let limit = match req.get_limit() {
            0 => DEFAULT_LIMIT,
            n => n,
        };
        let inner = self.inner.clone();
        let participant = self.participant.clone();
        Promise::from_future(async move {
            let url = format!(
                "{WAVE_BASE}/search/?query={}&index={}&numResults={}",
                urlencoding::encode(&query),
                offset,
                limit
            );
            let json: serde_json::Value = inner
                .http
                .get(&url)
                .header("X-Darude-Username", &participant)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("wave search: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("wave search parse: {e}")))?;
            write_search_results(&json, results.get())?;
            Ok(())
        })
    }

    fn get_wave(
        &mut self,
        params: wave_v1::GetWaveParams,
        mut results: wave_v1::GetWaveResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let wave_id = pry!(pry!(req.get_wave_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let participant = self.participant.clone();
        Promise::from_future(async move {
            // Wave's /fetch/<waveId> returns the wave view as JSON.
            // The full conversation structure is nested; we surface
            // a flat list of blip refs to keep the wire compact.
            let url = format!("{WAVE_BASE}/fetch/{}", urlencoding::encode(&wave_id));
            let json: serde_json::Value = inner
                .http
                .get(&url)
                .header("X-Darude-Username", &participant)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("wave fetch: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("wave fetch parse: {e}")))?;
            write_wave_view(&json, results.get())?;
            Ok(())
        })
    }

    fn get_blip(
        &mut self,
        _params: wave_v1::GetBlipParams,
        _results: wave_v1::GetBlipResults,
    ) -> Promise<(), capnp::Error> {
        // Wave's /fetch/ path returns wavelet documents, not single
        // blips. Surfacing a single blip's text means walking the
        // wavelet's document tree by blip id. Doable but mechanical;
        // deferred until the surface area sees actual use.
        Promise::err(capnp::Error::unimplemented(
            "wave.v1 getBlip: not implemented in MVP (use getWave + walk blips)".into(),
        ))
    }

    fn create_wave(
        &mut self,
        params: wave_v1::CreateWaveParams,
        mut results: wave_v1::CreateWaveResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let initial_text = pry!(pry!(req.get_initial_blip_text()).to_str()).to_string();
        let ps_reader = pry!(req.get_participants());
        let mut participants = Vec::with_capacity(ps_reader.len() as usize);
        for i in 0..ps_reader.len() {
            participants.push(pry!(pry!(ps_reader.get(i)).to_str()).to_string());
        }
        let inner = self.inner.clone();
        let author = self.participant.clone();
        Promise::from_future(async move {
            let body = serde_json::json!({
                "initialBlipText": initial_text,
                "participants": participants,
            });
            let raw: serde_json::Value = inner
                .http
                .post(&format!("{WAVE_BASE}/_darude/wave/createWave"))
                .header("X-Darude-Username", &author)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("wave createWave: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("wave createWave parse: {e}")))?;
            let mut resp = results.get().init_resp();
            resp.set_wave_id(raw.get("waveId").and_then(|v| v.as_str()).unwrap_or(""));
            resp.set_root_blip_id(raw.get("rootBlipId").and_then(|v| v.as_str()).unwrap_or(""));
            Ok(())
        })
    }

    fn open_blip_writer(
        &mut self,
        params: wave_v1::OpenBlipWriterParams,
        mut results: wave_v1::OpenBlipWriterResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let wave_id = pry!(pry!(req.get_wave_id()).to_str()).to_string();
        let blip_id = pry!(pry!(req.get_blip_id()).to_str()).to_string();
        let writer = BlipWriterImpl {
            inner: self.inner.clone(),
            participant: self.participant.clone(),
            wave_id,
            blip_id,
            // tokio::sync::Mutex is FIFO: appends queued through
            // this cap acquire the lock in dispatch order, so
            // chunks land in send order at the Wave side too.
            write_lock: Rc::new(tokio::sync::Mutex::new(())),
        };
        // openBlipWriter returns a TextWriter (shared interface;
        // rustpad-bridge's openWriter returns the same type).
        let cap: darude_wire::text_writer_capnp::text_writer::Client =
            capnp_rpc::new_client(writer);
        results.get().set_writer(cap);
        Promise::ok(())
    }

    fn subscribe(
        &mut self,
        params: wave_v1::SubscribeParams,
        mut results: wave_v1::SubscribeResults,
    ) -> Promise<(), capnp::Error> {
        let params = pry!(params.get());
        let subscriber = pry!(params.get_subscriber());
        let req = pry!(params.get_req());
        let ids_reader = pry!(req.get_wave_ids());
        let mut wave_ids = Vec::with_capacity(ids_reader.len() as usize);
        for i in 0..ids_reader.len() {
            wave_ids.push(pry!(pry!(ids_reader.get(i)).to_str()).to_string());
        }
        let inner = self.inner.clone();
        let participant = self.participant.clone();

        // Cancellation channel — fires when the Subscription cap on
        // the caller's side is released. The streaming task selects
        // between the channel and the SSE stream and exits on either.
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::task::spawn_local(async move {
            if let Err(e) = run_subscription_stream(
                inner,
                participant,
                wave_ids,
                subscriber,
                cancel_rx,
            )
            .await
            {
                tracing::warn!("wave subscription ended: {e}");
            }
        });

        let sub: wave_v1::subscription::Client = capnp_rpc::new_client(SubscriptionImpl {
            cancel: Some(cancel_tx),
            _task: task,
        });
        results.get().set_subscription(sub);
        Promise::ok(())
    }

    fn listen(
        &mut self,
        params: wave_v1::ListenParams,
        mut results: wave_v1::ListenResults,
    ) -> Promise<(), capnp::Error> {
        let params = pry!(params.get());
        let listener = pry!(params.get_listener());
        let inner = self.inner.clone();
        let participant = self.participant.clone();

        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        // listen() doesn't take a wave-id filter (the LLM agent
        // listens to whichever wave the cap points at; we use the
        // bridge's identity-bound view). Pass an empty filter so
        // wave's SSE endpoint streams every event the participant
        // can see.
        let task = tokio::task::spawn_local(async move {
            if let Err(e) =
                run_listen_stream(inner, participant, listener, cancel_rx).await
            {
                tracing::warn!("wave listen ended: {e}");
            }
        });
        let sub: darude_wire::change_listener_capnp::subscription::Client =
            capnp_rpc::new_client(SubscriptionImpl {
                cancel: Some(cancel_tx),
                _task: task,
            });
        results.get().set_subscription(sub);
        Promise::ok(())
    }

    fn append_blip(
        &mut self,
        params: wave_v1::AppendBlipParams,
        mut results: wave_v1::AppendBlipResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let wave_id = pry!(pry!(req.get_wave_id()).to_str()).to_string();
        let parent_blip_id = pry!(pry!(req.get_parent_blip_id()).to_str()).to_string();
        let text = pry!(pry!(req.get_text()).to_str()).to_string();
        let inner = self.inner.clone();
        let author = self.participant.clone();
        Promise::from_future(async move {
            let body = serde_json::json!({
                "waveId": wave_id,
                "parentBlipId": parent_blip_id,
                "text": text,
            });
            let raw: serde_json::Value = inner
                .http
                .post(&format!("{WAVE_BASE}/_darude/wave/appendBlip"))
                .header("X-Darude-Username", &author)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("wave appendBlip: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("wave appendBlip parse: {e}")))?;
            let mut resp = results.get().init_resp();
            resp.set_blip_id(raw.get("blipId").and_then(|v| v.as_str()).unwrap_or(""));
            Ok(())
        })
    }
}

// Wave's SearchServlet wraps results as
//   { "data": { "searchResults": { "digests": [...], "numResults": N } } }
// We only need a couple of fields off each digest.
#[derive(Deserialize, Default)]
#[allow(non_snake_case)]
struct WaveDigest {
    #[serde(default)]
    waveId: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    participants: Vec<String>,
    #[serde(default)]
    lastModified: u64,
    #[serde(default)]
    blipCount: u32,
}

fn write_search_results(
    json: &serde_json::Value,
    out: wave_v1::search_results::Builder,
) -> Result<(), capnp::Error> {
    // Walk the envelope defensively — Wave's older releases vary
    // between top-level and `data:`-wrapped responses.
    let results = json
        .get("data")
        .and_then(|d| d.get("searchResults"))
        .or_else(|| json.get("searchResults"))
        .unwrap_or(&serde_json::Value::Null);
    let num_results = results
        .get("numResults")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let digests_json = results
        .get("digests")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let digests: Vec<WaveDigest> = digests_json
        .into_iter()
        .map(|v| serde_json::from_value(v).unwrap_or_default())
        .collect();
    let mut resp = out.init_resp();
    resp.set_total(num_results);
    let mut out_digests = resp.init_digests(digests.len() as u32);
    for (i, d) in digests.into_iter().enumerate() {
        let mut dest = out_digests.reborrow().get(i as u32);
        dest.set_wave_id(&d.waveId);
        dest.set_title(&d.title);
        dest.set_snippet(&d.snippet);
        dest.set_last_modified(d.lastModified);
        dest.set_blip_count(d.blipCount);
        let mut ps = dest.init_participants(d.participants.len() as u32);
        for (j, p) in d.participants.iter().enumerate() {
            ps.set(j as u32, p);
        }
    }
    Ok(())
}

fn write_wave_view(
    _json: &serde_json::Value,
    out: wave_v1::get_wave_results::Builder,
) -> Result<(), capnp::Error> {
    // The /fetch/ JSON shape is verbose — wavelets, documents, ops.
    // Surfacing a clean list of blip refs requires walking the doc
    // tree. Out of scope for the MVP wire; we return an empty view
    // here so a caller can verify the round-trip without crashing.
    // TODO(wave-bridge): parse and surface participants + blip list.
    let mut resp = out.init_resp();
    resp.set_title("");
    let _ = resp.reborrow().init_participants(0);
    let _ = resp.init_blips(0);
    Ok(())
}

mod urlencoding {
    /// Minimal application/x-www-form-urlencoded encoder — same set
    /// of safe chars as the percent-encoder we'd otherwise pull in
    /// from the `urlencoding` crate, but without the dep.
    pub fn encode(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    }
}

/// TextWriter impl bound to a specific Wave blip. The shared
/// `write_lock` serialises appends on this writer; capnp-rpc
/// dispatches incoming calls in order, and the FIFO Mutex ensures
/// each call's HTTP POST completes before the next acquires the
/// lock. So chunks arrive at Wave in send order even though
/// WaveletProvider would accept them in any order and OT the result.
///
/// No explicit close — the cap going away (caller dropped the
/// reference, broker severed a caretaker) drops this struct, which
/// drops the Mutex; any append in flight at that moment finishes
/// against the lock it already holds.
struct BlipWriterImpl {
    inner: Rc<Inner>,
    participant: String,
    wave_id: String,
    blip_id: String,
    write_lock: Rc<tokio::sync::Mutex<()>>,
}

impl darude_wire::text_writer_capnp::text_writer::Server for BlipWriterImpl {
    fn append(
        &mut self,
        params: darude_wire::text_writer_capnp::text_writer::AppendParams,
        _results: darude_wire::text_writer_capnp::text_writer::AppendResults,
    ) -> Promise<(), capnp::Error> {
        let text = pry!(pry!(pry!(params.get()).get_text()).to_str()).to_string();
        if text.is_empty() {
            // Skip the round-trip entirely — Java side would also
            // short-circuit on empty text, but no point burning a
            // commit on a no-op.
            return Promise::ok(());
        }
        let inner = self.inner.clone();
        let participant = self.participant.clone();
        let wave_id = self.wave_id.clone();
        let blip_id = self.blip_id.clone();
        let lock = self.write_lock.clone();
        Promise::from_future(async move {
            let _guard = lock.lock().await;
            let body = serde_json::json!({
                "waveId": wave_id,
                "blipId": blip_id,
                "text": text,
            });
            inner
                .http
                .post(format!("{WAVE_BASE}/_darude/wave/appendText"))
                .header("X-Darude-Username", &participant)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("wave appendText: {e}")))?;
            Ok(())
        })
    }
}

/// Subscription cap — its lifetime IS the subscription's lifetime.
/// Dropping the server-side impl (because the remote released the
/// cap, or the broker severed a caretaker in its chain) cancels the
/// running stream task via the oneshot, and the held JoinHandle
/// drops too (no abort needed — the task exits on its own once the
/// receiver future returns).
struct SubscriptionImpl {
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    _task: tokio::task::JoinHandle<()>,
}

impl wave_v1::subscription::Server for SubscriptionImpl {}
// listen() returns the shared change_listener Subscription type;
// the implementation is the same opaque-handle stub.
impl darude_wire::change_listener_capnp::subscription::Server for SubscriptionImpl {}

impl Drop for SubscriptionImpl {
    fn drop(&mut self) {
        if let Some(tx) = self.cancel.take() {
            let _ = tx.send(());
        }
    }
}

/// Drive the SSE stream for one subscription. Opens POST
/// /_darude/wave/events with the filter in the body, reads the
/// response stream line-by-line, parses each `data: <json>` event,
/// invokes subscriber.event(...) once per event. Exits on:
///   - cancellation (subscription cap dropped on the caller side)
///   - HTTP stream end (server closed; e.g. Wave JVM restart)
///   - any read or parse error
///   - subscriber.event call failure (means the caller's cap is
///     unreachable; no point continuing to fan events into a sink
///     that won't accept them)
async fn run_subscription_stream(
    inner: Rc<Inner>,
    participant: String,
    wave_ids: Vec<String>,
    subscriber: wave_v1::subscriber::Client,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), capnp::Error> {
    let body = serde_json::json!({ "waveIds": wave_ids });
    let resp = inner
        .http
        .post(&format!("{WAVE_BASE}/_darude/wave/events"))
        .header("X-Darude-Username", &participant)
        .header("Accept", "text/event-stream")
        .json(&body)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| capnp::Error::failed(format!("wave subscribe: {e}")))?;

    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(4096);

    loop {
        // Select between cancellation and the next chunk. The biased
        // select prefers cancellation so a drop during a long
        // heartbeat gap exits promptly.
        tokio::select! {
            biased;
            _ = &mut cancel => return Ok(()),
            chunk = stream.next() => {
                let Some(chunk) = chunk else { return Ok(()); };
                let chunk = chunk.map_err(|e| {
                    capnp::Error::failed(format!("wave subscribe stream: {e}"))
                })?;
                buf.extend_from_slice(&chunk);
                while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=nl).collect();
                    // Trim trailing \n (and \r if Jetty ever sent
                    // CRLF; defensive).
                    let mut end = line.len();
                    while end > 0 && (line[end - 1] == b'\n' || line[end - 1] == b'\r') {
                        end -= 1;
                    }
                    let line = match std::str::from_utf8(&line[..end]) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    if line.is_empty() || line.starts_with(':') {
                        // Event terminator or heartbeat comment.
                        continue;
                    }
                    if let Some(data) = line.strip_prefix("data: ") {
                        if let Err(e) = dispatch_event(&subscriber, data).await {
                            return Err(e);
                        }
                    }
                    // Other SSE field lines (event:, id:, retry:) —
                    // we don't use them; ignore.
                }
            }
        }
    }
}

/// Parse one event JSON and invoke subscriber.event. Bubbles up the
/// subscriber's failure so the stream task can tear the subscription
/// down — there's no point holding the SSE connection open if the
/// caller can't receive.
async fn dispatch_event(
    subscriber: &wave_v1::subscriber::Client,
    json: &str,
) -> Result<(), capnp::Error> {
    let parsed: WireChangeEvent = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("wave subscribe: malformed event JSON ({e}): {json}");
            return Ok(());
        }
    };
    let mut req = subscriber.event_request();
    {
        let mut e = req.get().init_event();
        e.set_wave_id(&parsed.waveId);
        e.set_wavelet_id(&parsed.waveletId);
        e.set_author(&parsed.author);
        e.set_timestamp(parsed.timestamp);
        e.set_version(parsed.version);
        e.set_blip_id(&parsed.blipId);
        e.set_kind(match parsed.kind.as_str() {
            "blipAdded" => wave_v1::EventKind::BlipAdded,
            "blipModified" => wave_v1::EventKind::BlipModified,
            "participantAdded" => wave_v1::EventKind::ParticipantAdded,
            "participantRemoved" => wave_v1::EventKind::ParticipantRemoved,
            _ => wave_v1::EventKind::Other,
        });
    }
    req.send().promise.await.map(|_| ())
}

/// listen() variant of the streaming task. Same SSE wire format as
/// run_subscription_stream, but each event is formatted as a text
/// description and delivered via ChangeListener.changed(text)
/// instead of the typed Subscriber.event(ChangeEvent).
async fn run_listen_stream(
    inner: Rc<Inner>,
    participant: String,
    listener: darude_wire::change_listener_capnp::change_listener::Client,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), capnp::Error> {
    use futures::StreamExt;
    let resp = inner
        .http
        .post(&format!("{WAVE_BASE}/_darude/wave/events"))
        .header("X-Darude-Username", &participant)
        .header("Accept", "text/event-stream")
        .json(&serde_json::json!({}))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| capnp::Error::failed(format!("wave listen: {e}")))?;
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    loop {
        tokio::select! {
            biased;
            _ = &mut cancel => return Ok(()),
            chunk = stream.next() => {
                let Some(chunk) = chunk else { return Ok(()) };
                let chunk = chunk.map_err(|e|
                    capnp::Error::failed(format!("wave listen stream: {e}")))?;
                buf.extend_from_slice(&chunk);
                // Line-by-line SSE parse — same loop the subscribe
                // path uses; reformat each data: line to text and
                // dispatch.
                while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=nl).collect();
                    let mut end = line.len();
                    while end > 0 && (line[end - 1] == b'\n' || line[end - 1] == b'\r') {
                        end -= 1;
                    }
                    let line = match std::str::from_utf8(&line[..end]) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    if line.is_empty() || line.starts_with(':') {
                        continue;
                    }
                    if let Some(data) = line.strip_prefix("data: ") {
                        if let Err(e) = dispatch_listen_event(&listener, data).await {
                            return Err(e);
                        }
                    }
                }
            }
        }
    }
}

async fn dispatch_listen_event(
    listener: &darude_wire::change_listener_capnp::change_listener::Client,
    json: &str,
) -> Result<(), capnp::Error> {
    let parsed: WireChangeEvent = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("wave listen: malformed event JSON ({e}): {json}");
            return Ok(());
        }
    };
    // Short human-readable summary. The LLM agent uses this as a
    // tool result string, so keep it parseable but informal.
    let mut desc = format!(
        "wave {wave} wavelet {wavelet} v{version} by {author}",
        wave = parsed.waveId,
        wavelet = parsed.waveletId,
        version = parsed.version,
        author = parsed.author,
    );
    if !parsed.kind.is_empty() {
        desc.push_str(&format!(" [{}]", parsed.kind));
    }
    if !parsed.blipId.is_empty() {
        desc.push_str(&format!(" blip {}", parsed.blipId));
    }
    let mut req = listener.changed_request();
    req.get().set_description(&desc);
    req.send().promise.await.map(|_| ())
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct WireChangeEvent {
    #[serde(default)] waveId: String,
    #[serde(default)] waveletId: String,
    #[serde(default)] author: String,
    #[serde(default)] timestamp: u64,
    #[serde(default)] version: u64,
    #[serde(default)] kind: String,
    #[serde(default)] blipId: String,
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
        let inner = Rc::new(Inner::new()?);
        // Legacy provides path (cap.sock dial-out). Kept until
        // platformd's resolver fully switches to sessions.
        let bridge = WaveBridge {
            inner: inner.clone(),
            participant: DEFAULT_PARTICIPANT.into(),
        };
        let bridge_client: wave_v1::Client = capnp_rpc::new_client(bridge);
        let provides = vec![("wave.v1".to_string(), bridge_client.into_client_hook())];
        let (_requires, _handle) = connect_to_platform(provides)
            .await
            .map_err(|e| anyhow::anyhow!("bootstrap: {e}"))?;

        // New session path: platformd dials our session.sock per
        // (principal, rights). The factory builds a fresh WaveBridge
        // bound to the principal's username so every call attributes
        // to the right user without a withParticipant indirection.
        let factory_inner = inner.clone();
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |principal: PrincipalInfo, _rights: Vec<String>| {
                let factory_inner = factory_inner.clone();
                Box::pin(async move {
                    // Wave's auth filter is keyed by username string;
                    // fall back to display_name when username is blank
                    // (anonymous sessions still need *some* participant
                    // id, and Wave will auto-create the account).
                    let participant = if !principal.username.is_empty() {
                        principal.username.clone()
                    } else if !principal.display_name.is_empty() {
                        principal.display_name.clone()
                    } else {
                        DEFAULT_PARTICIPANT.to_string()
                    };
                    let bridge = WaveBridge {
                        inner: factory_inner,
                        participant,
                    };
                    let cap: wave_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add("wave.v1", cap.into_client_hook()))
                })
            });
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("wave-bridge: serve_sessions ended: {e}");
            }
        });

        tracing::info!("wave-bridge: ready (wave.v1 provided; sessions enabled)");
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
