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
use capnp::private::capability::{ClientHook, ParamsHook, ResultsHook};
use capnp::traits::HasTypeId;
use capnp::Error;
use capnp_rpc::{local, pry};
use darude_broker::{Broker, CapabilityRow, Db};
use darude_runtime::introspect::{dynamic_call, SchemaCache, Value};
use darude_wire::schedule_v1_capnp::deliver;
use darude_wire::trigger_v1_capnp::trigger;

use darude_runtime::now_millis;

use super::lazy_provider::{InstanceStarter, LazyProvider};
use super::session_pool::SessionPool;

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
    let owner_principal = super::offer::owner_principal_for(db, &row.provider_id);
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
        offer_interface: None,
        created_at: 0,
        expires_at: None,
        restore_key: None,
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
    payloads: &[Value],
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
    let mut list = req.get().init_payloads(payloads.len() as u32);
    for (i, p) in payloads.iter().enumerate() {
        darude_runtime::trigger::build_trigger_value(list.reborrow().get(i as u32), p)?;
    }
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
        // Legacy trigger.v1 row: one payload -> a 1-element batch.
        return deliver(token, std::slice::from_ref(params), db, broker, sessions, starter).await;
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

/// Decode a single serialized TriggerValue payload (legacy schedule.v1 rows,
/// which carry one value) back to a runtime `Value`.
fn decode_trigger_payload(bytes: &[u8]) -> Result<Value> {
    use darude_wire::trigger_v1_capnp::trigger_value;
    let reader = capnp::serialize::read_message(bytes, capnp::message::ReaderOptions::new())?;
    let tv: trigger_value::Reader = reader.get_root()?;
    darude_runtime::trigger::read_trigger_value(tv).map_err(|e| anyhow!("decode payload: {e}"))
}

/// Decode a serialized batch payload (a `trigger.v1.trigger` params message,
/// root = the `payloads` list) back to a `Vec<Value>` — the durable-held-cap
/// pending/scheduled format. The list is length-1 today (one poke per fire);
/// inbox-keyed delivery (Stage 2) is what fills it with multiple.
fn decode_trigger_payloads(bytes: &[u8]) -> Result<Vec<Value>> {
    let reader = capnp::serialize::read_message(bytes, capnp::message::ReaderOptions::new())?;
    let params: trigger::trigger_params::Reader = reader.get_root()?;
    let mut out = Vec::new();
    for tv in params.get_payloads()?.iter() {
        out.push(
            darude_runtime::trigger::read_trigger_value(tv)
                .map_err(|e| anyhow!("decode payloads: {e}"))?,
        );
    }
    Ok(out)
}

/// Take + merge the pending pokes for `token`'s INBOX into one batch
/// (docs/durable-held-caps.md — "every fire on the cap, batched per policy").
/// A token whose ref names a sub-object shares its inbox `(provider, objectId)`
/// with every other token a Sink handed the same cap to; draining one sweeps
/// them all, so the delivery carries every source's latest poke in one
/// `trigger(List)`. The siblings' own later drains then find nothing and no-op.
/// A token with no objectId (a direct cap) falls back to its own pending.
fn take_batch(broker: &Arc<Broker>, holder: &str, token: &str) -> Result<Vec<Value>> {
    let blobs = match broker.inbox_for_token(token)? {
        Some((provider, object_id)) => broker.take_inbox_pending(&provider, &object_id)?,
        None => broker.take_saved_cap_pending(holder, token)?.into_iter().collect(),
    };
    let mut out = Vec::new();
    for bytes in blobs {
        out.extend(decode_trigger_payloads(&bytes)?);
    }
    Ok(out)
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
///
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
            // Mark the row a durable drain so the schedule sweep delivers the
            // COALESCED pending (latest wins) at fire time, not this payload
            // captured at schedule time. `holder` is the owner_subject — the
            // saved_caps key drain_durable drains. The stored payload is a
            // fallback only if pending was somehow cleared.
            broker.schedule_trigger(
                token,
                Some(payload),
                Some(DURABLE_DRAIN_METHOD),
                fire_at,
                repeat_ms,
                holder,
                parent_cap_id,
            )?;
            Ok(true)
        }
        FireAction::DeliverNow => {
            // Gather + drain the inbox's pending across all its tokens, decode
            // the merged batch, and deliver it as one trigger(List). Fall back
            // to this fire's payload if a sibling token's drain already swept
            // the inbox empty.
            let mut values = take_batch(broker, holder, token)?;
            if values.is_empty() {
                values = decode_trigger_payloads(payload)?;
            }
            deliver(token, &values, db, broker, sessions, starter).await
        }
    }
}

