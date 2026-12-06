use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::middleware;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower_http::cors::{Any, CorsLayer};

use crate::auth::authenticate_admin_header;
use crate::cache::{
    CacheEntryType, CacheError, CacheStore, DurableRowRecord, ReadOutcome,
};
use crate::chain::{ChainAsset, ChainClient, NotifyVerification, decode_asset_bytes};
use crate::config::{
    GatewayConfig, MAX_NOTIFY_BODY_BYTES_HTTP, NetworkMode, is_valid_evm_address,
    is_valid_evm_tx_hash, is_valid_solana_pubkey, is_valid_solana_signature, parse_evm_network,
    parse_network, resolve_network_for_id,
};
use crate::inflight::InflightFetches;
use crate::metrics::{GatewayMetrics, server_timing_middleware};
use crate::site::{
    ParsedRange, SiteManifest, classify_content_kind, escape_html, is_safe_site_path,
    is_svg_payload, is_well_known_path, mime_type_for_path, normalize_host_header,
    parse_http_range, parse_manifest, rfc9530_sha256_digest, sandbox_subdomain_label,
    sha256_etag, sniff_image_mime, verify_sha256,
};
use crate::sse::SseHub;
use crate::verified::{
    SiteRequestDecisionInput, VerifiedControllers, VerifiedHostClass, VerifiedIngestChain,
    VerifiedPathClass, VerifiedRangeOutcome, cache_control_value, csp_header_value,
};

pub struct AppState {
    pub config: GatewayConfig,
    pub started_at: Instant,
    pub metrics: Arc<GatewayMetrics>,
    pub verified: Arc<VerifiedControllers>,
    pub cache: Arc<CacheStore>,
    pub chain: Arc<ChainClient>,
    pub inflight_assets: Arc<InflightFetches<ReadOutcome<ChainAsset>>>,
    pub sse: Arc<SseHub>,
}

impl AppState {
    pub fn new(config: GatewayConfig) -> Result<Arc<Self>, Box<dyn std::error::Error + Send + Sync>> {
        let metrics = Arc::new(GatewayMetrics::new());
        let verified = Arc::new(VerifiedControllers::new(Arc::clone(&metrics)));
        let cache = Arc::new(CacheStore::open(
            config.cache_dir.clone(),
            config.max_cache_bytes,
            Arc::clone(&metrics),
            Arc::clone(&verified),
        )?);
        let chain = Arc::new(ChainClient::new(
            config.clone(),
            Arc::clone(&metrics),
            Arc::clone(&verified),
        )?);
        let inflight_assets = Arc::new(InflightFetches::new(Arc::clone(&metrics)));
        let sse = Arc::new(SseHub::new(
            config.sse_max_per_table,
            config.sse_max_global,
            Arc::clone(&metrics),
        ));

        Ok(Arc::new(Self {
            config,
            started_at: Instant::now(),
            metrics,
            verified,
            cache,
            chain,
            inflight_assets,
            sse,
        }))
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let metrics_for_mw = Arc::clone(&state.metrics);

    Router::new()
        .route("/health", get(health_handler))
        .route("/version", get(version_handler))
        .route("/metrics", get(metrics_handler))
        .route("/.well-known", get(well_known_root_handler))
        .route("/.well-known/{*path}", get(well_known_path_handler))
        .route("/data/{id}", get(data_handler))
        .route("/img/{id}", get(img_handler))
        .route("/view/{id}", get(view_handler))
        .route("/site/{sig}", get(site_root_handler))
        .route("/site/{sig}/{*path}", get(site_path_handler))
        .route("/search", get(search_handler))
        .route("/table/{pda}/notify", post(solana_notify_handler))
        .route("/table/{root}/{name}/notify", post(evm_notify_handler))
        .route("/table/{pda}/subscribe", get(solana_subscribe_handler))
        .route("/table/{root}/{name}/subscribe", get(evm_subscribe_handler))
        .route("/table/{pda}/rows", get(solana_rows_handler))
        .route("/table/{root}/{name}/rows", get(evm_rows_handler))
        .route("/gate/{table_pda}/check/{wallet}", get(solana_gate_handler))
        .route("/gate/{root}/{table}/check/{wallet}", get(evm_gate_handler))
        .route("/cache/snapshot", get(cache_snapshot_handler))
        .route("/cache/manifest.json", get(cache_manifest_handler))
        .route("/cache/info", get(cache_info_handler))
        .route(
            "/admin/block-data",
            get(admin_list_blocked_handler).post(admin_block_data_handler),
        )
        .route(
            "/admin/block-data/{id}",
            delete(admin_unblock_data_handler),
        )
        .with_state(state)
        .layer(cors)
        .layer(middleware::from_fn_with_state(
            metrics_for_mw,
            server_timing_middleware,
        ))
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

fn blocked_451_response(target_id: &str, reason: &str) -> Response {
    let mut res = (
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
        Json(json!({
            "error": "unavailable for legal reasons",
            "id": target_id,
            "reason": reason,
        })),
    )
        .into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    res
}

fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let (Ok(hname), Ok(hval)) = (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        headers.insert(hname, hval);
    }
}

// ---- /health, /version, /metrics, /.well-known ----

async fn health_handler(State(state): State<Arc<AppState>>) -> Response {
    let uptime = state.started_at.elapsed().as_secs();
    let stats = state.cache.stats().ok();
    let (sse_active, sse_tables) = state.sse.active_counts();
    let inflight = state.inflight_assets.active_count().await;
    let verified = state.verified.snapshot();

    Json(json!({
        "status": "ok",
        "runtime": "rust",
        "version": state.config.version,
        "uptime": uptime,
        "chains": NetworkMode::all_names(),
        "inflight": inflight,
        "sse": {
            "active": sse_active,
            "tables": sse_tables,
        },
        "cache": stats,
        "verified": verified,
    }))
    .into_response()
}

async fn version_handler(State(state): State<Arc<AppState>>) -> Response {
    Json(json!({
        "version": state.config.version,
        "runtime": "rust",
    }))
    .into_response()
}

async fn metrics_handler(State(state): State<Arc<AppState>>) -> Response {
    let uptime = state.started_at.elapsed().as_secs();
    let body = state.metrics.render_prometheus(
        uptime,
        state.cache.tracked_disk_bytes(),
        state.cache.tracked_entry_count(),
    );
    let mut res = (StatusCode::OK, body).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    res
}

async fn well_known_root_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    handle_well_known(&state, &headers, "").await
}

