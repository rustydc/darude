// Platform-side server for delegate.v1 — held-cap delegation.
//
// DelegateImpl lets the holder grain hand one of its saved sub-caps (a
// SturdyRef token it got from `save()`) to another grain. It's the
// grain-facing surface over `Broker::delegate_held`: the broker verifies
// the holder actually holds the token, then mints the recipient its own
// grant + token for the same sub-object (see the broker method for the
// full mechanics). The recipient picks it up on its next handshake via
// the ordinary durable re-vend path.
//
// Constructed per-session in SupervisorRequiresResolver and authorized by
// the broker grant that delivered it (authority_cap_id), exactly like
// SaverImpl/ScheduleImpl. The authority cap is BOTH the revocation anchor
// for the Delegate cap itself AND — because delegate() only acts on caps
// the holder already holds — a fail-closed gate: a revoked Delegate cap
// can mint nothing.

use std::rc::Rc;
use std::sync::Arc;

use capnp::capability::Promise;
use capnp_rpc::pry;
use darude_broker::{Broker, Db};
use darude_wire::delegate_v1_capnp::delegate;

/// Post-mint delivery plumbing: with this present, a fresh delegation
/// is SLOT-TARGETED at the recipient (auto-routed into a matching
/// declared slot, slotBound diff pushed) instead of sitting as an
/// unslotted grant until the recipient's next pull — the stage-2
/// graveyard tail. Absent in bare unit tests, where the rows alone are
/// under test.
#[derive(Clone)]
pub struct DeliveryCtx {
    pub db: Db,
    pub sessions: Rc<super::session_pool::SessionPool>,
    pub starter: Rc<dyn super::lazy_provider::InstanceStarter>,
}

pub struct DelegateImpl {
    pub broker: Arc<Broker>,
    /// The grain that holds this Delegate cap — the `holder` whose saved
    /// caps it may share. delegate_held authorizes against this subject,
    /// so a grain can only delegate tokens it actually holds.
    pub holder_instance_id: String,
    /// Broker cap row id for the Delegate grant. Revoking it stops the
    /// grain from delegating anything further (checked here); it does NOT
    /// retroactively revoke already-made delegations — those chain under
    /// the holder's own hold on each source cap, not under this grant.
    pub authority_cap_id: String,
    /// See DeliveryCtx. None = rows only (tests).
    pub delivery: Option<DeliveryCtx>,
}

