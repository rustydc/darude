//! Offline integration test: real HTTP and Cap'n Proto requests against
//! in-process fixtures. No external account or development URL in the image.
use super::*;
use crate::{
    jot_v1_capnp::jot_v1 as jot,
    sync::{Row, Rows},
};
use capnp::capability::{FromClientHook, Promise};
use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Bytes, Incoming},
    Request, Response,
};
use hyper_util::rt::TokioIo;
type Call = Promise<(), capnp::Error>;
type Data = Rc<RefCell<Rows>>;

struct Grants(jot::Client);
impl self_::Server for Grants {
    fn held(&mut self, _: self_::HeldParams, mut out: self_::HeldResults) -> Call {
        let mut slot = out.get().init_slots(1).get(0);
        slot.set_name("jot");
        let mut entry = slot.init_bindings(1).get(0);
        entry.set_source(self_::Source::Grant);
        entry.set_interface("jot.v1");
        entry.set_key("edit-grant");
        entry.set_label("Kitchen");
        entry.reborrow().init_rights(1).set(0, "edit");
        entry.init_cap().set_as_capability(self.0.clone().into_client_hook());
        Promise::ok(())
    }
}

struct Note(Data);
impl jot::Server for Note {
    fn snapshot(&mut self, _: jot::SnapshotParams, mut out: jot::SnapshotResults) -> Call {
        let data = self.0.borrow();
        out.get().set_title("Kitchen");
        let mut rows = out.get().init_items(data.len() as u32);
        for (i, (id, r)) in data.iter().enumerate() {
            let mut row = rows.reborrow().get(i as u32);
            row.set_id(id);
            row.set_text(&r.text);
            row.set_checked(r.checked);
        }
        Promise::ok(())
    }
    fn add_item(&mut self, p: jot::AddItemParams, mut out: jot::AddItemResults) -> Call {
        let id = Uuid::new_v4().to_string();
        let text = p.get().unwrap().get_text().unwrap().to_string().unwrap();
        self.0.borrow_mut().insert(id.clone(), Row { text, checked: false });
        out.get().set_id(&id);
        Promise::ok(())
    }
    fn open_item(&mut self, p: jot::OpenItemParams, mut out: jot::OpenItemResults) -> Call {
        let id = p.get().unwrap().get_id().unwrap().to_string().unwrap();
        assert!(p.get().unwrap().get_writable());
        let cap: jot::item_cap::Client = capnp_rpc::new_client(Checkbox(self.0.clone(), id));
        out.get().set_cap(cap);
        Promise::ok(())
    }
}
struct Checkbox(Data, String);
impl jot::item_cap::Server for Checkbox {
    fn set_checked(
        &mut self,
        p: jot::item_cap::SetCheckedParams,
        _: jot::item_cap::SetCheckedResults,
    ) -> Call {
        self.0.borrow_mut().get_mut(&self.1).unwrap().checked = p.get().unwrap().get_checked();
        Promise::ok(())
    }
}

