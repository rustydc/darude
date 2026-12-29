// SessionPool — per-(grain, Principal, rights) session cache.
//
// A grain registers a Grain cap over its platform.sock connection
// (v2_register); the pool opens sessions as OBJECT calls on that
// hook — Grain.initSession per distinct (principal, rights), then
// pipelined Session.get pulls per interface, cached in a
// SessionEntry. Subsequent caretaker resolutions for the same
// session reuse the cached entry — no re-open, hooks stay live
// until the session is evicted or the grain re-registers.
//
// Requires resolution: a RequiresResolver trait turns the grain's
// manifest into the slot caps delivered at registration, each
// session-bound to the grain's principal so its outgoing calls
// auto-attribute. The supervisor implements this in production;
// tests use an empty default that gives the grain no slots.
//
// Idle user sessions are evicted by sweep_idle; the platform
// channel survives sweeps (it IS the grain's wiring).
//
// !Send by design — lives on the LocalSet alongside the rest of
// capnp-rpc.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use capnp::capability::FromClientHook;
use capnp::private::capability::ClientHook;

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

/// How long to wait for the grain's v2 registration to land after
/// `ensure_running` reports the process up. Registration normally IS
/// readiness, but the platform-channel open can race the register
/// call by a beat; this buys a small window without hard-failing
/// the first call.
const REGISTRATION_WAIT: Duration = Duration::from_secs(2);

/// The account ID and public profile travel together on the session.
/// Synthetic principals may have a name without an account ID.
#[derive(Debug, Clone, Default, Hash, Eq, PartialEq)]
pub struct PrincipalKey {
    pub user_id: String,
    pub is_agent: bool,
    pub username: String,
    pub display_name: String,
}

impl PrincipalKey {
    pub fn for_user(user: &crate::users::UserRow) -> Self {
        Self {
            user_id: user.id.clone(),
            is_agent: user.is_agent(),
            username: user.handle.clone(),
            display_name: user.display_name.clone(),
        }
    }

    pub(crate) fn for_offerer(db: &darude_broker::Db, handle: &str) -> Self {
        match crate::users::get_user_by_handle(db, handle) {
            Ok(Some(user)) => Self::for_user(&user),
            _ => Self { username: handle.into(), ..Self::default() },
        }
    }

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

/// One open session (docs/grain-abi-v2.md): a Session OBJECT on the
/// grain's registered connection. `get` PULLS per interface,
/// pipelined — the pull and the first method call share a round trip
/// — and caches the resolved cap for the session's lifetime. Nothing
/// is snapshotted, so a freshly announced interface is servable on
/// the next pull. (The v1 provides-snapshot entry is graveyard,
/// stage 3.)
pub struct SessionEntry {
    session: Box<dyn ClientHook>,
    cache: RefCell<HashMap<String, Box<dyn ClientHook>>>,
    /// Last time this entry was pulled from the pool (opened or cache
    /// hit). Drives idle eviction of USER sessions — cheap identity
    /// views, safe to drop and re-open (caretakers resolve through
    /// the pool per call).
    last_used: std::cell::Cell<std::time::Instant>,
}

impl SessionEntry {
    /// Pull a provided cap by interface name. The pull always yields
    /// a cap — a name the session doesn't serve resolves to a null
    /// cap whose calls fail — so Some() doesn't guarantee the
    /// interface exists; the error surfaces on first use.
    pub fn get(&self, interface: &str) -> Option<Box<dyn ClientHook>> {
        if let Some(h) = self.cache.borrow().get(interface) {
            return Some(h.add_ref());
        }
        use darude_wire::grain_v2_capnp::session;
        let client: session::Client = FromClientHook::new(self.session.add_ref());
        let mut req = client.get_request();
        req.get().set_interface(interface);
        let promise = req.send();
        let hook = promise.pipeline.get_cap().as_cap();
        // Keep the call driven; dropping the promise would cancel the
        // pipelined cap's resolution.
        tokio::task::spawn_local(async move {
            let _ = promise.promise.await;
        });
        self.cache.borrow_mut().insert(interface.to_string(), hook.add_ref());
        Some(hook)
    }