impl delegate::Server for DelegateImpl {
    fn delegate(
        &mut self,
        params: delegate::DelegateParams,
        mut results: delegate::DelegateResults,
    ) -> Promise<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed(format!(
                "delegate: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        let p = pry!(params.get());
        let token = pry!(std::str::from_utf8(pry!(p.get_token()))
            .map_err(|e| capnp::Error::failed(format!("delegate: token not utf8: {e}"))));
        let recipient = pry!(pry!(p.get_recipient()).to_str()).to_string();
        if recipient.is_empty() {
            return Promise::err(capnp::Error::failed(
                "delegate: recipient must be a non-empty instance id".into(),
            ));
        }
        let mut rights: Vec<String> = Vec::new();
        for r in pry!(p.get_rights()).iter() {
            rights.push(pry!(pry!(r).to_str()).to_string());
        }

        let (grant, recipient_token) = pry!(self
            .broker
            .delegate_held(&self.holder_instance_id, token, &recipient, &rights)
            .map_err(|e| capnp::Error::failed(format!("delegate: {e}"))));
        results.get().set_recipient_token(recipient_token.as_bytes());
        // Slot-target the recipient's grant, detached: the token return
        // must not wait on the recipient's wiring, and the row is the
        // durable delivery either way.
        if let Some(ctx) = self.delivery.clone() {
            let broker = self.broker.clone();
            tokio::task::spawn_local(async move {
                if let Err(e) = super::offer::slot_target_grant(
                    &grant,
                    &recipient,
                    &ctx.db,
                    &broker,
                    ctx.sessions,
                    ctx.starter,
                )
                .await
                {
                    tracing::warn!(recipient = %recipient, "delegate: slot-target: {e}");
                }
            });
        }
        Promise::ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::{Broker, Db, GrantParams};

    fn fresh_broker() -> Arc<Broker> {
        Arc::new(Broker::new(Db::memory().unwrap()).unwrap())
    }

    fn grant(b: &Broker, subject: &str) -> String {
        b.grant_capability(&GrantParams {
            subject_id: subject.into(),
            object_id: "provider".into(),
            rights: vec![],
            parent_id: None,
            logical: None,
            display_tag: None,
            offerer_username: None,
            offer_label: None,
            offer_interface: None,
        })
        .unwrap()
    }

    fn run<F: std::future::Future>(f: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, f)
    }

    #[test]
    fn delegate_shares_a_held_token_to_a_recipient() {
        run(async {
            let b = fresh_broker();
            // The holder holds a saved sub-cap.
            let hold = grant(&b, "holder");
            let src = b
                .mint_sturdy_ref("provider", "foo.v1", Some("obj-1"), "holder", Some(&hold))
                .unwrap();
            b.record_saved_cap("holder", &src, "immediate", None, "").unwrap();

            // The Delegate cap the holder was vended.
            let auth = grant(&b, "holder");
            let client: delegate::Client = capnp_rpc::new_client(DelegateImpl {
                broker: b.clone(),
                holder_instance_id: "holder".into(),
                authority_cap_id: auth.clone(),
                delivery: None,
            });

            let mut req = client.delegate_request();
            req.get().set_token(src.as_bytes());
            req.get().set_recipient("subagent");
            req.get().init_rights(1).set(0, "read");
            let resp = req.send().promise.await.unwrap();
            let rtok = std::str::from_utf8(resp.get().unwrap().get_recipient_token().unwrap())
                .unwrap()
                .to_string();

            // The recipient now holds a saved cap for the SAME sub-object,
            // keyed by the returned token — its re-vend pickup.
            let saved = b.list_saved_caps("subagent").unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].token, rtok);
            let row = b.restore_sturdy_ref_privileged(&rtok).unwrap().unwrap();
            assert_eq!(row.provider_id, "provider");
            assert_eq!(row.interface, "foo.v1");
            assert_eq!(row.object_id.as_deref(), Some("obj-1"));
        });
    }

    #[test]
    fn delegate_refuses_a_token_the_holder_does_not_hold() {
        run(async {
            let b = fresh_broker();
            // A token held by SOMEONE ELSE.
            let other = grant(&b, "other");
            let foreign =
                b.mint_sturdy_ref("provider", "foo.v1", Some("o"), "other", Some(&other)).unwrap();
            b.record_saved_cap("other", &foreign, "immediate", None, "").unwrap();

            let auth = grant(&b, "holder");
            let client: delegate::Client = capnp_rpc::new_client(DelegateImpl {
                broker: b.clone(),
                holder_instance_id: "holder".into(),
                authority_cap_id: auth,
                delivery: None,
            });
            let mut req = client.delegate_request();
            req.get().set_token(foreign.as_bytes());
            req.get().set_recipient("subagent");
            let err = match req.send().promise.await {
                Ok(_) => panic!("must refuse a token the holder does not hold"),
                Err(e) => e,
            };
            assert!(err.to_string().contains("does not hold"), "got: {err}");
            assert!(b.list_saved_caps("subagent").unwrap().is_empty());
        });
    }

    #[test]
    fn delegate_refused_when_authority_severed() {
        run(async {
            let b = fresh_broker();
            let hold = grant(&b, "holder");
            let src =
                b.mint_sturdy_ref("provider", "foo.v1", Some("o"), "holder", Some(&hold)).unwrap();
            b.record_saved_cap("holder", &src, "immediate", None, "").unwrap();

            let auth = grant(&b, "holder");
            b.sever(&auth, "test").unwrap();
            let client: delegate::Client = capnp_rpc::new_client(DelegateImpl {
                broker: b.clone(),
                holder_instance_id: "holder".into(),
                authority_cap_id: auth,
                delivery: None,
            });
            let mut req = client.delegate_request();
            req.get().set_token(src.as_bytes());
            req.get().set_recipient("subagent");
            let err = match req.send().promise.await {
                Ok(_) => panic!("a revoked Delegate cap must mint nothing"),
                Err(e) => e,
            };
            assert!(err.to_string().contains("revoked"), "got: {err}");
            assert!(b.list_saved_caps("subagent").unwrap().is_empty());
        });
    }
}
