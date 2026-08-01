// SessionPool — per-(grain, Principal, rights) connection cache.
//
// platformd dials a fresh capnp-rpc connection on the grain's
// session.sock for every distinct session. The grain's
// SessionBootstrap.handshake returns the provides scoped to that
// session, which we cache in a SessionEntry. Subsequent caretaker
// resolutions for the same session reuse the cached entry — no
// re-dial, no re-handshake, hooks stay live until the session is
// evicted or the grain restarts.
//
// Requires resolution: a RequiresResolver trait turns the grain's
// manifest into the requires caps to offer on the handshake, each
// session-bound to the same principal so the grain's outgoing
// calls auto-attribute. The supervisor implements this in
// production; tests use an empty default that gives the grain no
// requires.
//
// Eviction: not done yet (the pool grows unboundedly with new
// sessions). Future work: drop entries idle for >N seconds, evict
// on grain restart by listening for supervisor mark_ready events.
//
// !Send by design — lives on the LocalSet alongside the rest of
// capnp-rpc.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use capnp::capability::FromClientHook;
use capnp::private::capability::ClientHook;
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use darude_wire::accept_cap_capnp::accept_cap;
use darude_wire::session_capnp::session_bootstrap;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::lazy_provider::InstanceStarter;

/// One cap offered to a grain on the session handshake: the manifest
/// logical name it satisfies, a per-binding label (meaningful for
/// `many:` requires, where several caps share one logical), and the
/// live hook. Singular requires use label == logical.
pub struct RequiredCap {
    pub logical: String,
    pub label: String,
    pub hook: Box<dyn ClientHook>,
}

/// One durable held cap the platform re-vends at a holder's handshake
/// (docs/durable-held-caps.md, Mechanism 2): the saved-cap `token` the
/// holder persisted, plus the durable wrapper to hand back (a
/// `DurableTriggerHook`, which routes each call through the saved cap's
/// wakeup policy).
pub struct RestoredCap {
    pub token: String,
    pub hook: Box<dyn ClientHook>,
}

/// Resolves the durable held caps to re-vend at a grain's handshake — one
/// per `saved_caps` row whose holder is this grain. The supervisor
/// implements it (it owns the broker + the deps a durable wrapper needs);
/// the default `EmptyRestoredResolver` re-vends nothing.
pub trait RestoredResolver {
    fn resolve_for<'a>(
        &'a self,
        grain_id: &'a str,
        starter: &'a Rc<dyn InstanceStarter>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<RestoredCap>>> + 'a>>;
}

