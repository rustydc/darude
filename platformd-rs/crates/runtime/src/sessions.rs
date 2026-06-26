// Grain-side SessionBootstrap server.
//
// The grain creates a UDS listener at `DARUDE_SESSION_SOCKET` and
// runs an accept loop. Each accepted connection runs its own
// capnp-rpc RpcSystem with a `SessionBootstrap` as the bootstrap
// cap. platformd dials per session — one connection per (Principal,
// rights) tuple — and the handshake carries both directions:
// platformd hands the grain its requires (caps pre-bound to the
// session's principal so outgoing calls auto-attribute), the grain
// returns its provides scoped to (principal, rights).
//
// This is the only bootstrap path between platformd and a grain;
// there's no legacy cap.sock dial-out anymore.

use anyhow::{anyhow, Context, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp::private::capability::ClientHook;
use capnp_rpc::pry;
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use std::collections::HashMap;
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
    /// (name, hook, interface_id, schema_bytes). The id + schema are
    /// attached so platformd can introspect/offer the interface without
    /// compiling it in; `add` auto-fills them from the wire schema
    /// registry by name (empty when the name is unknown to this grain's
    /// linked schemas — fine for platform-known interfaces).
    pub entries: Vec<(String, Box<dyn ClientHook>, u64, Vec<u8>)>,
}

impl SessionProvides {
    pub fn new() -> Self {
        Self::default()
    }
    /// Add a provided interface. The interface's type id + CGR schema
    /// bytes are looked up from the wire schema registry by `name` and
    /// shipped in the handshake, so the platform can register them.
    pub fn add(mut self, name: impl Into<String>, hook: Box<dyn ClientHook>) -> Self {
        let name = name.into();
        // Self-describe from the COMPILED schemas (the build artifact this
        // grain links), not the platform's runtime registry — a grain
        // knows its own interface's bytes regardless of what platformd has
        // registered. This is what lets an app interface that platformd
        // doesn't seed still ship its schema at handshake.
        let (id, schema) = darude_wire::compiled_schema_for_interface(&name)
            .map(|(id, bytes)| (id, bytes.to_vec()))
            .unwrap_or((0, Vec::new()));
        self.entries.push((name, hook, id, schema));
        self
    }
    /// Add a provided interface with explicit schema bytes — for a grain
    /// whose interface isn't in `darude_wire` (a true third party). The
    /// grain supplies its own compiled CGR bytes + type id.
    pub fn add_with_schema(
        mut self,
        name: impl Into<String>,
        hook: Box<dyn ClientHook>,
        interface_id: u64,
        schema: Vec<u8>,
    ) -> Self {
        self.entries.push((name.into(), hook, interface_id, schema));
        self
    }
}

/// Requires the grain receives from platformd at handshake time,
/// keyed by the manifest's logical name. Each cap is pre-bound to
/// the session's principal so outgoing calls auto-attribute.
///
/// A singular require has exactly one entry per logical name; a
/// `many:` require carries every current binding, each with a label
/// (offer label / providing sibling's grain id) to tell them apart.
/// Each handshake's set is COMPLETE — consumers replace any cached
/// bindings rather than appending, so a re-handshake after a new
/// offer (or a sever) converges on the platform's current truth.
#[derive(Default)]
pub struct SessionRequires {
    inner: HashMap<String, Vec<(String, Box<dyn ClientHook>)>>,
}

