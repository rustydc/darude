//! Dispatch the same projected schema we publish to the broker. The calling
//! session and method ordinal determine authority before reading any arguments.
use super::*;
use capnp::any_pointer::Owned;
use capnp::capability::{DispatchCallResult, Params, Promise, Results, Server};
use darude_runtime::{
    introspect::{struct_to_value, value_to_struct},
    json_value::{json_to_value, value_to_json},
    sessions::{serve_grain, GrainProfile, SessionFactory, SessionProvides},
};
use schema::Api;

pub fn register(app: App) {
    let apis = app.try_lock().expect("initialization").apis.clone();
    let factory: SessionFactory = Rc::new(move |ctx| {
        let mut provided = SessionProvides::new();
        for api in &apis {
            let hook = Box::new(capnp_rpc::local::Client::new(Provider {
                api: api.clone(),
                app: app.clone(),
                rights: ctx.rights.clone(),
            }));
            provided = provided.add_with_schema(api.key, hook, api.id, api.bytes.clone());
        }
        Box::pin(async move { Ok(provided) })
    });
    tokio::task::spawn_local(async move {
        if serve_grain(factory, GrainProfile::default()).await.is_err() {
            eprintln!("Google Bridge registration ended");
        }
    });
}

pub struct Provider {
    pub app: App,
    pub api: Rc<Api>,
    pub rights: Vec<String>,
}

fn allowed(rights: &[String], right: &str) -> bool {
    use darude_runtime::rights::allows;
    allows(rights, right)
        || match right {
            "calendar-read" | "calendar-create" => allows(rights, "calendar-edit"),
            "sheets-read" => allows(rights, "sheets-edit"),
            _ => false,
        }
}

impl Server for Provider {
    fn dispatch_call(
        &mut self,
        interface: u64,
        ordinal: u16,
        params: Params<Owned>,
        mut results: Results<Owned>,
    ) -> DispatchCallResult {
        let api = self.api.clone();
        let app = self.app.clone();
        let fail = |reason: String| {
            DispatchCallResult::new(Promise::err(capnp::Error::failed(reason)), false)
        };
        let Some(op) = api.ops.get(ordinal as usize).filter(|_| api.id == interface).copied()
        else {
            return fail("Unknown Google method.".into());
        };
        if !allowed(&self.rights, op.right) {
            return fail(format!("Requires {} access.", op.right));
        }
        let execute = async move {
            let iface = api.cache.interface(interface)?;
            let method = iface.method(op.name).context("Unknown method")?;
            let input = api.cache.struct_schema(method.param_type_id).context("Missing input")?;
            let output =
                api.cache.struct_schema(method.result_type_id).context("Missing result")?;
            let args = value_to_json(&struct_to_value(params.get()?.get_dynamic(input)?)?);
            let value = app.lock().await.call(&api, op, &args).await?;
            let result = json_to_value(&value, output)?;
            value_to_struct(&mut results.get().init_dynamic(output)?, &result)
        };
        DispatchCallResult::new(
            Promise::from_future(async move {
                execute.await.map_err(|e| capnp::Error::failed(e.to_string()))
            }),
            false,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_cross_service_or_write_escalation() {
        for api in schema::all().unwrap() {
            for op in api.ops {
                assert!(allowed(&[op.right.into()], op.right));
                assert!(allowed(&["owner".into()], op.right));
                assert!(!allowed(&[], op.right));
                assert_eq!(allowed(&["drive-create".into()], op.right), op.right == "drive-create");
                assert_eq!(
                    allowed(&["calendar-read".into()], op.right),
                    op.right == "calendar-read"
                );
            }
        }
    }
}
