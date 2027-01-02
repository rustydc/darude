//! Real HTTP, dynamic RPC and agent schema lowering with an offline fixture.
//! The network override is compiled out of the grain.
use super::*;
use auth::{Mode, Modes};
use darude_runtime::{
    introspect::dynamic_call,
    json_value::{json_to_value, value_to_json},
    tool_schema::lower_struct,
};
use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Bytes, Incoming},
    Request, Response,
};
use std::cell::RefCell;

#[derive(Default)]
struct Fixture {
    subject: String,
    calls: usize,
    refreshes: usize,
    downloads: usize,
    moved: bool,
}
type Fake = Rc<RefCell<Fixture>>;

fn event() -> Value {
    json!({"summary":"Dentist","id":"event1","etag":"v2","start":{"date":"2027-02-01"},
        "end":{"date":"2027-02-02"},"eventType":"default","organizer":{"self":true},"private":"hidden"})
}

async fn serve(
    f: Fake,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let (parts, body) = req.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    let mut f = f.borrow_mut();
    f.calls += 1;
    let url = Url::parse(&format!("http://localhost{}", parts.uri)).unwrap();
    let query = url.query_pairs().collect::<std::collections::HashMap<_, _>>();
    let string = String::from_utf8_lossy(&body);
    let parse = || serde_json::from_slice::<Value>(&body).unwrap();
    let path = url.path();
    let verb = parts.method.as_str();
    let mut status = 200;
    if path != "/token" {
        assert_eq!(parts.headers["authorization"], "Bearer test-access")
    }
    let data = match (verb, path) {
        ("POST", "/token") => {
            assert!(!parts.headers.contains_key("authorization"));
            if string.contains("grant_type=authorization_code") {
                assert!(string.contains("code_verifier="));
            } else {
                assert!(string.contains("refresh_token=refresh1"));
                f.refreshes += 1;
            }
            json!({"access_token":"test-access","refresh_token":if f.refreshes==0{"refresh1"}else{"refresh2"},
            "expires_in":3600,"scope":"openid email https://www.googleapis.com/auth/calendar.calendarlist.readonly https://www.googleapis.com/auth/calendar.events https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/spreadsheets"})
        }
        ("GET", "/v1/userinfo") => json!({"sub":f.subject,"email":"family@example.test"}),
        ("GET", "/calendar/v3/users/me/calendarList") => {
            json!({"items":[{"id":"family","summary":"Home","accessRole":"owner"}]})
        }
        ("GET", "/calendar/v3/calendars/family/events") => {
            if query.get("syncToken").is_some_and(|s| s == "expired") {
                status = 410;
            }
            json!({"items":[event()],"nextSyncToken":"delta"})
        }
        ("GET", "/calendar/v3/calendars/family/events/event1") => event(),
        ("GET", "/calendar/v3/calendars/family/events/guests") => {
            let mut item = event();
            item["attendees"] = json!([{"email":"a@example.test"}]);
            item
        }
        ("POST", "/calendar/v3/calendars/family/events")
        | ("PATCH", "/calendar/v3/calendars/family/events/event1") => {
            if verb == "PATCH" {
                assert_eq!(parts.headers["if-match"], "v2");
            }
            let v = parse();
            assert_eq!(v["start"], json!({"date":"2027-02-01"}));
            assert!(v.get("attendees").is_none());
            event()
        }
        ("DELETE", "/calendar/v3/calendars/family/events/event1") => {
            assert_eq!(parts.headers["if-match"], "v2");
            Value::Null
        }
        ("GET", "/drive/v3/files/folder") => {
            json!({"id":"folder","mimeType":"application/vnd.google-apps.folder","name":"Home","trashed":false})
        }
        ("GET", "/drive/v3/files") => {
            assert_eq!(query["q"], "'folder' in parents and trashed=false");
            json!({"files":[{"id":"file","name":"Recipe"}]})
        }
        ("GET", "/drive/v3/files/file") if query.contains_key("alt") => {
            f.downloads += 1;
            return Ok(Response::new(Full::new(Bytes::from_static(b"hello"))));
        }
        ("GET", "/drive/v3/files/file") => {
            let parent = if f.moved { "elsewhere" } else { "folder" };
            json!({"id":"file","parents":[parent],"trashed":false,"mimeType":"text/plain","size":"5","version":"1"})
        }
        ("POST", "/upload/drive/v3/files") => {
            assert!(string.contains(r#""parents":["folder"]"#) && string.contains("hello"));
            json!({"id":"fresh","name":"New"})
        }
        ("GET", "/v4/spreadsheets/budget") => {
            json!({"spreadsheetId":"budget","properties":{"title":"Home"}})
        }
        ("GET", "/v4/spreadsheets/budget/values/A1") => {
            json!({"range":"Sheet1!A1","values":[["Apples","3"]]})
        }
        ("PUT", "/v4/spreadsheets/budget/values/A1")
        | ("POST", "/v4/spreadsheets/budget/values/A1:append") => {
            assert_eq!(query["valueInputOption"], "RAW");
            assert_eq!(parse()["values"], json!([["=1+1", "2"]]));
            if verb == "PUT" {
                json!({"updatedCells":2})
            } else {
                json!({"updates":{"updatedCells":2}})
            }
        }
        _ => panic!("Unexpected operation {verb} {path}"),
    };
    Ok(Response::builder().status(status).body(Full::new(Bytes::from(data.to_string()))).unwrap())
}

async fn mock() -> Result<(Fake, Url)> {
    let f = Fake::default();
    f.borrow_mut().subject = "a".into();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = Url::parse(&format!("http://{}", listener.local_addr()?))?;
    let state = f.clone();
    tokio::task::spawn_local(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = state.clone();
            tokio::task::spawn_local(async move {
                let svc = hyper::service::service_fn(move |r| serve(state.clone(), r));
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    Ok((f, url))
}

async fn invoke(
    app: &App,
    service: usize,
    right: &str,
    name: &str,
    params: Value,
) -> Result<Value> {
    let api = app.lock().await.apis[service].clone();
    let provider = rpc::Provider { app: app.clone(), api: api.clone(), rights: vec![right.into()] };
    let hook = capnp_rpc::local::Client::new(provider);
    let interface = api.cache.interface(api.id)?;
    let method = interface.method(name).unwrap();
    let input = api.cache.struct_schema(method.param_type_id).unwrap();
    let output = api.cache.struct_schema(method.result_type_id).unwrap();
    assert!(method.doc.as_ref().is_some_and(|d| d.contains("Requires")));
    let lowered = lower_struct(input, Some(&api.cache))?;
    assert!(!lowered.to_string().contains("calendarId"));
    let args = json_to_value(&params, input)?;
    let reply = dynamic_call(&hook, api.id, method, input, output, &args).await?;
    Ok(value_to_json(&reply))
}

#[tokio::test(flavor = "current_thread")]
async fn full_roundtrip() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(async {
            let path = std::env::temp_dir().join(format!("google-{}.json", Uuid::new_v4()));
            let (f, origin) = mock().await?;
            let make = || -> Result<Bridge> {
                let mut b = Bridge::open(path.clone())?;
                b.origin = Some(origin.clone());
                b.http = reqwest::Client::builder().no_proxy().build()?;
                Ok(b)
            };
            let mut b = make()?;
            let state = "s".repeat(32);
            let start = |b: &mut Bridge| {
                b.begin(
                    &state,
                    "https://darude.test/oauth/callback",
                    "test.apps.googleusercontent.com",
                    "secret",
                    Modes { calendar: Mode::Write, drive: Mode::Write, sheets: Mode::Write },
                )
            };
            let url = start(&mut b)?;
            assert!(url.contains("code_challenge_method=S256") && !url.contains("secret"));
            assert!(b.finish("wrong", "bad").await.is_err());
            assert_eq!(f.borrow().calls, 0);
            start(&mut b)?;
            b.finish(&state, "code").await?;
            b.pin("calendar", "family").await?;
            b.pin("drive", "folder").await?;
            b.pin("sheets", "budget").await?;
            assert!(b.pin("calendar", "elsewhere").await.is_err());
            f.borrow_mut().subject = "other".into();
            start(&mut b)?;
            assert!(b.finish(&state, "code").await.is_err());
            drop(b);
            let app = Rc::new(Mutex::new(make()?));
            let cal = |name, args| invoke(&app, 0, "calendar-edit", name, args);
            let list = cal(
                "listEvents",
                json!({"timeMin":"2027-01-01T00:00:00Z","timeMax":"2027-03-01T00:00:00Z"}),
            )
            .await?;
            assert_eq!(list["items"][0]["start"]["date"], "2027-02-01");
            assert_eq!(f.borrow().refreshes, 1);
            assert!(fs::read_to_string(&path)?.contains("refresh2"));
            let delta = cal("changes", json!({})).await?;
            assert_eq!(delta["nextSyncToken"], "delta");
            assert!(cal("changes", json!({"syncToken":"expired"}))
                .await
                .unwrap_err()
                .to_string()
                .contains("expired"));
            let read = cal("getEvent", json!({"eventId":"event1"})).await?;
            assert!(read["event"].get("private").is_none());
            let create = invoke(&app, 0, "calendar-create", "createEvent", event()).await?;
            assert_eq!(create["event"]["summary"], "Dentist");
            let mut update = event();
            update["eventId"] = json!("event1");
            cal("updateEvent", update).await?;
            assert!(cal("deleteEvent", json!({"eventId":"guests","etag":"v2"})).await.is_err());
            assert!(cal("deleteEvent", json!({"eventId":"event1","etag":"stale"})).await.is_err());
            cal("deleteEvent", json!({"eventId":"event1","etag":"v2"})).await?;
            let drive = |name, args| invoke(&app, 1, "drive-read", name, args);
            assert_eq!(drive("listFiles", json!({})).await?["files"][0]["name"], "Recipe");
            assert_eq!(drive("readFile", json!({"fileId":"file"})).await?["data"], "aGVsbG8=");
            f.borrow_mut().moved = true;
            assert!(drive("readFile", json!({"fileId":"file"})).await.is_err());
            assert_eq!(f.borrow().downloads, 1);
            let upload = json!({"data":"aGVsbG8=","name":"New","mimeType":"text/plain"});
            let file = invoke(&app, 1, "drive-create", "createFile", upload).await?;
            assert_eq!(file["file"]["id"], "fresh");
            let sheet = |name, args| invoke(&app, 2, "sheets-edit", name, args);
            let data = sheet("readRange", json!({"range":"A1"})).await?;
            assert_eq!(data["rows"][0]["cells"][0], "Apples");
            let rows = json!({"range":"A1","rows":[{"cells":["=1+1","2"]}]});
            assert_eq!(sheet("writeRange", rows.clone()).await?["updatedCells"], 2);
            assert_eq!(sheet("appendRows", rows).await?["updates"]["updatedCells"], 2);
            let calls = f.borrow().calls;
            assert!(cal("getEvent", json!({"eventId":"../other"})).await.is_err());
            assert!(invoke(&app, 0, "calendar-create", "getEvent", json!({"eventId":"event1"}))
                .await
                .is_err());
            assert!(sheet("readRange", json!({"range":"../other"})).await.is_err());
            app.lock().await.disconnect()?;
            assert!(drive("listFiles", json!({})).await.is_err());
            assert_eq!(f.borrow().calls, calls);
            let saved = fs::read_to_string(&path)?;
            assert!(!saved.contains("secret") && !saved.contains("refresh2"));
            fs::remove_file(path)?;
            Ok(())
        })
        .await
}
