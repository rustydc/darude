// Platform-side servers for schedule.v1 and saver.capnp.
//
// SaverImpl  — mint a SturdyRef token for one of the holder's own
//              restorable sub-objects. The save-side counterpart to the
//              restorable.v1 restore path; lets a grain hand out a saved
//              Trigger as opaque bytes without a live cap crossing the
//              membrane.
// ScheduleImpl — record clock-driven trigger fires (at/after/every) and
//              cancel them. The supervisor's schedule sweep does the
//              actual firing (see supervisor::schedule_sweep_once); this
//              just writes/removes broker rows.
//
// Both are constructed per-session in SupervisorRequiresResolver and
// authorized by the broker grant that delivered them (authority_cap_id),
// exactly like SpawnImpl.

use std::sync::Arc;

use capnp::capability::Promise;
use capnp_rpc::pry;
use darude_broker::Broker;
use darude_runtime::introspect::Value;
use darude_wire::saver_capnp::saver;
use darude_wire::schedule_v1_capnp::schedule;
use darude_wire::trigger_v1_capnp::trigger_value;

/// Wall-clock millis. Matches the platformd convention (no chrono dep).
fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// -- Saver ------------------------------------------------------------

pub struct SaverImpl {
    pub broker: Arc<Broker>,
    /// The grain that holds this Saver cap — owner_subject + provider_id
    /// of every token it mints (the grain reconstitutes its own
    /// sub-objects via restorable.v1).
    pub holder_instance_id: String,
    /// Broker cap row id for the Saver grant. Becomes parent_cap_id on
    /// every minted token, so revoking the Saver cap severs them all.
    pub authority_cap_id: String,
}

impl saver::Server for SaverImpl {
    fn save(
        &mut self,
        params: saver::SaveParams,
        mut results: saver::SaveResults,
    ) -> Promise<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed(format!(
                "saver: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        let p = pry!(params.get());
        let interface = pry!(pry!(p.get_interface()).to_str()).to_string();
        let object_id = pry!(p.get_object_id());
        // object_id is grain-opaque bytes; store url-safe base64 so it
        // round-trips through sturdy_refs.object_id (TEXT) and decodes
        // cleanly in restore_for_fire.
        use base64::Engine;
        let object_id_b64 =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(object_id);
        let token = pry!(self
            .broker
            .mint_sturdy_ref(
                &self.holder_instance_id,
                &interface,
                Some(&object_id_b64),
                &self.holder_instance_id,
                Some(&self.authority_cap_id),
            )
            .map_err(|e| capnp::Error::failed(format!("saver: mint: {e}"))));
        results.get().set_token(token.as_bytes());
        Promise::ok(())
    }
}

// -- Schedule ---------------------------------------------------------

pub struct ScheduleImpl {
    pub broker: Arc<Broker>,
    /// The grain that holds this Schedule cap. owner_subject on every
    /// row it creates; gates cancel() so a holder only cancels its own.
    pub holder_instance_id: String,
    /// Broker cap row id for the Schedule grant — parent_cap_id on every
    /// scheduled row, so revoking the cap stops (and prunes) its fires.
    pub authority_cap_id: String,
}

impl ScheduleImpl {
    fn revoked(&self) -> Option<Promise<(), capnp::Error>> {
        self.broker.is_severed(&self.authority_cap_id).then(|| {
            Promise::err(capnp::Error::failed(format!(
                "schedule: capability {} has been revoked",
                self.authority_cap_id
            )))
        })
    }