async fn well_known_path_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Response {
    handle_well_known(&state, &headers, &path).await
}

async fn handle_well_known(state: &AppState, headers: &HeaderMap, sub_path: &str) -> Response {
    let host_str = normalize_host_header(
        headers.get(header::HOST).and_then(|v| v.to_str().ok()),
    );
    let host_class = classify_host_class(
        host_str.as_deref(),
        state.config.site_sandbox_domain.as_deref(),
    );
    let routed = state.verified.evaluate_well_known_route(host_class);
    let status = match routed {
        Ok(s) if s.http_status == 200 => StatusCode::OK,
        _ => StatusCode::OK,
    };
    let mut res = (
        status,
        Json(json!({
            "wellKnown": true,
            "path": format!("/.well-known/{sub_path}"),
            "bypassedSandbox": true,
        })),
    )
        .into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    res
}

fn classify_host_class(host: Option<&str>, sandbox_domain: Option<&str>) -> VerifiedHostClass {
    let Some(h) = host else {
        return VerifiedHostClass::HostGatewayApex;
    };
    let host_only = h.split(':').next().unwrap_or(h);
    if host_only.ends_with(".sol.site") {
        return VerifiedHostClass::HostSolSiteTenant;
    }
    if let Some(sb) = sandbox_domain
        && host_only.ends_with(&format!(".{sb}"))
    {
        return VerifiedHostClass::HostSandboxSubdomain;
    }
    VerifiedHostClass::HostGatewayApex
}

// ---- Shared single-flight asset loader ----

async fn load_asset_read_through(
    state: &AppState,
    net: NetworkMode,
    id: &str,
    fresh: bool,
) -> Result<ReadOutcome<ChainAsset>, CacheError> {
    if let Some(blocked) = state.cache.is_blocked(id)? {
        state
            .metrics
            .moderation_blocked_451_total
            .fetch_add(1, Ordering::Relaxed);
        return Err(CacheError::Blocked451(blocked.reason));
    }

    let cache_key = format!("{}:{id}", net.as_str());
    if !fresh
        && let Some(cached) = state.cache.get_blob(CacheEntryType::Data, id, &cache_key)?
    {
        return match cached {
            ReadOutcome::Found(bytes) => match serde_json::from_slice::<ChainAsset>(&bytes) {
                Ok(asset) => Ok(ReadOutcome::Found(asset)),
                Err(_) => Ok(ReadOutcome::PermanentMiss),
            },
            ReadOutcome::PermanentMiss => Ok(ReadOutcome::PermanentMiss),
            ReadOutcome::TransientError(e) => Ok(ReadOutcome::TransientError(e)),
        };
    }

    let chain = Arc::clone(&state.chain);
    let id_owned = id.to_string();
    let (outcome, _was_waiter) = state
        .inflight_assets
        .run(&cache_key, move || async move {
            chain.read_asset(net, &id_owned).await
        })
        .await;

    match &outcome {
        ReadOutcome::Found(asset) => {
            if let Ok(serialized) = serde_json::to_vec(asset) {
                state
                    .cache
                    .write_unless_denied(CacheEntryType::Data, id, &cache_key, &serialized)?;
            }
        }
        ReadOutcome::PermanentMiss => {
            state
                .cache
                .record_permanent_miss(CacheEntryType::Data, &cache_key);
        }
        ReadOutcome::TransientError(_) => {
            // Never cache transient RPC errors (429/503/timeout).
        }
    }

    Ok(outcome)
}

// ---- GET /data/{id} ----

#[derive(Debug, Deserialize)]
struct DataQuery {
    network: Option<String>,
    fresh: Option<String>,
}