/// The trigger.v1 `Trigger` interface id, for routing a `trigger()` call
/// without typed dispatch.
fn trigger_type_id() -> u64 {
    <trigger::Client as HasTypeId>::TYPE_ID
}

/// The Persistent interface id, for routing `forget()` (and a no-op
/// `save()`) on a durable wrapper.
fn persistent_type_id() -> u64 {
    <darude_wire::persistent_capnp::persistent::Client as HasTypeId>::TYPE_ID
}

/// Serialize a `trigger()` call's `payload` (a TriggerValue reader) to the
/// canonical message bytes stored in `saved_caps.pending_payload` /
/// `scheduled_triggers.payload` and decoded back by
/// `decode_trigger_payload`. A payload carrying live caps (OpaqueCap) can't
/// survive deferred delivery — the caps go stale once the calling grain
/// hibernates — so durable notifications carry plain metadata (a cursor);
/// this is the same constraint the scheduled-trigger path already has.
fn serialize_trigger_payloads(params: trigger::trigger_params::Reader) -> Result<Vec<u8>> {
    let mut msg = capnp::message::Builder::new_default();
    msg.set_root(params)
        .map_err(|e| anyhow!("serialize trigger payloads: {e}"))?;
    Ok(capnp::serialize::write_message_to_words(&msg))
}

/// The durable-held-cap wrapper a Source grain holds and *calls*
/// (docs/durable-held-caps.md, Mechanism 2). It is re-vended into the
/// Source's session at handshake, keyed by its saved-cap `token`. To the
/// Source it looks like an ordinary `trigger.v1.Trigger` (plus Persistent):
///
///   - `trigger(payload)` → serialize the payload and route it through
///     `fire_durable`, which applies the Sink's wakeup policy: deliver now
///     (waking the Sink), defer a drain (debounce/digest), or hold for the
///     Sink's next handshake (piggyback). The Source never sees any of this
///     — it just calls the cap.
///   - `Persistent.forget(token)` → end the subscription: drop the
///     `saved_caps` registry row (stops re-vend + routing) and the
///     `sturdy_refs` row (privileged, since in 1a the token's owner is the
///     *provider*, not this holder). Idempotent.
///   - `Persistent.save()` → idempotent no-op returning the same token: the
///     cap is already durable. Lets a Source that re-saves a re-vended cap
///     get its token back without minting a duplicate.
///
/// Unlike `GenericCaretaker`'s captured wrapper, a durable wrapper carries
/// no live upstream session — every fire re-derives one from the token
/// inside `fire_durable`/`deliver`, which is what survives the Sink's
/// hibernation.
pub struct DurableTriggerHook {
    inner: Rc<DurableTriggerInner>,
}

struct DurableTriggerInner {
    /// The Source grain that holds (and calls) this cap — the `holder_id`
    /// of the `saved_caps` row.
    holder: String,
    token: String,
    /// Anchors a deferred drain's sever walk (the offer grant). None falls
    /// back to a synthetic id inside `restore_for_fire`.
    parent_cap_id: Option<String>,
    db: Db,
    broker: Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
}

impl DurableTriggerHook {
    #[allow(clippy::too_many_arguments, clippy::new_ret_no_self)]
    pub fn new(
        holder: String,
        token: String,
        parent_cap_id: Option<String>,
        db: Db,
        broker: Arc<Broker>,
        sessions: Rc<SessionPool>,
        starter: Rc<dyn InstanceStarter>,
    ) -> Box<dyn ClientHook> {
        Box::new(DurableTriggerHook {
            inner: Rc::new(DurableTriggerInner {
                holder,
                token,
                parent_cap_id,
                db,
                broker,
                sessions,
                starter,
            }),
        })
    }

    fn clone_hook(&self) -> DurableTriggerHook {
        DurableTriggerHook { inner: self.inner.clone() }
    }