    /// Shared insert path for at/after/every. Validates the payload is
    /// data-only (a live cap can't be durably stored), serializes it,
    /// records the row, and writes the row id back as the cancel handle.
    fn insert(
        &self,
        token: &[u8],
        payload: trigger_value::Reader,
        fire_at: i64,
        repeat_ms: Option<i64>,
        id_out: capnp::data::Builder,
    ) -> Result<(), capnp::Error> {
        let token = std::str::from_utf8(token)
            .map_err(|e| capnp::Error::failed(format!("schedule: token not utf8: {e}")))?;
        let value = darude_runtime::trigger::read_trigger_value(payload)
            .map_err(|e| capnp::Error::failed(format!("schedule: read payload: {e}")))?;
        if value_contains_cap(&value) {
            return Err(capnp::Error::failed(
                "schedule: payload must be data-only; a live cap can't be \
                 durably stored (put a saved-Trigger token in the payload \
                 instead)"
                    .into(),
            ));
        }
        let payload_bytes = serialize_trigger_value(&value)
            .map_err(|e| capnp::Error::failed(format!("schedule: serialize payload: {e}")))?;
        let id = self
            .broker
            .schedule_trigger(
                token,
                Some(&payload_bytes),
                // Grain-held Schedule caps target trigger.v1's
                // fire-and-forget trigger(); None keeps that behavior.
                None,
                fire_at,
                repeat_ms,
                &self.holder_instance_id,
                Some(&self.authority_cap_id),
            )
            .map_err(|e| capnp::Error::failed(format!("schedule: record: {e}")))?;
        // init_id(ID_LEN) sized the buffer to a uuid v4 string; ids are
        // exactly that length, so copy straight in.
        id_out.copy_from_slice(id.as_bytes());
        Ok(())
    }
}

impl schedule::Server for ScheduleImpl {
    fn at(
        &mut self,
        params: schedule::AtParams,
        mut results: schedule::AtResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.revoked() {
            return e;
        }
        let p = pry!(params.get());
        let fire_at = p.get_epoch_millis();
        let token = pry!(p.get_token()).to_vec();
        let payload = pry!(p.get_payload());
        let id_out = results.get().init_id(ID_LEN);
        pry!(self.insert(&token, payload, fire_at, None, id_out));
        Promise::ok(())
    }

    fn after(
        &mut self,
        params: schedule::AfterParams,
        mut results: schedule::AfterResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.revoked() {
            return e;
        }
        let p = pry!(params.get());
        let fire_at = now_millis().saturating_add(p.get_delay_millis() as i64);
        let token = pry!(p.get_token()).to_vec();
        let payload = pry!(p.get_payload());
        let id_out = results.get().init_id(ID_LEN);
        pry!(self.insert(&token, payload, fire_at, None, id_out));
        Promise::ok(())
    }

    fn every(
        &mut self,
        params: schedule::EveryParams,
        mut results: schedule::EveryResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.revoked() {
            return e;
        }
        let p = pry!(params.get());
        let period = p.get_period_millis();
        if period == 0 {
            return Promise::err(capnp::Error::failed(
                "schedule.every: periodMillis must be > 0".into(),
            ));
        }
        // First fire one period out (not immediately).
        let fire_at = now_millis().saturating_add(period as i64);
        let token = pry!(p.get_token()).to_vec();
        let payload = pry!(p.get_payload());
        let id_out = results.get().init_id(ID_LEN);
        pry!(self.insert(&token, payload, fire_at, Some(period as i64), id_out));
        Promise::ok(())
    }

