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
use capnp::capability::Promise;
use capnp_rpc::pry;
use darude_runtime::connect_to_platform;
use darude_wire::wave_v1_capnp::wave_v1;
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
        let bridge = WaveBridge {
            inner: inner.clone(),
            participant: DEFAULT_PARTICIPANT.into(),
        };
        let bridge_client: wave_v1::Client = capnp_rpc::new_client(bridge);
        use capnp::capability::FromClientHook;
        let provides = vec![("wave.v1".to_string(), bridge_client.into_client_hook())];
        let (_requires, _handle) = connect_to_platform(provides)
            .await
            .map_err(|e| anyhow::anyhow!("bootstrap: {e}"))?;
        tracing::info!("wave-bridge: ready (wave.v1 provided)");
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