    /// trigger.v1 `trigger(payloads)`: serialize the batch + route through the
    /// policy.
    fn handle_trigger(&self, params: Box<dyn ParamsHook>) -> Promise<(), Error> {
        let payload = {
            let read = (|| -> Result<Vec<u8>, Error> {
                let p = params.get()?;
                let typed: trigger::trigger_params::Reader = p.get_as()?;
                serialize_trigger_payloads(typed)
                    .map_err(|e| Error::failed(format!("durable trigger: {e}")))
            })();
            match read {
                Ok(b) => b,
                Err(e) => return Promise::err(e),
            }
        };
        let inner = self.inner.clone();
        let now = now_millis();
        Promise::from_future(async move {
            match fire_durable(
                &inner.holder,
                &inner.token,
                &payload,
                now,
                inner.parent_cap_id.as_deref(),
                &inner.db,
                &inner.broker,
                inner.sessions.clone(),
                inner.starter.clone(),
            )
            .await
            {
                Ok(true) => Ok(()),
                // The token is no longer a registered saved cap — it was
                // forgotten or severed out from under this wrapper. Surface
                // it so the Source can drop the stale handle.
                Ok(false) => Err(Error::failed(
                    "durable trigger: token no longer registered".into(),
                )),
                Err(e) => Err(Error::failed(format!("durable trigger: {e}"))),
            }
        })
    }

    /// Persistent.forget(token): end the subscription. Drops both the
    /// holder<->token registry row and the sturdy_ref (privileged — 1a's
    /// token owner is the provider). Idempotent. `forget()` returns nothing.
    fn handle_forget(&self) -> Promise<(), Error> {
        if let Err(e) = self
            .inner
            .broker
            .delete_saved_cap(&self.inner.holder, &self.inner.token)
        {
            return Promise::err(Error::failed(format!("durable forget: {e}")));
        }
        if let Err(e) = self
            .inner
            .broker
            .forget_sturdy_ref_privileged(&self.inner.token)
        {
            return Promise::err(Error::failed(format!("durable forget: {e}")));
        }
        Promise::ok(())
    }

    /// Persistent.save(): idempotent no-op — the cap is already durable.
    /// Return the existing token + the registered wakeup policy.
    fn handle_save(&self, results: Box<dyn ResultsHook>) -> Promise<(), Error> {
        use darude_wire::persistent_capnp::persistent::save_results;
        use darude_wire::persistent_capnp::wakeup_policy;
        let row = match self.inner.broker.list_saved_caps(&self.inner.holder) {
            Ok(rows) => rows.into_iter().find(|r| r.token == self.inner.token),
            Err(e) => return Promise::err(Error::failed(format!("durable save: {e}"))),
        };
        let Some(row) = row else {
            return Promise::err(Error::failed(
                "durable save: token no longer registered".into(),
            ));
        };
        let mut results = results;
        let any = match results.get() {
            Ok(a) => a,
            Err(e) => return Promise::err(e),
        };
        let mut typed: save_results::Builder = any.init_as();
        typed.set_token(self.inner.token.as_bytes());
        let mut pol = typed.init_policy();
        let kind = match row.policy_kind.as_str() {
            "debounce" => wakeup_policy::Kind::Debounce,
            "digest" => wakeup_policy::Kind::Digest,
            "piggyback" => wakeup_policy::Kind::Piggyback,
            _ => wakeup_policy::Kind::Immediate,
        };
        pol.set_kind(kind);
        if let Some(ms) = row.policy_interval_ms {
            pol.set_interval_ms(ms as u32);
        }
        Promise::ok(())
    }
}

impl ClientHook for DurableTriggerHook {
    fn add_ref(&self) -> Box<dyn ClientHook> {
        Box::new(self.clone_hook())
    }

    fn new_call(
        &self,
        interface_id: u64,
        method_id: u16,
        size_hint: Option<capnp::MessageSize>,
    ) -> capnp::capability::Request<capnp::any_pointer::Owned, capnp::any_pointer::Owned> {
        // Route send() back into our call() (same trick as GenericCaretaker).
        capnp::capability::Request::new(Box::new(local::Request::new(
            interface_id,
            method_id,
            size_hint,
            self.add_ref(),
        )))
    }

    fn call(
        &self,
        interface_id: u64,
        method_id: u16,
        params: Box<dyn ParamsHook>,
        results: Box<dyn ResultsHook>,
    ) -> Promise<(), Error> {
        if interface_id == trigger_type_id() && method_id == 0 {
            return self.handle_trigger(params);
        }
        if interface_id == persistent_type_id() {
            match method_id {
                0 => return self.handle_save(results),
                1 => return self.handle_forget(),
                _ => {}
            }
        }
        Promise::err(Error::unimplemented(format!(
            "durable trigger wrapper: unsupported call {interface_id:#x}#{method_id}"
        )))
    }