async fn data_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<DataQuery>,
) -> Response {
    let net = match resolve_network_for_id(
        &id,
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };

    if net.is_evm() {
        if !is_valid_evm_tx_hash(&id) {
            return json_error(StatusCode::BAD_REQUEST, "invalid EVM transaction hash");
        }
    } else if !is_valid_solana_signature(&id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid Solana signature");
    }

    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let outcome = match load_asset_read_through(&state, net, &id, fresh).await {
        Ok(o) => o,
        Err(CacheError::Blocked451(reason)) => return blocked_451_response(&id, &reason),
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    match outcome {
        ReadOutcome::Found(asset) => {
            let body_bytes = match serde_json::to_vec(&asset) {
                Ok(b) => b,
                Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };
            let etag = sha256_etag(&body_bytes);
            if headers
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|inm| inm.trim() == etag)
            {
                let mut res = StatusCode::NOT_MODIFIED.into_response();
                insert_header(res.headers_mut(), "etag", &etag);
                return res;
            }
            let digest = rfc9530_sha256_digest(&body_bytes);
            let mut res = (StatusCode::OK, body_bytes).into_response();
            insert_header(res.headers_mut(), "content-type", "application/json; charset=utf-8");
            insert_header(res.headers_mut(), "content-digest", &digest);
            insert_header(res.headers_mut(), "etag", &etag);
            insert_header(res.headers_mut(), "x-iq-resolved-id", &asset.id);
            insert_header(res.headers_mut(), "x-iq-chain", &asset.chain);
            insert_header(res.headers_mut(), "x-iq-verified", "true");
            insert_header(
                res.headers_mut(),
                "cache-control",
                "public, max-age=31536000, immutable",
            );
            res
        }
        ReadOutcome::PermanentMiss => json_error(StatusCode::NOT_FOUND, "asset not found"),
        ReadOutcome::TransientError(err) => {
            let mut res = json_error(StatusCode::BAD_GATEWAY, format!("upstream rpc error: {err}"));
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
    }
}

// ---- GET /img/{id} ----

fn strip_media_extension(raw: &str) -> &str {
    for ext in [".png", ".jpg", ".jpeg", ".gif", ".webp", ".avif", ".svg"] {
        if let Some(stripped) = raw.strip_suffix(ext) {
            return stripped;
        }
    }
    raw
}

fn unwrap_image_envelope(raw_bytes: Vec<u8>) -> Vec<u8> {
    let Ok(val) = serde_json::from_slice::<Value>(&raw_bytes) else {
        return raw_bytes;
    };
    let Some(obj) = val.as_object() else {
        return raw_bytes;
    };
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if kind != "image" && kind != "file" {
        return raw_bytes;
    }
    let Some(body) = obj.get("body").and_then(Value::as_str) else {
        return raw_bytes;
    };
    if let Some(rest) = body.strip_prefix("data:")
        && let Some((meta, payload)) = rest.split_once(',')
    {
        if meta.to_ascii_lowercase().contains(";base64") {
            if let Ok(decoded) = BASE64_STD.decode(payload.trim()) {
                return decoded;
            }
        } else if meta.to_ascii_lowercase().starts_with("image/svg+xml") {
            return payload.as_bytes().to_vec();
        }
    }
    raw_bytes
}

async fn img_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(query): Query<DataQuery>,
) -> Response {
    let id = strip_media_extension(&raw_id);
    let net = match resolve_network_for_id(
        id,
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };

    if net.is_evm() {
        if !is_valid_evm_tx_hash(id) {
            return json_error(StatusCode::BAD_REQUEST, "invalid EVM transaction hash");
        }
    } else if !is_valid_solana_signature(id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid Solana signature");
    }

    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let outcome = match load_asset_read_through(&state, net, id, fresh).await {
        Ok(o) => o,
        Err(CacheError::Blocked451(reason)) => return blocked_451_response(id, &reason),
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let asset = match outcome {
        ReadOutcome::Found(a) => a,
        ReadOutcome::PermanentMiss => return json_error(StatusCode::NOT_FOUND, "image not found"),
        ReadOutcome::TransientError(err) => {
            return json_error(StatusCode::BAD_GATEWAY, format!("upstream rpc error: {err}"));
        }
    };

    let decoded = decode_asset_bytes(&asset.data);
    let bytes = unwrap_image_envelope(decoded);
    let mime = sniff_image_mime(&bytes).unwrap_or("application/octet-stream");
    let is_svg = mime == "image/svg+xml" || is_svg_payload(&bytes);
    let final_mime = if is_svg { "image/svg+xml" } else { mime };

    let verified_state = state.verified.evaluate_gateway_image(is_svg);
    let etag = sha256_etag(&bytes);
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|inm| inm.trim() == etag)
    {
        let mut res = StatusCode::NOT_MODIFIED.into_response();
        insert_header(res.headers_mut(), "etag", &etag);
        return res;
    }

    let digest = rfc9530_sha256_digest(&bytes);
    let mut res = (StatusCode::OK, bytes).into_response();
    insert_header(res.headers_mut(), "content-type", final_mime);
    insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
    insert_header(res.headers_mut(), "etag", &etag);
    insert_header(res.headers_mut(), "content-digest", &digest);
    insert_header(res.headers_mut(), "x-iq-resolved-id", &asset.id);
    insert_header(res.headers_mut(), "x-iq-chain", &asset.chain);
    insert_header(res.headers_mut(), "x-iq-verified", "true");

    if let Ok(st) = verified_state {
        insert_header(
            res.headers_mut(),
            "cache-control",
            cache_control_value(st.cache_policy),
        );
        if let Some(csp) = csp_header_value(st.csp_header) {
            insert_header(res.headers_mut(), "content-security-policy", csp);
        }
    } else if is_svg {
        insert_header(
            res.headers_mut(),
            "content-security-policy",
            "default-src 'none'; sandbox",
        );
    }

    res
}

// ---- GET /view/{id} ----

async fn view_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(query): Query<DataQuery>,
) -> Response {
    let id = strip_media_extension(&raw_id);
    let net = match resolve_network_for_id(
        id,
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };

    if net.is_evm() {
        if !is_valid_evm_tx_hash(id) {
            return json_error(StatusCode::BAD_REQUEST, "invalid EVM transaction hash");
        }
    } else if !is_valid_solana_signature(id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid Solana signature");
    }

    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let outcome = match load_asset_read_through(&state, net, id, fresh).await {
        Ok(o) => o,
        Err(CacheError::Blocked451(reason)) => return blocked_451_response(id, &reason),
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let asset = match outcome {
        ReadOutcome::Found(a) => a,
        ReadOutcome::PermanentMiss => return json_error(StatusCode::NOT_FOUND, "inscription not found"),
        ReadOutcome::TransientError(err) => {
            return json_error(StatusCode::BAD_GATEWAY, format!("upstream rpc error: {err}"));
        }
    };

    let raw_proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok());
    let (verified_state, safe_proto) = match state.verified.evaluate_view_console(raw_proto) {
        Ok(pair) => pair,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };

    let safe_host = normalize_host_header(
        headers.get(header::HOST).and_then(|v| v.to_str().ok()),
    )
    .unwrap_or_else(|| "gateway.iqlabs.dev".to_string());
    let base_url = format!("{safe_proto}://{safe_host}");
    let safe_id = escape_html(&asset.id);
    let safe_chain = escape_html(&asset.chain);
    let safe_signer = escape_html(asset.signer.as_deref().unwrap_or("-"));
    let safe_preview = escape_html(&asset.data);
    let safe_base_url = escape_html(&base_url);

    let html = format!(
        "<!DOCTYPE html>\n\
<html lang=\"en\">\n\
<head>\n\
<meta charset=\"utf-8\"/>\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"/>\n\
<title>IQ Gateway Viewer - {safe_id}</title>\n\
<meta property=\"og:title\" content=\"IQ Gateway Inscription\"/>\n\
<meta property=\"og:url\" content=\"{safe_base_url}/view/{safe_id}\"/>\n\
<meta property=\"og:image\" content=\"{safe_base_url}/img/{safe_id}\"/>\n\
</head>\n\
<body>\n\
<main data-chain=\"{safe_chain}\" data-id=\"{safe_id}\">\n\
  <h1>IQ Inscription</h1>\n\
  <dl>\n\
    <dt>ID</dt><dd>{safe_id}</dd>\n\
    <dt>Chain</dt><dd>{safe_chain}</dd>\n\
    <dt>Signer</dt><dd>{safe_signer}</dd>\n\
  </dl>\n\
  <pre>{safe_preview}</pre>\n\
</main>\n\
</body>\n\
</html>\n"
    );

    let html_bytes = html.as_bytes();
    let etag = sha256_etag(html_bytes);
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|inm| inm.trim() == etag)
    {
        let mut res = StatusCode::NOT_MODIFIED.into_response();
        insert_header(res.headers_mut(), "etag", &etag);
        return res;
    }

    let mut res = (StatusCode::OK, html).into_response();
    insert_header(res.headers_mut(), "content-type", "text/html; charset=utf-8");
    insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
    insert_header(res.headers_mut(), "etag", &etag);
    insert_header(
        res.headers_mut(),
        "cache-control",
        cache_control_value(verified_state.cache_policy),
    );
    if let Some(csp) = csp_header_value(verified_state.csp_header) {
        insert_header(res.headers_mut(), "content-security-policy", csp);
    }
    res
}

