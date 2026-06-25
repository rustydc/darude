// Trigger firing — the platform's side of saved-Trigger delivery.
//
// A "saved Trigger" is a SturdyRef token (saver.capnp) whose target is a
// `trigger.v1.Trigger` sub-object on some grain. Firing it means:
//
//   1. restore_for_fire: token -> live, caretaker-wrapped Trigger cap.
//      Composes three existing pieces — a privileged SturdyRef lookup
//      (sever-checked, owner-check skipped because the platform is the
//      TCB acting on the holder's behalf), a LazyProvider that wakes the
//      target grain and reconstitutes the sub-object via restorable.v1,
//      and mint_caretaker for audit/sever/save plumbing.
//   2. deliver: call Trigger.trigger(payload) on that cap.
//
// Both the clock sweep (Schedule) and event sources (Deliver) route
// through `deliver`. The platform never learns what a token targets or
// why it fired — only opaque bytes and a payload.

use std::rc::Rc;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use base64::Engine;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_broker::{Broker, CapabilityRow, Db};
use darude_runtime::introspect::{dynamic_call, SchemaCache, Value};
use darude_wire::schedule_v1_capnp::deliver;
use darude_wire::trigger_v1_capnp::trigger;

use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::session_pool::{PrincipalKey, SessionPool};

/// Restore a saved-Trigger token to a live, caretaker-wrapped cap, or
/// None if the token is unknown, its parent grant is severed, or the
/// target can't reconstruct the sub-object. Wakes the target grain.
///
/// `owner_principal` resolves the SessionBootstrap dial against the
/// token's owning grain (the target); anonymous when it has no recorded
/// owner. The returned hook speaks `trigger.v1` (plus Persistent +
/// Taggable via the generic caretaker).
pub async fn restore_for_fire(
    token: &str,
    db: &Db,
    broker: &Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
) -> Result<Option<Box<dyn capnp::private::capability::ClientHook>>> {
    let Some(row) = broker.restore_sturdy_ref_privileged(token)? else {
        return Ok(None);
    };
    let owner_principal = lookup_owner_principal(db, &row.provider_id)
        .unwrap_or_else(PrincipalKey::anonymous);
    let lp = match &row.object_id {
        Some(b64) => {
            let object_id = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(b64)
                .map_err(|e| anyhow!("decode object_id for token: {e}"))?;
            LazyProvider::sub_object(
                row.provider_id.clone(),
                row.interface.clone(),
                object_id,
                starter,
                sessions,
                owner_principal,
                Vec::new(),
            )
        }
        None => LazyProvider::direct(
            row.provider_id.clone(),
            row.interface.clone(),
            starter,
            sessions,
            owner_principal,
            Vec::new(),
        ),
    };
    // Synthesize a capability row anchored at the token's parent grant
    // so the caretaker's audit + sever checks honour the same chain the
    // privileged restore already walked.
    let cap_row = CapabilityRow {
        id: row.parent_cap_id.clone().unwrap_or_else(|| format!("trigger-fire:{token}")),
        subject_id: row.provider_id.clone(),
        object_id: row.provider_id.clone(),
        rights_json: "[]".into(),
        parent_id: row.parent_cap_id.clone(),
        logical: None,
        display_tag: None,
        offerer_username: None,
        offer_label: None,
        created_at: 0,
        expires_at: None,
        revoked_at: None,
    };
    Ok(super::generic_caretaker::mint_caretaker(
        broker,
        &cap_row,
        &row.interface,
        &row.provider_id,
        "trigger-fire",
        lp,
    ))
}

/// Fire a saved Trigger: restore the token and call
/// `trigger(payload)`. Returns false (caller should drop the token) if
/// the token is dead — unknown, severed, or the target couldn't
/// reconstruct or accept the call. Fire-and-forget on success.
pub async fn deliver(
    token: &str,
    payload: &Value,
    db: &Db,
    broker: &Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
) -> Result<bool> {
    let Some(hook) = restore_for_fire(token, db, broker, sessions, starter).await? else {
        return Ok(false);
    };
    let client: trigger::Client = FromClientHook::new(hook);
    let mut req = client.trigger_request();
    darude_runtime::trigger::build_trigger_value(req.get().init_payload(), payload)?;
    match req.send().promise.await {
        Ok(_) => Ok(true),
        Err(e) => {
            tracing::warn!(token = %&token[..token.len().min(8)], "deliver: trigger() failed: {e}");
            Ok(false)
        }
    }
}