impl SessionRequires {
    /// Take ownership of one of the requires caps by logical name.
    /// Returns None if the grain manifested a require but platformd
    /// didn't supply it for this session (typically: the user
    /// hasn't been granted access to that backend). For a `many:`
    /// logical use `take_all`; this takes the first binding and
    /// warns if others were silently dropped.
    pub fn take<T: FromClientHook>(&mut self, logical: &str) -> Option<T> {
        let mut entries = self.inner.remove(logical)?;
        if entries.len() > 1 {
            tracing::warn!(
                logical,
                n = entries.len(),
                "SessionRequires::take on a multi-binding logical; \
                 dropping all but the first (use take_all)"
            );
        }
        if entries.is_empty() {
            return None;
        }
        Some(FromClientHook::new(entries.swap_remove(0).1))
    }
    /// Take every binding of a `many:` logical name, as (label, cap)
    /// pairs in delivery order. Empty vec = the slot exists but holds
    /// no bindings for this session.
    pub fn take_all<T: FromClientHook>(&mut self, logical: &str) -> Vec<(String, T)> {
        self.inner
            .remove(logical)
            .unwrap_or_default()
            .into_iter()
            .map(|(label, hook)| (label, FromClientHook::new(hook)))
            .collect()
    }
    /// Peek without consuming — useful when the same cap feeds
    /// multiple Server impls inside one session.
    pub fn get<T: FromClientHook>(&self, logical: &str) -> Option<T> {
        self.inner
            .get(logical)
            .and_then(|v| v.first())
            .map(|(_, h)| FromClientHook::new(h.add_ref()))
    }
    pub fn logical_names(&self) -> impl Iterator<Item = &str> {
        self.inner.keys().map(|s| s.as_str())
    }
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

/// The durable held caps the platform re-vends at this handshake
/// (docs/durable-held-caps.md, Mechanism 2), keyed by the saved-cap
/// `token` the grain persisted. A grain that `save()`d a peer's cap gets
/// it back here on its own wake and just *calls* it — the platform owns
/// the token/restore/wake machinery. The grain correlates each token to
/// its own subscription record (the irreducible app-side residue).
///
/// Empty for the common case (a grain that never saved a peer cap).
#[derive(Default)]
pub struct SessionRestored {
    inner: HashMap<String, Box<dyn ClientHook>>,
}

impl SessionRestored {
    /// Take the re-vended cap for `token`, typed as `T`. None if the
    /// platform didn't re-vend that token this handshake (forgotten,
    /// severed, or never saved).
    pub fn take<T: FromClientHook>(&mut self, token: &str) -> Option<T> {
        self.inner.remove(token).map(FromClientHook::new)
    }
    /// The tokens re-vended this handshake, in arbitrary order.
    pub fn tokens(&self) -> impl Iterator<Item = &str> {
        self.inner.keys().map(|s| s.as_str())
    }
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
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

/// Everything one session needs: identity, rights, and the
/// requires caps platformd handed over.
pub struct SessionContext {
    pub principal: PrincipalInfo,
    pub rights: Vec<String>,
    pub requires: SessionRequires,
    pub restored: SessionRestored,
}

/// Factory closure: given a SessionContext, return a future that
/// yields the provides that session should see. The grain typically
/// constructs fresh Server impls here (one per provided interface),
/// each holding the principal + rights + requires as their own
/// state so method dispatch sees them as ambient data.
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
    dyn Fn(SessionContext) -> Pin<Box<dyn Future<Output = Result<SessionProvides>>>> + 'static,
>;

/// Listen on `DARUDE_SESSION_SOCKET` for SessionBootstrap dials
/// from platformd, run an RpcSystem per accepted connection. Each
/// connection's handshake invokes `factory` with the session's
/// context and replies with the resulting provides.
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
        // Requires the dialer is offering this session.
        let requires_reader = pry!(p.get_requires());
        let mut requires = SessionRequires::default();
        for i in 0..requires_reader.len() {
            let r = requires_reader.get(i);
            let name = pry!(pry!(r.get_name()).to_str()).to_string();
            // Label falls back to the logical name for entries minted
            // before the field existed (or singular requires).
            let label = pry!(pry!(r.get_label()).to_str()).to_string();
            let label = if label.is_empty() { name.clone() } else { label };
            // Carrier type only — we immediately strip to the hook.
            // accept_cap::Client is a convenient choice; the static
            // type doesn't constrain what the hook actually points
            // at on the wire.
            let cap: darude_wire::accept_cap_capnp::accept_cap::Client =
                pry!(r.get_cap().get_as_capability());
            requires
                .inner
                .entry(name)
                .or_default()
                .push((label, cap.into_client_hook()));
        }
        // Durable held caps the platform is re-vending for this grain's
        // saved tokens (Mechanism 2). Absent for grains that never saved a
        // peer cap; the field is also absent on dialers minted before it
        // existed, so a read error is treated as "none".
        let mut restored = SessionRestored::default();
        if let Ok(restored_reader) = p.get_restored() {
            for i in 0..restored_reader.len() {
                let r = restored_reader.get(i);
                let token = pry!(pry!(r.get_token()).to_str()).to_string();
                let cap: darude_wire::accept_cap_capnp::accept_cap::Client =
                    pry!(r.get_cap().get_as_capability());
                restored.inner.insert(token, cap.into_client_hook());
            }
        }
        tracing::debug!(
            user = %principal.username, rights = ?rights,
            requires = ?requires.logical_names().collect::<Vec<_>>(),
            restored = ?restored.tokens().collect::<Vec<_>>(),
            "SessionBootstrap.handshake"
        );
        let ctx = SessionContext { principal, rights, requires, restored };
        // Kick the factory's future, then write its provides into
        // the response. Factory failures propagate as
        // capnp::Error::failed so the dialer's handshake call
        // surfaces them (and SessionPool::open_session falls into
        // its `handshake` error context).
        let fut = (self.factory)(ctx);
        Promise::from_future(async move {
            let provides = fut
                .await
                .map_err(|e| capnp::Error::failed(format!("session factory: {e}")))?;
            let mut provides_builder =
                results.get().init_provides(provides.entries.len() as u32);
            for (i, (name, hook, id, schema)) in provides.entries.into_iter().enumerate() {
                let mut entry = provides_builder.reborrow().get(i as u32);
                entry.set_name(&name);
                entry.set_interface_id(id);
                if !schema.is_empty() {
                    entry.set_schema(&schema);
                }
                entry.get_cap().set_as_capability(hook);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_wire::accept_cap_capnp::accept_cap;

    // Any Server impl works — we only need live hooks to store.
    struct NopAccept;
    impl accept_cap::Server for NopAccept {}

    fn hook() -> Box<dyn ClientHook> {
        let c: accept_cap::Client = capnp_rpc::new_client(NopAccept);
        c.into_client_hook()
    }

    #[test]
    fn take_all_returns_every_labeled_binding() {
        let mut r = SessionRequires::default();
        r.inner
            .entry("providers".to_string())
            .or_default()
            .push(("openai".to_string(), hook()));
        r.inner
            .entry("providers".to_string())
            .or_default()
            .push(("anthropic".to_string(), hook()));
        let all = r.take_all::<accept_cap::Client>("providers");
        assert_eq!(
            all.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(),
            vec!["openai", "anthropic"],
        );
        // Consumed: a second take_all is empty.
        assert!(r.take_all::<accept_cap::Client>("providers").is_empty());
        assert!(r.take_all::<accept_cap::Client>("absent").is_empty());
    }

    #[test]
    fn take_keeps_singular_semantics() {
        let mut r = SessionRequires::default();
        r.inner
            .entry("llm".to_string())
            .or_default()
            .push(("llm".to_string(), hook()));
        assert!(r.take::<accept_cap::Client>("llm").is_some());
        assert!(r.take::<accept_cap::Client>("llm").is_none());
        assert!(r.take::<accept_cap::Client>("absent").is_none());
    }

    #[test]
    fn restored_take_is_keyed_by_token_and_consuming() {
        let mut r = SessionRestored::default();
        r.inner.insert("tok-a".to_string(), hook());
        assert!(!r.is_empty());
        assert_eq!(r.tokens().collect::<Vec<_>>(), ["tok-a"]);
        assert!(r.take::<accept_cap::Client>("tok-a").is_some());
        // Consumed: a second take is None, and an unknown token is None.
        assert!(r.take::<accept_cap::Client>("tok-a").is_none());
        assert!(r.take::<accept_cap::Client>("absent").is_none());
        assert!(r.is_empty());
    }
}
