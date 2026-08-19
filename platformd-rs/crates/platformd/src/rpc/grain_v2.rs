// ABI v2 dial-in registration, platform side (docs/grain-abi-v2.md;
// schemas/grain-v2.capnp).
//
// For any grain with a capnp surface the supervisor binds `<run>/platform.sock`
// BEFORE spawning and serves this Bootstrap on every accepted
// connection. The grain dials when its init is done and calls
// registerGrain — which IS readiness: the handler stores the Grain
// cap in the SessionPool (sessions are objects pulled over this one
// connection), resolves the manifest requires into the slot snapshot,
// hands back a GrainCtl for claims, and fires the supervisor's ready
// callback. No socket polling, no handshake retry loop.
//
// Lifecycle: each accepted connection runs its own RpcSystem; a
// re-registration (grain restart) replaces the pool entry under a new
// generation, and a connection ending clears its own generation only
// — a stale death can't clobber a fresh registration.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use capnp::capability::Promise;
use capnp_rpc::pry;
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use darude_wire::grain_v2_capnp::{bootstrap, grain_ctl};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::session_pool::{PrincipalKey, RequiresResolver, SessionPool};

/// Serve the per-grain platform.sock: accept loop, one RpcSystem per
/// connection, Bootstrap as the bootstrap cap. Spawned on the
/// LocalSet at instance start; lives for the instance's lifetime
/// (relaunches re-dial the same socket).
/// Builds the Principal cap for an `embodied: true` grain at
/// registration, or None when the manifest isn't embodied (the
/// closure encodes both the flag and the construction, so this module
/// needs no supervisor context).
pub type PrincipalFactory = Rc<dyn Fn() -> Option<Box<dyn capnp::private::capability::ClientHook>>>;

#[allow(clippy::too_many_arguments)]
pub async fn serve_platform_sock(
    sock_path: PathBuf,
    instance_id: String,
    pool: Rc<SessionPool>,
    broker: std::sync::Arc<darude_broker::Broker>,
    resolver: Rc<dyn RequiresResolver>,
    on_ready: Rc<dyn Fn()>,
    mk_principal: PrincipalFactory,
) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(&sock_path);
    let listener = tokio::net::UnixListener::bind(&sock_path)?;
    tracing::info!(instance = %instance_id, socket = %sock_path.display(),
        "grain v2: platform.sock listening");
    loop {
        let (stream, _) = listener.accept().await?;
        let (read, write) = stream.into_split();
        let network = twoparty::VatNetwork::new(
            futures::io::BufReader::new(read.compat()),
            futures::io::BufWriter::new(write.compat_write()),
            rpc_twoparty_capnp::Side::Server,
            Default::default(),
        );
        let boot = BootstrapImpl {
            instance_id: instance_id.clone(),
            pool: pool.clone(),
            broker: broker.clone(),
            resolver: resolver.clone(),
            on_ready: on_ready.clone(),
            mk_principal: mk_principal.clone(),
            my_generation: Rc::new(RefCell::new(None)),
        };
        let my_gen = boot.my_generation.clone();
        let client: bootstrap::Client = capnp_rpc::new_client(boot);
        let rpc_system = RpcSystem::new(
            Box::new(network),
            Some(capnp::capability::Client::new(
                capnp::capability::FromClientHook::into_client_hook(client),
            )),
        );
        let pool2 = pool.clone();
        let id2 = instance_id.clone();
        tokio::task::spawn_local(async move {
            let _ = rpc_system.await;
            // Connection gone = this registration's grain is gone.
            // Clear only OUR generation — a relaunch may already have
            // re-registered on a fresh connection.
            if let Some(g) = *my_gen.borrow() {
                pool2.v2_clear_if(&id2, g);
            }
        });
    }
}

