// forgejo-git-shim — standalone tool: dial a forgejo grain's session
// socket, obtain the per-repo `forgejo.v1` cap, and serve it as a local
// git smart-HTTP endpoint so unmodified `git` can clone/fetch/push
// through the cap.
//
// This is the *dial* variant (acts as the session client, self-asserting
// principal/rights from env) — handy for testing against a forgejo-bridge
// directly. Inside a workspace/devcontainer grain the cap arrives the
// other way, via the grain's slot wiring; that path is the
// `workspace-init` sidecar, which reuses this crate's `serve`/`handle`
// core (see crates/apps/workspace-init).
//
// GRAVEYARD (docs/grain-abi-v2.md, stage 3): grains no longer bind a
// session.sock — the v1 session ABI this dev tool dials is retired, so
// this binary has nothing to talk to in a stage-3 platform. It keeps
// compiling as a reference v1 *client* (and for the shared lib), but
// the production path is workspace-init; a future rewrite would speak
// the platform HTTP/API surface instead.

use anyhow::{anyhow, Context, Result};
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use darude_forgejo_git_shim::{forgejo_v1, serve, RepoEntry, Repos};
use darude_wire::session_capnp::session_bootstrap;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

struct Config {
    session_socket: String,
    listen: String,
    principal: String,
    display_name: String,
    rights: Vec<String>,
}

impl Config {
    fn from_env_args() -> Result<Self> {
        let session_socket = std::env::args()
            .nth(1)
            .or_else(|| std::env::var("FORGEJO_SESSION_SOCKET").ok())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow!("usage: forgejo-git-shim <session-socket> (or FORGEJO_SESSION_SOCKET)")
            })?;
        let listen =
            std::env::var("GIT_SHIM_LISTEN").unwrap_or_else(|_| "127.0.0.1:9419".to_string());
        let principal =
            std::env::var("DARUDE_PRINCIPAL").unwrap_or_else(|_| "anonymous".to_string());
        let display_name =
            std::env::var("DARUDE_PRINCIPAL_NAME").unwrap_or_else(|_| principal.clone());
        let rights = std::env::var("DARUDE_RIGHTS")
            .unwrap_or_else(|_| "read".to_string())
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Ok(Self { session_socket, listen, principal, display_name, rights })
    }
}

/// Dial the forgejo grain, handshake, and return the forgejo.v1 cap.
async fn connect_forgejo(cfg: &Config) -> Result<forgejo_v1::Client> {
    let stream = tokio::net::UnixStream::connect(&cfg.session_socket)
        .await
        .with_context(|| format!("connect {}", cfg.session_socket))?;
    let (read, write) = stream.into_split();
    let network = twoparty::VatNetwork::new(
        futures::io::BufReader::new(read.compat()),
        futures::io::BufWriter::new(write.compat_write()),
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    );
    let mut rpc = RpcSystem::new(Box::new(network), None);
    let boot: session_bootstrap::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
    tokio::task::spawn_local(async move {
        if let Err(e) = rpc.await {
            tracing::warn!("git-shim: session rpc ended: {e}");
        }
    });

    let mut req = boot.handshake_request();
    {
        let mut b = req.get();
        {
            let mut pr = b.reborrow().init_principal();
            pr.set_username(&cfg.principal);
            pr.set_display_name(&cfg.display_name);
        }
        {
            let mut r = b.reborrow().init_rights(cfg.rights.len() as u32);
            for (i, right) in cfg.rights.iter().enumerate() {
                r.set(i as u32, right.as_str());
            }
        }
        b.reborrow().init_requires(0);
    }
    let reply = req.send().promise.await.context("handshake")?;
    let provides = reply.get()?.get_provides()?;
    for i in 0..provides.len() {
        let e = provides.get(i);
        if e.get_name()?.to_str()? == "forgejo.v1" {
            return Ok(e.get_cap().get_as_capability()?);
        }
    }
    Err(anyhow!("grain did not provide forgejo.v1"))
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let cfg = Config::from_env_args()?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let forgejo = connect_forgejo(&cfg).await?;
        tracing::info!(
            socket = %cfg.session_socket,
            principal = %cfg.principal,
            rights = %cfg.rights.join(","),
            "git-shim: got forgejo.v1 cap"
        );
        // One repo, dialed directly — path-agnostic routing (clone from
        // any path on the listener).
        let repos = Repos::new();
        repos.replace(vec![RepoEntry {
            name: "repo".to_string(),
            default_branch: String::new(),
            clone_url: format!("http://{}/repo.git", cfg.listen),
            cap: forgejo,
        }]);

        let listener = tokio::net::TcpListener::bind(&cfg.listen)
            .await
            .with_context(|| format!("bind {}", cfg.listen))?;
        tracing::info!(listen = %cfg.listen, "git-shim: serving git smart-HTTP");
        println!("forgejo-git-shim: clone from http://{}/repo.git", cfg.listen);
        serve(listener, repos).await
    })
}
