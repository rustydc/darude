// cap-echo — a test grain whose only method takes a CAPABILITY param.
//
// echo(llm :llm.chat.v1, prompt :Text) -> (text :Text) calls
// llm.chat({user: prompt}) through the passed-in cap and returns the
// response text. It exists to exercise the console's cap-param
// delegation end to end: the console renders `llm` as a grain picker,
// resolves the user's pick into a caretaker, and binds it here — a
// successful round trip (e.g. "fake-echo: hi" via the llm-fake grain)
// proves the whole chain with no network dependency.

use anyhow::Result;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_wire::cap_echo_v1_capnp::{cap_echo, session_trigger_source};
use darude_wire::llm_chat_v1_capnp::llm_chat_v1;
use darude_wire::powerbox_request_capnp::powerbox_request;
use darude_wire::self_v1_capnp::self_;
use darude_wire::shelf_capnp::shelf;
use darude_wire::trigger_v1_capnp::trigger;
use std::cell::RefCell;
use std::rc::Rc;

struct CapEcho {
    /// The owner's shelf, delivered at handshake (requires.home).
    /// None when the platform didn't grant the slot (e.g. a spawned
    /// child, whose owner is a grain) — shelfLabels then errors.
    shelf: Option<shelf::Client>,
    /// The consent-request door, delivered at handshake
    /// (requires.powerbox). None when ungranted — requestCap errors.
    powerbox: Option<powerbox_request::Client>,
    /// The reflective self-discovery handle (requires.self). PULL-FIRST:
    /// cap-echo has no accept_cap channel — an offered/approved cap is a
    /// GRANT, and receivedCount() counts the stash entries in
    /// Self.held() at call time. None when ungranted — receivedCount
    /// errors rather than lying with 0.
    self_cap: Option<self_::Client>,
}

/// A trigger with no `Recreatable`: honestly session-bound, so a
/// holder's save() is refused (see `TriggerSource`).
struct SessionTrigger;

impl trigger::Server for SessionTrigger {
    fn trigger(
        &mut self,
        _: trigger::TriggerParams,
        _: trigger::TriggerResults,
    ) -> Promise<(), capnp::Error> {
        Promise::ok(())
    }
}

/// Serves session_trigger_source.v1, offered separately from the echo cap.
struct TriggerSource;

impl session_trigger_source::Server for TriggerSource {
    fn mint(
        &mut self,
        _: session_trigger_source::MintParams,
        mut results: session_trigger_source::MintResults,
    ) -> Promise<(), capnp::Error> {
        results.get().set_trigger(capnp_rpc::new_client(SessionTrigger));
        Promise::ok(())
    }
}

impl cap_echo::Server for CapEcho {
    fn echo(
        &mut self,
        params: cap_echo::EchoParams,
        mut results: cap_echo::EchoResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let llm: llm_chat_v1::Client = pry!(p.get_llm());
        let prompt = pry!(pry!(p.get_prompt()).to_str()).to_string();
        Promise::from_future(async move {
            // Build chat({ messages: [{user, prompt}] }) and call it
            // through the delegated cap.
            let mut req = llm.chat_request();
            {
                let mut r = req.get().init_req();
                let mut msgs = r.reborrow().init_messages(1);
                let mut m = msgs.reborrow().get(0);
                m.set_role(llm_chat_v1::Role::User);
                let mut parts = m.init_parts(1);
                parts.reborrow().get(0).set_text(&prompt);
                r.set_model("");
                r.set_temperature(0.0);
                r.set_max_output_tokens(0);
            }
            let resp = req.send().promise.await?;
            let text = resp.get()?.get_resp()?.get_text()?.to_str()?.to_string();
            results.get().set_text(format!("cap-echo[{text}]"));
            Ok(())
        })
    }

    fn passthru(
        &mut self,
        params: cap_echo::PassthruParams,
        mut results: cap_echo::PassthruResults,
    ) -> Promise<(), capnp::Error> {
        // Hand the passed cap straight back as the result.
        let llm: llm_chat_v1::Client = pry!(pry!(params.get()).get_llm());
        results.get().set_llm(llm);
        Promise::ok(())
    }

    fn ping(
        &mut self,
        params: cap_echo::PingParams,
        mut results: cap_echo::PingResults,
    ) -> Promise<(), capnp::Error> {
        let msg = pry!(pry!(pry!(params.get()).get_msg()).to_str()).to_string();
        results.get().set_msg(format!("pong: {msg}"));
        Promise::ok(())
    }

    fn passthru_many(
        &mut self,
        params: cap_echo::PassthruManyParams,
        mut results: cap_echo::PassthruManyResults,
    ) -> Promise<(), capnp::Error> {
        // Hand the whole list of caps straight back.
        let llms = pry!(pry!(params.get()).get_llms());
        pry!(results.get().set_llms(llms));
        Promise::ok(())
    }

    fn shelf_labels(
        &mut self,
        _: cap_echo::ShelfLabelsParams,
        mut results: cap_echo::ShelfLabelsResults,
    ) -> Promise<(), capnp::Error> {
        let Some(shelf) = self.shelf.clone() else {
            return Promise::err(capnp::Error::failed(
                "cap-echo: no shelf cap was delivered on this session".into(),
            ));
        };
        Promise::from_future(async move {
            let resp = shelf.list_request().send().promise.await?;
            let entries = resp.get()?.get_entries()?;
            let mut labels = results.get().init_labels(entries.len());
            for i in 0..entries.len() {
                labels.set(i, entries.get(i).get_label()?);
            }
            Ok(())
        })
    }