struct BootstrapImpl {
    instance_id: String,
    pool: Rc<SessionPool>,
    broker: std::sync::Arc<darude_broker::Broker>,
    resolver: Rc<dyn RequiresResolver>,
    on_ready: Rc<dyn Fn()>,
    mk_principal: PrincipalFactory,
    /// The generation this connection's registration got, if any —
    /// what the connection-drop cleanup clears.
    my_generation: Rc<RefCell<Option<u64>>>,
}

impl bootstrap::Server for BootstrapImpl {
    fn register_grain(
        &mut self,
        params: bootstrap::RegisterGrainParams,
        mut results: bootstrap::RegisterGrainResults,
    ) -> Promise<(), capnp::Error> {
        let (grain_hook, slot_decls) = {
            let p = pry!(params.get());
            let g = pry!(p.get_grain());
            // The grain's needs-claims, carried in the register call
            // (the manifest exit) — decoded here, recorded below
            // BEFORE readiness fires so an offer that awaited this
            // registration can route against them immediately.
            let mut decls: Vec<darude_broker::SlotClaim> = Vec::new();
            for d in pry!(p.get_slot_decls()).iter() {
                let name = pry!(pry!(d.get_name()).to_str()).to_string();
                if name.is_empty() {
                    continue;
                }
                let interface = pry!(pry!(d.get_interface()).to_str()).to_string();
                let doc = pry!(pry!(d.get_doc()).to_str()).to_string();
                let mut rights = Vec::new();
                for r in pry!(d.get_rights()).iter() {
                    rights.push(pry!(pry!(r).to_str()).to_string());
                }
                decls.push(darude_broker::SlotClaim {
                    name,
                    interface,
                    rights,
                    many: d.get_many(),
                    doc,
                });
            }
            (capnp::capability::FromClientHook::into_client_hook(g), decls)
        };
        let instance_id = self.instance_id.clone();
        let pool = self.pool.clone();
        let broker = self.broker.clone();
        let resolver = self.resolver.clone();
        let on_ready = self.on_ready.clone();
        let mk_principal = self.mk_principal.clone();
        let my_gen = self.my_generation.clone();
        Promise::from_future(async move {
            // Record the needs-claims first: readiness (below) is the
            // signal offer routing awaits, so the claims must be rows
            // by the time it fires.
            for c in &slot_decls {
                if let Err(e) = broker.record_slot_claim(&instance_id, c) {
                    tracing::warn!(instance = %instance_id, slot = %c.name,
                        "grain v2: register slot claim: {e}");
                }
            }
            // Slot snapshot: the declared wiring, resolved for the
            // grain's own (anonymous) principal — v2 delivers wiring
            // once, at the sync point.
            let slots = resolver
                .resolve_for(&instance_id, &PrincipalKey::anonymous(), &[])
                .await
                .map_err(|e| capnp::Error::failed(format!("resolve slots: {e}")))?;
            let generation = pool.v2_register(&instance_id, grain_hook);
            *my_gen.borrow_mut() = Some(generation);
            tracing::info!(instance = %instance_id, gen = generation,
                slots = slots.len(), "grain v2: registered");

            let ctl: grain_ctl::Client = capnp_rpc::new_client(GrainCtlImpl {
                instance_id: instance_id.clone(),
                broker,
            });
            let mut r = results.get();
            r.set_ctl(ctl);
            // Identity is provisioned at birth, not wired: an
            // `embodied: true` grain gets its Principal here (the
            // factory returns None otherwise — the field stays null).
            if let Some(hook) = (mk_principal)() {
                use capnp::capability::FromClientHook;
                r.set_principal(FromClientHook::new(hook));
            }
            let mut out = r.reborrow().init_slots(slots.len() as u32);
            for (i, rc) in slots.into_iter().enumerate() {
                let mut s = out.reborrow().get(i as u32);
                s.set_slot(&rc.logical);
                s.set_label(&rc.label);
                s.get_cap().set_as_capability(rc.hook);
            }
            // Registration IS readiness.
            on_ready();
            Ok(())
        })
    }
}

