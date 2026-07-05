// PowerboxRequestImpl — platform-side server for powerbox_request.v1
// (schemas/powerbox-request.capnp; docs/powerbox.md).
//
// The smallest platform cap there is: request() records a pending
// consent row and pokes the shell. It grants nothing — approval
// happens in the owner's session (http.rs) and rides the ordinary
// offer machinery. The impl is sever-anchored on the grant row like
// every platform cap (SpawnImpl, ScheduleImpl, ShelfImpl): cut the
// row and the grain loses even the ability to ask.

use capnp::capability::Promise;
use capnp_rpc::pry;
use darude_broker::{Broker, Db};
use darude_wire::powerbox_request_capnp::powerbox_request;
use std::sync::Arc;

pub struct PowerboxRequestImpl {
    pub db: Db,
    pub broker: Arc<Broker>,
    /// The requesting grain (the grant row's subject).
    pub instance_id: String,
    pub authority_cap_id: String,
    /// Live-update bus; a new request should light up the owner's
    /// shell without a refresh.
    pub events: Option<crate::events::EventBus>,
}

impl powerbox_request::Server for PowerboxRequestImpl {
    fn request(
        &mut self,
        params: powerbox_request::RequestParams,
        mut results: powerbox_request::RequestResults,
    ) -> Promise<(), capnp::Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Promise::err(capnp::Error::failed(format!(
                "powerbox: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        let p = pry!(params.get());
        let interface = pry!(pry!(p.get_interface_name()).to_str()).to_string();
        let reason = pry!(pry!(p.get_reason()).to_str()).to_string();
        let label = pry!(pry!(p.get_label()).to_str()).to_string();
        let slot = pry!(pry!(p.get_slot()).to_str()).to_string();
        // A label is required: it names the delivery on the accept
        // channel (dedup key) and the consent card in the shell.
        if label.is_empty() {
            return Promise::err(capnp::Error::failed("powerbox: request needs a label".into()));
        }
        // A named slot must be one of the grain's own declared `many:`
        // interface requires matching the requested interface — checked
        // now, not at approval, so a bogus ask fails at the asker.
        if !slot.is_empty() {
            let ok = crate::rpc::offer::read_manifest_and_grain_for_instance(
                &self.db,
                &self.instance_id,
            )
            .ok()
            .and_then(|(m, gid)| m.grain(&gid).cloned())
            .map(|g| {
                matches!(
                    g.requires.get(&slot),
                    Some(crate::manifest::Requirement::Interface { interface: i, many: true, .. })
                        if *i == interface
                )
            })
            .unwrap_or(false);
            if !ok {
                return Promise::err(capnp::Error::failed(format!(
                    "powerbox: slot {slot:?} is not a declared many: requires for {interface}"
                )));
            }
        }
        let id = pry!(crate::powerbox::create_request(
            &self.db,
            &self.instance_id,
            &interface,
            &reason,
            &label,
            &slot,
        )
        .map_err(|e| capnp::Error::failed(format!("powerbox request: {e:#}"))));
        if let Some(bus) = &self.events {
            bus.send(crate::events::BusEvent::Powerbox);
        }
        results.get().set_request_id(id.as_str());
        Promise::ok(())
    }
}
