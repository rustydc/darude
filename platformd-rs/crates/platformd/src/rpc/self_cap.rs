// self.v1 — the reflective self-discovery handle (docs/self-discovery.md,
// "The `Self` metacap", migration step 2). The READ half:
//
//   held() — enumerate the caps this principal holds, as cap-detail entries
//            (rpc::discovery::enumerate_held over Broker::held_caps). Lazy:
//            metadata only, no live cap, so listing wakes no saved provider.
//   get(label) — vend a live cap for one entry, membraned and dialed under
//            the grant's own rights: a held grant is wrapped in a fresh
//            caretaker (mint_caretaker, exactly as the requires resolver and
//            shelf do); a saved cap is re-vended as its durable wrapper
//            (DurableTriggerHook, exactly as the handshake re-vend does).
//
// HELD, not rooted (docs/self-discovery.md, "Hold vs. rooted"): held()
// enumerates `subject`'s holdings — the shelf — never the delegation
// subtree, which drives sever/observe. Constructed per-session in
// SupervisorRequiresResolver and sever-anchored on the grant that delivered
// it (authority_cap_id), like the other platform-served caps.
//
// Deferred (later migration steps): watch() (needs broker listener handles —
// a grain re-enumerates per turn until then), the operations half
// (observe/sever/spawn/attenuate), and vending platform-synthesized caps
// through get() (those still arrive via requires).

use std::rc::Rc;
use std::sync::Arc;

use capnp::capability::Promise;
use capnp_rpc::pry;
use darude_broker::{Broker, CapSource, Db};

use super::generic_caretaker::mint_caretaker;
use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::session_pool::{PrincipalKey, SessionPool};
use super::triggers::DurableTriggerHook;
use darude_wire::self_v1_capnp::self_;
use darude_wire::trigger_v1_capnp::trigger;

pub struct SelfImpl {
    pub db: Db,
    pub broker: Arc<Broker>,
    pub sessions: Rc<SessionPool>,
    pub starter: Rc<dyn InstanceStarter>,
    /// Whose authority this handle reflects — the principal whose held caps
    /// `held()` enumerates and `get()` vends. The discovery root.
    pub subject_id: String,
    /// The session principal, used to dial a provider for a grant that
    /// carries no offerer (mirrors the requires resolver's fallback).
    pub principal: PrincipalKey,
    /// Broker row anchoring sever for this handle.
    pub authority_cap_id: String,
    pub session_id: String,
}