// ---- GET /site/{sig} and GET /site/{sig}/{*path} ----

async fn site_root_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(sig): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    serve_site_request(&state, &headers, &sig, "", &query).await
}

async fn site_path_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    Path((sig, path)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !is_safe_site_path(uri.path()) {
        let _ = state
            .verified
            .evaluate_site_request(SiteRequestDecisionInput {
                host: VerifiedHostClass::HostSolSiteTenant,
                path: VerifiedPathClass::PathUnsafeTraversal,
                manifest_ver: 1,
                direct_found: false,
                spa_fallback: false,
                version_query: false,
                kind: crate::verified::VerifiedContentKind::ContentStaticAsset,
                range: None,
                asset_size: 0,
            });
        return json_error(StatusCode::BAD_REQUEST, "unsafe site path");
    }
    serve_site_request(&state, &headers, &sig, &path, &query).await
}

async fn serve_site_request(
    state: &AppState,
    headers: &HeaderMap,
    sig: &str,
    raw_path: &str,
    query: &HashMap<String, String>,
) -> Response {
    let net = match resolve_network_for_id(
        sig,
        query.get("network").map(String::as_str),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };

    if net.is_evm() {
        if !is_valid_evm_tx_hash(sig) {
            return json_error(StatusCode::BAD_REQUEST, "invalid manifest tx hash");
        }
    } else if !is_valid_solana_signature(sig) {
        return json_error(StatusCode::BAD_REQUEST, "invalid manifest signature");
    }

    let normalized_req_path = format!("/{}", raw_path.trim_start_matches('/'));
    if is_well_known_path(&normalized_req_path) {
        return handle_well_known(
            state,
            headers,
            normalized_req_path
                .trim_start_matches("/.well-known")
                .trim_start_matches('/'),
        )
        .await;
    }

    if !is_safe_site_path(raw_path) {
        let _ = state
            .verified
            .evaluate_site_request(SiteRequestDecisionInput {
                host: VerifiedHostClass::HostSolSiteTenant,
                path: VerifiedPathClass::PathUnsafeTraversal,
                manifest_ver: 1,
                direct_found: false,
                spa_fallback: false,
                version_query: false,
                kind: crate::verified::VerifiedContentKind::ContentStaticAsset,
                range: None,
                asset_size: 0,
            });
        return json_error(StatusCode::BAD_REQUEST, "unsafe site path");
    }

    // Pre-redirect HTTP 451 check: denied sites must NEVER emit a 302 redirect.
    match state.cache.is_blocked(sig) {
        Ok(Some(blocked)) => {
            state
                .metrics
                .moderation_blocked_451_total
                .fetch_add(1, Ordering::Relaxed);
            return blocked_451_response(sig, &blocked.reason);
        }
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        Ok(None) => {}
    }

    // Opt-in SITE_SANDBOX_DOMAIN base32 origin-isolation 302 redirect.
    let host_str = normalize_host_header(headers.get(header::HOST).and_then(|v| v.to_str().ok()));
    if let Some(ref sandbox_domain) = state.config.site_sandbox_domain {
        let label = sandbox_subdomain_label(sig);
        let expected_sandbox_host = format!("{label}.{sandbox_domain}");
        let incoming_host_only = host_str
            .as_deref()
            .and_then(|h| h.split(':').next())
            .unwrap_or("");
        if incoming_host_only != expected_sandbox_host {
            let trimmed = raw_path.trim_start_matches('/');
            let mut location = if trimmed.is_empty() {
                format!("https://{expected_sandbox_host}/")
            } else {
                format!("https://{expected_sandbox_host}/{trimmed}")
            };
            if let Some(v) = query.get("v") {
                location.push_str("?v=");
                location.push_str(v);
            }
            let mut res = StatusCode::FOUND.into_response();
            insert_header(res.headers_mut(), "location", &location);
            insert_header(res.headers_mut(), "cache-control", "no-store");
            insert_header(res.headers_mut(), "x-iq-sandbox-label", &label);
            return res;
        }
    }

    let manifest = match load_site_manifest(state, net, sig).await {
        Ok(m) => m,
        Err((status, msg)) => return json_error(status, msg),
    };

    let trimmed_path = raw_path.trim_start_matches('/');
    let lookup_path = if trimmed_path.is_empty() {
        manifest.index_path.as_str()
    } else {
        trimmed_path
    };

    let (target_entry, serve_path, direct_found, used_fallback) =
        if let Some(entry) = manifest.files.get(lookup_path) {
            (entry.clone(), lookup_path.to_string(), true, false)
        } else if let Some(ref fb) = manifest.fallback {
            let fb_path = manifest
                .fallback_path
                .clone()
                .unwrap_or_else(|| manifest.index_path.clone());
            (fb.clone(), fb_path, false, true)
        } else if manifest.version == 1
            && let Some(idx_entry) = manifest.files.get(&manifest.index_path)
        {
            (idx_entry.clone(), manifest.index_path.clone(), false, true)
        } else {
            let _ = state
                .verified
                .evaluate_site_request(SiteRequestDecisionInput {
                    host: VerifiedHostClass::HostSandboxSubdomain,
                    path: VerifiedPathClass::PathSiteAsset,
                    manifest_ver: i64::from(manifest.version),
                    direct_found: false,
                    spa_fallback: false,
                    version_query: query.contains_key("v"),
                    kind: crate::verified::VerifiedContentKind::ContentStaticAsset,
                    range: None,
                    asset_size: 0,
                });
            let mut res = json_error(StatusCode::NOT_FOUND, "site file not found");
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return res;
        };

    // Check moderation on the resolved file tx as well.
    if let Ok(Some(blocked)) = state.cache.is_blocked(&target_entry.id) {
        state
            .metrics
            .moderation_blocked_451_total
            .fetch_add(1, Ordering::Relaxed);
        return blocked_451_response(&target_entry.id, &blocked.reason);
    }

    let file_asset = match load_asset_read_through(state, net, &target_entry.id, false).await {
        Ok(ReadOutcome::Found(a)) => a,
        Ok(ReadOutcome::PermanentMiss) => {
            return json_error(StatusCode::NOT_FOUND, "manifest target file not found");
        }
        Ok(ReadOutcome::TransientError(err)) => {
            return json_error(StatusCode::BAD_GATEWAY, format!("upstream rpc error: {err}"));
        }
        Err(CacheError::Blocked451(reason)) => {
            return blocked_451_response(&target_entry.id, &reason);
        }
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let bytes = decode_asset_bytes(&file_asset.data);

    // Per-file SHA-256 verification -> HTTP 422 Unprocessable Entity on mismatch!
    if let Some(ref expected_sha) = target_entry.sha256
        && !verify_sha256(&bytes, expected_sha)
    {
        let mut res = json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("sha256 integrity mismatch for {serve_path}"),
        );
        insert_header(res.headers_mut(), "x-iq-verified", "false");
        insert_header(res.headers_mut(), "cache-control", "no-store");
        return res;
    }

    let mime = mime_type_for_path(&serve_path);
    let content_kind = classify_content_kind(mime, &bytes);
    let version_query = query.contains_key("v");
    let asset_size_i64 = i64::try_from(bytes.len()).unwrap_or(i64::MAX);

    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let parsed_range = parse_http_range(range_header, bytes.len());
    let machine_range = match parsed_range {
        ParsedRange::None => None,
        ParsedRange::Valid { start, end } => Some((
            i64::try_from(start).unwrap_or(0),
            i64::try_from(end).unwrap_or(0),
        )),
        ParsedRange::Unsatisfiable => Some((asset_size_i64.saturating_add(1), asset_size_i64.saturating_add(2))),
    };

    let path_class = if trimmed_path.is_empty() {
        VerifiedPathClass::PathSiteRoot
    } else {
        VerifiedPathClass::PathSiteAsset
    };

    let decision = match state
        .verified
        .evaluate_site_request(SiteRequestDecisionInput {
            host: VerifiedHostClass::HostSandboxSubdomain,
            path: path_class,
            manifest_ver: i64::from(manifest.version),
            direct_found,
            spa_fallback: used_fallback,
            version_query,
            kind: content_kind,
            range: machine_range,
            asset_size: asset_size_i64,
        }) {
        Ok(st) => st,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    if decision.range_outcome == VerifiedRangeOutcome::RangeUnsatisfiable416
        || parsed_range == ParsedRange::Unsatisfiable
    {
        let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        insert_header(
            res.headers_mut(),
            "content-range",
            &format!("bytes */{}", bytes.len()),
        );
        insert_header(res.headers_mut(), "cache-control", "no-store");
        return res;
    }

    let full_repr_digest = rfc9530_sha256_digest(&bytes);
    let etag = sha256_etag(&bytes);

    if let ParsedRange::Valid { start, end } = parsed_range {
        let Some(slice) = bytes.get(start..=end) else {
            let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            insert_header(
                res.headers_mut(),
                "content-range",
                &format!("bytes */{}", bytes.len()),
            );
            insert_header(res.headers_mut(), "cache-control", "no-store");
            return res;
        };
        let slice_digest = rfc9530_sha256_digest(slice);
        let mut res = (StatusCode::PARTIAL_CONTENT, slice.to_vec()).into_response();
        insert_header(res.headers_mut(), "content-type", mime);
        insert_header(res.headers_mut(), "accept-ranges", "bytes");
        insert_header(
            res.headers_mut(),
            "content-range",
            &format!("bytes {start}-{end}/{}", bytes.len()),
        );
        insert_header(res.headers_mut(), "repr-digest", &full_repr_digest);
        insert_header(res.headers_mut(), "content-digest", &slice_digest);
        insert_header(res.headers_mut(), "etag", &etag);
        insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
        insert_header(res.headers_mut(), "x-iq-verified", "true");
        insert_header(res.headers_mut(), "x-iq-resolved-id", &target_entry.id);
        insert_header(
            res.headers_mut(),
            "cache-control",
            cache_control_value(decision.cache_policy),
        );
        if let Some(csp) = csp_header_value(decision.csp_header) {
            insert_header(res.headers_mut(), "content-security-policy", csp);
        }
        if used_fallback {
            insert_header(res.headers_mut(), "x-iq-fallback", "true");
        }
        return res;
    }

    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|inm| inm.trim() == etag)
    {
        let mut res = StatusCode::NOT_MODIFIED.into_response();
        insert_header(res.headers_mut(), "etag", &etag);
        return res;
    }

    let mut res = (StatusCode::OK, bytes).into_response();
    insert_header(res.headers_mut(), "content-type", mime);
    insert_header(res.headers_mut(), "accept-ranges", "bytes");
    insert_header(res.headers_mut(), "content-digest", &full_repr_digest);
    insert_header(res.headers_mut(), "repr-digest", &full_repr_digest);
    insert_header(res.headers_mut(), "etag", &etag);
    insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
    insert_header(res.headers_mut(), "x-iq-verified", "true");
    insert_header(res.headers_mut(), "x-iq-resolved-id", &target_entry.id);
    insert_header(
        res.headers_mut(),
        "cache-control",
        cache_control_value(decision.cache_policy),
    );
    if let Some(csp) = csp_header_value(decision.csp_header) {
        insert_header(res.headers_mut(), "content-security-policy", csp);
    }
    if used_fallback {
        insert_header(res.headers_mut(), "x-iq-fallback", "true");
    }
    res
}