    fn shelf_spawn(
        &mut self,
        params: cap_echo::ShelfSpawnParams,
        mut results: cap_echo::ShelfSpawnResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let app_id = pry!(pry!(p.get_app_id()).to_str()).to_string();
        let name = pry!(pry!(p.get_name()).to_str()).to_string();
        let Some(shelf) = self.shelf.clone() else {
            return Promise::err(capnp::Error::failed(
                "cap-echo: no shelf cap was delivered on this session".into(),
            ));
        };
        Promise::from_future(async move {
            use darude_wire::shelf_capnp::factory;
            let resp = shelf.list_request().send().promise.await?;
            let entries = resp.get()?.get_entries()?;
            let mut fac: Option<factory::Client> = None;
            for i in 0..entries.len() {
                let e = entries.get(i);
                // Factory entries are `f:<packageId>`; appId carries the
                // package id either way.
                if e.get_id()?.to_str()?.starts_with("f:") && e.get_app_id()?.to_str()? == app_id {
                    // Entry.cap is an OpaqueCap; the factory client is inside.
                    fac = Some(e.get_cap()?.get_cap().get_as_capability()?);
                    break;
                }
            }
            let Some(fac) = fac else {
                return Err(capnp::Error::failed(format!(
                    "cap-echo: no factory entry for app {app_id} on the shelf"
                )));
            };
            let mut req = fac.spawn_request();
            req.get().set_display_name(&name);
            let resp = req.send().promise.await?;
            let iid = resp.get()?.get_instance_id()?.to_str()?.to_string();
            results.get().set_instance_id(&iid);
            Ok(())
        })
    }

    fn request_cap(
        &mut self,
        params: cap_echo::RequestCapParams,
        mut results: cap_echo::RequestCapResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let interface = pry!(pry!(p.get_interface()).to_str()).to_string();
        let reason = pry!(pry!(p.get_reason()).to_str()).to_string();
        let label = pry!(pry!(p.get_label()).to_str()).to_string();
        let Some(pb) = self.powerbox.clone() else {
            return Promise::err(capnp::Error::failed(
                "cap-echo: no powerbox_request cap on this session".into(),
            ));
        };
        Promise::from_future(async move {
            let mut req = pb.request_request();
            {
                let mut r = req.get();
                r.set_interface_name(&interface);
                r.set_reason(&reason);
                r.set_label(&label);
                r.set_slot("");
            }
            let resp = req.send().promise.await?;
            let id = resp.get()?.get_request_id()?.to_str()?.to_string();
            results.get().set_request_id(&id);
            Ok(())
        })
    }

    fn received_count(
        &mut self,
        _: cap_echo::ReceivedCountParams,
        mut results: cap_echo::ReceivedCountResults,
    ) -> Promise<(), capnp::Error> {
        // Pull-first: an approved/offered cap is a GRANT; count the
        // stash entries of Self.held() at call time. A denied request
        // grants nothing, so the count stays flat — same observable
        // the accept-push counter used to report, now derived from
        // the durable state instead of delivery events.
        let Some(sc) = self.self_cap.clone() else {
            return Promise::err(capnp::Error::failed("receivedCount: no self.v1 bound".into()));
        };
        Promise::from_future(async move {
            let resp = sc.held_request().send().promise.await?;
            let n = resp.get()?.get_entries()?.len();
            results.get().set_count(n);
            Ok(())
        })
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        // Platform-cap bindings arrive once, on the platform channel;
        // user sessions read them from this cache.
        let shelf_cell: Rc<RefCell<Option<shelf::Client>>> = Rc::new(RefCell::new(None));
        let powerbox_cell: Rc<RefCell<Option<powerbox_request::Client>>> =
            Rc::new(RefCell::new(None));
        let self_cell: Rc<RefCell<Option<self_::Client>>> = Rc::new(RefCell::new(None));
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |mut ctx: SessionContext| {
                let shelf_cell = shelf_cell.clone();
                let powerbox_cell = powerbox_cell.clone();
                let self_cell = self_cell.clone();
                Box::pin(async move {
                    if let Some(s) = ctx.requires.take::<shelf::Client>("home") {
                        *shelf_cell.borrow_mut() = Some(s);
                    }
                    if let Some(pb) = ctx.requires.take::<powerbox_request::Client>("powerbox") {
                        *powerbox_cell.borrow_mut() = Some(pb);
                    }
                    if let Some(sc) = ctx.requires.take::<self_::Client>("self") {
                        *self_cell.borrow_mut() = Some(sc);
                    }
                    let shelf: Option<shelf::Client> = shelf_cell.borrow().clone();
                    let powerbox: Option<powerbox_request::Client> = powerbox_cell.borrow().clone();
                    let self_cap: Option<self_::Client> = self_cell.borrow().clone();
                    let cap: cap_echo::Client =
                        capnp_rpc::new_client(CapEcho { shelf, powerbox, self_cap });
                    let triggers: session_trigger_source::Client =
                        capnp_rpc::new_client(TriggerSource);
                    Ok(SessionProvides::new()
                        .add("cap_echo.v1", cap.into_client_hook())
                        .add("session_trigger_source.v1", triggers.into_client_hook()))
                })
            });
        tracing::info!("cap-echo: ready");
        serve_sessions(factory).await
    })
}