/// Default: re-vend nothing (tests, and grains that never saved a cap).
pub struct EmptyRestoredResolver;
impl RestoredResolver for EmptyRestoredResolver {
    fn resolve_for<'a>(
        &'a self,
        _grain_id: &'a str,
        _starter: &'a Rc<dyn InstanceStarter>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<RestoredCap>>> + 'a>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Resolves the per-session `requires` list a given grain needs:
/// for each entry in the grain's manifest `requires:` map, return
/// every bound cap (one for singular requires, 0..N for `many:`),
/// each pre-bound to `principal` so the grain's outgoing calls
/// auto-attribute. The supervisor implements this in production; an
/// `EmptyRequiresResolver` is used for tests and grains that
/// genuinely have no requires.
pub trait RequiresResolver {
    fn resolve_for<'a>(
        &'a self,
        grain_id: &'a str,
        principal: &'a PrincipalKey,
        rights: &'a [String],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<RequiredCap>>> + 'a>>;
}

/// Default resolver for grains with no requires (and for tests).
pub struct EmptyRequiresResolver;
impl RequiresResolver for EmptyRequiresResolver {
    fn resolve_for<'a>(
        &'a self,
        _grain_id: &'a str,
        _principal: &'a PrincipalKey,
        _rights: &'a [String],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<RequiredCap>>> + 'a>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// How long to wait for the grain to bring its session.sock up
/// after `ensure_running` reports Ready. Some grains spawn the
/// session listener slightly after the cap.sock connect; this
/// buys a small window without hard-failing the first call.
const SESSION_SOCK_WAIT: Duration = Duration::from_secs(2);

/// Identity of a Principal as far as the pool is concerned: the
/// stable username (the broker grant's offerer_username, typically)
/// plus the human display name (looked up from the users table).
#[derive(Debug, Clone, Default, Hash, Eq, PartialEq)]
pub struct PrincipalKey {
    pub username: String,
    pub display_name: String,
}

impl PrincipalKey {
    pub fn anonymous() -> Self {
        Self::default()
    }
    pub fn is_anonymous(&self) -> bool {
        self.username.is_empty()
    }
}

/// Pool key: which grain, acting as which principal, with which rights.
/// Two grants for the same (grain, principal) but different rights are
/// distinct sessions; the grain may filter its provides differently.
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
struct SessionKey {
    grain_id: String,
    principal: PrincipalKey,
    rights: Vec<String>,
}

/// One open session: the provides the grain returned for it, keyed by
/// interface name, plus the RpcSystem driver task that keeps the
/// connection alive (and the hooks valid).
pub struct SessionEntry {
    provides: HashMap<String, Box<dyn ClientHook>>,
    /// Last time this entry was pulled from the pool (opened or cache
    /// hit). Drives idle eviction of USER sessions — cheap identity
    /// views since the handshake split, safe to drop and re-open
    /// (caretakers resolve through the pool per call).
    last_used: std::cell::Cell<std::time::Instant>,
    _driver: tokio::task::JoinHandle<Result<(), capnp::Error>>,
}

impl SessionEntry {
    /// Look up a provided cap by interface name. Caller add_refs the
    /// hook to keep it alive past the session entry's lifetime.
    pub fn get(&self, interface: &str) -> Option<Box<dyn ClientHook>> {
        self.provides.get(interface).map(|h| h.add_ref())
    }

    /// Interface names this session exposes (after the grain's
    /// rights-based filtering applied).
    pub fn interface_names(&self) -> impl Iterator<Item = &str> {
        self.provides.keys().map(|s| s.as_str())
    }
}

pub struct SessionPool {
    data_dir: PathBuf,
    entries: RefCell<HashMap<SessionKey, Rc<SessionEntry>>>,
    /// The per-instance PLATFORM CHANNEL: one per grain boot, opened
    /// before any user session. Carries requires + restored and
    /// returns the grain's exports; platform work (accept delivery,
    /// restores, spawn provisioning) uses this entry instead of
    /// borrowing an owner's principal.
    platform_channels: RefCell<HashMap<String, Rc<SessionEntry>>>,
    requires_resolver: RefCell<Rc<dyn RequiresResolver>>,
    restored_resolver: RefCell<Rc<dyn RestoredResolver>>,
    /// The rights the platform channel hands a grain — its full owner
    /// vocabulary, so rights-gated factories construct their complete
    /// surface. The supervisor installs a manifest-backed lookup;
    /// the default hands no rights (tests).
    platform_rights: RefCell<Rc<dyn Fn(&str) -> Vec<String>>>,
    /// Broker handle, used to persist interface schemas a grain declares
    /// at handshake so the wire registry can rehydrate at boot. None in
    /// standalone test pools that don't exercise schema persistence.
    broker: Option<std::sync::Arc<darude_broker::Broker>>,
}

impl SessionPool {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            entries: RefCell::new(HashMap::new()),
            platform_channels: RefCell::new(HashMap::new()),
            requires_resolver: RefCell::new(Rc::new(EmptyRequiresResolver)),
            restored_resolver: RefCell::new(Rc::new(EmptyRestoredResolver)),
            platform_rights: RefCell::new(Rc::new(|_| Vec::new())),
            broker: None,
        }
    }