fn item(id: &str, r: &Row) -> Value {
    json!({"id":id,"type":"list_item","attributes":{"label":r.text,"status":if r.checked{"completed"}else{"pending"}}})
}
async fn endpoint(
    data: Data,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let (parts, body) = req.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let mut sky = data.borrow_mut();
    let path = parts.uri.path();
    let status = if path != "/oauth/token" && parts.headers["authorization"] == "Bearer old" {
        401
    } else {
        200
    };
    let v = if status == 401 {
        json!({})
    } else if path == "/oauth/token" {
        let form = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(form.contains("skylight_api_client_device_fingerprint="));
        if form.contains("grant_type=authorization_code") {
            assert!(form.contains("code_verifier="));
            json!({"access_token":"old","refresh_token":"r1","expires_in":3600})
        } else {
            assert!(form.contains("refresh_token=r1"));
            json!({"access_token":"new","refresh_token":"r2","expires_in":3600})
        }
    } else {
        assert_eq!(parts.headers["authorization"], "Bearer new");
        match (parts.method.as_str(), path) {
            ("GET", "/api/frames") => {
                json!({"data":[{"id":"1","attributes":{"household_name":"Home"}}]})
            }
            ("GET", "/api/frames/1/lists") => {
                json!({"data":[{"id":"2","attributes":{"label":"Shopping"}}]})
            }
            ("GET", "/api/frames/1/lists/2") => {
                assert_eq!(parts.uri.query(), Some("include=list_items"));
                json!({"data":{"type":"list","id":"2"},"included":sky.iter().map(|(id,r)|item(id,r)).collect::<Vec<_>>()})
            }
            ("POST", "/api/frames/1/lists/2/list_items") => {
                let payload: Value = serde_json::from_slice(&bytes).unwrap();
                let r = Row { text: payload["label"].as_str().unwrap().into(), checked: false };
                assert!(sky.insert("8".into(), r.clone()).is_none());
                json!({"data":item("8",&r)})
            }
            ("PUT", "/api/frames/1/lists/2/list_items/8") => {
                let payload: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(payload, json!({"label":"Oat milk"}));
                let r = sky.get_mut("8").unwrap();
                r.text = "Oat milk".into();
                json!({"data":item("8",r)})
            }
            _ => panic!("Unexpected request"),
        }
    };
    Ok(Response::builder().status(status).body(Full::new(Bytes::from(v.to_string()))).unwrap())
}
#[tokio::test(flavor = "current_thread")]
async fn sign_in_reconcile_restart_and_revoke() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let sky = Data::default();
            sky.borrow_mut().insert("7".into(), Row { text: "Coffee".into(), checked: false });
            let data = sky.clone();
            tokio::task::spawn_local(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let data = data.clone();
                    tokio::task::spawn_local(async move {
                        let svc =
                            hyper::service::service_fn(move |req| endpoint(data.clone(), req));
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            });
            let note = Data::default();
            note.borrow_mut().insert("j".into(), Row { text: "Milk".into(), checked: false });
            let shelf: Shelf = Rc::new(RefCell::new(Some(capnp_rpc::new_client(Grants(
                capnp_rpc::new_client(Note(note.clone())),
            )))));
            let path = std::env::temp_dir().join(format!("skylight-{}.json", Uuid::new_v4()));
            let make = || -> Result<Bridge> {
                let mut b = Bridge::open(path.clone(), shelf.clone())?;
                b.http = reqwest::Client::builder().no_proxy().build()?;
                b.origin = format!("http://{addr}");
                Ok(b)
            };
            let mut bridge = make()?;
            let auth = reqwest::Url::parse(&bridge.begin()?)?;
            let state = auth.query_pairs().find(|(key, _)| key == "state").unwrap().1;
            bridge
                .finish(&format!("https://ourskylight.com/welcome?code=abc&state={state}"))
                .await?;
            bridge.state.frame = bridge.frames().await?.pop();
            bridge.state.list = bridge.lists().await?.pop();
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(&path)?)?["auth"]["refresh"],
                "r2"
            );
            let p = bridge.preview("edit-grant", None).await?;
            assert_eq!(p["intoJot"], 1);
            assert_eq!(p["intoSky"], 1);
            assert!(bridge.preview("edit-grant", Some("stale")).await.is_err());
            assert_eq!(sky.borrow().len(), 1);
            bridge.preview("edit-grant", p["code"].as_str()).await?;
            assert_eq!(note.borrow().len(), 2);
            assert_eq!(sky.borrow()["8"].text, "Milk");
            drop(bridge);
            let mut bridge = make()?;
            note.borrow_mut().get_mut("j").unwrap().text = "Oat milk".into();
            sky.borrow_mut().get_mut("8").unwrap().checked = true;
            bridge.synchronize(None).await?;
            assert_eq!(note.borrow()["j"], sky.borrow()["8"]);
            assert!(note.borrow()["j"].checked);
            assert_eq!(sky.borrow()["8"].text, "Oat milk");
            bridge.synchronize(None).await?;
            sky.borrow_mut().remove("8");
            bridge.synchronize(None).await?;
            assert!(note.borrow().contains_key("j"));
            assert_eq!(bridge.state.link.as_ref().unwrap().issues.len(), 1);
            shelf.replace(None);
            assert!(bridge.synchronize(None).await.is_err());
            fs::remove_file(path)?;
            Ok(())
        })
        .await
}