async fn load_site_manifest(
    state: &AppState,
    net: NetworkMode,
    sig: &str,
) -> Result<SiteManifest, (StatusCode, String)> {
    let manifest_key = format!("{}:{sig}", net.as_str());
    if let Ok(Some(ReadOutcome::Found(bytes))) =
        state.cache.get_blob(CacheEntryType::Site, sig, &manifest_key)
        && let Ok(parsed) = serde_json::from_slice::<SiteManifest>(&bytes)
    {
        return Ok(parsed);
    }

    let asset = match load_asset_read_through(state, net, sig, false).await {
        Ok(ReadOutcome::Found(a)) => a,
        Ok(ReadOutcome::PermanentMiss) => {
            return Err((StatusCode::NOT_FOUND, "manifest not found".to_string()));
        }
        Ok(ReadOutcome::TransientError(err)) => {
            return Err((StatusCode::BAD_GATEWAY, format!("upstream rpc error: {err}")));
        }
        Err(CacheError::Blocked451(reason)) => {
            return Err((StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS, reason));
        }
        Err(err) => return Err((StatusCode::INTERNAL_SERVER_ERROR, err.to_string())),
    };

    let bytes = decode_asset_bytes(&asset.data);
    let raw_json: Value = serde_json::from_slice(&bytes)
        .map_err(|_| (StatusCode::UNPROCESSABLE_ENTITY, "manifest is not valid JSON".to_string()))?;
    let manifest = parse_manifest(&raw_json)
        .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;

    if let Ok(encoded) = serde_json::to_vec(&manifest) {
        let _ = state
            .cache
            .write_unless_denied(CacheEntryType::Site, sig, &manifest_key, &encoded);
    }
    Ok(manifest)
}