impl SelfImpl {
    fn check_severed(&self) -> Result<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Err(capnp::Error::failed(format!(
                "self: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        Ok(())
    }
}

impl darude_wire::introspectable_capnp::introspectable::Server for SelfImpl {
    fn what_am_i(
        &mut self,
        _: darude_wire::introspectable_capnp::introspectable::WhatAmIParams,
        mut results: darude_wire::introspectable_capnp::introspectable::WhatAmIResults,
    ) -> Promise<(), capnp::Error> {
        use capnp::traits::HasTypeId;
        results.get().set_interface_id(self_::Client::TYPE_ID);
        Promise::ok(())
    }
}

impl self_::Server for SelfImpl {
    fn held(
        &mut self,
        _: self_::HeldParams,
        mut results: self_::HeldResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        // The owner sees its whole shelf; rights-filtering is a query knob on
        // enumerate_held for attenuated sessions (unused here for now).
        let caps = pry!(super::discovery::enumerate_held(&self.db, &self.broker, &self.subject_id, &[])
            .map_err(|e| capnp::Error::failed(format!("self.held: {e:#}"))));
        let mut list = results.get().init_entries(caps.len() as u32);
        for (i, c) in caps.iter().enumerate() {
            let mut ent = list.reborrow().get(i as u32);
            ent.set_label(c.label.as_deref().unwrap_or(""));
            if let Some(iface) = c.interface.as_deref() {
                ent.set_interface(iface);
                if let Some((iface_id, _)) = darude_wire::schema_for_interface(iface) {
                    ent.set_interface_id(iface_id);
                }
            }
            let mut rights = ent.reborrow().init_rights(c.rights.len() as u32);
            for (j, r) in c.rights.iter().enumerate() {
                rights.set(j as u32, r.as_str());
            }
            ent.set_source(match c.source {
                CapSource::Grant => self_::Source::Grant,
                CapSource::Saved => self_::Source::Saved,
            });
            ent.set_offerer(c.offerer_username.as_deref().unwrap_or(""));
            ent.set_tag(c.display_tag.as_deref().unwrap_or(""));
        }
        Promise::ok(())
    }

    fn get(
        &mut self,
        params: self_::GetParams,
        mut results: self_::GetResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let label = pry!(pry!(pry!(params.get()).get_label()).to_str()).to_string();
        let caps = pry!(super::discovery::enumerate_held(&self.db, &self.broker, &self.subject_id, &[])
            .map_err(|e| capnp::Error::failed(format!("self.get: {e:#}"))));
        let Some(entry) = caps.into_iter().find(|c| c.label.as_deref() == Some(label.as_str())) else {
            results.get().set_found(false);
            return Promise::ok(());
        };
        let interface = entry.interface.clone().unwrap_or_default();

        let hook: Box<dyn capnp::private::capability::ClientHook> = match entry.source {
            CapSource::Saved => {
                // Re-vend the durable wrapper, exactly as the handshake does.
                DurableTriggerHook::new(
                    self.subject_id.clone(),
                    entry.token.clone().unwrap_or_default(),
                    entry.parent_id.clone(),
                    self.db.clone(),
                    self.broker.clone(),
                    self.sessions.clone(),
                    self.starter.clone(),
                )
            }
            CapSource::Grant => {
                // Platform-synthesized caps are served by platformd, not a
                // provider grain — they arrive via requires, not through a
                // caretaker. Vending them through Self is a later step.
                if super::is_platform_synth(&interface) {
                    return Promise::err(capnp::Error::failed(format!(
                        "self.get: {label:?} ({interface}) is a platform capability — \
                         acquired via requires, not vendable through Self yet"
                    )));
                }
                let Ok(Some(row)) = self.broker.get_capability(&entry.cap_id) else {
                    return Promise::err(capnp::Error::failed(format!(
                        "self.get: cap row {} is gone",
                        entry.cap_id
                    )));
                };
                // Dial as the offerer for an offered cap, else as the session
                // principal — the requires resolver's exact rule.
                let source_principal = match row.offerer_username.as_deref() {
                    Some(u) if !u.is_empty() => PrincipalKey {
                        username: u.to_string(),
                        display_name: super::offer::lookup_display_name(&self.db, u)
                            .unwrap_or_default(),
                    },
                    _ => self.principal.clone(),
                };
                let provider = LazyProvider::direct(
                    row.object_id.clone(),
                    interface.clone(),
                    self.starter.clone(),
                    self.sessions.clone(),
                    source_principal,
                    entry.rights.clone(),
                );
                match mint_caretaker(
                    &self.broker,
                    &row,
                    &interface,
                    &self.subject_id,
                    &self.session_id,
                    provider,
                ) {
                    Some(h) => h,
                    None => {
                        return Promise::err(capnp::Error::failed(format!(
                            "self.get: could not mint caretaker for {label:?}"
                        )))
                    }
                }
            }
        };

        let mut r = results.get();
        if let Some((iface_id, schema)) = darude_wire::schema_for_interface(&interface) {
            r.set_interface_id(iface_id);
            r.set_schema(schema);
        }
        r.set_found(true);
        r.init_cap().set_as_capability(hook);
        Promise::ok(())
    }

    fn watch(
        &mut self,
        params: self_::WatchParams,
        _results: self_::WatchResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.check_severed());
        let cb: trigger::Client = pry!(pry!(params.get()).get_cb());
        let subject = self.subject_id.clone();

        // A broker event listener (Send) can't hold the !Send Trigger cap or
        // await, so it bridges over an mpsc to a LocalSet task that owns the
        // cap and fires it. The Subscription lives in that task; when the cap
        // dies (grain gone/hibernated) the fire fails, the task ends, and the
        // Subscription drops — deregistering the listener. No leak, no wake.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let sub = self.broker.subscribe(move |ev| {
            let hit = match ev {
                // A cap granted TO me — a new tool/share appeared.
                darude_broker::BrokerEvent::Mint { subject_id, .. } => *subject_id == subject,
                // A revoke somewhere — coarse: re-enumerate to see if it was
                // mine (severs are rare; the poke is cheap).
                darude_broker::BrokerEvent::Sever { .. } => true,
                _ => false,
            };
            if hit {
                // Receiver gone (task ended) => ignore.
                let _ = tx.send(());
            }
        });

