// Grain-side SessionBootstrap server.
//
// The grain creates a UDS listener at `DARUDE_SESSION_SOCKET` and
// runs an accept loop. Each accepted connection runs its own
// capnp-rpc RpcSystem with a `SessionBootstrap` as the bootstrap
// cap. platformd dials per session — one connection per (Principal,
// rights) tuple.
//
// The grain provides a `SessionFactory` closure: given a Principal
// + rights, it returns the list of provides scoped to that session
// (typically a fresh set of Server impls constructed with the
// principal + rights as construction-time data, so calls on those
// caps see the ambient session as plain fields).
//
// This is the inversion of `connect_to_platform`: that helper has
// the grain dialing platformd for requires; this one has the grain
// accepting from platformd for per-session provides. Both run
// concurrently on the same LocalSet for the grain's process
// lifetime.

use anyhow::{anyhow, Context, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp::private::capability::ClientHook;
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use capnp_rpc::pry;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::rc::Rc;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

pub use darude_wire::principal_capnp::principal;
pub use darude_wire::session_capnp::session_bootstrap;

/// One session's provides. The factory returns this from its
/// closure; serve_sessions feeds the entries into the handshake
/// response.
#[derive(Default)]
pub struct SessionProvides {
    pub entries: Vec<(String, Box<dyn ClientHook>)>,
}

impl SessionProvides {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn add(mut self, name: impl Into<String>, hook: Box<dyn ClientHook>) -> Self {
        self.entries.push((name.into(), hook));
        self
    }
}

/// The Principal struct the factory receives, as plain Rust strings.
/// Mirrors the schema's Principal — the helper does the wire
/// extraction once so each grain doesn't have to.
#[derive(Debug, Clone, Default)]
pub struct PrincipalInfo {
    pub username: String,
    pub display_name: String,
}

impl PrincipalInfo {
    /// `display_name`, falling back to `username` when blank. Useful
    /// for backends (wave) that need a human-readable handle.
    pub fn display(&self) -> &str {
        if self.display_name.is_empty() {
            &self.username
        } else {
            &self.display_name
        }
    }
}

/// Factory closure: takes a session's Principal + rights, returns
/// a future that yields the provides that session should see. The
/// grain typically constructs fresh Server impls here (one per
/// provided interface), each holding the principal + rights as
/// their own state so method dispatch sees them as ambient data.
///
/// Async so grains that need to do setup work per session (open a
/// backend WebSocket, hit a sub-service, etc) can do it before the
/// handshake reply lands. The factory runs inside the
/// SessionBootstrap.handshake Promise so blocking it just delays
/// that one session's first method call — other sessions stay
/// independent.
///
/// Rights filtering is the factory's job — the grain knows which
/// interfaces honor which rights. The platform passes the grant's
/// rights verbatim; the factory decides what to include.
pub type SessionFactory = Rc<
    dyn Fn(
            PrincipalInfo,
            Vec<String>,
        ) -> Pin<Box<dyn Future<Output = Result<SessionProvides>>>>
        + 'static,
>;

/// Listen on `DARUDE_SESSION_SOCKET` for SessionBootstrap dials
/// from platformd, run an RpcSystem per accepted connection. Each
/// connection's handshake invokes `factory` with the session's
/// principal + rights and replies with the resulting provides.
///
/// Returns when the listener fails (typically when the process is
/// shutting down). Apps usually spawn_local this on their LocalSet
/// and let it run for the process's lifetime.
pub async fn serve_sessions(factory: SessionFactory) -> Result<()> {
    let socket_path = std::env::var("DARUDE_SESSION_SOCKET")
        .map_err(|_| anyhow!("serve_sessions: DARUDE_SESSION_SOCKET not set"))?;
    serve_sessions_at(Path::new(&socket_path), factory).await
}

pub async fn serve_sessions_at(socket_path: &Path, factory: SessionFactory) -> Result<()> {
    let _ = std::fs::remove_file(socket_path);
    let listener = tokio::net::UnixListener::bind(socket_path)
        .with_context(|| format!("bind {}", socket_path.display()))?;
    tracing::info!(socket = %socket_path.display(), "serve_sessions: listening");
    loop {
        let (stream, _) = listener.accept().await?;
        let factory = factory.clone();
        tokio::task::spawn_local(async move {
            if let Err(e) = run_one_connection(stream, factory).await {
                tracing::warn!("serve_sessions: connection ended: {e}");
            }
        });
    }
}

async fn run_one_connection(
    stream: tokio::net::UnixStream,
    factory: SessionFactory,
) -> Result<()> {
    let (read, write) = stream.into_split();
    let network = twoparty::VatNetwork::new(
        futures::io::BufReader::new(read.compat()),
        futures::io::BufWriter::new(write.compat_write()),
        // We're the server side from the dialer's perspective.
        rpc_twoparty_capnp::Side::Server,
        Default::default(),
    );
    let bootstrap_impl = SessionBootstrapImpl { factory };
    let bootstrap_client: session_bootstrap::Client = capnp_rpc::new_client(bootstrap_impl);
    let rpc_system = RpcSystem::new(
        Box::new(network),
        Some(capnp::capability::Client::new(bootstrap_client.into_client_hook())),
    );
    rpc_system.await?;
    Ok(())
}

struct SessionBootstrapImpl {
    factory: SessionFactory,
}

impl session_bootstrap::Server for SessionBootstrapImpl {
    fn handshake(
        &mut self,
        params: session_bootstrap::HandshakeParams,
        mut results: session_bootstrap::HandshakeResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        // Pull the Principal off the wire into plain strings.
        let principal_reader = pry!(p.get_principal());
        let username = pry!(pry!(principal_reader.get_username()).to_str()).to_string();
        let display_name = pry!(pry!(principal_reader.get_display_name()).to_str()).to_string();
        let principal = PrincipalInfo { username, display_name };
        // Rights list.
        let rights_reader = pry!(p.get_rights());
        let mut rights = Vec::with_capacity(rights_reader.len() as usize);
        for i in 0..rights_reader.len() {
            let r = pry!(pry!(rights_reader.get(i)).to_str()).to_string();
            rights.push(r);
        }
        tracing::debug!(
            user = %principal.username, rights = ?rights,
            "SessionBootstrap.handshake"
        );
        // Kick the factory's future, then write its provides into
        // the response. Factory failures propagate as
        // capnp::Error::failed so the dialer's handshake call
        // surfaces them (and SessionPool::open_session falls into
        // its `handshake` error context).
        let fut = (self.factory)(principal, rights);
        Promise::from_future(async move {
            let provides = fut
                .await
                .map_err(|e| capnp::Error::failed(format!("session factory: {e}")))?;
            let mut provides_builder =
                results.get().init_provides(provides.entries.len() as u32);
            for (i, (name, hook)) in provides.entries.into_iter().enumerate() {
                let mut entry = provides_builder.reborrow().get(i as u32);
                entry.set_name(&name);
                entry.get_cap().set_as_capability(hook);
            }
            Ok(())
        })
    }
}
