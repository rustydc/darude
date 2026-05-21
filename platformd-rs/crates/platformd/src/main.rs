// platformd entrypoint. Skeleton — currently only enough to prove the
// workspace builds, links the wire crate, and can stand up a tokio
// runtime. Real wiring (HTTP, RPC, supervisor) lands slice by slice.

use anyhow::Result;
use darude_broker::{Broker, Db};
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
    tracing::info!(data_dir = %data_dir.display(), "platformd: opening control db");
    let db = Db::open(&data_dir)?;
    let _broker = Broker::new(db)?;

    // Touch a generated capnp type so we get a link failure if the wire
    // crate didn't build.
    use capnp::traits::HasTypeId;
    let type_id = <darude_wire::bootstrap_capnp::bootstrap_api::Client as HasTypeId>::TYPE_ID;
    tracing::info!("wire: BootstrapApi typeId = 0x{type_id:016x}");
    tracing::info!("platformd: scaffold-only build, no listeners yet");
    Ok(())
}
