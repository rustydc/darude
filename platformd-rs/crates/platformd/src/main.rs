// platformd entrypoint. Slice 4: HTTP shell + auth + sessions wired up.
// Listens on DARUDE_PORT (default 7777) and serves the shell + auth
// routes. RPC bridge, supervisor, and subdomain routing land in later
// slices per SLICES.md.

// Many helpers ported here are referenced by later slices (anonymous
// signup, instance ownership, per-instance opaque user ids). Letting
// dead_code lint warnings flood the build hides the real ones, so
// allow at the crate level until parity is reached.
#![allow(dead_code)]

mod auth;
mod grain;
mod http;
mod install;
mod manifest;
mod rpc;
mod share_links;
mod state;
mod supervisor;
mod users;

use anyhow::Result;
use darude_broker::{Broker, Db};
use std::net::SocketAddr;
use std::path::PathBuf;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let data_dir = std::env::var("DARUDE_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./data"));
    let workspace_root = std::env::var("DARUDE_WORKSPACE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap());
    let bind_host = std::env::var("DARUDE_BIND_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("DARUDE_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(7777);
    let public_scheme =
        std::env::var("DARUDE_PUBLIC_SCHEME").unwrap_or_else(|_| "http".into());
    let public_host =
        std::env::var("DARUDE_SHELL_HOST").unwrap_or_else(|_| format!("localhost:{port}"));
    let trust_proxy = std::env::var("DARUDE_TRUST_PROXY")
        .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    tracing::info!(data_dir = %data_dir.display(), "platformd: opening control db");
    let db = Db::open(&data_dir)?;
    let broker = Broker::new(db.clone())?;
    let server_salt = state::load_or_create_salt(&data_dir)?;

    let app_state = state::AppState::new(state::AppStateInner {
        db,
        broker,
        data_dir,
        workspace_root,
        server_salt,
        public_host,
        public_scheme,
        trust_proxy,
    });

    let addr: SocketAddr = format!("{bind_host}:{port}").parse()?;
    http::serve(app_state, addr).await
}
