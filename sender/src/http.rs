use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use serde_json::{Value, json};
use tower_http::cors::CorsLayer;

use crate::config::SenderConfig;
use crate::sink::{HandoffRetryTiming, RemoteHandoffSink, StageSink};
use crate::tpu::{TpuMetrics, TpuRelay};

pub async fn shutdown_signal() {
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

pub async fn read_bounded_body(
    headers: &HeaderMap,
    body: Body,
    max_bytes: usize,
) -> Result<Bytes, String> {
    if let Some(cl) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        && cl > max_bytes
    {
        return Err(format!(
            "request body size {cl} exceeds max {max_bytes} bytes"
        ));
    }
    axum::body::to_bytes(body, max_bytes)
        .await
        .map_err(|_| format!("request body exceeds max {max_bytes} bytes"))
}

pub fn handle_tpu_health(relay: Option<&TpuRelay>) -> Response {
    let Some(relay) = relay else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "ok": false,
                "enabled": false,
                "mode": "disabled",
                "error": "in-process TPU QUIC relay is not configured",
            })),
        )
            .into_response();
    };
    (StatusCode::OK, Json(relay.health())).into_response()
}

fn tpu_payload_too_large(message: String) -> Response {
    let mut res = (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(json!({
            "ok": false,
            "error": message,
            "reason": "PayloadTooLarge",
        })),
    )
        .into_response();
    res.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    res
}

pub async fn handle_tpu_blast(
    relay: Option<&TpuRelay>,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let Some(relay) = relay else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "ok": false,
                "error": "in-process TPU QUIC relay is not configured",
                "reason": "TpuDisabled",
            })),
        )
            .into_response();
    };

    let raw_body = match read_bounded_body(headers, body, relay.max_body_bytes()).await {
        Ok(b) => b,
        Err(msg) => return tpu_payload_too_large(msg),
    };

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let (status, payload) = relay.blast(content_type, &raw_body).await;
    (status, Json(payload)).into_response()
}

fn tpu_rpc_payload_too_large(message: String) -> Response {
    let mut res = (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": {
                "code": -32600,
                "message": message,
            },
        })),
    )
        .into_response();
    res.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    res
}

pub async fn handle_tpu_rpc(relay: Option<&TpuRelay>, headers: &HeaderMap, body: Body) -> Response {
    let Some(relay) = relay else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": -32005,
                    "message": "in-process TPU QUIC relay is disabled",
                },
            })),
        )
            .into_response();
    };

    let raw_body = match read_bounded_body(headers, body, relay.max_body_bytes()).await {
        Ok(b) => b,
        Err(msg) => return tpu_rpc_payload_too_large(msg),
    };

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let (status, payload) = relay.rpc(content_type, &raw_body).await;
    (status, Json(payload)).into_response()
}

pub struct SenderState {
    pub started_at: Instant,
    pub version: String,
    pub handoff_configured: bool,
    pub tpu: Option<Arc<TpuRelay>>,
}

impl SenderState {
    pub async fn new(cfg: &SenderConfig) -> Result<Arc<Self>, String> {
        Self::new_with_handoff_timing(cfg, HandoffRetryTiming::default()).await
    }

    pub async fn new_with_handoff_timing(
        cfg: &SenderConfig,
        handoff_timing: HandoffRetryTiming,
    ) -> Result<Arc<Self>, String> {
        let metrics = Arc::new(TpuMetrics::default());
        let handoff_configured = cfg.handoff_url.is_some();

        let sink: Option<Arc<dyn StageSink>> = match cfg.handoff_url {
            Some(ref url) => Some(RemoteHandoffSink::with_timing(
                url.clone(),
                cfg.handoff_token.clone(),
                handoff_timing,
            )? as Arc<dyn StageSink>),
            None => None,
        };

        let tpu = TpuRelay::start(&cfg.tpu, sink, metrics).await?;
        Ok(Arc::new(Self {
            started_at: Instant::now(),
            version: cfg.version.clone(),
            handoff_configured,
            tpu,
        }))
    }
}

pub fn build_sender_router(state: Arc<SenderState>) -> Router {
    Router::new()
        .route("/", post(sender_rpc_handler))
        .route("/tpu/rpc", post(sender_rpc_handler))
        .route("/tpu/blast", post(sender_blast_handler))
        .route("/tpu/health", get(sender_tpu_health_handler))
        .route("/health", get(sender_health_handler))
        .with_state(state)
        .layer(CorsLayer::permissive())
}

async fn sender_rpc_handler(
    State(state): State<Arc<SenderState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    handle_tpu_rpc(state.tpu.as_deref(), &headers, body).await
}

async fn sender_blast_handler(
    State(state): State<Arc<SenderState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    handle_tpu_blast(state.tpu.as_deref(), &headers, body).await
}

async fn sender_tpu_health_handler(State(state): State<Arc<SenderState>>) -> Response {
    handle_tpu_health(state.tpu.as_deref())
}

async fn sender_health_handler(State(state): State<Arc<SenderState>>) -> Response {
    let tpu = state.tpu.as_deref().map_or_else(
        || json!({ "enabled": false, "mode": "disabled", "awake": false, "idle_sleep_secs": 0 }),
        TpuRelay::health,
    );
    let awake = tpu.get("awake").and_then(Value::as_bool).unwrap_or(false);
    let idle_sleep_secs = tpu
        .get("idle_sleep_secs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Json(json!({
        "status": "ok",
        "service": "iq-sender",
        "runtime": "rust",
        "version": state.version,
        "uptime": state.started_at.elapsed().as_secs(),
        "awake": awake,
        "idle_sleep_secs": idle_sleep_secs,
        "handoff_configured": state.handoff_configured,
        "tpu": tpu,
    }))
    .into_response()
}