/// Fire a saved cap by invoking an arbitrary `method` on it with
/// `params`, via dynamic dispatch. The generalized form of `deliver`:
/// the scheduler uses this so a scheduled row can target any method of
/// the token's interface, not just `trigger.v1`'s `trigger()`. Returns
/// false (caller should drop the row) if the token is dead or the call
/// fails. The result is discarded — a scheduled call is fire-and-forget.
///
/// `method == None` falls back to `deliver` (legacy trigger.v1 rows).
pub async fn invoke_saved(
    token: &str,
    method: Option<&str>,
    params: &Value,
    db: &Db,
    broker: &Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
) -> Result<bool> {
    let Some(method) = method else {
        return deliver(token, params, db, broker, sessions, starter).await;
    };
    let Some(row) = broker.restore_sturdy_ref_privileged(token)? else {
        return Ok(false);
    };
    // The interface schema comes from the (rehydrated) registry; no need
    // to contact the grain just to resolve the method.
    let Some((iface_id, schema_bytes)) = darude_wire::schema_for_interface(&row.interface) else {
        tracing::warn!(interface = %row.interface, "invoke_saved: interface not introspectable");
        return Ok(false);
    };
    let cache = SchemaCache::new();
    cache.load(schema_bytes)?;
    let info = cache.interface(iface_id)?;
    let Some(minfo) = info.method(method) else {
        tracing::warn!(interface = %row.interface, method, "invoke_saved: no such method");
        return Ok(false);
    };
    let (Some(param_schema), Some(result_schema)) = (
        cache.struct_schema(minfo.param_type_id),
        cache.struct_schema(minfo.result_type_id),
    ) else {
        return Ok(false);
    };
    // Restore (waking the target grain) to get the live cap to call.
    let Some(hook) = restore_for_fire(token, db, broker, sessions, starter).await? else {
        return Ok(false);
    };
    match dynamic_call(&*hook, iface_id, minfo, param_schema, result_schema, params).await {
        Ok(_) => Ok(true),
        Err(e) => {
            tracing::warn!(
                token = %&token[..token.len().min(8)], method,
                "invoke_saved: dynamic_call failed: {e}"
            );
            Ok(false)
        }
    }
}

/// Decode a serialized TriggerValue payload (as stored in saved_caps /
/// scheduled_triggers) back to a runtime `Value`.
fn decode_trigger_payload(bytes: &[u8]) -> Result<Value> {
    use darude_wire::trigger_v1_capnp::trigger_value;
    let reader = capnp::serialize::read_message(bytes, capnp::message::ReaderOptions::new())?;
    let tv: trigger_value::Reader = reader.get_root()?;
    darude_runtime::trigger::read_trigger_value(tv).map_err(|e| anyhow!("decode payload: {e}"))
}

/// Fire a durable held cap through its wakeup policy (docs/durable-held-
/// caps.md). Always coalesces `payload` into the saved_cap, then acts on the
/// `FireAction`:
///   - DeliverNow → drain the coalesced pending and `deliver` it (restore +
///     wake the target + Trigger.trigger),
///   - Defer{fire_at, repeat_ms} → write a scheduled_trigger drain (the
///     supervisor's schedule sweep fires it; digest repeats),
///   - Hold → nothing (a drain is already pending, or piggyback waits for the
///     holder's next handshake).
/// `payload` is a serialized TriggerValue. Returns false (caller may drop the
/// wrapper) when the token isn't a registered saved cap.
#[allow(clippy::too_many_arguments)]
pub async fn fire_durable(
    holder: &str,
    token: &str,
    payload: &[u8],
    now: i64,
    parent_cap_id: Option<&str>,
    db: &Db,
    broker: &Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
) -> Result<bool> {
    use darude_broker::FireAction;
    match broker.route_saved_cap_fire(holder, token, payload, now)? {
        FireAction::Unknown => Ok(false),
        FireAction::Hold => Ok(true),
        FireAction::Defer { fire_at, repeat_ms } => {
            broker.schedule_trigger(
                token,
                Some(payload),
                None,
                fire_at,
                repeat_ms,
                holder,
                parent_cap_id,
            )?;
            Ok(true)
        }
        FireAction::DeliverNow => {
            // Drain the coalesced pending (falling back to this payload if a
            // concurrent drain already took it), decode, and deliver.
            let bytes = broker
                .take_saved_cap_pending(holder, token)?
                .unwrap_or_else(|| payload.to_vec());
            let value = decode_trigger_payload(&bytes)?;
            deliver(token, &value, db, broker, sessions, starter).await
        }
    }
}

