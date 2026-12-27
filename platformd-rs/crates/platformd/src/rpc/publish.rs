// Platform-side server for publish.v1 (schemas/publish-v1.capnp;
// docs/grain-updates.md): a grain sends a package file by file, and
// `finish` queues it for an admin. The rules about what may be queued are
// in submissions.rs; this is only the wire.

use crate::submissions::{self, Draft};
use capnp::capability::Promise;
use capnp::Error;
use capnp_rpc::pry;
use darude_broker::Broker;
use darude_wire::publish_v1_capnp::publisher;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

struct Ctx {
    broker: Arc<Broker>,
    data_dir: PathBuf,
    /// The submitting grain (the grant row's subject).
    instance_id: String,
    authority_cap_id: String,
    events: Option<crate::events::EventBus>,
}

impl Ctx {
    /// Checked on every call, so revoking stops an upload half-way.
    fn check(&self) -> Result<(), Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Err(Error::failed("publish: this permission has been revoked".into()));
        }
        Ok(())
    }
}

fn failed(e: anyhow::Error) -> Error {
    Error::failed(format!("publish: {e:#}"))
}

pub fn client(
    broker: Arc<Broker>,
    data_dir: PathBuf,
    instance_id: String,
    authority_cap_id: String,
    events: Option<crate::events::EventBus>,
) -> publisher::Client {
    capnp_rpc::new_client(PublisherImpl(Rc::new(Ctx {
        broker,
        data_dir,
        instance_id,
        authority_cap_id,
        events,
    })))
}

struct PublisherImpl(Rc<Ctx>);

impl publisher::Server for PublisherImpl {
    fn submit(
        &mut self,
        params: publisher::SubmitParams,
        mut results: publisher::SubmitResults,
    ) -> Promise<(), Error> {
        pry!(self.0.check());
        let p = pry!(params.get());
        let note = pry!(pry!(p.get_note()).to_str());
        let draft = pry!(Draft::new(
            &self.0.broker.db(),
            &self.0.data_dir,
            &self.0.instance_id,
            note,
            p.get_as_new(),
        )
        .map_err(failed));
        results.get().set_upload(capnp_rpc::new_client(UploadImpl {
            ctx: self.0.clone(),
            draft: Rc::new(tokio::sync::Mutex::new(Some(draft))),
        }));
        Promise::ok(())
    }

    fn status(
        &mut self,
        params: publisher::StatusParams,
        mut results: publisher::StatusResults,
    ) -> Promise<(), Error> {
        pry!(self.0.check());
        let id = pry!(pry!(pry!(params.get()).get_id()).to_str());
        let status =
            pry!(submissions::status(&self.0.broker.db(), &self.0.instance_id, id).map_err(failed));
        results.get().set_status(status.as_str());
        Promise::ok(())
    }
}

struct UploadImpl {
    ctx: Rc<Ctx>,
    /// Behind an async lock so chunks land in the order they were sent.
    /// None once finished.
    draft: Rc<tokio::sync::Mutex<Option<Draft>>>,
}

impl publisher::upload::Server for UploadImpl {
    fn write(
        &mut self,
        params: publisher::upload::WriteParams,
        _results: publisher::upload::WriteResults,
    ) -> Promise<(), Error> {
        pry!(self.ctx.check());
        let draft = self.draft.clone();
        Promise::from_future(async move {
            let p = params.get()?;
            let mut held = draft.lock().await;
            let draft = held.as_mut().ok_or_else(|| Error::failed("already finished".into()))?;
            draft.write(p.get_path()?.to_str()?, p.get_data()?).await.map_err(failed)
        })
    }

    fn finish(
        &mut self,
        _params: publisher::upload::FinishParams,
        mut results: publisher::upload::FinishResults,
    ) -> Promise<(), Error> {
        pry!(self.ctx.check());
        let (ctx, draft) = (self.ctx.clone(), self.draft.clone());
        Promise::from_future(async move {
            let draft = draft
                .lock()
                .await
                .take()
                .ok_or_else(|| Error::failed("already finished".into()))?;
            let (id, summary) = draft.finish(&ctx.broker.db()).await.map_err(failed)?;
            if let Some(bus) = &ctx.events {
                bus.send(crate::events::BusEvent::Powerbox);
            }
            results.get().set_id(id.as_str());
            results.get().set_summary(summary.as_str());
            Ok(())
        })
    }
}
