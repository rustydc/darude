//! Owner-configured bridge to one Skylight household. The same serialized
//! client serves the owner UI, periodic reconciliation and delegated tools.
mod api;
mod cloud;
mod jot;
mod sync;
mod web;
#[allow(unused_parens, dead_code, clippy::all)]
pub mod skylight_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/skylight_v1_capnp.rs"));
}
#[allow(unused_parens, dead_code, clippy::all)]
pub mod jot_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/jot_v1_capnp.rs"));
}
use anyhow::{anyhow, bail, ensure, Context, Result};
use darude_runtime::self_;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    fs,
    io::Write,
    path::PathBuf,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;
use uuid::Uuid;

type App = Rc<Mutex<Bridge>>;
type Shelf = Rc<RefCell<Option<self_::Client>>>;
const HOST: &str = "https://app.ourskylight.com";

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Choice {
    id: String,
    name: String,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    auth: Option<cloud::Token>,
    frame: Option<Choice>,
    list: Option<Choice>,
    link: Option<sync::Link>,
}

struct Bridge {
    shelf: Shelf,
    path: PathBuf,
    state: State,
    login: Option<cloud::Login>,
    http: reqwest::Client,
    // A test server is injected only in unit tests. Never configurable via HTTP or a grant.
    #[cfg(test)]
    origin: String,
    failed: bool,
    error: Option<String>,
}

impl Bridge {
    fn open(path: PathBuf, shelf: Shelf) -> Result<Self> {
        let state = match fs::read(&path) {
            Ok(v) => serde_json::from_slice(&v).map_err(|_| anyhow!("Invalid Skylight state"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e.into()),
        };
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(22))
            .user_agent("Darude-Skylight/0.1")
            .build()?;
        Ok(Self {
            state,
            path,
            shelf,
            http,
            login: None,
            failed: false,
            error: None,
            #[cfg(test)]
            origin: HOST.into(),
        })
    }

    fn save(&mut self) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let persist = || -> Result<()> {
            let tmp = self.path.with_extension("next");
            let mut f = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&serde_json::to_vec(&self.state)?)?;
            f.sync_all()?;
            fs::rename(tmp, &self.path)?;
            fs::File::open(self.path.parent().unwrap())?.sync_all()?;
            Ok(())
        };
        self.failed = persist().is_err();
        self.healthy()
    }
    fn healthy(&self) -> Result<()> {
        ensure!(!self.failed, "Storage error. Restart the grain after checking available space.");
        Ok(())
    }
    fn frame(&self) -> Result<&str> {
        Ok(&self.state.frame.as_ref().context("Choose a frame first.")?.id)
    }
    fn list(&self) -> Result<&str> {
        Ok(&self.state.list.as_ref().context("Choose a list first.")?.id)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(async {
            let shelf = Shelf::default();
            let path = PathBuf::from(std::env::var("DARUDE_STATE_DIR")?).join("bridge.json");
            let app = Rc::new(Mutex::new(Bridge::open(path, shelf.clone())?));
            api::register(app.clone(), shelf);
            let bg = app.clone();
            tokio::task::spawn_local(async move {
                tokio::time::sleep(Duration::from_secs(8)).await;
                loop {
                    {
                        let mut bridge = bg.lock().await;
                        if bridge.state.auth.is_some()
                            && bridge.state.link.as_ref().is_some_and(|l| l.enabled)
                        {
                            bridge.error =
                                bridge.synchronize(None).await.err().map(|e| e.to_string());
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(120)).await;
                }
            });
            web::serve(app).await
        })
        .await
}

#[cfg(test)]
mod tests;