    fn cancel(
        &mut self,
        params: schedule::CancelParams,
        _results: schedule::CancelResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let id_bytes = pry!(p.get_id());
        let id = pry!(std::str::from_utf8(id_bytes)
            .map_err(|e| capnp::Error::failed(format!("schedule.cancel: id not utf8: {e}"))));
        // Scoped to this holder — a cap can only cancel rows it created.
        pry!(self
            .broker
            .delete_scheduled_trigger(id, Some(&self.holder_instance_id))
            .map_err(|e| capnp::Error::failed(format!("schedule.cancel: {e}"))));
        Promise::ok(())
    }
}

/// Length of a scheduled-trigger id (a uuid v4 hyphenated string).
const ID_LEN: u32 = 36;

/// True if a payload tree carries a live capability anywhere — the cap
/// arm of TriggerValue surfaces as an OpaqueCap-shaped struct (with a
/// `Value::Cap`) or a bare `Value::Cap`. Scheduled payloads must be
/// data-only since they're stored and replayed long after the call.
fn value_contains_cap(v: &Value) -> bool {
    match v {
        Value::Cap(_) => true,
        Value::List(items) => items.iter().any(value_contains_cap),
        Value::Struct(fields) => fields.iter().any(|(_, v)| value_contains_cap(v)),
        _ => false,
    }
}

/// Serialize a (cap-free) `Value` into a standalone TriggerValue message
/// for durable storage in scheduled_triggers.payload.
fn serialize_trigger_value(v: &Value) -> anyhow::Result<Vec<u8>> {
    let mut msg = capnp::message::Builder::new_default();
    darude_runtime::trigger::build_trigger_value(
        msg.init_root::<trigger_value::Builder>(),
        v,
    )?;
    Ok(capnp::serialize::write_message_to_words(&msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::session_pool::PrincipalKey;
    use capnp::capability::FromClientHook;
    use darude_broker::{Broker, Db, GrantParams};

    fn fresh_broker() -> Arc<Broker> {
        Arc::new(Broker::new(Db::memory().unwrap()).unwrap())
    }

    fn grant(b: &Broker) -> String {
        b.grant_capability(&GrantParams {
            subject_id: "holder".into(),
            object_id: "holder".into(),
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
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, f)
    }

    #[test]
    fn saver_mints_token_for_holder_sub_object() {
        run(async {
            let b = fresh_broker();
            let auth = grant(&b);
            let client: saver::Client = capnp_rpc::new_client(SaverImpl {
                broker: b.clone(),
                holder_instance_id: "holder".into(),
                authority_cap_id: auth.clone(),
            });
            let mut req = client.save_request();
            req.get().set_interface("trigger.v1");
            req.get().set_object_id(b"my-blob");
            let resp = req.send().promise.await.unwrap();
            let token = std::str::from_utf8(resp.get().unwrap().get_token().unwrap())
                .unwrap()
                .to_string();
            // The token restores (privileged) to the holder's interface
            // + blob, and is anchored at the Saver grant.
            let row = b.restore_sturdy_ref_privileged(&token).unwrap().unwrap();
            assert_eq!(row.provider_id, "holder");
            assert_eq!(row.interface, "trigger.v1");
            assert_eq!(row.parent_cap_id.as_deref(), Some(auth.as_str()));
            // Severing the Saver cap kills the token.
            b.sever(&auth, "test").unwrap();
            assert!(b.restore_sturdy_ref_privileged(&token).unwrap().is_none());
        });
    }

    #[test]
    fn schedule_after_records_row_and_cancel_removes_it() {
        run(async {
            let b = fresh_broker();
            let auth = grant(&b);
            let client: schedule::Client = capnp_rpc::new_client(ScheduleImpl {
                broker: b.clone(),
                holder_instance_id: "holder".into(),
                authority_cap_id: auth.clone(),
            });
            let mut req = client.after_request();
            req.get().set_delay_millis(50_000);
            req.get().set_token(b"tok");
            req.get().init_payload().set_null(());
            let resp = req.send().promise.await.unwrap();
            let id = std::str::from_utf8(resp.get().unwrap().get_id().unwrap())
                .unwrap()
                .to_string();
            assert!(b.next_scheduled_trigger_at().unwrap().is_some());

            // Cancel scoped to the holder removes it.
            let mut creq = client.cancel_request();
            creq.get().set_id(id.as_bytes());
            creq.send().promise.await.unwrap();
            assert!(b.next_scheduled_trigger_at().unwrap().is_none());
        });
    }

    #[test]
    fn schedule_rejects_cap_bearing_payload() {
        run(async {
            let b = fresh_broker();
            let auth = grant(&b);
            let client: schedule::Client = capnp_rpc::new_client(ScheduleImpl {
                broker: b.clone(),
                holder_instance_id: "holder".into(),
                authority_cap_id: auth,
            });
            let mut req = client.at_request();
            req.get().set_epoch_millis(now_millis() + 1000);
            req.get().set_token(b"tok");
            // Put a live cap in the payload's cap arm: a self-cap is fine
            // as a stand-in — what matters is the cap arm is populated.
            {
                let payload = req.get().init_payload();
                let mut oc = payload.init_cap();
                oc.set_interface_id(1);
                let stub: saver::Client = capnp_rpc::new_client(SaverImpl {
                    broker: b.clone(),
                    holder_instance_id: "x".into(),
                    authority_cap_id: "x".into(),
                });
                oc.reborrow().init_cap().set_as_capability(stub.into_client_hook());
            }
            let err = match req.send().promise.await {
                Ok(_) => panic!("cap-bearing payload should be rejected"),
                Err(e) => e,
            };
            assert!(err.to_string().contains("data-only"), "got: {err}");
            assert!(b.next_scheduled_trigger_at().unwrap().is_none());
            let _ = PrincipalKey::anonymous; // keep import used in all cfgs
        });
    }
}
