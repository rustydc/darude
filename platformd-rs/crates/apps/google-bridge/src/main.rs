//! One Google account. Each independent API is bound to a fixed resource.
//! Only the owner UI can handle sign-in and choose the resources.
mod auth;
mod rpc;
mod schema;
mod services;
#[cfg(test)]
mod tests;
mod web;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use url::Url;
use uuid::Uuid;

type App = Rc<Mutex<Bridge>>;
const LIMIT: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone)]
struct Resource {
    id: String,
    name: String,
}
#[derive(Serialize, Deserialize, Clone)]
struct Account {
    sub: String,
    email: String,
}
#[derive(Serialize, Deserialize, Default, Clone)]
struct State {
    account: Option<Account>,
    calendar: Option<Resource>,
    drive: Option<Resource>,
    sheets: Option<Resource>,
    credentials: Option<auth::Credentials>,
}
struct Bridge {
    path: PathBuf,
    state: State,
    apis: Vec<Rc<schema::Api>>,
    http: reqwest::Client,
    login: Option<auth::Login>,
    access: Option<auth::Access>,
    #[cfg(test)]
    origin: Option<Url>,
}

impl Bridge {
    fn open(path: PathBuf) -> Result<Self> {
        let state = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| anyhow!("Invalid Google Bridge state"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e.into()),
        };
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            path,
            state,
            http,
            apis: schema::all()?,
            access: None,
            login: None,
            #[cfg(test)]
            origin: None,
        })
    }

    fn save(&mut self, state: State) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = self.path.with_extension("next");
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&serde_json::to_vec(&state)?)?;
        f.sync_all()?;
        fs::rename(tmp, &self.path)?;
        self.state = state;
        fs::File::open(self.path.parent().context("No state directory")?)?.sync_all()?;
        Ok(())
    }

    fn endpoint(&self, url: Url) -> Url {
        #[cfg(test)]
        if let Some(base) = &self.origin {
            let mut dest = base.clone();
            dest.set_path(url.path());
            dest.set_query(url.query());
            return dest;
        }
        url
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(async {
            let path = PathBuf::from(std::env::var("DARUDE_STATE_DIR")?).join("google.json");
            let app = Rc::new(Mutex::new(Bridge::open(path)?));
            rpc::register(app.clone());
            web::serve(app).await
        })
        .await
}