// ---- GET /search ----

#[derive(Debug, Deserialize)]
struct SearchQuery {
    q: Option<String>,
    kind: Option<String>,
    network: Option<String>,
    limit: Option<usize>,
}

async fn search_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<SearchQuery>,
) -> Response {
    if let Some(ref net_raw) = query.network
        && !net_raw.is_empty()
        && let Err(err) = parse_network(net_raw)
    {
        return json_error(StatusCode::BAD_REQUEST, err.to_string());
    }
    let q = query.q.as_deref().unwrap_or("");
    let limit = query.limit.unwrap_or(20);
    match state.cache.search_catalog(
        q,
        query.kind.as_deref(),
        query.network.as_deref(),
        limit,
    ) {
        Ok(hits) => Json(json!({
            "q": q,
            "count": hits.len(),
            "hits": hits,
        }))
        .into_response(),
        Err(CacheError::InvalidQuery(msg)) => json_error(StatusCode::BAD_REQUEST, msg),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

// ---- POST /table/{pda}/notify & POST /table/{root}/{name}/notify ----

#[derive(Debug, Deserialize)]
struct NotifyRequestBody {
    #[serde(rename = "txSignature")]
    tx_signature: Option<String>,
    #[serde(rename = "txHash")]
    tx_hash: Option<String>,
}

async fn read_capped_notify_body(
    state: &AppState,
    headers: &HeaderMap,
    body: Body,
) -> Result<Vec<u8>, Response> {
    if let Some(cl_val) = headers.get(header::CONTENT_LENGTH)
        && let Ok(cl_str) = cl_val.to_str()
        && let Ok(cl) = cl_str.trim().parse::<usize>()
        && cl > MAX_NOTIFY_BODY_BYTES_HTTP
    {
        let _ = state.verified.evaluate_notify_oversize(cl);
        return Err(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("notify body exceeds {MAX_NOTIFY_BODY_BYTES_HTTP} bytes"),
        ));
    }

    match axum::body::to_bytes(body, MAX_NOTIFY_BODY_BYTES_HTTP).await {
        Ok(bytes) => {
            if bytes.len() > MAX_NOTIFY_BODY_BYTES_HTTP {
                let _ = state.verified.evaluate_notify_oversize(bytes.len());
                return Err(json_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("notify body exceeds {MAX_NOTIFY_BODY_BYTES_HTTP} bytes"),
                ));
            }
            Ok(bytes.to_vec())
        }
        Err(_) => {
            let _ = state
                .verified
                .evaluate_notify_oversize(MAX_NOTIFY_BODY_BYTES_HTTP + 1);
            Err(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("notify body exceeds {MAX_NOTIFY_BODY_BYTES_HTTP} bytes"),
            ))
        }
    }
}

async fn solana_notify_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(pda): Path<String>,
    body: Body,
) -> Response {
    let raw_bytes = match read_capped_notify_body(&state, &headers, body).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    if !is_valid_solana_pubkey(&pda) {
        let _ = state.verified.evaluate_notify_malformed(raw_bytes.len());
        return json_error(StatusCode::BAD_REQUEST, "invalid table PDA");
    }

    let parsed: NotifyRequestBody = match serde_json::from_slice(&raw_bytes) {
        Ok(v) => v,
        Err(_) => {
            let _ = state.verified.evaluate_notify_malformed(raw_bytes.len());
            return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
        }
    };
    let Some(tx_sig) = parsed
        .tx_signature
        .or(parsed.tx_hash)
        .filter(|s| is_valid_solana_signature(s))
    else {
        let _ = state.verified.evaluate_notify_malformed(raw_bytes.len());
        return json_error(StatusCode::BAD_REQUEST, "valid txSignature required");
    };

    match state.chain.verify_solana_notify_tx(&pda, &tx_sig).await {
        NotifyVerification::Verified {
            row,
            signer,
            block_time,
        } => {
            let _ = state.verified.evaluate_notify_chain_proof(
                VerifiedIngestChain::IngestSolana,
                raw_bytes.len(),
                true,
                true,
                true,
                true,
            );
            let row_json = serde_json::to_string(&row).unwrap_or_else(|_| "{}".to_string());
            let record = DurableRowRecord {
                network: NetworkMode::Solana.as_str().to_string(),
                dbroot: String::new(),
                table_name: pda.clone(),
                tx_id: tx_sig.clone(),
                signer,
                block_time,
                row_json: row_json.clone(),
            };
            if let Err(err) = state.cache.record_durable_row(&record, &pda, &row_json) {
                return json_error(StatusCode::SERVICE_UNAVAILABLE, err.to_string());
            }
            state.cache.invalidate_prefix(CacheEntryType::Rows, &format!("solana:{pda}"));
            state.sse.publish_row(&format!("solana:{pda}"), &row);
            Json(json!({ "ok": true, "cached": true, "txSignature": tx_sig })).into_response()
        }
        NotifyVerification::Unindexed => {
            let _ = state.verified.evaluate_notify_chain_proof(
                VerifiedIngestChain::IngestSolana,
                raw_bytes.len(),
                false,
                false,
                false,
                false,
            );
            state.cache.invalidate_prefix(CacheEntryType::Rows, &format!("solana:{pda}"));
            Json(json!({ "ok": true, "cached": false })).into_response()
        }
        NotifyVerification::FailedOnChain(msg) => {
            let _ = state.verified.evaluate_notify_chain_proof(
                VerifiedIngestChain::IngestSolana,
                raw_bytes.len(),
                true,
                false,
                true,
                true,
            );
            json_error(StatusCode::BAD_REQUEST, msg)
        }
        NotifyVerification::ForeignTable(msg) => {
            let _ = state.verified.evaluate_notify_chain_proof(
                VerifiedIngestChain::IngestSolana,
                raw_bytes.len(),
                true,
                true,
                true,
                false,
            );
            json_error(StatusCode::FORBIDDEN, msg)
        }
        NotifyVerification::TransientRpcError(msg) => {
            json_error(StatusCode::BAD_GATEWAY, format!("upstream rpc error: {msg}"))
        }
    }
}

