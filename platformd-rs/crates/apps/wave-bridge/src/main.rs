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
// Identity. Each wave.v1 cap is bound to a participant id at
// session-handshake time (the session factory below reads it from
// the dialing principal). The bridge attaches X-Darude-Username on
// outbound HTTP; Wave's DarudeAuthFilter (apps/wave/bridge-java)
// auto-creates the account if missing and stamps the HttpSession's
// `user` field, so each request is properly attributed in Wave's
// audit trail.
//
// Rights. The same handshake carries the grant's rights; the factory
// freezes `can_mutate` into the cap (`mutate` or `owner`). Mutating
// methods refuse on a read-only cap; reads and the notification
// surfaces (subscribe/listen/watch) work with `read` alone.

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::rights;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{Hit, WatchSet};
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod wave_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/wave_v1_capnp.rs"));
}
use wave_v1_capnp::wave_v1;
const WAVE_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wave-v1.schema.bin"));
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::time::Duration;

const WAVE_BASE: &str = "http://127.0.0.1:9898";
const DEFAULT_PARTICIPANT: &str = "__darude_bridge__";
const DEFAULT_LIMIT: u32 = 10;
/// How often the durable-watch poller probes Wave while the grain is
/// awake (both probe shapes are one in-process call over loopback).
const WATCH_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Search page size for inbox-scoped watch probes. Wave orders search
/// results freshest-first, so one page bounds the lastModified max.
const WATCH_SEARCH_LIMIT: u32 = 50;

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

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet
/// owns persistence to run/watches.json, handshake re-arm, and the
/// poll-and-fire loop; this scope is the app-specific probe context
/// per watch. `participant` is carried because the bridge's caps are
/// identity-bound — the probe must poll AS the participant who
/// registered the watch, so it sees exactly that participant's view.
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone, Default)]
struct WatchScope {
    /// One wave to watch; empty = the participant's whole inbox view.
    #[serde(default)]
    wave_id: String,
    #[serde(default)]
    participant: String,
}

/// One wave.v1 capability. `participant` is the participant id every
/// call through this cap will be attributed to. The session factory
/// binds it to the dialing principal's username at handshake time;
/// the sentinel default (`DEFAULT_PARTICIPANT`) only applies to
/// anonymous sessions the auto-login filter treats as untrusted.
/// `can_mutate` is derived from the grant's rights at the same
/// moment: a read-only cap can search/read/subscribe/watch but not
/// create waves, append, annotate, or open a blip writer. Both are
/// frozen at session-handshake time.
struct WaveBridge {
    inner: Rc<Inner>,
    participant: String,
    can_mutate: bool,
    /// Shared durable-subscription registry (process-global).
    watches: Watches,
}

impl WaveBridge {
    /// Reject a mutating call made through a read-only cap. Returns the
    /// guard error to hand straight back as the method's Promise.
    fn deny_if_readonly(&self) -> Option<capnp::Error> {
        rights::deny_if_readonly("wave", "mutate", self.can_mutate)
    }

    /// Fire-and-check POST to one of DarudeWaveServlet's flat-JSON
    /// mutation endpoints (the ones that respond `{}` on success).
    fn post_mutation(
        &self,
        endpoint: &'static str,
        body: serde_json::Value,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let participant = self.participant.clone();
        Promise::from_future(async move {
            inner
                .http
                .post(format!("{WAVE_BASE}/_darude/wave/{endpoint}"))
                .header("X-Darude-Username", &participant)
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("wave {endpoint}: {e}")))?;
            Ok(())
        })
    }
}

