#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use iq_sender::{SenderConfig, SenderState, build_sender_router, shutdown_signal};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let mut config = SenderConfig::from_env();
    config.apply_cli_args(std::env::args().skip(1))?;

    let addr: SocketAddr = config.bind_addr.parse()?;
    let state = SenderState::new(&config).await?;
    let shutdown_state = Arc::clone(&state);
    let app = build_sender_router(state);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("iq-sender (native Rust TPU sender) listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    if let Some(ref tpu) = shutdown_state.tpu {
        tpu.shutdown();
    }
    Ok(())
}