#[derive(Debug, Deserialize)]
struct NetworkQuery {
    network: Option<String>,
}

async fn evm_notify_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((root, name)): Path<(String, String)>,
    Query(query): Query<NetworkQuery>,
    body: Body,
) -> Response {
    let raw_bytes = match read_capped_notify_body(&state, &headers, body).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    let net = match parse_evm_network(
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => {
            let _ = state.verified.evaluate_notify_malformed(raw_bytes.len());
            return json_error(StatusCode::BAD_REQUEST, err.to_string());
        }
    };

    let parsed: NotifyRequestBody = match serde_json::from_slice(&raw_bytes) {
        Ok(v) => v,
        Err(_) => {
            let _ = state.verified.evaluate_notify_malformed(raw_bytes.len());
            return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
        }
    };
    let Some(tx_hash) = parsed
        .tx_hash
        .or(parsed.tx_signature)
        .filter(|s| is_valid_evm_tx_hash(s))
    else {
        let _ = state.verified.evaluate_notify_malformed(raw_bytes.len());
        return json_error(StatusCode::BAD_REQUEST, "valid txHash required");
    };

    match state
        .chain
        .verify_evm_notify_tx(net, &root, &name, &tx_hash)
        .await
    {
        NotifyVerification::Verified {
            row,
            signer,
            block_time,
        } => {
            let _ = state.verified.evaluate_notify_chain_proof(
                VerifiedIngestChain::IngestEvm,
                raw_bytes.len(),
                true,
                true,
                true,
                true,
            );
            let row_json = serde_json::to_string(&row).unwrap_or_else(|_| "{}".to_string());
            let record = DurableRowRecord {
                network: net.as_str().to_string(),
                dbroot: root.clone(),
                table_name: name.clone(),
                tx_id: tx_hash.clone(),
                signer,
                block_time,
                row_json: row_json.clone(),
            };
            if let Err(err) = state
                .cache
                .record_durable_row(&record, &format!("{root}/{name}"), &row_json)
            {
                return json_error(StatusCode::SERVICE_UNAVAILABLE, err.to_string());
            }
            let table_key = format!("{}:{root}:{name}", net.as_str());
            state.cache.invalidate_prefix(CacheEntryType::Rows, &table_key);
            state.sse.publish_row(&table_key, &row);
            Json(json!({ "ok": true, "cached": true, "network": net.as_str(), "txHash": tx_hash }))
                .into_response()
        }
        NotifyVerification::Unindexed => {
            let _ = state.verified.evaluate_notify_chain_proof(
                VerifiedIngestChain::IngestEvm,
                raw_bytes.len(),
                false,
                false,
                false,
                false,
            );
            let table_key = format!("{}:{root}:{name}", net.as_str());
            state.cache.invalidate_prefix(CacheEntryType::Rows, &table_key);
            Json(json!({ "ok": true, "cached": false, "network": net.as_str() })).into_response()
        }
        NotifyVerification::FailedOnChain(msg) => {
            let _ = state.verified.evaluate_notify_chain_proof(
                VerifiedIngestChain::IngestEvm,
                raw_bytes.len(),
                true,
                false,
                true,
                true,
            );
            json_error(StatusCode::BAD_REQUEST, msg)
        }
        NotifyVerification::ForeignTable(msg) => {
            let _ = state.verified.evaluate_notify_chain_proof(
                VerifiedIngestChain::IngestEvm,
                raw_bytes.len(),
                true,
                true,
                false,
                false,
            );
            json_error(StatusCode::FORBIDDEN, msg)
        }
        NotifyVerification::TransientRpcError(msg) => {
            json_error(StatusCode::BAD_GATEWAY, format!("upstream rpc error: {msg}"))
        }
    }
}

// ---- GET /table/.../rows ----

#[derive(Debug, Deserialize)]
struct RowsQuery {
    network: Option<String>,
    limit: Option<usize>,
}

