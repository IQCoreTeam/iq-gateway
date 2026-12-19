#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use iq_gateway::bt_peer::{BtPeerBackend, BtPeerServer, EdgeUpstream};
use iq_gateway::{AppState, GatewayConfig, build_router};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let mut config = GatewayConfig::from_env();
    config.apply_cli_args(std::env::args().skip(1))?;

    if config.bt_peer_only {
        let bind_addr = config
            .bt_peer_bind
            .as_deref()
            .ok_or("IQ_BT_PEER_ONLY requires IQ_BT_PEER_BIND (e.g. 0.0.0.0:6889)")?;
        let upstream_url = config
            .bt_upstream_gateway
            .clone()
            .ok_or("IQ_BT_PEER_ONLY requires IQ_BT_UPSTREAM_GATEWAY (e.g. https://gateway.solanainternet.com)")?;
        let upstream = EdgeUpstream::new(upstream_url)?;
        let bt_server = BtPeerServer::bind(bind_addr, BtPeerBackend::Edge(upstream)).await?;
        let actual_addr = bt_server.local_addr()?;
        tracing::info!("iq-gateway BitTorrent edge peer listening on tcp://{actual_addr}");
        bt_server.serve(shutdown_signal()).await;
        return Ok(());
    }

    let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;
    let bt_peer_bind = config.bt_peer_bind.clone();
    let bt_upstream_gateway = config.bt_upstream_gateway.clone();
    let state = AppState::new(config).await?;
    let shutdown_state = Arc::clone(&state);

    let bt_shutdown = Arc::new(tokio::sync::Notify::new());
    let bt_task = if let Some(bind_addr) = bt_peer_bind {
        let upstream = match bt_upstream_gateway {
            Some(url) => Some(EdgeUpstream::new(url)?),
            None => None,
        };
        let bt_server = BtPeerServer::bind(
            &bind_addr,
            BtPeerBackend::Local {
                state: Arc::clone(&state),
                upstream,
            },
        )
        .await?;
        let actual_bt_addr = bt_server.local_addr()?;
        tracing::info!("iq-gateway BitTorrent TCP peer listening on tcp://{actual_bt_addr}");
        let notify = Arc::clone(&bt_shutdown);
        Some(tokio::spawn(async move {
            bt_server.serve(notify.notified()).await;
        }))
    } else {
        None
    };

    let app = build_router(state);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("iq-gateway (native Rust v2) listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    bt_shutdown.notify_waiters();
    if let Some(handle) = bt_task {
        let _ = handle.await;
    }
    if let Some(ref tpu) = shutdown_state.tpu {
        tpu.shutdown();
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
