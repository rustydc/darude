// platformd entrypoint. Skeleton — currently only enough to prove the
// workspace builds, links the wire crate, and can stand up a tokio
// runtime. Real wiring (HTTP, RPC, supervisor) lands slice by slice.

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tracing::info!("platformd-rs: scaffold-only build, no listeners yet");
    // Touch a generated capnp type so we get a real link failure if the
    // wire crate didn't build, instead of silently passing.
    use capnp::traits::HasTypeId;
    let type_id = <darude_wire::bootstrap_capnp::bootstrap_api::Client as HasTypeId>::TYPE_ID;
    tracing::info!("wire: BootstrapApi typeId = 0x{type_id:016x}");
    Ok(())
}