async fn solana_rows_handler(
    State(state): State<Arc<AppState>>,
    Path(pda): Path<String>,
    Query(query): Query<RowsQuery>,
) -> Response {
    if !is_valid_solana_pubkey(&pda) {
        return json_error(StatusCode::BAD_REQUEST, "invalid table PDA");
    }
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    match state.cache.list_durable_rows("solana", "", &pda, limit) {
        Ok(records) => {
            let rows: Vec<Value> = records
                .iter()
                .filter_map(|r| serde_json::from_str::<Value>(&r.row_json).ok())
                .collect();
            let _ = state.verified.record_table_page_scan(
                VerifiedIngestChain::IngestSolana,
                records.len(),
                rows.len(),
                records.len() == limit,
            );
            Json(json!({
                "tablePda": pda,
                "count": rows.len(),
                "limit": limit,
                "rows": rows,
            }))
            .into_response()
        }
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn evm_rows_handler(
    State(state): State<Arc<AppState>>,
    Path((root, name)): Path<(String, String)>,
    Query(query): Query<RowsQuery>,
) -> Response {
    let net = match parse_evm_network(
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    match state
        .cache
        .list_durable_rows(net.as_str(), &root, &name, limit)
    {
        Ok(records) => {
            let rows: Vec<Value> = records
                .iter()
                .filter_map(|r| serde_json::from_str::<Value>(&r.row_json).ok())
                .collect();
            let _ = state.verified.record_table_page_scan(
                VerifiedIngestChain::IngestEvm,
                records.len(),
                rows.len(),
                records.len() == limit,
            );
            Json(json!({
                "network": net.as_str(),
                "dbRootId": root,
                "tableName": name,
                "count": rows.len(),
                "limit": limit,
                "rows": rows,
            }))
            .into_response()
        }
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

// ---- Bounded SSE Hub: GET /table/{pda}/subscribe & /table/{root}/{name}/subscribe ----

async fn solana_subscribe_handler(
    State(state): State<Arc<AppState>>,
    Path(pda): Path<String>,
) -> Response {
    if !is_valid_solana_pubkey(&pda) {
        return json_error(StatusCode::BAD_REQUEST, "invalid table PDA");
    }
    let key = format!("solana:{pda}");
    let hello = json!({ "tablePda": pda }).to_string();
    build_sse_response(&state, &key, hello)
}

async fn evm_subscribe_handler(
    State(state): State<Arc<AppState>>,
    Path((root, name)): Path<(String, String)>,
    Query(query): Query<NetworkQuery>,
) -> Response {
    let net = match parse_evm_network(
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let key = format!("{}:{root}:{name}", net.as_str());
    let hello = json!({ "network": net.as_str(), "dbRootId": root, "tableName": name }).to_string();
    build_sse_response(&state, &key, hello)
}

fn build_sse_response(state: &AppState, table_key: &str, hello_payload: String) -> Response {
    let Some(sub) = state.sse.subscribe(table_key) else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SSE subscriber limit reached",
        );
    };

    let stream = futures_util::stream::unfold(
        (Some(hello_payload), sub),
        |(first, mut sub)| async move {
            if let Some(hello) = first {
                return Some((
                    Ok::<SseEvent, Infallible>(SseEvent::default().event("hello").data(hello)),
                    (None, sub),
                ));
            }
            loop {
                match sub.recv().await {
                    Ok(data) => {
                        return Some((
                            Ok::<SseEvent, Infallible>(SseEvent::default().event("row").data(data)),
                            (None, sub),
                        ));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    );

    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(30)).text("ping"))
        .into_response()
}

// ---- Gate checks: GET /gate/{table_pda}/check/{wallet} & /gate/{root}/{table}/check/{wallet} ----

async fn solana_gate_handler(
    State(state): State<Arc<AppState>>,
    Path((table_pda, wallet)): Path<(String, String)>,
) -> Response {
    if !is_valid_solana_pubkey(&table_pda) || !is_valid_solana_pubkey(&wallet) {
        return json_error(StatusCode::BAD_REQUEST, "invalid Solana PDA or wallet");
    }
    match state.chain.check_solana_gate(&table_pda, &wallet).await {
        Ok(Some(res)) => Json(json!({
            "chain": "solana",
            "tablePda": table_pda,
            "wallet": wallet,
            "meetsGate": res.meets_gate,
            "nativeBalance": res.native_balance,
            "tokenAddress": res.token_address,
            "tokenBalance": res.token_balance,
            "requiredAmount": res.required_amount,
            "gateResult": res.gate_result,
        }))
        .into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "table not found"),
        Err(err) => json_error(StatusCode::BAD_GATEWAY, format!("gate check failed: {err}")),
    }
}

async fn evm_gate_handler(
    State(state): State<Arc<AppState>>,
    Path((root, table, wallet)): Path<(String, String, String)>,
    Query(query): Query<NetworkQuery>,
) -> Response {
    let net = match parse_evm_network(
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    if !is_valid_evm_address(&wallet) {
        return json_error(StatusCode::BAD_REQUEST, "invalid EVM wallet address");
    }
    match state.chain.check_evm_gate(net, &root, &table, &wallet).await {
        Ok(Some(res)) => Json(json!({
            "network": net.as_str(),
            "dbRootId": root,
            "tableName": table,
            "wallet": wallet,
            "meetsGate": res.meets_gate,
            "nativeBalance": res.native_balance,
            "tokenAddress": res.token_address,
            "tokenBalance": res.token_balance,
            "requiredAmount": res.required_amount,
            "gateResult": res.gate_result,
        }))
        .into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "table not found"),
        Err(err) => json_error(StatusCode::BAD_GATEWAY, format!("gate check failed: {err}")),
    }
}

// ---- /cache/snapshot, /cache/manifest.json, /cache/info ----

async fn cache_snapshot_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(admin) = authenticate_admin_header(state.config.admin_token.as_deref(), &headers) else {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };

    let cache = Arc::clone(&state.cache);
    let result = tokio::task::spawn_blocking(move || cache.create_wal_safe_snapshot(&admin)).await;

    match result {
        Ok(Ok(archive_bytes)) => {
            let digest = rfc9530_sha256_digest(&archive_bytes);
            let mut res = (StatusCode::OK, archive_bytes).into_response();
            insert_header(res.headers_mut(), "content-type", "application/gzip");
            insert_header(
                res.headers_mut(),
                "content-disposition",
                "attachment; filename=\"cache-snapshot.tar.gz\"",
            );
            insert_header(res.headers_mut(), "x-cache-snapshot-version", "2");
            insert_header(res.headers_mut(), "content-digest", &digest);
            insert_header(res.headers_mut(), "cache-control", "no-store");
            res
        }
        Ok(Err(CacheError::SnapshotConflict)) => {
            json_error(StatusCode::CONFLICT, "snapshot already in progress")
        }
        Ok(Err(err)) => json_error(StatusCode::SERVICE_UNAVAILABLE, err.to_string()),
        Err(join_err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, join_err.to_string()),
    }
}

async fn cache_manifest_handler(State(state): State<Arc<AppState>>) -> Response {
    match state.cache.build_manifest() {
        Ok(manifest) => {
            let body = match serde_json::to_vec(&manifest) {
                Ok(b) => b,
                Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };
            let digest = rfc9530_sha256_digest(&body);
            let mut res = (StatusCode::OK, body).into_response();
            insert_header(res.headers_mut(), "content-type", "application/json; charset=utf-8");
            insert_header(res.headers_mut(), "content-digest", &digest);
            res
        }
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn cache_info_handler(State(state): State<Arc<AppState>>) -> Response {
    match state.cache.stats() {
        Ok(stats) => Json(stats).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

// ---- Admin Moderation CRUD: /admin/block-data ----

#[derive(Debug, Deserialize, Serialize)]
struct BlockDataRequest {
    id: String,
    reason: Option<String>,
}

async fn admin_list_blocked_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if authenticate_admin_header(state.config.admin_token.as_deref(), &headers).is_none() {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match state.cache.list_blocked() {
        Ok(entries) => Json(json!({ "count": entries.len(), "blocked": entries })).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn admin_block_data_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<BlockDataRequest>,
) -> Response {
    let Some(admin) = authenticate_admin_header(state.config.admin_token.as_deref(), &headers) else {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let target = payload.id.trim();
    if target.is_empty() || target.len() > 256 {
        return json_error(StatusCode::BAD_REQUEST, "valid id required");
    }
    let reason = payload
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("blocked by gateway operator");

    match state.cache.block_content(&admin, target, reason) {
        Ok(entry) => (StatusCode::CREATED, Json(json!({ "ok": true, "blocked": entry }))).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn admin_unblock_data_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(admin) = authenticate_admin_header(state.config.admin_token.as_deref(), &headers) else {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    match state.cache.unblock_content(&admin, &id) {
        Ok(removed) => Json(json!({ "ok": true, "id": id, "removed": removed })).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}