    /// Interface names pulled so far (diagnostic only).
    pub fn interface_names(&self) -> Vec<String> {
        self.cache.borrow().keys().cloned().collect()
    }
}

pub struct SessionPool {
    data_dir: PathBuf,
    entries: RefCell<HashMap<SessionKey, Rc<SessionEntry>>>,
    /// The per-instance PLATFORM CHANNEL: one per grain boot, opened
    /// before any user session. Carries requires and returns the
    /// grain's exports; platform work (spawn provisioning, wakes)
    /// uses this entry instead of borrowing an owner's principal.
    platform_channels: RefCell<HashMap<String, Rc<SessionEntry>>>,
    requires_resolver: RefCell<Rc<dyn RequiresResolver>>,
    /// The rights the platform channel hands a grain — its full owner
    /// vocabulary, so rights-gated factories construct their complete
    /// surface. The supervisor installs a manifest-backed lookup;
    /// the default hands no rights (tests).
    platform_rights: RefCell<Rc<dyn Fn(&str) -> Vec<String>>>,
    /// Broker handle, used to persist interface schemas a grain declares
    /// at handshake so the wire registry can rehydrate at boot. None in
    /// standalone test pools that don't exercise schema persistence.
    broker: Option<std::sync::Arc<darude_broker::Broker>>,
    /// ABI v2 registrations (docs/grain-abi-v2.md): grain id → the
    /// Grain cap the grain registered by dialing platform.sock, under
    /// a generation so a stale connection's death can't clobber a
    /// fresh re-registration. Presence here IS "this grain is v2 and
    /// up"; ensure_running + readiness guarantee it before sessions
    /// open.
    v2_grains: RefCell<HashMap<String, (u64, Box<dyn ClientHook>)>>,
    v2_generation: std::cell::Cell<u64>,
}

impl SessionPool {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            entries: RefCell::new(HashMap::new()),
            platform_channels: RefCell::new(HashMap::new()),
            requires_resolver: RefCell::new(Rc::new(EmptyRequiresResolver)),
            platform_rights: RefCell::new(Rc::new(|_| Vec::new())),
            broker: None,
            v2_grains: RefCell::new(HashMap::new()),
            v2_generation: std::cell::Cell::new(0),
        }
    }

    /// Pool that persists grain-declared interface schemas via `broker`.
    pub fn with_broker(data_dir: PathBuf, broker: std::sync::Arc<darude_broker::Broker>) -> Self {
        Self {
            data_dir,
            entries: RefCell::new(HashMap::new()),
            platform_channels: RefCell::new(HashMap::new()),
            requires_resolver: RefCell::new(Rc::new(EmptyRequiresResolver)),
            platform_rights: RefCell::new(Rc::new(|_| Vec::new())),
            broker: Some(broker),
            v2_grains: RefCell::new(HashMap::new()),
            v2_generation: std::cell::Cell::new(0),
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

    /// The installed resolver — the v2 registration path resolves the
    /// slot snapshot through the same lens as v1 requires delivery.
    pub fn requires_resolver(&self) -> Rc<dyn RequiresResolver> {
        self.requires_resolver.borrow().clone()
    }

    /// Register an ABI v2 grain's Grain cap (called by the
    /// platform.sock Bootstrap on registerGrain). Evicts any cached
    /// sessions from the previous body and returns the new
    /// registration's generation.
    pub fn v2_register(&self, grain_id: &str, hook: Box<dyn ClientHook>) -> u64 {
        let generation = self.v2_generation.get() + 1;
        self.v2_generation.set(generation);
        self.evict_grain(grain_id);
        self.platform_channels.borrow_mut().remove(grain_id);
        self.v2_grains.borrow_mut().insert(grain_id.to_string(), (generation, hook));
        generation
    }

    /// Clear a v2 registration — but only if it is still `generation`
    /// (a relaunch may already have re-registered on a fresh
    /// connection; its entry must survive the old connection's death).
    pub fn v2_clear_if(&self, grain_id: &str, generation: u64) {
        let removed = {
            let mut m = self.v2_grains.borrow_mut();
            if m.get(grain_id).is_some_and(|(g, _)| *g == generation) {
                m.remove(grain_id);
                true
            } else {
                false
            }
        };
        if removed {
            self.evict_grain(grain_id);
            self.platform_channels.borrow_mut().remove(grain_id);
        }
    }

    /// The registered Grain cap for a v2 grain, if one is live —
    /// what platform-initiated calls (slotBound pushes) go over.
    pub(crate) fn v2_grain(&self, grain_id: &str) -> Option<Box<dyn ClientHook>> {
        self.v2_grains.borrow().get(grain_id).map(|(_, h)| h.add_ref())
    }

    /// Is `grain_id` currently registered under ABI v2? Used to skip
    /// v1-era machinery (the rebind nudge) that has no meaning when
    /// nothing is snapshotted.
    pub fn is_v2(&self, grain_id: &str) -> bool {
        self.v2_grains.borrow().contains_key(grain_id)
    }

    /// Best-effort `Grain.slotRevoked` push to a registered grain —
    /// the sever-side twin of the offer path's slotBound push. Fire
    /// and forget: rows are the truth, a missed diff reconciles at
    /// the next pull; an unregistered grain simply gets nothing.
    pub fn push_slot_revoked(&self, grain_id: &str, slot: &str, label: &str) {
        let Some(hook) = self.v2_grain(grain_id) else { return };
        let grain: darude_wire::grain_v2_capnp::grain::Client =
            capnp::capability::FromClientHook::new(hook);
        let mut req = grain.slot_revoked_request();
        {
            let mut b = req.get();
            b.set_slot(slot);
            b.set_label(label);
        }
        let grain_id = grain_id.to_string();
        let slot = slot.to_string();
        tokio::task::spawn_local(async move {
            if let Err(e) = req.send().promise.await {
                tracing::debug!(grain = %grain_id, slot = %slot, "slotRevoked push: {e}");
            }
        });
    }

    /// Get an existing session or open a new one. Ensures the grain
    /// is running first (via `starter`), then opens a session on its registered hook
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
        // The platform channel precedes any user session (the grain's
        // instance-fact provisioning point). Cheap once open (map hit).
        self.get_or_open_platform(grain_id, starter).await?;
        // Sessions are objects on the registered connection — the
        // platform-channel open above guarantees the registration.
        let grain_hook = self.v2_grain(grain_id).ok_or_else(|| {
            anyhow!("grain {grain_id} has no v2 registration (the v1 session ABI is retired)")
        })?;
        let entry =
            open_session_v2(grain_hook, grain_id, principal, rights, false).await.with_context(
                || format!("open v2 session for grain {grain_id} as `{}`", principal.username),
            )?;
        let entry = Rc::new(entry);
        self.entries.borrow_mut().insert(key, entry.clone());
        Ok(entry)
    }

    /// Get (or open) the grain's PLATFORM CHANNEL: open a session on its
    /// registered hook,
    /// resolve the instance's requires, call platformHandshake, and
    /// cache the returned exports. Completing this is what the
    /// supervisor's readiness path validates against the manifest;
    /// platform work (spawn provisioning, wakes) reads caps off this
    /// entry.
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
    /// caller vouches that the process is up and its registration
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
        // Readiness IS the registration for a v2 grain, but the two
        // land on different tasks — poll briefly for the ordering.
        self.wait_for_registration(grain_id).await?;
        let grain_hook = self
            .v2_grain(grain_id)
            .ok_or_else(|| anyhow!("grain {grain_id}: registration vanished"))?;
        let rights = (self.platform_rights.borrow().clone())(grain_id);
        let entry =
            open_session_v2(grain_hook, grain_id, &PrincipalKey::anonymous(), &rights, true)
                .await
                .with_context(|| format!("open v2 platform session for grain {grain_id}"))?;
        let entry = Rc::new(entry);
        self.platform_channels.borrow_mut().insert(grain_id.to_string(), entry.clone());
        Ok(entry)
    }

    /// Wait briefly for the grain's v2 registration to land —
    /// readiness fires on the registration path, but the pool may ask
    /// a beat before the entry is stored.
    async fn wait_for_registration(&self, grain_id: &str) -> Result<()> {
        let deadline = std::time::Instant::now() + REGISTRATION_WAIT;
        loop {
            if self.v2_grains.borrow().contains_key(grain_id) {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(anyhow!(
                    "grain {grain_id}: no v2 registration within {:?} after \
                     ensure_running (the v1 session ABI is retired)",
                    REGISTRATION_WAIT
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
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
        entries
            .retain(|k, e| now.duration_since(e.last_used.get()) < max_idle || keep(&k.grain_id));
        before - entries.len()
    }
}

/// ABI v2 session open: initSession on the registered Grain cap —
/// an object on the grain's one connection, no dial.
async fn open_session_v2(
    grain_hook: Box<dyn ClientHook>,
    grain_id: &str,
    principal: &PrincipalKey,
    rights: &[String],
    is_platform: bool,
) -> Result<SessionEntry> {
    use darude_wire::grain_v2_capnp::grain;
    let client: grain::Client = FromClientHook::new(grain_hook);
    let mut req = client.init_session_request();
    {
        let mut p = req.get();
        {
            let mut pr = p.reborrow().init_principal();
            pr.set_username(&principal.username);
            pr.set_display_name(&principal.display_name);
            pr.set_user_id(&principal.user_id);
            pr.set_is_agent(principal.is_agent);
        }
        {
            let mut r = p.reborrow().init_rights(rights.len() as u32);
            for (i, right) in rights.iter().enumerate() {
                r.set(i as u32, right.as_str());
            }
        }
        p.set_is_platform(is_platform);
    }
    let resp = req.send().promise.await.map_err(|e| anyhow!("initSession for {grain_id}: {e}"))?;
    let session = resp.get()?.get_session()?;
    tracing::info!(grain = %grain_id, principal = %principal.username, is_platform,
        "v2 session opened");
    Ok(SessionEntry {
        session: session.into_client_hook(),
        cache: RefCell::new(HashMap::new()),
        last_used: std::cell::Cell::new(std::time::Instant::now()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::lazy_provider::NoopStarter;
    use crate::rpc::test_grain;
    use std::collections::HashMap;

    fn run<F: std::future::Future>(f: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, f)
    }

    // The split: the PLATFORM CHANNEL (opened first, exactly once,
    // is_platform + the grain's platform rights) precedes USER
    // sessions (identity only). Sessions are OBJECTS on the
    // registered connection; Session.get pulls per interface.
    #[test]
    fn platform_channel_precedes_user_sessions_and_get_pulls() {
        run(async {
            let data_dir =
                std::env::temp_dir().join(format!("darude-split-{}", uuid::Uuid::new_v4()));
            type Seen = Rc<RefCell<Vec<(bool, String, Vec<String>)>>>;
            let seen: Seen = Rc::new(RefCell::new(Vec::new()));
            let seen_f = seen.clone();
            let pool = SessionPool::new(data_dir);
            pool.set_platform_rights(Rc::new(|_| vec!["owner".to_string()]));
            test_grain::register(
                &pool,
                "g1",
                Rc::new(move |args| {
                    seen_f.borrow_mut().push((args.is_platform, args.username, args.rights));
                    let mut m: HashMap<String, Box<dyn ClientHook>> = HashMap::new();
                    struct Stub;
                    impl darude_wire::accept_cap_capnp::accept_cap::Server for Stub {}
                    let c: darude_wire::accept_cap_capnp::accept_cap::Client =
                        capnp_rpc::new_client(Stub);
                    m.insert("accept_cap.v1".into(), c.into_client_hook());
                    m
                }),
            );
            let starter: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);
            let alice = PrincipalKey {
                username: "alice".into(),
                display_name: "Alice".into(),
                ..Default::default()
            };
            let entry = pool
                .get_or_open("g1", &alice, &["edit".into()], &starter)
                .await
                .expect("session opens");
            // Session.get pulls a provided cap (and caches the pull).
            assert!(entry.get("accept_cap.v1").is_some());
            assert_eq!(entry.interface_names(), vec!["accept_cap.v1".to_string()]);
            // A second user needs no new platform channel.
            let bob = PrincipalKey { username: "bob".into(), ..Default::default() };
            pool.get_or_open("g1", &bob, &[], &starter).await.expect("bob opens");

            // Scoped so the RefCell borrow ends before the next await.
            {
                let seen = seen.borrow();
                assert_eq!(seen.len(), 3, "platform channel + two user sessions: {seen:?}");
                let (is_platform, user, rights) = &seen[0];
                assert!(is_platform);
                assert!(user.is_empty(), "platform channel is principal-less");
                assert_eq!(rights, &vec!["owner".to_string()], "platform rights delivered");
                for (is_platform, _, _) in &seen[1..] {
                    assert!(!is_platform);
                }
                assert_eq!(seen[1].1, "alice");
                assert_eq!(seen[2].1, "bob");
            }

            // An unregistered grain is an ERROR — the v1 dial is gone.
            let err = match pool.get_or_open("ghost", &alice, &[], &starter).await {
                Err(e) => e,
                Ok(_) => panic!("no registration must fail"),
            };
            assert!(format!("{err:#}").contains("no v2 registration"), "{err:#}");
        });
    }

    // Idle eviction drops USER sessions only; the platform channel is
    // boot-lifetime. A dropped user session transparently re-opens on
    // next use (caretakers resolve through the pool per call).
    #[test]
    fn idle_eviction_spares_the_platform_channel() {
        run(async {
            let data_dir =
                std::env::temp_dir().join(format!("darude-evict-{}", uuid::Uuid::new_v4()));
            let handshakes: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
            let seen = handshakes.clone();
            let pool = SessionPool::new(data_dir);
            test_grain::register(
                &pool,
                "g1",
                Rc::new(move |args| {
                    seen.borrow_mut().push(args.is_platform);
                    HashMap::new()
                }),
            );
            let starter: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);
            let alice = PrincipalKey { username: "alice".into(), ..Default::default() };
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
}
