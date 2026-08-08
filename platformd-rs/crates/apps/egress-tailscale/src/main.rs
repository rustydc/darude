// egress-tailscale — an egress PROVIDER grain that reaches the user's own
// Tailscale/Headscale tailnet (docs/egress-providers.md, docs/tailnet-egress.md).
//
// Route another grain's egress through this one (shell → egress tab) and it
// reaches the user's tailnet peers — a home NAS, a homelab box behind NAT —
// with no port-forward and no public exposure. Admin-free: the user's own
// auth key joins the user's own tailnet.
//
// Two faces, exactly like egress-filter:
//   - egress-out.sock  — the data plane (crate::proxy). Each CONNECT is
//                        dialed over the tailnet via `Device::dial_tcp`;
//                        each ASSOCIATE (the platform proxy's UDP verb)
//                        relays datagrams via a tailnet-side UDP socket.
//   - http.sock        — the config UI (paste an auth key, pick a control
//                        server, connect) and the readiness signal.
//
// Pure Rust on a VENDORED FORK of tailscale-rs (GeiserX): the fork routes
// tailscale's own control + DERP TCP dials through the grain's HTTP CONNECT
// proxy (vendor/geiserx_ts_* + the workspace `[patch.crates-io]`), because a
// sandboxed grain's only egress is that proxy. Userspace netstack, no TUN,
// no CAP_NET_ADMIN.
//
// SECURITY: tailscale-rs is EXPERIMENTAL and its crypto is UNAUDITED — the
// upstream README says to assume traffic could be exposed in the clear. This
// grain is opt-in and labeled as such in the UI; do not route sensitive
// traffic through it until tailscale-rs has been audited.

mod proxy;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tailscale::{Config, Device};
use tokio::sync::RwLock;

use proxy::SharedServer;

/// Owner-set connection settings, persisted as JSON in the state dir. The
/// auth key is the only required field; leaving `control_url` empty targets
/// the public Tailscale control plane, a non-empty value targets a
/// self-hosted Headscale (or other control server).
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct Settings {
    #[serde(default)]
    auth_key: String,
    #[serde(default)]
    control_url: String,
    #[serde(default)]
    hostname: String,
    /// Optional exit node: a peer that advertises a default route
    /// (`tailscale up --advertise-exit-node`). Empty = reach tailnet
    /// peers only (the leaf default). Set to an exit node's tailnet IP
    /// or MagicDNS name and this grain routes PUBLIC internet traffic —
    /// TCP and UDP alike — out through that peer's origin, so a routed
    /// consumer reaches the public internet from the exit node's IP,
    /// not the platform host's. This is the full-tunnel path that makes
    /// public UDP over the tailnet work (a plain leaf reaches only
    /// tailnet-local addresses).
    #[serde(default)]
    exit_node: String,
}

impl Settings {
    fn path(state_dir: &str) -> PathBuf {
        PathBuf::from(state_dir).join("settings.json")
    }