/// Platform-side server for the deliver.v1 cap. A source grain holds
/// this and calls `deliver(token, payload)` when its object changes, to
/// fire each subscriber's saved Trigger. Thin wrapper over `deliver` —
/// the grain owns its subscriber-token list; the platform just fires.
pub struct DeliverImpl {
    pub db: Db,
    pub broker: Arc<Broker>,
    pub sessions: Rc<SessionPool>,
    pub starter: Rc<dyn InstanceStarter>,
    /// Broker grant that authorized this Deliver cap. Severing it
    /// disables firing through this cap.
    pub authority_cap_id: String,
}

impl deliver::Server for DeliverImpl {
    fn deliver(
        &mut self,
        params: deliver::DeliverParams,
        mut results: deliver::DeliverResults,
    ) -> Promise<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed(format!(
                "deliver: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        let p = pry!(params.get());
        let token = match std::str::from_utf8(pry!(p.get_token())) {
            Ok(t) => t.to_string(),
            Err(e) => {
                return Promise::err(capnp::Error::failed(format!(
                    "deliver: token not utf8: {e}"
                )))
            }
        };
        let payload = match darude_runtime::trigger::read_trigger_value(pry!(p.get_payload())) {
            Ok(v) => v,
            Err(e) => {
                return Promise::err(capnp::Error::failed(format!(
                    "deliver: read payload: {e}"
                )))
            }
        };
        let db = self.db.clone();
        let broker = self.broker.clone();
        let sessions = self.sessions.clone();
        let starter = self.starter.clone();
        Promise::from_future(async move {
            let delivered = deliver(&token, &payload, &db, &broker, sessions, starter)
                .await
                .map_err(|e| capnp::Error::failed(format!("deliver: {e}")))?;
            results.get().set_delivered(delivered);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::lazy_provider::NoopStarter;
    use darude_broker::Broker;
    use std::path::PathBuf;

    fn deps() -> (Db, Arc<Broker>, Rc<SessionPool>, Rc<dyn InstanceStarter>) {
        let db = Db::memory().unwrap();
        let broker = Arc::new(Broker::new(db.clone()).unwrap());
        let sessions = Rc::new(SessionPool::new(PathBuf::from(std::env::temp_dir())));
        let starter: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);
        (db, broker, sessions, starter)
    }

    // The Defer/Hold/Unknown branches of fire_durable are exercised purely at
    // the broker level (no session). DeliverNow's restore-to-a-grain is the
    // gVisor smoke path.
    #[test]
    fn fire_durable_holds_piggyback_and_defers_debounce() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let (db, broker, sessions, starter) = deps();

            // piggyback -> Hold: coalesce, schedule nothing.
            broker.record_saved_cap("h", "pig", "piggyback", None).unwrap();
            assert!(fire_durable(
                "h", "pig", b"c1", 1_000, None, &db, &broker, sessions.clone(), starter.clone()
            ).await.unwrap());
            assert!(broker.list_scheduled_triggers_for_owner("h").unwrap().is_empty());
            let pending = broker
                .list_saved_caps("h").unwrap()
                .into_iter().find(|c| c.token == "pig").unwrap().pending_payload;
            assert_eq!(pending.as_deref(), Some(&b"c1"[..]));

            // debounce -> Defer: a one-shot drain at now + interval.
            broker.record_saved_cap("h", "deb", "debounce", Some(300_000)).unwrap();
            assert!(fire_durable(
                "h", "deb", b"c2", 1_000, None, &db, &broker, sessions.clone(), starter.clone()
            ).await.unwrap());
            let sched = broker.list_scheduled_triggers_for_owner("h").unwrap();
            assert_eq!(sched.len(), 1);
            assert_eq!(sched[0].token, "deb");
            assert_eq!(sched[0].fire_at, 301_000);
            assert_eq!(sched[0].repeat_ms, None);
            // A second fire inside the window coalesces (Hold) — no new drain.
            assert!(fire_durable(
                "h", "deb", b"c3", 1_200, None, &db, &broker, sessions.clone(), starter.clone()
            ).await.unwrap());
            assert_eq!(broker.list_scheduled_triggers_for_owner("h").unwrap().len(), 1);

            // unknown token -> false (caller may drop the wrapper).
            assert!(!fire_durable(
                "h", "nope", b"x", 0, None, &db, &broker, sessions, starter
            ).await.unwrap());
        });
    }
}

/// Resolve the owner principal for the grain that owns a token's target.
/// Mirrors offer.rs's same-named helper; duplicated rather than made pub
/// to keep the offer module's surface unchanged.
fn lookup_owner_principal(db: &Db, instance_id: &str) -> Option<PrincipalKey> {
    let owner_id = crate::owners::get_owner(db, instance_id).ok().flatten()?;
    let user = crate::users::get_user_by_id(db, &owner_id).ok().flatten()?;
    Some(PrincipalKey {
        username: user.handle,
        display_name: user.display_name,
    })
}