/// The machine's half of the claims registry — the v2 face of
/// Self.announce/retract, same table, same rules, provenance fixed to
/// this instance by construction.
struct GrainCtlImpl {
    instance_id: String,
    broker: std::sync::Arc<darude_broker::Broker>,
}

impl grain_ctl::Server for GrainCtlImpl {
    fn announce(
        &mut self,
        params: grain_ctl::AnnounceParams,
        _results: grain_ctl::AnnounceResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let name = pry!(pry!(p.get_name()).to_str()).to_string();
        let interface_id = p.get_interface_id();
        let schema = pry!(p.get_schema());
        if name.is_empty() || interface_id == 0 {
            return Promise::err(capnp::Error::failed(
                "announce needs a name and a non-zero interface id".into(),
            ));
        }
        // Platform-SEEDED interfaces claim the fact without the bytes
        // — the boot registry is their authority. Merely-compiled app
        // interfaces (cap_echo.v1) still ship bytes: the platform
        // deliberately learns app schemas only from grains.
        let bytes: &[u8] =
            if darude_wire::platform_seeded(&name) { &[] } else { schema };
        pry!(self
            .broker
            .record_interface_claim(&self.instance_id, &name, interface_id, bytes)
            .map_err(|e| capnp::Error::failed(format!("announce: {e}"))));
        if !bytes.is_empty() && !darude_wire::reregister_schema(&name, interface_id, bytes.to_vec())
        {
            return Promise::err(capnp::Error::failed(format!(
                "announce: {name} already names a different interface"
            )));
        }
        tracing::info!(grain = %self.instance_id, interface = %name, "grain v2: announced");
        Promise::ok(())
    }

    fn retract(
        &mut self,
        params: grain_ctl::RetractParams,
        _results: grain_ctl::RetractResults,
    ) -> Promise<(), capnp::Error> {
        let name = pry!(pry!(pry!(params.get()).get_name()).to_str()).to_string();
        if name.is_empty() {
            return Promise::err(capnp::Error::failed("retract needs a name".into()));
        }
        pry!(self
            .broker
            .retract_interface_claim(&self.instance_id, &name)
            .map_err(|e| capnp::Error::failed(format!("retract: {e}"))));
        Promise::ok(())
    }

    fn declare_slot(
        &mut self,
        params: grain_ctl::DeclareSlotParams,
        _results: grain_ctl::DeclareSlotResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let s = pry!(p.get_slot());
        let name = pry!(pry!(s.get_name()).to_str()).to_string();
        if name.is_empty() {
            return Promise::err(capnp::Error::failed("declareSlot needs a name".into()));
        }
        let mut rights = Vec::new();
        for r in pry!(s.get_rights()).iter() {
            rights.push(pry!(pry!(r).to_str()).to_string());
        }
        let claim = darude_broker::SlotClaim {
            name: name.clone(),
            interface: pry!(pry!(s.get_interface()).to_str()).to_string(),
            rights,
            many: s.get_many(),
            doc: pry!(pry!(s.get_doc()).to_str()).to_string(),
        };
        pry!(self
            .broker
            .record_slot_claim(&self.instance_id, &claim)
            .map_err(|e| capnp::Error::failed(format!("declareSlot: {e}"))));
        tracing::info!(grain = %self.instance_id, slot = %name, many = claim.many,
            "grain v2: slot declared");
        Promise::ok(())
    }

    fn retract_slot(
        &mut self,
        params: grain_ctl::RetractSlotParams,
        _results: grain_ctl::RetractSlotResults,
    ) -> Promise<(), capnp::Error> {
        let name = pry!(pry!(pry!(params.get()).get_name()).to_str()).to_string();
        if name.is_empty() {
            return Promise::err(capnp::Error::failed("retractSlot needs a name".into()));
        }
        pry!(self
            .broker
            .retract_slot_claim(&self.instance_id, &name)
            .map_err(|e| capnp::Error::failed(format!("retractSlot: {e}"))));
        Promise::ok(())
    }
}