    fn load(state_dir: &str) -> Settings {
        std::fs::read_to_string(Self::path(state_dir))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, state_dir: &str) -> Result<()> {
        std::fs::write(Self::path(state_dir), serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    fn configured(&self) -> bool {
        !self.auth_key.trim().is_empty()
    }
}

/// Shared connection status, surfaced in the config UI so an owner can tell
/// whether the node actually joined (a failed join otherwise looks like a
/// silent no-op — the same class of bug we hit routing through egress-filter).
#[derive(Clone)]
enum Status {
    /// No auth key configured yet.
    Idle,
    /// A join is in flight.
    Connecting,
    /// Joined; the tailnet IPv4 the node was assigned.
    Connected { ipv4: String },
    /// The last join attempt failed.
    Failed { error: String },
}

impl Status {
    fn label(&self) -> String {
        match self {
            Status::Idle => "not configured".into(),
            Status::Connecting => "connecting…".into(),
            // Say "relayed" plainly: peer traffic goes through DERP, always,
            // and an owner expecting direct paths would otherwise see only an
            // unexplained throughput ceiling. The config page explains why.
            Status::Connected { ipv4 } => format!("connected as {ipv4} (DERP-relayed)"),
            Status::Failed { error } => format!("failed: {error}"),
        }
    }
}

type SharedStatus = Arc<RwLock<Status>>;

/// The run dir (where the platform bind-mounts our sockets). Derived from
/// the session-socket env, else the sandbox default.
fn run_dir() -> PathBuf {
    std::env::var("DARUDE_SESSION_SOCKET")
        .ok()
        .and_then(|s| PathBuf::from(s).parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("/darude/run"))
}

/// Build a tailscale `Device` from the owner's settings and register it on
/// the tailnet. The node key persists in the state dir so a restart rejoins
/// as the same node rather than churning a fresh ephemeral peer.
async fn connect(settings: &Settings, state_dir: &str) -> Result<Device> {
    let mut config = Config::default_with_key_file(PathBuf::from(state_dir).join("ts_node_key.json"))
        .await
        .map_err(|e| anyhow::anyhow!("load key file: {e}"))?;

    let control = settings.control_url.trim();
    if !control.is_empty() {
        config.control_server_url =
            url::Url::parse(control).map_err(|e| anyhow::anyhow!("control url: {e}"))?;
    }
    let hostname = settings.hostname.trim();
    config.requested_hostname = Some(if hostname.is_empty() {
        "darude-egress".to_string()
    } else {
        hostname.to_string()
    });
    // Leaf node: never accept subnet routes and never advertise ourselves as
    // an exit node — this grain reaches peers, it does not reshape the tailnet.
    config.accept_routes = false;
    config.advertise_exit_node = false;
    // Optional full-tunnel: routing through an exit node installs that
    // peer's advertised default route (`0.0.0.0/0`), so public
    // internet traffic — TCP dials and UDP associations both — egresses
    // via the exit node's origin IP instead of being dropped as
    // un-routed. Independent of accept_routes (the default route rides
    // the exit-node selection, not the subnet-route accept). The
    // selector parses infallibly: an IP literal → Ip, anything else →
    // MagicDNS Name, re-resolved against the live peer set on each
    // netmap change. A typo'd/absent exit node resolves to nothing and
    // fails closed (public traffic dropped, tailnet peers still
    // reachable).
    let exit = settings.exit_node.trim();
    if !exit.is_empty() {
        config.exit_node = Some(exit.parse().expect("ExitNodeSelector::from_str is infallible"));
    }
    // Ephemeral so an abandoned grain's node reaps itself from the tailnet
    // instead of lingering as a stale peer (default, set explicitly).
    config.ephemeral = true;

    Device::new(&config, Some(settings.auth_key.trim().to_string()))
        .await
        .map_err(|e| anyhow::anyhow!("join tailnet: {e}"))
}

/// Run a join attempt, publishing the outcome to `status` and, on success,
/// the live `Device` to `server`.
async fn attempt_connect(
    settings: Settings,
    state_dir: String,
    server: SharedServer,
    status: SharedStatus,
) {
    *status.write().await = Status::Connecting;
    match connect(&settings, &state_dir).await {
        Ok(dev) => {
            let ipv4 = match dev.ipv4_addr().await {
                Ok(ip) => ip.to_string(),
                Err(e) => format!("(ip pending: {e})"),
            };
            tracing::info!(%ipv4, "egress-tailscale: joined tailnet");
            *server.write().await = Some(Arc::new(dev));
            *status.write().await = Status::Connected { ipv4 };
        }
        Err(e) => {
            tracing::error!("egress-tailscale: join failed: {e}");
            *server.write().await = None;
            *status.write().await = Status::Failed { error: e.to_string() };
        }
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // tailscale-rs refuses to run without this opt-in — it gates the
    // unaudited-crypto experiment. Set before any Device is built.
    if std::env::var("TS_RS_EXPERIMENT").is_err() {
        std::env::set_var("TS_RS_EXPERIMENT", "this_is_unstable_software");
    }

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async {
        let state_dir =
            std::env::var("DARUDE_STATE_DIR").unwrap_or_else(|_| "/darude/state".into());
        let _ = std::fs::create_dir_all(&state_dir);

        let server: SharedServer = Arc::new(RwLock::new(None));
        let status: SharedStatus = Arc::new(RwLock::new(Status::Idle));

        // The data plane: the forward proxy on egress-out.sock. It answers
        // 503 until a node has joined, so a consumer routed here before the
        // owner pastes a key gets a clear "not connected yet", not a hang.
        {
            let sock = run_dir().join("egress-out.sock");
            let server = server.clone();
            tokio::spawn(async move {
                if let Err(e) = proxy::serve(&sock, server).await {
                    tracing::error!("egress-tailscale: forward proxy ended: {e}");
                }
            });
        }

        // If an auth key was already persisted, rejoin at boot.
        let settings = Settings::load(&state_dir);
        if settings.configured() {
            tokio::spawn(attempt_connect(
                settings,
                state_dir.clone(),
                server.clone(),
                status.clone(),
            ));
        }
        tracing::info!("egress-tailscale: ready");

        // The config UI on http.sock (readiness signal), served last.
        if let Ok(socket) = std::env::var("DARUDE_HTTP_SOCKET") {
            config_ui::serve(socket, state_dir, server, status).await?;
        } else {
            std::future::pending::<()>().await;
        }
        Ok::<(), anyhow::Error>(())
    })
}

mod config_ui {
    use std::sync::Arc;

    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Method, Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;

    use crate::proxy::SharedServer;
    use crate::{attempt_connect, SharedStatus, Settings};

    fn has_write(req: &Request<Incoming>) -> bool {
        req.headers()
            .get("x-darude-permissions")
            .and_then(|v| v.to_str().ok())
            .map(|s| {
                s.split(',')
                    .map(|p| p.trim())
                    .any(|p| p == "owner" || p == "edit" || p == "admin")
            })
            .unwrap_or(false)
    }

    fn esc(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }

    fn page(settings: &Settings, status_label: &str) -> String {
        // The auth key is a secret; never echo it back. Show only whether one
        // is set, and let the owner overwrite it.
        let key_note = if settings.configured() {
            "an auth key is set — paste a new one to replace it, or leave blank to keep it"
        } else {
            "paste a Tailscale/Headscale auth key to join your tailnet"
        };
        format!(
            r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Tailnet egress</title>
<style>
 body {{ font-family: system-ui, sans-serif; max-width: 40rem; margin: 3rem auto; padding: 0 1rem; }}
 label {{ display: block; margin: .9rem 0 .2rem; font-weight: 600; }}
 input {{ width: 100%; padding: .5rem; font: inherit; box-sizing: border-box; }}
 button {{ margin-top: 1rem; padding: .5rem 1rem; font: inherit; }}
 .muted {{ color: #5f6368; font-size: .9rem; }}
 .status {{ margin: .6rem 0; padding: .5rem .7rem; background: #f1f3f4; border-radius: 6px; font: 13px monospace; }}
 .banner {{ border: 2px solid #b3261e; background: #fce8e6; color: #7a1c14;
           padding: .8rem 1rem; border-radius: 8px; margin-bottom: 1.4rem; }}
 .banner b {{ display: block; margin-bottom: .3rem; }}
 #result {{ margin-top: .6rem; }}
</style></head><body>
 <h1>Tailnet egress</h1>
 <div class="banner">
   <b>⚠ Experimental — unaudited cryptography</b>
   This provider joins your tailnet with a pure-Rust Tailscale implementation
   (tailscale-rs) whose crypto has <em>not</em> been audited. Conservatively,
   assume traffic routed through it could be exposed. Use it for convenience and
   testing against your own tailnet — not for anything sensitive.
 </div>
 <p class="muted">Route another grain's egress through this one (shell → egress
 tab) and it reaches your tailnet peers — a home NAS, a homelab box behind NAT —
 with no port-forward. Your own key, your own tailnet; no platform admin needed.</p>

 <div class="status">status: {status}</div>
 <p class="muted"><strong>Peer traffic is relayed, not peer-to-peer.</strong>
 Tailscale normally hole-punches a direct UDP path between peers. This grain
 cannot: it runs in an empty network namespace whose only route out is the
 platform's proxy, so there is no socket to hole-punch from and no external
 endpoint to advertise. Everything rides DERP over TCP.
 <br><br>
 That costs latency and throughput on every tailnet connection — fine for SSH,
 config fetches and API calls, poor for bulk transfer. It does <em>not</em> cost
 confidentiality: DERP relays ciphertext, and the WireGuard keys are
 endpoint-to-endpoint, so the relay carries opaque bytes.</p>

 <label for="key">Auth key</label>
 <input id="key" type="password" placeholder="tskey-auth-…" autocomplete="off">
 <div class="muted">{key_note}</div>

 <label for="control">Control server URL <span class="muted">(optional)</span></label>
 <input id="control" value="{control}" placeholder="https://controlplane.tailscale.com (leave blank for Tailscale)">
 <div class="muted">Set this to your Headscale URL to join a self-hosted control server.</div>

 <label for="hostname">Node hostname <span class="muted">(optional)</span></label>
 <input id="hostname" value="{hostname}" placeholder="darude-egress">

 <label for="exit">Exit node <span class="muted">(optional)</span></label>
 <input id="exit" value="{exit_node}" placeholder="100.x.y.z or magicdns-name">
 <div class="muted">Leave blank to reach tailnet peers only. Set an exit
 node's IP or name to route <em>public</em> internet traffic (TCP and UDP)
 out through that peer — the full-tunnel path, and the only way public UDP
 leaves over the tailnet.</div>

 <div><button id="save">Connect</button></div>
 <div id="result"></div>
<script>
 const result = document.getElementById("result");
 document.getElementById("save").addEventListener("click", async () => {{
   result.textContent = "connecting…";
   const body = {{
     auth_key: document.getElementById("key").value,
     control_url: document.getElementById("control").value,
     hostname: document.getElementById("hostname").value,
     exit_node: document.getElementById("exit").value,
   }};
   const r = await fetch("api/connect", {{ method: "POST",
     headers: {{ "content-type": "application/json" }},
     body: JSON.stringify(body) }});
   result.textContent = r.ok ? "Joining… reload to see status." : "Failed: " + (await r.text());
 }});
</script>
</body></html>
"#,
            status = esc(status_label),
            control = esc(&settings.control_url),
            hostname = esc(&settings.hostname),
            exit_node = esc(&settings.exit_node),
        )
    }

    fn full(b: impl Into<Bytes>) -> Full<Bytes> {
        Full::new(b.into())
    }

    fn reply(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
        Response::builder()
            .status(status)
            .header("content-type", "text/plain; charset=utf-8")
            .body(full(msg.to_string()))
            .unwrap()
    }

    #[derive(serde::Deserialize)]
    struct ConnectReq {
        #[serde(default)]
        auth_key: String,
        #[serde(default)]
        control_url: String,
        #[serde(default)]
        hostname: String,
        #[serde(default)]
        exit_node: String,
    }

    struct Ctx {
        state_dir: String,
        server: SharedServer,
        status: SharedStatus,
    }

    async fn handle(
        ctx: Arc<Ctx>,
        req: Request<Incoming>,
    ) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
        let method = req.method().clone();
        let path = req.uri().path().to_string();

        if method == Method::GET && (path == "/" || path == "/index.html") {
            let settings = Settings::load(&ctx.state_dir);
            let label = ctx.status.read().await.label();
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/html; charset=utf-8")
                .body(full(page(&settings, &label)))
                .unwrap());
        }
        if method == Method::GET && path == "/api/status" {
            let settings = Settings::load(&ctx.state_dir);
            let body = serde_json::json!({
                "status": ctx.status.read().await.label(),
                "configured": settings.configured(),
                "control_url": settings.control_url,
                "hostname": settings.hostname,
                "exit_node": settings.exit_node,
            })
            .to_string();
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(full(body))
                .unwrap());
        }
        if method == Method::POST && path == "/api/connect" {
            if !has_write(&req) {
                return Ok(reply(StatusCode::FORBIDDEN, "edit permission required"));
            }
            let body = match req.collect().await {
                Ok(b) => b.to_bytes(),
                Err(_) => return Ok(reply(StatusCode::BAD_REQUEST, "bad body")),
            };
            let incoming: ConnectReq = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => return Ok(reply(StatusCode::BAD_REQUEST, &format!("bad json: {e}"))),
            };
            // Preserve the existing auth key when the field is left blank (the
            // page never echoes the secret back, so a blank means "keep").
            let mut settings = Settings::load(&ctx.state_dir);
            if !incoming.auth_key.trim().is_empty() {
                settings.auth_key = incoming.auth_key.trim().to_string();
            }
            settings.control_url = incoming.control_url.trim().to_string();
            settings.hostname = incoming.hostname.trim().to_string();
            settings.exit_node = incoming.exit_node.trim().to_string();

            if !settings.configured() {
                return Ok(reply(StatusCode::BAD_REQUEST, "an auth key is required"));
            }
            if let Err(e) = settings.save(&ctx.state_dir) {
                return Ok(reply(StatusCode::INTERNAL_SERVER_ERROR, &format!("persist: {e}")));
            }
            tokio::spawn(attempt_connect(
                settings,
                ctx.state_dir.clone(),
                ctx.server.clone(),
                ctx.status.clone(),
            ));
            return Ok(reply(StatusCode::OK, "connecting"));
        }
        Ok(reply(StatusCode::NOT_FOUND, "not found"))
    }

    pub async fn serve(
        socket_path: String,
        state_dir: String,
        server: SharedServer,
        status: SharedStatus,
    ) -> anyhow::Result<()> {
        let _ = std::fs::remove_file(&socket_path);
        let listener = tokio::net::UnixListener::bind(&socket_path)?;
        tracing::info!("egress-tailscale: config UI on {socket_path}");
        let ctx = Arc::new(Ctx { state_dir, server, status });
        loop {
            let (stream, _) = listener.accept().await?;
            let ctx = ctx.clone();
            let io = TokioIo::new(stream);
            tokio::spawn(async move {
                if let Err(e) = http1::Builder::new()
                    .serve_connection(io, service_fn(move |req| handle(ctx.clone(), req)))
                    .await
                {
                    tracing::debug!("egress-tailscale config UI conn: {e}");
                }
            });
        }
    }
}