    fn get_brand(&self) -> usize {
        0
    }

    fn get_ptr(&self) -> usize {
        Rc::as_ptr(&self.inner) as usize
    }

    fn get_resolved(&self) -> Option<Box<dyn ClientHook>> {
        None
    }

    fn when_more_resolved(&self) -> Option<Promise<Box<dyn ClientHook>, Error>> {
        None
    }

    fn when_resolved(&self) -> Promise<(), Error> {
        Promise::ok(())
    }
}

/// Sentinel `method` marking a `scheduled_triggers` row as a durable-cap
/// drain (a debounce/digest Defer), routed through `drain_durable` instead
/// of `invoke_saved`. Not a real interface method — the schedule sweep
/// intercepts it before any dynamic dispatch.
pub const DURABLE_DRAIN_METHOD: &str = "@durable-drain";

/// Drain a deferred durable fire when its scheduled time arrives: deliver
/// the COALESCED pending payload (latest wins), not the stale payload
/// captured when the drain was first scheduled. This is what makes
/// debounce/digest actually coalesce — a burst writes one pending and one
/// drain, and the drain delivers the final cursor.
///
/// Returns Ok(false) — prune the schedule row — only when the saved cap is
/// gone (forgotten/severed) or its target is dead. When nothing is pending
/// (a digest period with no activity) returns Ok(true) so a repeating row
/// re-arms cheaply without waking the target.
pub async fn drain_durable(
    holder: &str,
    token: &str,
    db: &Db,
    broker: &Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
) -> Result<bool> {
    // Saved cap gone (forgotten / severed out) — let the caller prune the
    // now-orphaned schedule row instead of firing forever.
    let exists = broker
        .list_saved_caps(holder)?
        .into_iter()
        .any(|c| c.token == token);
    if !exists {
        return Ok(false);
    }
    let values = take_batch(broker, holder, token)?;
    match values.is_empty() {
        false => deliver(token, &values, db, broker, sessions, starter).await,
        // Nothing pending this period — alive, nothing to deliver (the row
        // re-arms if it's a digest, or is deleted if it was a one-shot).
        true => Ok(true),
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
            // deliver.v1 carries one payload -> a 1-element trigger batch.
            let delivered = deliver(&token, std::slice::from_ref(&payload), &db, &broker, sessions, starter)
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

    fn deps() -> (Db, Arc<Broker>, Rc<SessionPool>, Rc<dyn InstanceStarter>) {
        let db = Db::memory().unwrap();
        let broker = Arc::new(Broker::new(db.clone()).unwrap());
        let sessions = Rc::new(SessionPool::new(std::env::temp_dir()));
        let starter: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);
        (db, broker, sessions, starter)
    }

    // The Defer/Hold/Unknown branches of fire_durable are exercised purely at
    // the broker level here; DeliverNow's full restore-to-a-grain path has its
    // own end-to-end test below (fire_durable_delivers_now_through_restore_to_a_grain).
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
            broker.record_saved_cap("h", "pig", "piggyback", None, "").unwrap();
            assert!(fire_durable(
                "h", "pig", b"c1", 1_000, None, &db, &broker, sessions.clone(), starter.clone()
            ).await.unwrap());
            assert!(broker.list_scheduled_triggers_for_owner("h").unwrap().is_empty());
            let pending = broker
                .list_saved_caps("h").unwrap()
                .into_iter().find(|c| c.token == "pig").unwrap().pending_payload;
            assert_eq!(pending.as_deref(), Some(&b"c1"[..]));

            // debounce -> Defer: a one-shot drain at now + interval.
            broker.record_saved_cap("h", "deb", "debounce", Some(300_000), "").unwrap();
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

    // drain_durable's non-delivery branches (the delivery branch is the
    // gVisor restore path): nothing pending -> alive (Ok(true)); saved cap
    // gone -> prune (Ok(false)).
    #[test]
    fn drain_durable_holds_when_empty_and_prunes_when_gone() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let (db, broker, sessions, starter) = deps();
            broker.record_saved_cap("h", "tok", "digest", Some(60_000), "").unwrap();

            // Registered but nothing pending -> alive, nothing delivered.
            assert!(drain_durable(
                "h", "tok", &db, &broker, sessions.clone(), starter.clone()
            ).await.unwrap());

            // Saved cap forgotten -> prune the orphaned schedule row.
            broker.delete_saved_cap("h", "tok").unwrap();
            assert!(!drain_durable(
                "h", "tok", &db, &broker, sessions, starter
            ).await.unwrap());
        });
    }

    // take_batch gathers + decodes the whole inbox: two tokens a Sink handed
    // the same cap to (same provider+objectId) merge into one payload list, and
    // a sibling's later drain finds the inbox already swept.
    #[test]
    fn take_batch_gathers_and_merges_the_inbox() {
        let (_db, broker, _sessions, _starter) = deps();
        // A pending payload for one source, as the durable TriggerParams blob.
        let blob = |text: &str| {
            let mut msg = capnp::message::Builder::new_default();
            let params = msg.init_root::<trigger::trigger_params::Builder>();
            params.init_payloads(1).get(0).set_text(text);
            capnp::serialize::write_message_to_words(&msg)
        };
        // Two tokens, same inbox (provider "sink", objectId "inbox-1").
        let parent = broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: "sink".into(),
                object_id: "obj".into(),
                rights: Vec::new(),
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let t1 = broker
            .mint_sturdy_ref("sink", "trigger.v1", Some("inbox-1"), "sink", Some(&parent))
            .unwrap();
        let t2 = broker
            .mint_sturdy_ref("sink", "trigger.v1", Some("inbox-1"), "sink", Some(&parent))
            .unwrap();
        broker.record_saved_cap("srcA", &t1, "immediate", None, "").unwrap();
        broker.record_saved_cap("srcB", &t2, "immediate", None, "").unwrap();
        broker.set_saved_cap_pending("srcA", &t1, &blob("cur-A")).unwrap();
        broker.set_saved_cap_pending("srcB", &t2, &blob("cur-B")).unwrap();

        // Draining either token gathers both sources, ordered by created_at.
        let got = take_batch(&broker, "srcA", &t1).unwrap();
        let texts: Vec<String> = got
            .iter()
            .map(|v| match v {
                Value::Text(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(texts, vec!["cur-A".to_string(), "cur-B".to_string()]);

        // The sibling's own later drain finds the inbox already empty.
        assert!(take_batch(&broker, "srcB", &t2).unwrap().is_empty());
    }

    // A trigger() call on the durable wrapper routes through the saved-cap
    // policy: a debounce cap schedules a drain instead of waking now. Drives
    // the ClientHook end-to-end (new_call -> local::Request -> call), the
    // surface a re-vended Source actually uses.
    #[test]
    fn durable_trigger_hook_routes_call_through_policy() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let (db, broker, sessions, starter) = deps();
            broker.record_saved_cap("src", "tok", "debounce", Some(60_000), "").unwrap();

            let hook = DurableTriggerHook::new(
                "src".into(), "tok".into(), None,
                db, broker.clone(), sessions, starter,
            );
            let client: trigger::Client = FromClientHook::new(hook);
            let mut req = client.trigger_request();
            req.get().init_payloads(1).get(0).set_text("cursor-1");
            req.send().promise.await.expect("durable trigger() must succeed");

            // Debounce -> a deferred drain was scheduled (no synchronous wake).
            let sched = broker.list_scheduled_triggers_for_owner("src").unwrap();
            assert_eq!(sched.len(), 1, "debounce fire should schedule one drain");
            assert_eq!(sched[0].token, "tok");
            assert_eq!(sched[0].repeat_ms, None);
        });
    }

    // Persistent.forget on the durable wrapper tears down BOTH the saved_caps
    // registry row and the sturdy_ref (privileged, since 1a's token owner is
    // the provider, not this holder). Idempotent.
    #[test]
    fn durable_trigger_hook_forget_drops_both_rows() {
        use darude_wire::persistent_capnp::persistent;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let (db, broker, sessions, starter) = deps();
            // Provider owns the token (1a); the Source holds it.
            let token = broker
                .mint_sturdy_ref("provider", "trigger.v1", Some("obj"), "provider", None)
                .unwrap();
            broker.record_saved_cap("src", &token, "immediate", None, "").unwrap();

            let hook = DurableTriggerHook::new(
                "src".into(), token.clone(), None,
                db, broker.clone(), sessions, starter,
            );
            let client: persistent::Client = FromClientHook::new(hook);
            client.forget_request().send().promise.await.expect("forget must succeed");

            assert!(broker.list_saved_caps("src").unwrap().is_empty(), "saved_cap gone");
            assert!(
                broker.restore_sturdy_ref_privileged(&token).unwrap().is_none(),
                "sturdy_ref gone"
            );
            // Idempotent: a second forget on a now-dead token still succeeds.
            let hook2 = DurableTriggerHook::new(
                "src".into(), token.clone(), None,
                Db::memory().unwrap(), broker.clone(),
                Rc::new(SessionPool::new(std::env::temp_dir())),
                Rc::new(NoopStarter),
            );
            let client2: persistent::Client = FromClientHook::new(hook2);
            client2.forget_request().send().promise.await.expect("idempotent forget");
        });
    }

    // End-to-end DeliverNow: fire_durable on an `immediate` saved cap restores
    // the token through a REAL SessionPool dial to a (fake) grain that serves
    // restorable.v1, reconstitutes the target Trigger via restore(objectId),
    // and delivers the coalesced payload to it. This drives the whole
    // restore-to-a-grain path the broker-level tests skip — the same path a
    // gVisor grain would take, minus the sandbox.
    #[test]
    fn fire_durable_delivers_now_through_restore_to_a_grain() {
        use darude_wire::restorable_capnp::restorable;
        use darude_wire::trigger_v1_capnp::{trigger, trigger_value};

        // The grain's target Trigger: records the text it's fired with.
        struct RecordingTrigger {
            got: Rc<std::cell::RefCell<Option<String>>>,
        }
        impl darude_wire::persistent_capnp::persistent::Server for RecordingTrigger {}
        impl trigger::Server for RecordingTrigger {
            fn trigger(
                &mut self,
                params: trigger::TriggerParams,
                _results: trigger::TriggerResults,
            ) -> Promise<(), Error> {
                let text = (|| -> Result<String, Error> {
                    let p = params.get()?;
                    // Record the first poke's text (the batch is length-1 here).
                    let payloads = p.get_payloads()?;
                    if payloads.is_empty() {
                        return Ok(String::new());
                    }
                    match payloads.get(0).which()? {
                        trigger_value::Which::Text(t) => Ok(t?.to_str()?.to_string()),
                        _ => Ok(String::new()),
                    }
                })();
                match text {
                    Ok(t) => {
                        *self.got.borrow_mut() = Some(t);
                        Promise::ok(())
                    }
                    Err(e) => Promise::err(e),
                }
            }
        }

        // The grain's restorable.v1: hands back the target Trigger for any
        // objectId (the test uses one object).
        struct Restorer {
            got: Rc<std::cell::RefCell<Option<String>>>,
        }
        impl darude_wire::persistent_capnp::persistent::Server for Restorer {}
        impl restorable::Server for Restorer {
            fn restore(
                &mut self,
                _params: restorable::RestoreParams,
                mut results: restorable::RestoreResults,
            ) -> Promise<(), Error> {
                let trig: trigger::Client = capnp_rpc::new_client(RecordingTrigger {
                    got: self.got.clone(),
                });
                results.get().get_cap().set_as_capability(trig.into_client_hook());
                Promise::ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            use darude_runtime::sessions::{serve_sessions_at, SessionFactory, SessionProvides};

            let db = Db::memory().unwrap();
            let broker = Arc::new(Broker::new(db.clone()).unwrap());

            // Fake "sink" grain with a session.sock under the pool's data dir.
            let data_dir = std::env::temp_dir()
                .join(format!("darude-deliver-{}", uuid::Uuid::new_v4()));
            let run = data_dir.join("instances").join("sink").join("run");
            std::fs::create_dir_all(&run).unwrap();
            let sock = run.join("session.sock");

            let got: Rc<std::cell::RefCell<Option<String>>> =
                Rc::new(std::cell::RefCell::new(None));
            let got_f = got.clone();
            let factory: SessionFactory = Rc::new(move |_ctx| {
                let got_f = got_f.clone();
                Box::pin(async move {
                    let r: restorable::Client =
                        capnp_rpc::new_client(Restorer { got: got_f.clone() });
                    Ok(SessionProvides::new().add("restorable.v1", r.into_client_hook()))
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
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }

            let sessions = Rc::new(SessionPool::new(data_dir));
            let starter: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);

            // A sub-object SturdyRef on the sink grain (objectId set => restore
            // path), plus an `immediate` saved_cap so fire_durable delivers now.
            let parent = broker
                .grant_capability(&darude_broker::GrantParams {
                    subject_id: "holder".into(),
                    object_id: "sink".into(),
                    rights: Vec::new(),
                    parent_id: None,
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
                })
                .unwrap();
            let obj_b64 =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"doc-1");
            let token = broker
                .mint_sturdy_ref("sink", "trigger.v1", Some(&obj_b64), "sink", Some(&parent))
                .unwrap();
            broker.record_saved_cap("holder", &token, "immediate", None, "").unwrap();

            // Serialize a trigger batch (root = TriggerParams { payloads }) with
            // one text poke — the durable pending/scheduled format.
            let payload = {
                let mut msg = capnp::message::Builder::new_default();
                let params = msg.init_root::<trigger::trigger_params::Builder>();
                params.init_payloads(1).get(0).set_text("changed!");
                capnp::serialize::write_message_to_words(&msg)
            };
            let delivered = fire_durable(
                "holder", &token, &payload, 1_000, Some(&parent),
                &db, &broker, sessions, starter,
            )
            .await
            .unwrap();

            assert!(delivered, "immediate fire should DeliverNow");
            assert_eq!(got.borrow().as_deref(), Some("changed!"),
                "the grain's Trigger must receive the coalesced payload");
        });
    }

    // Phase 4 — held-cap delegation across a wake + sever, end to end.
    //
    // A holder holds a saved sub-cap on a (fake, real-session) grain; it
    // DELEGATES that cap — over the grain-facing delegate.v1 surface
    // (DelegateImpl) — to a recipient. We then prove, against the SAME
    // durable-delivery machinery a real hibernated grain uses:
    //
    //   1. the recipient's OWN token DELIVERS: fire_durable restores it
    //      through a real SessionPool dial to the grain (the wake path)
    //      and the grain's Trigger receives the payload — the delegated
    //      cap works across the membrane, exactly like the holder's did;
    //   2. the recipient re-vends it at its handshake (list_saved_caps);
    //   3. severing the HOLDER's hold CASCADES: the recipient's token
    //      stops restoring (restore_sturdy_ref_privileged -> None) and
    //      fire_durable now reports not-delivered — revocation reaches
    //      the delegate through the parent chain, no coordination.
    #[test]
    fn delegated_cap_delivers_across_a_wake_then_severs() {
        use darude_wire::restorable_capnp::restorable;
        use darude_wire::trigger_v1_capnp::{trigger, trigger_value};

        struct RecordingTrigger {
            got: Rc<std::cell::RefCell<Option<String>>>,
        }
        impl darude_wire::persistent_capnp::persistent::Server for RecordingTrigger {}
        impl trigger::Server for RecordingTrigger {
            fn trigger(
                &mut self,
                params: trigger::TriggerParams,
                _results: trigger::TriggerResults,
            ) -> Promise<(), Error> {
                let text = (|| -> Result<String, Error> {
                    let payloads = params.get()?.get_payloads()?;
                    if payloads.is_empty() {
                        return Ok(String::new());
                    }
                    match payloads.get(0).which()? {
                        trigger_value::Which::Text(t) => Ok(t?.to_str()?.to_string()),
                        _ => Ok(String::new()),
                    }
                })();
                match text {
                    Ok(t) => {
                        *self.got.borrow_mut() = Some(t);
                        Promise::ok(())
                    }
                    Err(e) => Promise::err(e),
                }
            }
        }
        struct DelegRestorer {
            got: Rc<std::cell::RefCell<Option<String>>>,
        }
        impl darude_wire::persistent_capnp::persistent::Server for DelegRestorer {}
        impl restorable::Server for DelegRestorer {
            fn restore(
                &mut self,
                _params: restorable::RestoreParams,
                mut results: restorable::RestoreResults,
            ) -> Promise<(), Error> {
                let trig: trigger::Client =
                    capnp_rpc::new_client(RecordingTrigger { got: self.got.clone() });
                results.get().get_cap().set_as_capability(trig.into_client_hook());
                Promise::ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            use darude_runtime::sessions::{serve_sessions_at, SessionFactory, SessionProvides};
            use darude_wire::delegate_v1_capnp::delegate;

            let db = Db::memory().unwrap();
            let broker = Arc::new(Broker::new(db.clone()).unwrap());

            // Fake "sink" grain with a real session.sock under the pool dir.
            let data_dir =
                std::env::temp_dir().join(format!("darude-deleg-{}", uuid::Uuid::new_v4()));
            let run = data_dir.join("instances").join("sink").join("run");
            std::fs::create_dir_all(&run).unwrap();
            let sock = run.join("session.sock");
            let got: Rc<std::cell::RefCell<Option<String>>> =
                Rc::new(std::cell::RefCell::new(None));
            let got_f = got.clone();
            let factory: SessionFactory = Rc::new(move |_ctx| {
                let got_f = got_f.clone();
                Box::pin(async move {
                    let r: restorable::Client =
                        capnp_rpc::new_client(DelegRestorer { got: got_f.clone() });
                    Ok(SessionProvides::new().add("restorable.v1", r.into_client_hook()))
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
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }

            let sessions = Rc::new(SessionPool::new(data_dir));
            let starter: Rc<dyn InstanceStarter> = Rc::new(NoopStarter);

            // The holder's saved sub-cap on the sink grain (objectId set =>
            // restore path), anchored on the holder's own hold grant.
            let hold = broker
                .grant_capability(&darude_broker::GrantParams {
                    subject_id: "holder".into(),
                    object_id: "sink".into(),
                    rights: Vec::new(),
                    parent_id: None,
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
                })
                .unwrap();
            let obj_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"doc-1");
            let token_a = broker
                .mint_sturdy_ref("sink", "trigger.v1", Some(&obj_b64), "holder", Some(&hold))
                .unwrap();
            broker.record_saved_cap("holder", &token_a, "immediate", None, "").unwrap();

            // Delegate it to "recipient" over the grain-facing surface.
            let auth = broker
                .grant_capability(&darude_broker::GrantParams {
                    subject_id: "holder".into(),
                    object_id: "holder".into(),
                    rights: Vec::new(),
                    parent_id: None,
                    logical: None,
                    display_tag: None,
                    offerer_username: None,
                    offer_label: None,
                    offer_interface: None,
                })
                .unwrap();
            let deleg: delegate::Client = capnp_rpc::new_client(crate::rpc::delegate::DelegateImpl {
                broker: broker.clone(),
                holder_instance_id: "holder".into(),
                authority_cap_id: auth,
            });
            let mut req = deleg.delegate_request();
            req.get().set_token(token_a.as_bytes());
            req.get().set_recipient("recipient");
            let resp = req.send().promise.await.unwrap();
            let token_b = std::str::from_utf8(resp.get().unwrap().get_recipient_token().unwrap())
                .unwrap()
                .to_string();

            // (2) The recipient re-vends it at its handshake.
            let saved = broker.list_saved_caps("recipient").unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].token, token_b);
            let b_parent = broker
                .restore_sturdy_ref_privileged(&token_b)
                .unwrap()
                .unwrap()
                .parent_cap_id;

            // (1) The recipient's OWN token delivers across a real dial —
            // the wake path a hibernated grain takes.
            let payload = {
                let mut msg = capnp::message::Builder::new_default();
                msg.init_root::<trigger::trigger_params::Builder>()
                    .init_payloads(1)
                    .get(0)
                    .set_text("delegated!");
                capnp::serialize::write_message_to_words(&msg)
            };
            let delivered = fire_durable(
                "recipient", &token_b, &payload, 1_000, b_parent.as_deref(),
                &db, &broker, sessions.clone(), starter.clone(),
            )
            .await
            .unwrap();
            assert!(delivered, "delegated cap should DeliverNow across the wake");
            assert_eq!(got.borrow().as_deref(), Some("delegated!"),
                "the grain's Trigger must receive the delegated payload");

            // (3) Sever the HOLDER's hold -> cascades to the delegate.
            broker.sever(&hold, "test").unwrap();
            assert!(
                broker.restore_sturdy_ref_privileged(&token_b).unwrap().is_none(),
                "severing the holder's hold must revoke the recipient's token"
            );
            *got.borrow_mut() = None;
            let after = fire_durable(
                "recipient", &token_b, &payload, 2_000, b_parent.as_deref(),
                &db, &broker, sessions, starter,
            )
            .await
            .unwrap();
            assert!(!after, "a severed delegate must not deliver");
            assert!(got.borrow().is_none(), "no payload should reach the grain post-sever");
        });
    }
}