    /// Pool that persists grain-declared interface schemas via `broker`.
    pub fn with_broker(data_dir: PathBuf, broker: std::sync::Arc<darude_broker::Broker>) -> Self {
        Self {
            data_dir,
            entries: RefCell::new(HashMap::new()),
            platform_channels: RefCell::new(HashMap::new()),
            requires_resolver: RefCell::new(Rc::new(EmptyRequiresResolver)),
            restored_resolver: RefCell::new(Rc::new(EmptyRestoredResolver)),
            platform_rights: RefCell::new(Rc::new(|_| Vec::new())),
            broker: Some(broker),
        }
    }

    /// Install the platform-channel rights lookup (the grain's owner
    /// vocabulary, from its manifest). Supervisor-installed.
    pub fn set_platform_rights(&self, f: Rc<dyn Fn(&str) -> Vec<String>>) {
        *self.platform_rights.borrow_mut() = f;
    }

    /// Install the resolver. The supervisor calls this once it has
    /// the data it needs to walk grains' `requires:` maps — until
    /// then every handshake sends an empty requires list.
    pub fn set_requires_resolver(&self, r: Rc<dyn RequiresResolver>) {
        *self.requires_resolver.borrow_mut() = r;
    }

    /// Install the resolver for durable held caps to re-vend at handshake
    /// (Mechanism 2). Like `set_requires_resolver`, the supervisor calls
    /// this once it can build durable wrappers; until then no caps are
    /// re-vended.
    pub fn set_restored_resolver(&self, r: Rc<dyn RestoredResolver>) {
        *self.restored_resolver.borrow_mut() = r;
    }

    /// Get an existing session or open a new one. Ensures the grain
    /// is running first (via `starter`), then dials its session.sock
    /// and performs the SessionBootstrap.handshake.
    ///
    /// The returned Rc<SessionEntry> is shared with the pool — drop
    /// it when done, the pool keeps its own reference. Hooks
    /// extracted from the entry stay live until the entry is
    /// evicted or the session driver task ends.
    pub async fn get_or_open(
        &self,
        grain_id: &str,
        principal: &PrincipalKey,
        rights: &[String],
        starter: &Rc<dyn InstanceStarter>,
    ) -> Result<Rc<SessionEntry>> {
        let key = SessionKey {
            grain_id: grain_id.to_string(),
            principal: principal.clone(),
            rights: rights.to_vec(),
        };
        if let Some(e) = self.entries.borrow().get(&key).cloned() {
            e.last_used.set(std::time::Instant::now());
            return Ok(e);
        }
        // The platform channel precedes any user session: it delivers
        // the grain's requires + restored (instance facts), so grains
        // that cache bindings in instance state are provisioned before
        // a user-session factory runs. Cheap once open (map hit).
        self.get_or_open_platform(grain_id, starter).await?;
        let sock_path = self.session_sock_for(grain_id);
        // User sessions carry ONLY principal + rights: requires and
        // restored are platform-channel facts, delivered once above.
        let entry = open_session(&sock_path, principal, rights, self.broker.as_ref())
            .await
            .with_context(|| {
                format!(
                    "open session for grain {grain_id} as `{}`",
                    principal.username
                )
            })?;
        let entry = Rc::new(entry);
        self.entries.borrow_mut().insert(key, entry.clone());
        Ok(entry)
    }

    /// Get (or open) the grain's PLATFORM CHANNEL: dial session.sock,
    /// resolve the instance's requires + restored, call
    /// platformHandshake, and cache the returned exports. Completing
    /// this is what the supervisor's readiness path validates against
    /// the manifest; platform work (accept delivery, restores, spawn
    /// provisioning) reads caps off this entry.
    pub async fn get_or_open_platform(
        &self,
        grain_id: &str,
        starter: &Rc<dyn InstanceStarter>,
    ) -> Result<Rc<SessionEntry>> {
        self.open_platform_inner(grain_id, starter, true).await
    }

