// App-side bootstrap helper — the Rust equivalent of
// packages/runtime/src/bootstrap.ts (which wrapped Cap'n Web for TS).
//
// An app subprocess calls connect_to_platform() once at startup. The
// helper opens DARUDE_SOCKET (set by the platform; bound to
// /darude/run/cap.sock inside the sandbox), starts a capnp-rpc
// session, calls BootstrapApi.handshake(provides) with whatever caps
// the app provides, and returns the caps the platform handed back to
// satisfy the app's `requires:` map.
//
// MUST be called from a tokio LocalSet — capnp-rpc client types are
// !Send. Apps wanting both axum + this should use #[tokio::main(
// flavor = "current_thread")] and drive both on a LocalSet.

use anyhow::{anyhow, Context, Result};
use capnp::capability::FromClientHook;
use capnp::private::capability::ClientHook;
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use std::collections::HashMap;

/// Introspectable-cap dispatch: load an interface's schema at runtime
/// and call its methods dynamically. Built on the vendored capnp's
/// `schema_loader`; this is the receiver side of the OpaqueCap protocol.
pub mod introspect;

/// Grain-side SessionBootstrap server. Listens on
/// `DARUDE_SESSION_SOCKET` and runs an RpcSystem per accepted
/// connection, calling a grain-supplied factory to build the
/// per-session provides from (Principal, rights).
pub mod sessions;

use std::path::Path;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

pub use darude_wire::accept_cap_capnp::accept_cap;
pub use darude_wire::code_exec_v1_capnp::code_exec_v1;
pub use darude_wire::bootstrap_capnp::bootstrap_api;
pub use darude_wire::introspectable_capnp::opaque_cap;
pub use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
pub use darude_wire::persistent_capnp::persistent;
pub use darude_wire::taggable_capnp::taggable;
pub use darude_wire::web_fetch_v1_capnp::web_fetch_v1;
pub use darude_wire::web_search_v1_capnp::web_search_v1;

/// What the platform handed back: each entry is the cap the app
/// `requires:` under that logical name. Apps cast to the typed
/// Client using FromClientHook::new(hook).
pub struct Requires {
    inner: HashMap<String, Box<dyn ClientHook>>,
}

impl Requires {
    pub fn get<T: FromClientHook>(&self, logical: &str) -> Option<T> {
        self.inner
            .get(logical)
            .map(|h| FromClientHook::new(h.add_ref()))
    }

    pub fn logical_names(&self) -> impl Iterator<Item = &str> {
        self.inner.keys().map(|k| k.as_str())
    }
}

/// Connect to platformd's cap.sock, perform the bootstrap handshake,
/// and return the requires caps. The RpcSystem stays alive on the
/// LocalSet for the lifetime of the process; drop the returned guard
/// to disconnect (or just let it live forever — apps usually do).
///
/// `provides` is keyed by INTERFACE name (e.g. "llm.chat.v1"), per the
/// schema docs in bootstrap.capnp.
pub async fn connect_to_platform(provides: Vec<(String, Box<dyn ClientHook>)>) -> Result<(Requires, BootstrapHandle)> {
    let socket_path = std::env::var("DARUDE_SOCKET")
        .map_err(|_| anyhow!("connect_to_platform: DARUDE_SOCKET not set"))?;
    connect_at(Path::new(&socket_path), provides).await
}

pub async fn connect_at(
    socket_path: &Path,
    provides: Vec<(String, Box<dyn ClientHook>)>,
) -> Result<(Requires, BootstrapHandle)> {
    let stream = tokio::net::UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("connect {}", socket_path.display()))?;
    let (read, write) = stream.into_split();
    let network = twoparty::VatNetwork::new(
        futures::io::BufReader::new(read.compat()),
        futures::io::BufWriter::new(write.compat_write()),
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    );
    let mut rpc_system = RpcSystem::new(Box::new(network), None);
    let bootstrap: bootstrap_api::Client =
        rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
    // Drive the rpc system on the LocalSet. Hold the task handle so
    // the caller can keep it alive (typically: forever).
    let driver = tokio::task::spawn_local(rpc_system);

    let mut req = bootstrap.handshake_request();
    {
        let mut entries = req.get().init_provides(provides.len() as u32);
        for (i, (name, hook)) in provides.into_iter().enumerate() {
            let mut entry = entries.reborrow().get(i as u32);
            entry.set_name(&name);
            entry.get_cap().set_as_capability(hook);
        }
    }
    let resp = req.send().promise.await?;
    let reader = resp.get()?.get_requires()?;

    let mut requires = HashMap::new();
    for i in 0..reader.len() {
        let entry = reader.get(i);
        let name = entry.get_name()?.to_str()?.to_string();
        let client: bootstrap_api::Client = entry.get_cap().get_as_capability()?;
        requires.insert(name, client.into_client_hook());
    }

    Ok((Requires { inner: requires }, BootstrapHandle { driver }))
}

/// Holds the rpc-system task. Apps usually leak it (it lives for the
/// life of the process). Dropping it cancels the session.
pub struct BootstrapHandle {
    #[allow(dead_code)]
    driver: tokio::task::JoinHandle<Result<(), capnp::Error>>,
}