impl wave_v1::Server for WaveBridge {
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
            let json = fetch_search_json(&inner, &participant, &query, offset, limit).await?;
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
            let view = fetch_wave_view(&inner, &participant, &wave_id).await?;
            let mut resp = results.get().init_resp();
            resp.set_title(&view.title);
            {
                let mut ps = resp.reborrow().init_participants(view.participants.len() as u32);
                for (i, p) in view.participants.iter().enumerate() {
                    ps.set(i as u32, p);
                }
            }
            let mut blips = resp.init_blips(view.blips.len() as u32);
            for (i, b) in view.blips.iter().enumerate() {
                let mut dest = blips.reborrow().get(i as u32);
                dest.set_blip_id(&b.blipId);
                dest.set_author(&b.creator);
                dest.set_parent_id(&b.parentBlipId);
            }
            Ok(())
        })
    }

    fn get_blip(
        &mut self,
        params: wave_v1::GetBlipParams,
        mut results: wave_v1::GetBlipResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let wave_id = pry!(pry!(req.get_wave_id()).to_str()).to_string();
        let blip_id = pry!(pry!(req.get_blip_id()).to_str()).to_string();
        let inner = self.inner.clone();
        let participant = self.participant.clone();
        Promise::from_future(async move {
            // No single-blip endpoint on the Wave side — fetch the
            // wavelet view and pick the blip out. The view is one
            // in-process robot.fetchWave; fine at bridge call rates.
            let view = fetch_wave_view(&inner, &participant, &wave_id).await?;
            let blip = view
                .blips
                .iter()
                .find(|b| b.blipId == blip_id)
                .ok_or_else(|| {
                    capnp::Error::failed(format!("wave getBlip: no blip {blip_id} in {wave_id}"))
                })?;
            let mut resp = results.get().init_resp();
            resp.set_text(&blip.text);
            resp.set_author(&blip.creator);
            resp.set_last_modified(blip.lastModified);
            let mut anns = resp.init_annotations(blip.annotations.len() as u32);
            for (i, a) in blip.annotations.iter().enumerate() {
                let mut dest = anns.reborrow().get(i as u32);
                dest.set_key(&a.key);
                dest.set_value(&a.value);
                dest.set_start(a.start);
                dest.set_end(a.end);
            }
            Ok(())
        })
    }

    fn annotate(
        &mut self,
        params: wave_v1::AnnotateParams,
        _results: wave_v1::AnnotateResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let body = serde_json::json!({
            "waveId": pry!(pry!(req.get_wave_id()).to_str()),
            "blipId": pry!(pry!(req.get_blip_id()).to_str()),
            "start": req.get_start(),
            "end": req.get_end(),
            "key": pry!(pry!(req.get_key()).to_str()),
            "value": pry!(pry!(req.get_value()).to_str()),
        });
        self.post_mutation("annotate", body)
    }

    fn clear_annotation(
        &mut self,
        params: wave_v1::ClearAnnotationParams,
        _results: wave_v1::ClearAnnotationResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let body = serde_json::json!({
            "waveId": pry!(pry!(req.get_wave_id()).to_str()),
            "blipId": pry!(pry!(req.get_blip_id()).to_str()),
            "start": req.get_start(),
            "end": req.get_end(),
            "key": pry!(pry!(req.get_key()).to_str()),
        });
        self.post_mutation("clearAnnotation", body)
    }

    fn append_markup(
        &mut self,
        params: wave_v1::AppendMarkupParams,
        _results: wave_v1::AppendMarkupResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let body = serde_json::json!({
            "waveId": pry!(pry!(req.get_wave_id()).to_str()),
            "blipId": pry!(pry!(req.get_blip_id()).to_str()),
            "markup": pry!(pry!(req.get_markup()).to_str()),
        });
        self.post_mutation("appendMarkup", body)
    }

    fn create_wave(
        &mut self,
        params: wave_v1::CreateWaveParams,
        mut results: wave_v1::CreateWaveResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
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
                .post(format!("{WAVE_BASE}/_darude/wave/createWave"))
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
        // The returned BlipWriter is a write surface — vend it only to
        // caps that could call the other mutators.
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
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
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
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
                .post(format!("{WAVE_BASE}/_darude/wave/appendBlip"))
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

    fn watch(
        &mut self,
        params: wave_v1::WatchParams,
        mut results: wave_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        let (wave_id, notify_hook) = pry!((|| {
            let req = params.get()?.get_req()?;
            let wave_id = req.get_wave_id()?.to_str()?.to_string();
            let hook = req
                .get_notify_me()
                .get_as_capability::<darude_runtime::persistent::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((wave_id, hook))
        })());
        let scope = WatchScope {
            wave_id,
            participant: self.participant.clone(),
        };
        let inner = self.inner.clone();
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // Seed the baseline from the scope's current state so a
            // fresh watch doesn't fire on its first poll — the caller
            // just read (or is about to read) the present; only changes
            // past THIS moment are news.
            let baseline = probe_signal(&inner, &scope.participant, &scope.wave_id).await?;
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let tok = watches.register(notify_hook, scope, baseline).await?;
            let watch_cap: wave_v1::watch::Client =
                capnp_rpc::new_client(WatchImpl { token: tok, watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

/// The `Watch` cap returned by `watch()`: `stop()` forgets the saved Trigger
/// and drops the bridge's watch row. Idempotent.
struct WatchImpl {
    token: String,
    watches: Watches,
}

impl wave_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: wave_v1::watch::StopParams,
        _results: wave_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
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

/// Walk the search envelope defensively — Wave's older releases vary
/// between top-level and `data:`-wrapped responses. Returns
/// (numResults, digests).
fn parse_search_results(json: &serde_json::Value) -> (u32, Vec<WaveDigest>) {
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
    (num_results, digests)
}

fn write_search_results(
    json: &serde_json::Value,
    out: wave_v1::search_results::Builder,
) -> Result<(), capnp::Error> {
    let (num_results, digests) = parse_search_results(json);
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

// /_darude/wave/fetchWave response — the servlet runs robot.fetchWave
// in-process and flattens the wavelet + per-blip view (text in API
// coordinates, rich-text annotations over that text) into this shape.
#[derive(Deserialize, Default)]
#[allow(non_snake_case)]
struct WireWaveView {
    #[serde(default)]
    title: String,
    #[serde(default)]
    participants: Vec<String>,
    #[serde(default)]
    blips: Vec<WireBlip>,
}

#[derive(Deserialize, Default)]
#[allow(non_snake_case)]
struct WireBlip {
    #[serde(default)]
    blipId: String,
    #[serde(default)]
    parentBlipId: String,
    #[serde(default)]
    creator: String,
    #[serde(default)]
    lastModified: u64,
    #[serde(default)]
    text: String,
    #[serde(default)]
    annotations: Vec<WireAnnotation>,
}

#[derive(Deserialize, Default)]
struct WireAnnotation {
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    start: u32,
    #[serde(default)]
    end: u32,
}

async fn fetch_wave_view(
    inner: &Inner,
    participant: &str,
    wave_id: &str,
) -> Result<WireWaveView, capnp::Error> {
    inner
        .http
        .post(format!("{WAVE_BASE}/_darude/wave/fetchWave"))
        .header("X-Darude-Username", participant)
        .json(&serde_json::json!({ "waveId": wave_id }))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| capnp::Error::failed(format!("wave fetchWave: {e}")))?
        .json()
        .await
        .map_err(|e| capnp::Error::failed(format!("wave fetchWave parse: {e}")))
}

/// GET Wave's search servlet as the given participant and hand back
/// the raw JSON envelope (write_search_results / parse_search_results
/// deal with the version-dependent wrapping).
async fn fetch_search_json(
    inner: &Inner,
    participant: &str,
    query: &str,
    offset: u32,
    limit: u32,
) -> Result<serde_json::Value, capnp::Error> {
    let url = format!(
        "{WAVE_BASE}/search/?query={}&index={}&numResults={}",
        urlencoding::encode(query),
        offset,
        limit
    );
    inner
        .http
        .get(&url)
        .header("X-Darude-Username", participant)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| capnp::Error::failed(format!("wave search: {e}")))?
        .json()
        .await
        .map_err(|e| capnp::Error::failed(format!("wave search parse: {e}")))
}

// --- Durable-watch change probe --------------------------------------
//
// Both watch shapes reduce to one monotonic signal: the freshest
// lastModified (unix millis) visible in the watch's scope, read AS the
// watch's participant so the probe sees exactly what the cap holder
// could. The poller fires when the signal advances past the cursor;
// the Sink drains by re-reading via search/getWave.

/// Max digest lastModified on one search page. SearchServlet reports
/// the wave-level modification time per digest, so any committed delta
/// (blip edit, participant change, new wave) advances it.
fn max_digest_last_modified(json: &serde_json::Value) -> i64 {
    parse_search_results(json)
        .1
        .iter()
        .map(|d| d.lastModified as i64)
        .max()
        .unwrap_or(0)
}

/// Max blip lastModified in one wave's fetchWave view. Every document
/// op (append, annotate, markup) bumps the touched blip's timestamp.
fn max_blip_last_modified(view: &WireWaveView) -> i64 {
    view.blips
        .iter()
        .map(|b| b.lastModified as i64)
        .max()
        .unwrap_or(0)
}

/// Read the change signal for one watch scope: the wave's own blip
/// timestamps when it names a wave, else the participant's inbox
/// (empty search query == inbox, same default the search method
/// documents).
async fn probe_signal(
    inner: &Inner,
    participant: &str,
    wave_id: &str,
) -> Result<i64, capnp::Error> {
    if wave_id.is_empty() {
        let json = fetch_search_json(inner, participant, "", 0, WATCH_SEARCH_LIMIT).await?;
        Ok(max_digest_last_modified(&json))
    } else {
        let view = fetch_wave_view(inner, participant, wave_id).await?;
        Ok(max_blip_last_modified(&view))
    }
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
        .post(format!("{WAVE_BASE}/_darude/wave/events"))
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
                        dispatch_event(&subscriber, data).await?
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
        .post(format!("{WAVE_BASE}/_darude/wave/events"))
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
                        dispatch_listen_event(&listener, data).await?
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

        // Durable watches: persisted rows reload cap-less; each is
        // re-armed from ctx.restored at the next handshake. The poller
        // re-reads each watch's scope (wave view or inbox search) as
        // the watch's participant and fires on a lastModified advance.
        let watches: Watches =
            WatchSet::load("wave.changed", darude_runtime::watch::default_run_dir());
        {
            let inner = inner.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                WATCH_POLL_INTERVAL,
                move |scope: WatchScope, cursor| {
                    let inner = inner.clone();
                    async move {
                        let signal = probe_signal(&inner, &scope.participant, &scope.wave_id)
                            .await
                            .map_err(|e| anyhow!("{e}"))?;
                        Ok((signal > cursor).then(|| Hit::cursor(signal)))
                    }
                },
            ));
        }

        // platformd dials our session.sock per (principal, rights).
        // The factory builds a fresh WaveBridge bound to the
        // principal's username so every call attributes to the
        // right user.
        let factory_inner = inner.clone();
        let factory_watches = watches.clone();
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |mut ctx: SessionContext| {
                let factory_inner = factory_inner.clone();
                let watches = factory_watches.clone();
                Box::pin(async move {
                    // Wave's auth filter is keyed by username string;
                    // fall back to display_name when username is blank
                    // (anonymous sessions still need *some* participant
                    // id, and Wave will auto-create the account).
                    let participant = if !ctx.principal.username.is_empty() {
                        ctx.principal.username.clone()
                    } else if !ctx.principal.display_name.is_empty() {
                        ctx.principal.display_name.clone()
                    } else {
                        DEFAULT_PARTICIPANT.to_string()
                    };

                    // Mutating methods require an explicit `mutate` right;
                    // a `read`-only cap gets a read-only view. "owner"
                    // (the supervisor's owner-session grant) implies
                    // mutate.
                    let can_mutate = rights::allows(&ctx.rights, "mutate");

                    // Re-arm: the platform re-vends a durable Trigger per
                    // saved token (Mechanism 2 in docs/durable-held-caps.md).
                    // Bind each back to its watch.
                    // PULL-FIRST re-arm (docs/self-discovery.md step 5):
                    // re-derive each saved token's durable Trigger via
                    // Self.restore. The pushed `restored` re-vend below
                    // stays as the fallback until every consumer is
                    // migrated and the push arm is deleted.
                    if let Some(sc) =
                        ctx.requires.take::<darude_runtime::self_::Client>("self")
                    {
                        watches.rearm_from_self(&sc).await;
                    }
                    watches.rearm(&mut ctx.restored);

                    let bridge = WaveBridge {
                        inner: factory_inner,
                        participant,
                        can_mutate,
                        watches,
                    };
                    let cap: wave_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "wave.v1",
                        cap.into_client_hook(),
                        <wave_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        WAVE_V1_SCHEMA.to_vec(),
                    ))
                })
            });
        tracing::info!("wave-bridge: ready");
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow::anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_signal_handles_both_search_envelopes() {
        // Newer Wave: data:-wrapped.
        let wrapped = serde_json::json!({
            "data": { "searchResults": {
                "numResults": 2,
                "digests": [
                    { "waveId": "local.net!w+a", "lastModified": 1700000001000u64 },
                    { "waveId": "local.net!w+b", "lastModified": 1700000005000u64 },
                ],
            }},
        });
        assert_eq!(max_digest_last_modified(&wrapped), 1_700_000_005_000);
        // Older Wave: top-level searchResults.
        let flat = serde_json::json!({
            "searchResults": {
                "numResults": 1,
                "digests": [ { "waveId": "local.net!w+c", "lastModified": 42u64 } ],
            },
        });
        assert_eq!(max_digest_last_modified(&flat), 42);
        // Empty/missing digests -> 0 (never advances a seeded cursor).
        assert_eq!(max_digest_last_modified(&serde_json::json!({})), 0);
    }

    #[test]
    fn blip_signal_is_max_last_modified() {
        let view: WireWaveView = serde_json::from_value(serde_json::json!({
            "title": "t",
            "participants": ["alice@local.net"],
            "blips": [
                { "blipId": "b+1", "lastModified": 1700000001000u64, "text": "\nhi" },
                { "blipId": "b+2", "lastModified": 1700000009000u64, "text": "\nyo" },
                { "blipId": "b+3" },
            ],
        }))
        .unwrap();
        assert_eq!(max_blip_last_modified(&view), 1_700_000_009_000);
        // A blipless wave reads as signal 0 until its first edit.
        let empty: WireWaveView = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(max_blip_last_modified(&empty), 0);
    }
}