        tokio::task::spawn_local(async move {
            // Move the Subscription in so it lives exactly as long as the
            // firing loop; dropping it here deregisters the listener.
            let _sub = sub;
            while rx.recv().await.is_some() {
                // Coalesce a burst into one poke (a busy authority shouldn't
                // fire N re-enumerates).
                while rx.try_recv().is_ok() {}
                let mut req = cb.trigger_request();
                req.get().init_payloads(0);
                if req.send().promise.await.is_err() {
                    // The callback is dead (holder gone). Stop watching.
                    break;
                }
            }
        });
        Promise::ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::GrantParams;

    fn run<F: std::future::Future>(f: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, f)
    }

    #[allow(clippy::too_many_arguments)]
    fn mk(
        b: &Broker,
        subject: &str,
        object: &str,
        rights: Vec<String>,
        logical: Option<&str>,
        offer_label: Option<&str>,
        offer_interface: Option<&str>,
        offerer: Option<&str>,
    ) -> String {
        b.grant_capability(&GrantParams {
            subject_id: subject.into(),
            object_id: object.into(),
            rights,
            parent_id: None,
            logical: logical.map(Into::into),
            display_tag: None,
            offerer_username: offerer.map(Into::into),
            offer_label: offer_label.map(Into::into),
            offer_interface: offer_interface.map(Into::into),
        })
        .unwrap()
    }

    fn self_impl(b: &Arc<Broker>, subject: &str, auth: &str) -> SelfImpl {
        let data_dir = std::env::temp_dir().join(format!("selftest-{}", uuid::Uuid::new_v4()));
        SelfImpl {
            db: b.db(),
            broker: b.clone(),
            sessions: Rc::new(SessionPool::new(data_dir)),
            starter: Rc::new(super::super::lazy_provider::NoopStarter),
            subject_id: subject.into(),
            principal: PrincipalKey::anonymous(),
            authority_cap_id: auth.into(),
            session_id: "test".into(),
        }
    }

    #[test]
    fn held_projects_grants_and_saved_and_get_vends_a_grant() {
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            // An offered tool (a leaf cap the agent would lower).
            let echo = mk(&b, "me", "toolgrain", vec!["use".into()], None, Some("echo"),
                Some("web.fetch.v1"), Some("alice"));
            // A platform-synth grant (interface set on the row for the test).
            mk(&b, "me", "me", vec![], Some("spawner"), Some("spawner"), Some("spawn.v1"), None);
            // A durable saved cap the principal holds.
            let anchor = mk(&b, "me", "provider", vec![], None, None, None, None);
            let tok = b.mint_sturdy_ref("provider", "trigger.v1", Some("o"), "me", Some(&anchor)).unwrap();
            b.record_saved_cap("me", &tok, "immediate", None).unwrap();

            let client: self_::Client = capnp_rpc::new_client(self_impl(&b, "me", &echo));

            // held(): all three sources surface, with detail.
            let resp = client.held_request().send().promise.await.unwrap();
            let entries = resp.get().unwrap().get_entries().unwrap();
            let mut by_label = std::collections::HashMap::new();
            for e in entries.iter() {
                by_label.insert(
                    e.get_label().unwrap().to_str().unwrap().to_string(),
                    (
                        e.get_interface().unwrap().to_str().unwrap().to_string(),
                        e.get_source().unwrap(),
                    ),
                );
            }
            assert_eq!(by_label["echo"].0, "web.fetch.v1");
            assert_eq!(by_label["echo"].1, self_::Source::Grant);
            assert_eq!(by_label["spawner"].0, "spawn.v1");
            // The saved cap is labelled by its interface today.
            assert_eq!(by_label["trigger.v1"].1, self_::Source::Saved);

            // get() vends a live cap for the offered tool (lazily — no dial).
            let mut req = client.get_request();
            req.get().set_label("echo");
            let got = req.send().promise.await.unwrap();
            let g = got.get().unwrap();
            assert!(g.get_found());
            assert_ne!(g.get_interface_id(), 0, "interfaceId packaged for lowering");
            assert!(g.has_cap(), "a live cap came back");

            // A platform-synth cap is not vendable through Self yet.
            let mut preq = client.get_request();
            preq.get().set_label("spawner");
            let err = match preq.send().promise.await {
                Ok(_) => panic!("platform-synth get should error"),
                Err(e) => e,
            };
            assert!(err.to_string().contains("platform capability"), "got: {err}");

            // Unknown label -> found=false, no cap.
            let mut mreq = client.get_request();
            mreq.get().set_label("nope");
            let miss = mreq.send().promise.await.unwrap();
            assert!(!miss.get().unwrap().get_found());
        });
    }

    #[test]
    fn watch_fires_the_callback_on_a_grant_to_the_subject() {
        use std::cell::Cell;
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let auth = mk(&b, "me", "me", vec![], None, None, None, None);
            let client: self_::Client = capnp_rpc::new_client(self_impl(&b, "me", &auth));

            // A recording callback that counts the pokes it receives.
            let hits = Rc::new(Cell::new(0usize));
            struct Rec {
                hits: Rc<Cell<usize>>,
            }
            impl darude_wire::persistent_capnp::persistent::Server for Rec {}
            impl trigger::Server for Rec {
                fn trigger(
                    &mut self,
                    _: trigger::TriggerParams,
                    _: trigger::TriggerResults,
                ) -> Promise<(), capnp::Error> {
                    self.hits.set(self.hits.get() + 1);
                    Promise::ok(())
                }
            }
            let cb: trigger::Client = capnp_rpc::new_client(Rec { hits: hits.clone() });

            let mut req = client.watch_request();
            req.get().set_cb(cb);
            req.send().promise.await.unwrap();

            // A grant TO "me" emits Mint -> the watch listener pokes the cb.
            let _g = mk(&b, "me", "toolgrain", vec![], None, Some("new-tool"), Some("web.fetch.v1"), None);

            // Let the bridged spawn_local task run the poke to completion.
            for _ in 0..100 {
                if hits.get() > 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(hits.get() >= 1, "watch cb should have been poked on the grant");
        });
    }

    #[test]
    fn severed_self_refuses() {
        run(async {
            let b = Arc::new(Broker::new(Db::memory().unwrap()).unwrap());
            let auth = mk(&b, "me", "me", vec![], None, None, None, None);
            b.sever(&auth, "test").unwrap();
            let client: self_::Client = capnp_rpc::new_client(self_impl(&b, "me", &auth));
            let err = match client.held_request().send().promise.await {
                Ok(_) => panic!("severed Self should refuse held()"),
                Err(e) => e,
            };
            assert!(err.to_string().contains("revoked"), "got: {err}");
        });
    }
}