    /// The readiness path's variant: the supervisor calls this from
    /// the sweep that DEFINES readiness, so it must not go through
    /// `ensure_running` (which waits for Ready — a deadlock). The
    /// caller vouches that the process is up and its session.sock
    /// is being brought up.
    pub async fn get_or_open_platform_assume_running(
        &self,
        grain_id: &str,
        starter: &Rc<dyn InstanceStarter>,
    ) -> Result<Rc<SessionEntry>> {
        self.open_platform_inner(grain_id, starter, false).await
    }

    async fn open_platform_inner(
        &self,
        grain_id: &str,
        starter: &Rc<dyn InstanceStarter>,
        wake: bool,
    ) -> Result<Rc<SessionEntry>> {
        if let Some(e) = self.platform_channels.borrow().get(grain_id).cloned() {
            e.last_used.set(std::time::Instant::now());
            return Ok(e);
        }
        // Wake the grain if hibernated/not-yet-started (skipped on the
        // readiness path, which is what makes a grain Ready at all).
        if wake {
            starter.ensure_running(grain_id).await?;
        }
        let sock_path = self.session_sock_for(grain_id);
        self.wait_for_listener(grain_id, &sock_path).await?;
        // Bindings bound to the INSTANCE (anonymous principal):
        // background work attributes as the grain — the honest actor.
        // Per-user attribution rides user sessions and offered caps.
        // Bind the clone first: `.borrow().clone()` inline keeps the Ref
        // guard alive to the end of the statement — across the await.
        let requires_resolver = self.requires_resolver.borrow().clone();
        let requires = requires_resolver
            .resolve_for(grain_id, &PrincipalKey::anonymous(), &[])
            .await
            .with_context(|| format!("resolve requires for {grain_id}"))?;
        // Durable held caps to re-vend (Mechanism 2). A resolve failure
        // shouldn't sink the channel — log and offer none, so a grain
        // with a broken saved_cap row still gets its requires.
        let restored_resolver = self.restored_resolver.borrow().clone();
        let restored = match restored_resolver
            .resolve_for(grain_id, starter)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(grain = %grain_id, "resolve restored caps: {e}");
                Vec::new()
            }
        };
        let rights = (self.platform_rights.borrow().clone())(grain_id);
        let entry = open_platform_channel(
            &sock_path,
            &rights,
            requires,
            restored,
            self.broker.as_ref(),
        )
        .await
        .with_context(|| format!("open platform channel for grain {grain_id}"))?;
        let entry = Rc::new(entry);
        self.platform_channels
            .borrow_mut()
            .insert(grain_id.to_string(), entry.clone());
        Ok(entry)
    }

    /// Poll for a session.sock that actually ACCEPTS, not just a file
    /// that exists (a wake-from-hibernation leaves a stale path until
    /// the new grain rebinds it).
    async fn wait_for_listener(&self, grain_id: &str, sock_path: &Path) -> Result<()> {
        let deadline = std::time::Instant::now() + SESSION_SOCK_WAIT;
        loop {
            if sock_path.exists()
                && tokio::net::UnixStream::connect(&sock_path).await.is_ok()
            {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(anyhow!(
                    "session.sock for {grain_id} not accepting within {:?} after ensure_running",
                    SESSION_SOCK_WAIT
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn session_sock_for(&self, grain_id: &str) -> PathBuf {
        self.data_dir
            .join("instances")
            .join(grain_id)
            .join("run")
            .join("session.sock")
    }

    /// Evict every session entry for `grain_id`. Called when a grain
    /// restarts — its old session hooks point at a dead RpcSystem.
    /// Next caretaker resolution opens fresh sessions.
    pub fn evict_grain(&self, grain_id: &str) {
        self.entries.borrow_mut().retain(|k, _| k.grain_id != grain_id);
        self.platform_channels.borrow_mut().remove(grain_id);
    }

    /// Drop USER sessions idle for longer than `max_idle`. Platform
    /// channels are exempt: they are the boot-lifetime channel, torn
    /// down with the grain (evict_grain), never by idleness. Safe by
    /// construction — caretakers resolve through the pool on every
    /// call, so a dropped entry just re-opens on next use. This is
    /// the answer to the pool's old "grows unboundedly" note: user
    /// sessions became disposable when the handshake split made them
    /// identity-only. Returns how many entries were dropped.
    pub fn evict_idle_user_sessions(&self, max_idle: Duration) -> usize {
        self.evict_idle_user_sessions_unless(max_idle, |_| false)
    }

    /// `evict_idle_user_sessions` with a per-grain KEEP predicate: a
    /// session whose grain `keep()` says is busy survives even past
    /// `max_idle`. The "re-opens on next use" safety above has one hole:
    /// caps vended INTO a session (params a caller passed in, e.g. a
    /// detached subagent's `done` Trigger) die with it and don't come
    /// back on re-open. Skipping actively-working grains keeps those
    /// live handles alive exactly while their holder is doing the work.
    pub fn evict_idle_user_sessions_unless(
        &self,
        max_idle: Duration,
        keep: impl Fn(&str) -> bool,
    ) -> usize {
        let now = std::time::Instant::now();
        let mut entries = self.entries.borrow_mut();
        let before = entries.len();
        entries.retain(|k, e| {
            now.duration_since(e.last_used.get()) < max_idle || keep(&k.grain_id)
        });
        before - entries.len()
    }
}

/// Dial session.sock and return (bootstrap, driver task).
async fn dial(
    sock_path: &Path,
) -> Result<(session_bootstrap::Client, tokio::task::JoinHandle<Result<(), capnp::Error>>)> {
    let stream = tokio::net::UnixStream::connect(sock_path)
        .await
        .with_context(|| format!("connect {}", sock_path.display()))?;
    let (read, write) = stream.into_split();
    let network = twoparty::VatNetwork::new(
        futures::io::BufReader::new(read.compat()),
        futures::io::BufWriter::new(write.compat_write()),
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    );
    let mut rpc_system = RpcSystem::new(Box::new(network), None);
    let bootstrap: session_bootstrap::Client =
        rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
    let driver = tokio::task::spawn_local(rpc_system);
    Ok((bootstrap, driver))
}

/// Read a wire `List(Provided)` into the entry map, registering any
/// grain-declared interface schemas along the way. The grain declares
/// its interface's schema (capnp type id + CGR bytes) in the
/// handshake; register it in the live wire registry and durably
/// persist it so the platform can introspect/offer the interface
/// without compiling it in — and after a restart, without contacting
/// the grain again (the registry rehydrates from the broker at boot).
/// First-wins in the registry keeps a built-in from being shadowed.
fn read_provided_list(
    provides_reader: capnp::struct_list::Reader<'_, session_bootstrap::provided::Owned>,
    broker: Option<&std::sync::Arc<darude_broker::Broker>>,
) -> Result<HashMap<String, Box<dyn ClientHook>>> {
    let mut provides: HashMap<String, Box<dyn ClientHook>> = HashMap::new();
    for i in 0..provides_reader.len() {
        let p = provides_reader.get(i);
        let name = p.get_name()?.to_str()?.to_string();
        let iface_id = p.get_interface_id();
        let schema = p.get_schema()?;
        if iface_id != 0 && !schema.is_empty() {
            darude_wire::register_schema(&name, iface_id, schema.to_vec());
            if let Some(b) = broker {
                if let Err(e) = b.record_interface_schema(&name, iface_id, schema) {
                    tracing::warn!(interface = %name, "persist interface schema: {e}");
                }
            }
        }
        // Cap field is untyped :Capability; the AnyPointer→Cap fix
        // applies on both sides, so this just works.
        let client: accept_cap::Client = p.get_cap().get_as_capability()?;
        provides.insert(name, client.into_client_hook());
    }
    Ok(provides)
}

/// A USER session: principal + rights only. Requires/restored are
/// platform-channel facts and are not sent here.
async fn open_session(
    sock_path: &Path,
    principal: &PrincipalKey,
    rights: &[String],
    broker: Option<&std::sync::Arc<darude_broker::Broker>>,
) -> Result<SessionEntry> {
    let (bootstrap, driver) = dial(sock_path).await?;
    let mut req = bootstrap.handshake_request();
    {
        let mut p = req.get();
        {
            let mut pr = p.reborrow().init_principal();
            pr.set_username(&principal.username);
            pr.set_display_name(&principal.display_name);
        }
        let mut r = p.reborrow().init_rights(rights.len() as u32);
        for (i, right) in rights.iter().enumerate() {
            r.set(i as u32, right.as_str());
        }
    }
    let resp = req.send().promise.await.map_err(|e| anyhow!("handshake: {e}"))?;
    let provides = read_provided_list(resp.get()?.get_provides()?, broker)?;
    tracing::info!(
        principal = %principal.username,
        n = provides.len(),
        provides = ?provides.keys().collect::<Vec<_>>(),
        "session opened"
    );
    Ok(SessionEntry {
        provides,
        last_used: std::cell::Cell::new(std::time::Instant::now()),
        _driver: driver,
    })
}

/// The PLATFORM CHANNEL handshake: requires + restored in, the
/// grain's exports out.
async fn open_platform_channel(
    sock_path: &Path,
    rights: &[String],
    requires: Vec<RequiredCap>,
    restored: Vec<RestoredCap>,
    broker: Option<&std::sync::Arc<darude_broker::Broker>>,
) -> Result<SessionEntry> {
    let (bootstrap, driver) = dial(sock_path).await?;
    let mut req = bootstrap.platform_handshake_request();
    {
        let mut p = req.get();
        {
            let mut r = p.reborrow().init_rights(rights.len() as u32);
            for (i, right) in rights.iter().enumerate() {
                r.set(i as u32, right.as_str());
            }
        }
        {
            let mut rs = p.reborrow().init_requires(requires.len() as u32);
            for (i, rc) in requires.into_iter().enumerate() {
                let mut entry = rs.reborrow().get(i as u32);
                entry.set_name(&rc.logical);
                entry.set_label(&rc.label);
                entry.get_cap().set_as_capability(rc.hook);
            }
        }
        {
            // Re-vended durable held caps, keyed by saved-cap token.
            let mut rst = p.reborrow().init_restored(restored.len() as u32);
            for (i, rc) in restored.into_iter().enumerate() {
                let mut entry = rst.reborrow().get(i as u32);
                entry.set_token(&rc.token);
                entry.get_cap().set_as_capability(rc.hook);
            }
        }
    }
    let resp = req.send().promise.await.map_err(|e| anyhow!("platformHandshake: {e}"))?;
    let provides = read_provided_list(resp.get()?.get_exports()?, broker)?;
    tracing::info!(
        n = provides.len(),
        exports = ?provides.keys().collect::<Vec<_>>(),
        "platform channel opened"
    );
    Ok(SessionEntry {
        provides,
        last_used: std::cell::Cell::new(std::time::Instant::now()),
        _driver: driver,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::lazy_provider::NoopStarter;
    use darude_runtime::sessions::{serve_sessions_at, SessionContext, SessionFactory, SessionProvides};

    /// A restored resolver that hands back one stub cap under a fixed token.
    struct OneTokenResolver {
        token: String,
    }
    impl RestoredResolver for OneTokenResolver {
        fn resolve_for<'a>(
            &'a self,
            _grain_id: &'a str,
            _starter: &'a Rc<dyn InstanceStarter>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<RestoredCap>>> + 'a>> {
            Box::pin(async move {
                struct Stub;
                impl darude_wire::persistent_capnp::persistent::Server for Stub {}
                let client: darude_wire::persistent_capnp::persistent::Client =
                    capnp_rpc::new_client(Stub);
                Ok(vec![RestoredCap {
                    token: self.token.clone(),
                    hook: client.into_client_hook(),
                }])
            })
        }
    }

    /// A requires resolver that binds one stub cap under logical "x".
    struct OneRequireResolver;
    impl RequiresResolver for OneRequireResolver {
        fn resolve_for<'a>(
            &'a self,
            _grain_id: &'a str,
            _principal: &'a PrincipalKey,
            _rights: &'a [String],
        ) -> Pin<Box<dyn Future<Output = Result<Vec<RequiredCap>>> + 'a>> {
            Box::pin(async move {
                struct Stub;
                impl darude_wire::persistent_capnp::persistent::Server for Stub {}
                let client: darude_wire::persistent_capnp::persistent::Client =
                    capnp_rpc::new_client(Stub);
                Ok(vec![RequiredCap {
                    logical: "x".into(),
                    label: "x".into(),
                    hook: client.into_client_hook(),
                }])
            })
        }
    }

    // The split: the PLATFORM CHANNEL (opened first, exactly once)
    // carries requires + restored; USER sessions carry identity only.
    // One factory serves both, told apart by ctx.is_platform.
    #[test]
    fn platform_channel_carries_bindings_user_sessions_carry_identity() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let data_dir = std::env::temp_dir()
                .join(format!("darude-split-{}", uuid::Uuid::new_v4()));
            let run = data_dir.join("instances").join("g1").join("run");
            std::fs::create_dir_all(&run).unwrap();
            let sock = run.join("session.sock");

            // Record every handshake the grain sees:
            // (is_platform, principal, requires names, restored tokens).
            type Seen = Rc<RefCell<Vec<(bool, String, Vec<String>, Vec<String>)>>>;
            let seen: Seen = Rc::new(RefCell::new(Vec::new()));
            let seen_f = seen.clone();
            let factory: SessionFactory = Rc::new(move |ctx: SessionContext| {
                let seen_f = seen_f.clone();
                Box::pin(async move {
                    seen_f.borrow_mut().push((
                        ctx.is_platform,
                        ctx.principal.username.clone(),
                        ctx.requires.logical_names().map(|s| s.to_string()).collect(),
                        ctx.restored.tokens().map(|t| t.to_string()).collect(),
                    ));
                    Ok(SessionProvides::new())
                })
            });
            let sock_for_task = sock.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_sessions_at(&sock_for_task, factory).await;
            });
            for _ in 0..40 {
                if sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }

            let pool = SessionPool::new(data_dir);
            pool.set_requires_resolver(Rc::new(OneRequireResolver));
            pool.set_restored_resolver(Rc::new(OneTokenResolver { token: "t1".into() }));
            let starter: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);
            let alice = PrincipalKey {
                username: "alice".into(),
                display_name: "Alice".into(),
            };
            pool.get_or_open("g1", &alice, &["edit".into()], &starter)
                .await
                .expect("session opens");
            // A second user needs no new platform channel.
            let bob = PrincipalKey { username: "bob".into(), display_name: String::new() };
            pool.get_or_open("g1", &bob, &[], &starter).await.expect("bob opens");

            let seen = seen.borrow();
            assert_eq!(seen.len(), 3, "platform channel + two user sessions: {seen:?}");
            let (is_platform, user, reqs, restored) = &seen[0];
            assert!(is_platform);
            assert!(user.is_empty(), "platform channel is principal-less");
            assert_eq!(reqs, &vec!["x".to_string()]);
            assert_eq!(restored, &vec!["t1".to_string()]);
            for (is_platform, _, reqs, restored) in &seen[1..] {
                assert!(!is_platform);
                assert!(reqs.is_empty(), "user sessions carry no requires");
                assert!(restored.is_empty(), "user sessions carry no restored");
            }
            assert_eq!(seen[1].1, "alice");
            assert_eq!(seen[2].1, "bob");
        });
    }

    // Idle eviction drops USER sessions only; the platform channel is
    // boot-lifetime. A dropped user session transparently re-opens on
    // next use (caretakers resolve through the pool per call).
    #[test]
    fn idle_eviction_spares_the_platform_channel() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let data_dir = std::env::temp_dir()
                .join(format!("darude-evict-{}", uuid::Uuid::new_v4()));
            let run = data_dir.join("instances").join("g1").join("run");
            std::fs::create_dir_all(&run).unwrap();
            let sock = run.join("session.sock");
            let handshakes: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
            let seen = handshakes.clone();
            let factory: SessionFactory = Rc::new(move |ctx: SessionContext| {
                let seen = seen.clone();
                Box::pin(async move {
                    seen.borrow_mut().push(ctx.is_platform);
                    Ok(SessionProvides::new())
                })
            });
            let sock_for_task = sock.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_sessions_at(&sock_for_task, factory).await;
            });
            for _ in 0..40 {
                if sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }

            let pool = SessionPool::new(data_dir);
            let starter: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);
            let alice = PrincipalKey { username: "alice".into(), display_name: String::new() };
            pool.get_or_open("g1", &alice, &[], &starter).await.unwrap();
            assert_eq!(handshakes.borrow().as_slice(), [true, false]);

            // Everything is idle at ZERO: the user session drops, the
            // platform channel stays.
            assert_eq!(pool.evict_idle_user_sessions(Duration::ZERO), 1);
            assert_eq!(pool.evict_idle_user_sessions(Duration::ZERO), 0, "idempotent");

            // Next use re-opens the user session; the platform channel
            // is a cache hit (no third platform handshake).
            pool.get_or_open("g1", &alice, &[], &starter).await.unwrap();
            assert_eq!(handshakes.borrow().as_slice(), [true, false, false]);

            // A busy grain's sessions survive the idle sweep (the keep
            // predicate), then fall to a sweep that no longer keeps them.
            assert_eq!(
                pool.evict_idle_user_sessions_unless(Duration::ZERO, |g| g == "g1"),
                0,
                "kept grain's session must survive"
            );
            assert_eq!(
                pool.evict_idle_user_sessions_unless(Duration::ZERO, |_| false),
                1,
                "un-kept idle session is evicted"
            );
        });
    }

    // End-to-end: a grain's handshake receives the durable caps the
    // RestoredResolver re-vends, keyed by token, in ctx.restored. Drives the
    // real SessionPool dial against a real serve_sessions_at listener.
    #[test]
    fn handshake_re_vends_restored_caps_keyed_by_token() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let data_dir = std::env::temp_dir()
                .join(format!("darude-revend-{}", uuid::Uuid::new_v4()));
            let run = data_dir.join("instances").join("g1").join("run");
            std::fs::create_dir_all(&run).unwrap();
            let sock = run.join("session.sock");

            // Grain side: a factory that records the restored tokens it sees.
            let seen: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
            let seen_f = seen.clone();
            let factory: SessionFactory = Rc::new(move |ctx: SessionContext| {
                let seen_f = seen_f.clone();
                Box::pin(async move {
                    seen_f
                        .borrow_mut()
                        .extend(ctx.restored.tokens().map(|t| t.to_string()));
                    Ok(SessionProvides::new())
                })
            });
            let sock_for_task = sock.clone();
            tokio::task::spawn_local(async move {
                let _ = serve_sessions_at(&sock_for_task, factory).await;
            });
            // Wait for the listener to bind.
            for _ in 0..40 {
                if sock.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }

            // Platform side: a pool whose restored resolver re-vends token "t1".
            let pool = SessionPool::new(data_dir);
            pool.set_restored_resolver(Rc::new(OneTokenResolver { token: "t1".into() }));
            let starter: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);
            pool.get_or_open("g1", &PrincipalKey::anonymous(), &[], &starter)
                .await
                .expect("session opens");

            assert_eq!(seen.borrow().as_slice(), ["t1".to_string()]);
        });
    }
}
