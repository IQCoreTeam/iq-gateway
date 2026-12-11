use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::io::SeekFrom;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::auth::authenticate_admin_header;
use crate::blockzilla::{BackfillRequest, BlockzillaBackfillManager};
use crate::cache::{
    CacheEntryType, CacheError, CacheStore, DurableRowRecord, MediaDiskRecord, ReadOutcome,
    RefIndexRecord, RefQueryFilter,
};
use crate::chain::{
    ChainAsset, ChainClient, NotifyVerification, SolanaMediaSource, decode_asset_bytes,
    decode_asset_bytes_with_metadata, is_iqgit_blob_metadata,
};
use crate::config::{
    GatewayConfig, MAX_NOTIFY_BODY_BYTES_HTTP, NetworkMode, is_valid_evm_address,
    is_valid_evm_tx_hash, is_valid_solana_pubkey, is_valid_solana_signature, parse_evm_network,
    parse_network, resolve_network_for_id,
};
use crate::inflight::InflightFetches;
use crate::media::{
    IqSessionPatchV1, MAX_PATCH_MANIFEST_BYTES, MAX_PATCH_MANIFEST_CHUNKS, MediaError,
    MediaPrewarmQueue, PrewarmEnqueue, decode_inline_data_url, extract_media_data_url,
    media_prewarm_src, parse_session_patch_v1, stream_media_chunks_to_disk,
    stream_media_chunks_to_disk_verified, stream_media_to_disk,
};
use crate::metrics::{GatewayMetrics, server_timing_middleware};
use crate::site::{
    ParsedRange, SiteManifest, classify_content_kind, escape_html, is_safe_site_path,
    is_sha256_hex, is_svg_payload, is_well_known_path, mime_type_for_path, normalize_host_header,
    parse_http_range, parse_manifest, rfc9530_sha256_digest, rfc9530_sha256_digest_from_hex,
    sandbox_subdomain_label, sha256_etag, sniff_image_mime, verify_sha256,
};
use crate::site_chunked::{
    SiteChunkError, SitePolicy, SpaFallbackRule, VerifiedObjectDiskCache,
    apply_site_policy_headers, parse_site_policy, read_chunked_site_range, verified_objects_dir,
};
use crate::sse::SseHub;
use crate::torrent::{
    BtPublicAddrResolver, BtRegistry, TorrentError, TorrentMeta, build_torrent_meta_from_file,
    build_web_seed_urls, decode_manifest_json_bytes, derive_universal_torrent_filename,
    encode_bep19_torrent_with_announce, encode_tracker_announce_response, encode_tracker_failure,
    looks_like_forever_magnet_manifest, parse_and_verify_v7_manifest, parse_announce_info_hash,
    resolve_public_origin, safe_ascii_torrent_download_name,
};
use crate::tpu::TpuRelay;
use crate::ui;
use crate::verified::{
    SiteRequestDecisionInput, VerifiedControllers, VerifiedHostClass, VerifiedIngestChain,
    VerifiedPathClass, VerifiedRangeOutcome, cache_control_value, csp_header_value,
};

const HEAD_REFRESH_THROTTLE: Duration = Duration::from_secs(30);
const MEDIA_EXPOSE_HEADERS: &str =
    "Content-Digest, Repr-Digest, X-IQ-Digest, Content-Range, Content-Length, Accept-Ranges";

pub struct AppState {
    pub config: GatewayConfig,
    pub started_at: Instant,
    pub metrics: Arc<GatewayMetrics>,
    pub verified: Arc<VerifiedControllers>,
    pub cache: Arc<CacheStore>,
    pub chain: Arc<ChainClient>,
    pub inflight_assets: Arc<InflightFetches<ReadOutcome<ChainAsset>>>,
    pub inflight_media: Arc<InflightFetches<Result<MediaDiskRecord, MediaError>>>,
    pub inflight_head_refresh: Arc<InflightFetches<()>>,
    pub head_refresh_at: std::sync::Mutex<HashMap<String, Instant>>,
    pub prewarm: Arc<MediaPrewarmQueue>,
    pub sse: Arc<SseHub>,
    pub tpu: Option<Arc<TpuRelay>>,
    pub verified_objects: Arc<VerifiedObjectDiskCache>,
    pub blockzilla_backfill: Arc<BlockzillaBackfillManager>,
    pub bt_registry: Arc<BtRegistry>,
    pub bt_public_addr_resolver: Option<Arc<BtPublicAddrResolver>>,
}

impl AppState {
    pub async fn new(
        config: GatewayConfig,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error + Send + Sync>> {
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
            Arc::clone(&cache),
            Arc::clone(&metrics),
            Arc::clone(&verified),
        )?);
        let inflight_assets = Arc::new(InflightFetches::new(Arc::clone(&metrics)));
        let inflight_media = Arc::new(InflightFetches::new(Arc::clone(&metrics)));
        let inflight_head_refresh = Arc::new(InflightFetches::new(Arc::clone(&metrics)));
        let prewarm = Arc::new(MediaPrewarmQueue::new());
        let sse = Arc::new(SseHub::new(
            config.sse_max_per_table,
            config.sse_max_global,
            Arc::clone(&metrics),
        ));
        let tpu = TpuRelay::start(
            &config.tpu,
            config.staged_chunk_dir.clone(),
            Arc::clone(&metrics),
        )
        .await
        .map_err(std::io::Error::other)?;
        let verified_objects = Arc::new(VerifiedObjectDiskCache::new(
            verified_objects_dir(&config.cache_dir),
            config.site_chunk_cache_bytes,
        ));
        let blockzilla_backfill = Arc::new(BlockzillaBackfillManager::new(
            config.blockzilla_archive_url.clone(),
        ));
        let bt_registry = Arc::new(BtRegistry::default());
        let bt_public_addr_resolver = config
            .bt_public_addr
            .clone()
            .map(|addr| Arc::new(BtPublicAddrResolver::new(addr)));

        Ok(Arc::new(Self {
            config,
            started_at: Instant::now(),
            metrics,
            verified,
            cache,
            chain,
            inflight_assets,
            inflight_media,
            inflight_head_refresh,
            head_refresh_at: std::sync::Mutex::new(HashMap::new()),
            prewarm,
            sse,
            tpu,
            verified_objects,
            blockzilla_backfill,
            bt_registry,
            bt_public_addr_resolver,
        }))
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let metrics_for_mw = Arc::clone(&state.metrics);
    let state_for_host_mw = Arc::clone(&state);

    Router::new()
        .route("/", get(home_handler))
        .route("/setup", get(setup_handler))
        .route("/setup/SKILL.md", get(setup_skill_handler))
        .route("/openapi.json", get(openapi_handler))
        .route("/docs", get(docs_handler))
        .route("/health", get(health_handler))
        .route("/version", get(version_handler))
        .route("/metrics", get(metrics_handler))
        .route("/.well-known", get(well_known_root_handler))
        .route("/.well-known/{*path}", get(well_known_path_handler))
        .route("/sns/tls-check", get(sns_tls_check_handler))
        .route("/sns/{name}/pointer", get(sns_pointer_handler))
        .route("/sns/{domain}/record", get(sns_record_handler))
        .route("/data/{id}", get(data_handler))
        .route("/meta/{id}", get(meta_handler))
        .route("/media/{id}", get(media_handler))
        .route("/torrent/{sig}", get(torrent_handler).head(torrent_handler))
        .route("/announce/{sig}", get(bt_announce_handler))
        .route("/bt/lookup/{info_hash}", get(bt_lookup_handler))
        .route("/dedup/{sha256}", get(dedup_handler))
        .route("/tpu/blast", post(tpu_blast_handler))
        .route("/tpu/health", get(tpu_health_handler))
        .route("/img/{id}", get(img_handler))
        .route("/view/{id}", get(view_handler))
        .route("/site/{sig}", get(site_root_handler).head(site_root_handler))
        .route("/site/{sig}/", get(site_root_handler).head(site_root_handler))
        .route(
            "/site/{sig}/{*path}",
            get(site_path_handler).head(site_path_handler),
        )
        .route("/search", get(search_handler))
        .route("/v1/query", post(v1_query_handler))
        .route("/v1/query/stats", get(v1_query_stats_handler))
        .route("/table/{pda}/notify", post(solana_notify_handler))
        .route("/table/{root}/{name}/notify", post(evm_notify_handler))
        .route("/table/{pda}/subscribe", get(solana_subscribe_handler))
        .route("/table/{root}/{name}/subscribe", get(evm_subscribe_handler))
        .route("/table/{pda}/rows", get(solana_rows_handler))
        .route("/table/{pda}/index", get(solana_table_index_handler))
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
        .route(
            "/admin/backfill/blockzilla",
            post(admin_blockzilla_backfill_handler),
        )
        .route(
            "/admin/backfill/blockzilla/status",
            get(admin_blockzilla_backfill_status_handler),
        )
        .with_state(state)
        .layer(middleware::from_fn_with_state(
            state_for_host_mw,
            host_site_routing_middleware,
        ))
        .layer(middleware::from_fn(cors_preserving_site_policy))
        .layer(middleware::from_fn_with_state(
            metrics_for_mw,
            server_timing_middleware,
        ))
}

/// Extracts `<name>` from `<name>.sol.site` or `<name>.solanainternet.com`
/// (excluding gateway/infra labels `gateway`, `www`, `sns`, `staging` on `.solanainternet.com`).
pub fn extract_sns_host_label(raw_host: Option<&str>) -> Option<String> {
    let raw = raw_host?.trim();
    let trimmed_fqdn = raw.strip_suffix('.').unwrap_or(raw);
    let normalized = normalize_host_header(Some(trimmed_fqdn))?;
    let host_only = normalized.split(':').next().unwrap_or(&normalized);
    let (label, is_solanainternet) = if let Some(prefix) = host_only.strip_suffix(".sol.site") {
        (prefix, false)
    } else if let Some(prefix) = host_only.strip_suffix(".solanainternet.com") {
        (prefix, true)
    } else {
        return None;
    };
    if label.is_empty()
        || label.len() > 63
        || label.contains('.')
        || label.starts_with('-')
        || label.ends_with('-')
        || !label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return None;
    }
    if is_solanainternet && matches!(label, "gateway" | "www" | "sns" | "staging") {
        return None;
    }
    Some(label.to_string())
}

/// Extracts an SNS site label from `Host`, `X-IQ-Host`, or `X-Forwarded-Host`
/// (first entry when comma-separated). `X-IQ-Host` is checked so reverse proxies
/// behind Kubernetes NGINX ingress (which overwrites `X-Forwarded-Host`) can forward
/// arbitrary `*.sol.site` hostnames cleanly.
pub fn extract_request_sns_host_label(headers: &HeaderMap) -> Option<String> {
    if let Some(label) =
        extract_sns_host_label(headers.get(header::HOST).and_then(|v| v.to_str().ok()))
    {
        return Some(label);
    }
    for header_name in ["x-iq-host", "x-forwarded-host"] {
        if let Some(raw) = headers.get(header_name).and_then(|v| v.to_str().ok()) {
            let first = raw.split(',').next().map(str::trim);
            if let Some(label) = extract_sns_host_label(first) {
                return Some(label);
            }
        }
    }
    None
}

fn normalize_tls_check_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 254 {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let domain = lower.strip_suffix('.').unwrap_or(&lower);
    if domain.is_empty() || domain.len() > 253 || domain.starts_with('.') || domain.ends_with('.') {
        return None;
    }
    if !domain
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    {
        return None;
    }
    for label in domain.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
        {
            return None;
        }
    }
    Some(domain.to_string())
}

const TLS_CHECK_STATIC_ALLOWLIST: &[&str] = &[
    "sns.solanainternet.com",
    "gateway.solanainternet.com",
    "weights.solanainternet.com",
    "forevermagnet.solanainternet.com",
    "staging.solanainternet.com",
];

fn parse_query_map(uri: &Uri) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(query) = uri.query() else {
        return map;
    };
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if !k.is_empty() {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

async fn resolve_sns_pointer_with_cache_flag(
    state: &AppState,
    raw_name: &str,
) -> Result<(String, bool), (StatusCode, String)> {
    let label = raw_name
        .trim()
        .to_ascii_lowercase()
        .strip_suffix(".sol")
        .unwrap_or(&raw_name.trim().to_ascii_lowercase())
        .to_string();
    if label.is_empty()
        || label.len() > 63
        || label.contains('.')
        || label.starts_with('-')
        || label.ends_with('-')
        || !label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err((StatusCode::BAD_REQUEST, "invalid SNS domain label".to_string()));
    }

    let cache_key = format!("solana:sns:txt:{label}");
    if let Ok(Some(cached)) = state.cache.get_blob(CacheEntryType::Sns, &label, &cache_key) {
        match cached {
            ReadOutcome::Found(bytes) => {
                if let Ok(sig) = String::from_utf8(bytes)
                    && is_valid_solana_signature(&sig)
                {
                    return Ok((sig, true));
                }
            }
            ReadOutcome::PermanentMiss => {
                return Err((StatusCode::NOT_FOUND, format!("SNS TXT pointer not found for {label}.sol")));
            }
            ReadOutcome::TransientError(_) => {}
        }
    }

    match state.chain.resolve_sns_txt_tree_sig(&label).await {
        ReadOutcome::Found(sig) => {
            let _ = state.cache.write_unless_denied(
                CacheEntryType::Sns,
                &label,
                &cache_key,
                sig.as_bytes(),
            );
            Ok((sig, false))
        }
        ReadOutcome::PermanentMiss => {
            state.cache.record_permanent_miss(CacheEntryType::Sns, &cache_key);
            Err((
                StatusCode::NOT_FOUND,
                format!("SNS TXT pointer not found for {label}.sol"),
            ))
        }
        ReadOutcome::TransientError(err) => {
            Err((StatusCode::BAD_GATEWAY, format!("upstream rpc error: {err}")))
        }
    }
}

async fn resolve_sns_pointer_cached(
    state: &AppState,
    raw_name: &str,
) -> Result<String, (StatusCode, String)> {
    resolve_sns_pointer_with_cache_flag(state, raw_name)
        .await
        .map(|(sig, _)| sig)
}

async fn sns_tls_check_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(raw_domain) = query.get("domain") else {
        let mut res = json_error(StatusCode::BAD_REQUEST, "missing domain query parameter");
        insert_header(res.headers_mut(), "cache-control", "no-store");
        return res;
    };
    let Some(domain) = normalize_tls_check_domain(raw_domain) else {
        let mut res = json_error(StatusCode::BAD_REQUEST, "invalid domain");
        insert_header(res.headers_mut(), "cache-control", "no-store");
        return res;
    };

    if TLS_CHECK_STATIC_ALLOWLIST.contains(&domain.as_str()) {
        let mut res = (
            StatusCode::OK,
            Json(json!({
                "allowed": true,
                "domain": domain,
            })),
        )
            .into_response();
        insert_header(res.headers_mut(), "cache-control", "public, max-age=300");
        return res;
    }

    if let Some(label) = domain.strip_suffix(".sol.site")
        && !label.is_empty()
        && !label.contains('.')
    {
        return match resolve_sns_pointer_cached(&state, label).await {
            Ok(sig) => {
                let mut res = (
                    StatusCode::OK,
                    Json(json!({
                        "allowed": true,
                        "domain": domain,
                        "sns": format!("{label}.sol"),
                        "treeSig": sig,
                    })),
                )
                    .into_response();
                insert_header(res.headers_mut(), "cache-control", "public, max-age=300");
                res
            }
            Err(_) => {
                let mut res = (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "allowed": false,
                        "domain": domain,
                        "error": "SNS pointer not found",
                    })),
                )
                    .into_response();
                insert_header(res.headers_mut(), "cache-control", "no-store");
                res
            }
        };
    }

    let mut res = (
        StatusCode::FORBIDDEN,
        Json(json!({
            "allowed": false,
            "domain": domain,
            "error": "domain not allowed for on-demand TLS",
        })),
    )
        .into_response();
    insert_header(res.headers_mut(), "cache-control", "no-store");
    res
}

async fn sns_pointer_handler(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    let label = name
        .trim()
        .to_ascii_lowercase()
        .strip_suffix(".sol")
        .unwrap_or(&name.trim().to_ascii_lowercase())
        .to_string();
    match resolve_sns_pointer_cached(&state, &label).await {
        Ok(sig) => {
            let mut res = (
                StatusCode::OK,
                Json(json!({
                    "domain": format!("{label}.sol"),
                    "txt": sig,
                    "treeSig": sig,
                })),
            )
                .into_response();
            insert_header(res.headers_mut(), "cache-control", "public, max-age=300");
            res
        }
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn sns_record_handler(
    State(state): State<Arc<AppState>>,
    Path(domain): Path<String>,
) -> Response {
    let label = domain
        .trim()
        .to_ascii_lowercase()
        .strip_suffix(".sol")
        .unwrap_or(&domain.trim().to_ascii_lowercase())
        .to_string();
    match resolve_sns_pointer_with_cache_flag(&state, &label).await {
        Ok((sig, cached)) => {
            let mut res = (
                StatusCode::OK,
                Json(json!({
                    "domain": format!("{label}.sol"),
                    "pointer": sig,
                    "treeSig": sig,
                    "txt": sig,
                    "cached": cached,
                    "source": if cached { "cache" } else { "chain" },
                })),
            )
                .into_response();
            insert_header(res.headers_mut(), "cache-control", "public, max-age=300");
            res
        }
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn host_site_routing_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return next.run(req).await;
    }
    let Some(label) = extract_request_sns_host_label(req.headers()) else {
        return next.run(req).await;
    };
    let path = req.uri().path().to_string();
    if is_well_known_path(&path) {
        return next.run(req).await;
    }
    if !is_safe_site_path(&path) {
        return json_error(StatusCode::BAD_REQUEST, "unsafe site path");
    }
    let tree_sig = match resolve_sns_pointer_cached(&state, &label).await {
        Ok(sig) => sig,
        Err((status, msg)) => return json_error(status, msg),
    };
    let query = parse_query_map(req.uri());
    let raw_path = path.trim_start_matches('/');
    serve_site_request(&state, &method, req.headers(), &tree_sig, raw_path, &query).await
}

async fn cors_preserving_site_policy(req: Request, next: Next) -> Response {
    if req.method() == Method::OPTIONS {
        let mut res = StatusCode::NO_CONTENT.into_response();
        insert_header(res.headers_mut(), "access-control-allow-origin", "*");
        insert_header(
            res.headers_mut(),
            "access-control-allow-methods",
            "GET, POST, PUT, DELETE, HEAD, OPTIONS",
        );
        insert_header(
            res.headers_mut(),
            "access-control-allow-headers",
            "Authorization, Content-Type, Range, If-None-Match, X-Cache-Snapshot-Token",
        );
        return res;
    }
    let mut res = next.run(req).await;
    let has_site_cors_policy = res
        .headers()
        .get(header::VARY)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("origin"));
    if !has_site_cors_policy && !res.headers().contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN) {
        insert_header(res.headers_mut(), "access-control-allow-origin", "*");
    }
    res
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

// ---- /, /setup, /setup/SKILL.md, /openapi.json, /docs ----

async fn home_handler() -> Response {
    ui::home_response()
}

async fn setup_handler() -> Response {
    ui::setup_wizard_response()
}

async fn setup_skill_handler() -> Response {
    ui::setup_skill_response()
}

async fn docs_handler() -> Response {
    ui::docs_response()
}

async fn openapi_handler(State(state): State<Arc<AppState>>) -> Response {
    Json(ui::build_openapi_spec(&state.config.version)).into_response()
}

// ---- /health, /version, /metrics, /.well-known ----

async fn health_handler(State(state): State<Arc<AppState>>) -> Response {
    let uptime = state.started_at.elapsed().as_secs();
    let stats = state.cache.stats().ok();
    let (sse_active, sse_tables) = state.sse.active_counts();
    let inflight = state.inflight_assets.active_count().await;
    let inflight_media = state.inflight_media.active_count().await;
    let verified = state.verified.snapshot();
    let tpu = state.tpu.as_ref().map_or_else(
        || json!({ "enabled": false, "mode": "disabled" }),
        |relay| relay.health(),
    );
    let (chunk_entries, chunk_bytes, chunk_max_bytes) = state.verified_objects.stats();
    let query_stats = state.cache.ref_index_stats().ok();

    Json(json!({
        "status": "ok",
        "runtime": "rust",
        "version": state.config.version,
        "uptime": uptime,
        "chains": NetworkMode::all_names(),
        "rpc": state.chain.rpc_pool_health(),
        "inflight": inflight,
        "inflightMedia": inflight_media,
        "media": {
            "maxMediaMib": state.config.effective_max_media_mib(),
            "prewarm": state.prewarm.stats(),
            "stagedIngest": state.chain.staged_ingest_snapshot(),
        },
        "chunkedSite": {
            "enabled": state.verified_objects.enabled(),
            "entries": chunk_entries,
            "bytes": chunk_bytes,
            "maxBytes": chunk_max_bytes,
        },
        "blockzilla": {
            "getBlock": state.chain.blockzilla_getblock_health(),
            "backfill": state.blockzilla_backfill.snapshot(),
            "queryIndex": query_stats,
        },
        "tpu": tpu,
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

    let slot_hint = if net == NetworkMode::Solana {
        state.cache.get_sig_slot(id).ok().flatten()
    } else {
        None
    };

    let chain = Arc::clone(&state.chain);
    let id_owned = id.to_string();
    let (outcome, _was_waiter) = state
        .inflight_assets
        .run(&cache_key, move || async move {
            chain.read_asset(net, &id_owned, slot_hint).await
        })
        .await;

    match &outcome {
        ReadOutcome::Found(asset) => {
            if let Ok(serialized) = serde_json::to_vec(asset) {
                state
                    .cache
                    .write_unless_denied(CacheEntryType::Data, id, &cache_key, &serialized)?;
            }
            let _ = state.cache.record_ref_index_item(&RefIndexRecord {
                sig: asset.id.clone(),
                network: net.as_str().to_string(),
                writer: asset.signer.clone(),
                table_pda: None,
                ref_key: None,
                instruction: Some("code_in".to_string()),
                kind: serde_json::from_str::<Value>(&asset.data)
                    .ok()
                    .and_then(|v| v.get("kind").and_then(Value::as_str).map(ToOwned::to_owned)),
                slot: asset.slot,
                block_time: asset.block_time,
                metadata_json: (!asset.metadata.is_empty()).then_some(asset.metadata.clone()),
            });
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

fn resolve_validated_tx_network(
    state: &AppState,
    id: &str,
    network_param: Option<&str>,
) -> Result<NetworkMode, Response> {
    let net = resolve_network_for_id(id, network_param, state.config.default_evm_network)
        .map_err(|err| json_error(StatusCode::BAD_REQUEST, err.to_string()))?;
    if net.is_evm() {
        if !is_valid_evm_tx_hash(id) {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "invalid EVM transaction hash",
            ));
        }
    } else if !is_valid_solana_signature(id) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid Solana signature",
        ));
    }
    Ok(net)
}

#[derive(Serialize)]
struct DataAssetResponse<'a> {
    id: &'a str,
    signature: &'a str,
    chain: &'a str,
    data: &'a str,
    metadata: &'a str,
    signer: Option<&'a str>,
    block_time: Option<i64>,
    #[serde(rename = "blockTime")]
    block_time_camel: Option<i64>,
    slot: Option<u64>,
}

async fn data_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<DataQuery>,
) -> Response {
    let net = match resolve_validated_tx_network(&state, &id, query.network.as_deref()) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let outcome = match load_asset_read_through(&state, net, &id, fresh).await {
        Ok(o) => o,
        Err(CacheError::Blocked451(reason)) => return blocked_451_response(&id, &reason),
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    match outcome {
        ReadOutcome::Found(asset) => {
            let response_payload = DataAssetResponse {
                id: &asset.id,
                signature: &asset.id,
                chain: &asset.chain,
                data: &asset.data,
                metadata: &asset.metadata,
                signer: asset.signer.as_deref(),
                block_time: asset.block_time,
                block_time_camel: asset.block_time,
                slot: asset.slot,
            };
            let body_bytes = match serde_json::to_vec(&response_payload) {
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

// ---- Universal Torrent Resolution, GET/HEAD /torrent/{sig}[.torrent], GET /announce/{sig}, GET /bt/lookup/{info_hash} ----

async fn build_universal_meta_from_disk_record(
    sig: &str,
    rec: MediaDiskRecord,
    raw_metadata: Option<String>,
) -> Result<Arc<TorrentMeta>, Response> {
    let filename = derive_universal_torrent_filename(
        sig,
        rec.filename.as_deref(),
        raw_metadata.as_deref(),
        &rec.mime,
    );
    let sig_owned = sig.to_string();
    let path = rec.bin_path.clone();
    let byte_length = rec.byte_length;
    let built = tokio::task::spawn_blocking(move || {
        build_torrent_meta_from_file(&sig_owned, filename, &path, byte_length)
    })
    .await
    .map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("torrent hash join: {e}")))?
    .map_err(|e| {
        json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("failed to build torrent from media: {e}"),
        )
    })?;
    Ok(Arc::new(built))
}

async fn resolve_torrent_meta_from_asset(
    state: &Arc<AppState>,
    net: NetworkMode,
    sig: &str,
    asset: &ChainAsset,
) -> Result<Arc<TorrentMeta>, Response> {
    let json_bytes_res = decode_manifest_json_bytes(&asset.data, Some(&asset.metadata));
    if let Ok(ref json_bytes) = json_bytes_res {
        match parse_and_verify_v7_manifest(json_bytes) {
            Ok(verified) => {
                let Some(meta) = TorrentMeta::from_verified_v7(sig, verified) else {
                    return Err(json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid verified info_hash hex",
                    ));
                };
                let arc = Arc::new(meta);
                state.bt_registry.insert(Arc::clone(&arc));
                return Ok(arc);
            }
            Err(err) => {
                if !matches!(err, TorrentError::InvalidJson(_))
                    || looks_like_forever_magnet_manifest(json_bytes)
                {
                    return Err(json_error(StatusCode::UNPROCESSABLE_ENTITY, err.to_string()));
                }
            }
        }
    }

    // General media fallback for regular IQ inscriptions (inline data URL, session patch, etc.).
    if parse_session_patch_v1(&asset.data, sig).is_some() {
        let rec = load_media_read_through(state, net, sig)
            .await
            .map_err(|err| json_error(err.status, err.message))?;
        let arc =
            build_universal_meta_from_disk_record(sig, rec, Some(asset.metadata.clone())).await?;
        state.bt_registry.insert(Arc::clone(&arc));
        return Ok(arc);
    }

    if extract_media_data_url(&asset.data).is_some() {
        let rec = if let Ok(Some(existing)) = state.cache.get_media_disk_entry(net.as_str(), sig) {
            existing
        } else {
            let cache = Arc::clone(&state.cache);
            let net_str = net.as_str().to_string();
            let sig_owned = sig.to_string();
            let data_owned = asset.data.clone();
            let max_bytes = state.config.max_media_bytes();
            tokio::task::spawn_blocking(move || {
                stream_media_to_disk(&cache, &net_str, &sig_owned, &data_owned, max_bytes)
            })
            .await
            .map_err(|e| {
                json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("stream join: {e}"))
            })?
            .map_err(|err| json_error(err.status, err.message))?
        };
        let arc =
            build_universal_meta_from_disk_record(sig, rec, Some(asset.metadata.clone())).await?;
        state.bt_registry.insert(Arc::clone(&arc));
        return Ok(arc);
    }

    Err(json_error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "inscription is neither a valid Forever Magnet v7 manifest nor a supported media payload",
    ))
}

async fn try_fetch_v7_from_bt_upstream(
    state: &Arc<AppState>,
    sig: &str,
    upstream_base: &str,
) -> Option<Arc<TorrentMeta>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .ok()?;
    let url = format!("{}/data/{sig}", upstream_base.trim_end_matches('/'));
    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.bytes().await.ok()?;
    let json_bytes = if let Ok(val) = serde_json::from_slice::<Value>(&body)
        && let Some(data_str) = val.get("data").and_then(Value::as_str)
    {
        let meta_str = val.get("metadata").and_then(Value::as_str);
        decode_manifest_json_bytes(data_str, meta_str).ok()?
    } else {
        body.to_vec()
    };
    let verified = parse_and_verify_v7_manifest(&json_bytes).ok()?;
    let meta = TorrentMeta::from_verified_v7(sig, verified)?;
    let arc = Arc::new(meta);
    state.bt_registry.insert(Arc::clone(&arc));
    Some(arc)
}

async fn fetch_media_from_bt_upstream(
    state: &Arc<AppState>,
    net: NetworkMode,
    sig: &str,
    upstream_base: &str,
) -> Result<MediaDiskRecord, Response> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;

    let max_bytes = state.config.max_media_bytes();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("http client: {e}")))?;

    let url = format!("{}/media/{sig}", upstream_base.trim_end_matches('/'));
    let mut resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| json_error(StatusCode::BAD_GATEWAY, format!("upstream media fetch: {e}")))?;

    if !resp.status().is_success() {
        let code = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return Err(json_error(
            code,
            format!("upstream media returned HTTP {}", resp.status().as_u16()),
        ));
    }

    let mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_string());

    let target = state
        .cache
        .prepare_media_write(net.as_str(), sig)
        .map_err(|e| json_error(StatusCode::BAD_GATEWAY, format!("prepare media write: {e}")))?;

    let mut file = tokio::fs::File::create(&target.bin_tmp_path)
        .await
        .map_err(|e| json_error(StatusCode::BAD_GATEWAY, format!("create tmp media: {e}")))?;
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| json_error(StatusCode::BAD_GATEWAY, format!("read upstream media: {e}")))?
    {
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        if usize::try_from(total_bytes).unwrap_or(usize::MAX) > max_bytes {
            let _ = tokio::fs::remove_file(&target.bin_tmp_path).await;
            return Err(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "upstream media exceeds configured max_media_mib",
            ));
        }
        hasher.update(&chunk);
        if let Err(e) = file.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(&target.bin_tmp_path).await;
            return Err(json_error(StatusCode::BAD_GATEWAY, format!("write tmp media: {e}")));
        }
    }
    if let Err(e) = file.flush().await {
        let _ = tokio::fs::remove_file(&target.bin_tmp_path).await;
        return Err(json_error(StatusCode::BAD_GATEWAY, format!("flush tmp media: {e}")));
    }
    drop(file);

    let sha256 = hex::encode(hasher.finalize());
    let meta = crate::cache::MediaDiskMeta {
        mime,
        byte_length: total_bytes,
        sha256,
        filename: None,
    };
    state
        .cache
        .commit_streamed_media(&target, &meta)
        .map_err(|e| {
            let _ = std::fs::remove_file(&target.bin_tmp_path);
            let _ = std::fs::remove_file(&target.meta_tmp_path);
            match e {
                CacheError::Blocked451(reason) => blocked_451_response(sig, &reason),
                other => json_error(StatusCode::BAD_GATEWAY, format!("commit media: {other}")),
            }
        })
}

async fn resolve_torrent_meta(
    state: &Arc<AppState>,
    net: NetworkMode,
    sig: &str,
    fresh: bool,
) -> Result<Arc<TorrentMeta>, Response> {
    if let Ok(Some(blocked)) = state.cache.is_blocked(sig) {
        state
            .metrics
            .moderation_blocked_451_total
            .fetch_add(1, Ordering::Relaxed);
        return Err(blocked_451_response(sig, &blocked.reason));
    }

    if !fresh
        && let Some(cached) = state.bt_registry.get_by_sig(sig)
    {
        return Ok(cached);
    }

    // 1. If already cached as a streamed media file on disk (e.g. large SolTube MP4 / GGUF),
    //    stream SHA-1 piece hashes directly from disk with zero chain reads and O(1) RAM.
    if !fresh
        && let Ok(Some(rec)) = state.cache.get_media_disk_entry(net.as_str(), sig)
    {
        let needs_patch_heal = net == NetworkMode::Solana
            && try_parse_disk_record_patch_manifest(&rec, sig)
                .await
                .is_some();
        if !needs_patch_heal {
            let arc = build_universal_meta_from_disk_record(sig, rec, None).await?;
            state.bt_registry.insert(Arc::clone(&arc));
            return Ok(arc);
        }
    }

    // 2. Check Data blob cache before hitting RPC so cached manifests and inline assets resolve locally.
    let cache_key = format!("{}:{sig}", net.as_str());
    if !fresh
        && let Ok(Some(cached)) = state
            .cache
            .get_blob(CacheEntryType::Data, sig, &cache_key)
    {
        match cached {
            ReadOutcome::Found(bytes) => {
                if let Ok(asset) = serde_json::from_slice::<ChainAsset>(&bytes) {
                    return resolve_torrent_meta_from_asset(state, net, sig, &asset).await;
                }
            }
            ReadOutcome::PermanentMiss => {
                return Err(json_error(StatusCode::NOT_FOUND, "asset not found"));
            }
            ReadOutcome::TransientError(err) => {
                let mut res = json_error(StatusCode::BAD_GATEWAY, format!("upstream rpc error: {err}"));
                res.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                return Err(res);
            }
        }
    }

    // 3. For Solana cache misses, peek the single header tx first so multi-chunk sessions
    //    (> 16 chunks, e.g. SolTube videos or weights.sol GGUFs) stream directly via
    //    `load_media_read_through` in O(1) RAM without ever buffering the full payload.
    if net == NetworkMode::Solana {
        match state.chain.peek_solana_tx_header_summary(sig, 16).await {
            ReadOutcome::Found(peek) if peek.is_large_session => {
                let rec = match load_media_read_through(state, net, sig).await {
                    Ok(rec) => rec,
                    Err(err) => {
                        if let Some(ref upstream) = state.config.bt_upstream_gateway {
                            fetch_media_from_bt_upstream(state, net, sig, upstream).await?
                        } else {
                            return Err(json_error(err.status, err.message));
                        }
                    }
                };
                let arc = build_universal_meta_from_disk_record(sig, rec, peek.metadata).await?;
                state.bt_registry.insert(Arc::clone(&arc));
                return Ok(arc);
            }
            ReadOutcome::PermanentMiss => {
                return Err(json_error(StatusCode::NOT_FOUND, "asset not found"));
            }
            ReadOutcome::TransientError(err) => {
                if let Some(ref upstream) = state.config.bt_upstream_gateway {
                    if let Some(meta) = try_fetch_v7_from_bt_upstream(state, sig, upstream).await {
                        return Ok(meta);
                    }
                    let rec = fetch_media_from_bt_upstream(state, net, sig, upstream).await?;
                    let arc = build_universal_meta_from_disk_record(sig, rec, None).await?;
                    state.bt_registry.insert(Arc::clone(&arc));
                    return Ok(arc);
                }
                let mut res = json_error(StatusCode::BAD_GATEWAY, format!("upstream rpc error: {err}"));
                res.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                return Err(res);
            }
            ReadOutcome::Found(_) => {}
        }
    }

    // 4. Small/inline/linked/EVM asset read-through (handles Forever Magnet v7 manifests and inline media).
    let outcome = match load_asset_read_through(state, net, sig, fresh).await {
        Ok(o) => o,
        Err(CacheError::Blocked451(reason)) => return Err(blocked_451_response(sig, &reason)),
        Err(err) => return Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())),
    };

    let asset = match outcome {
        ReadOutcome::Found(asset) => asset,
        ReadOutcome::PermanentMiss => {
            return Err(json_error(StatusCode::NOT_FOUND, "asset not found"));
        }
        ReadOutcome::TransientError(err) => {
            let mut res = json_error(StatusCode::BAD_GATEWAY, format!("upstream rpc error: {err}"));
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return Err(res);
        }
    };

    resolve_torrent_meta_from_asset(state, net, sig, &asset).await
}

async fn torrent_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
    Path(raw_sig): Path<String>,
    Query(query): Query<DataQuery>,
) -> Response {
    let sig = raw_sig.strip_suffix(".torrent").unwrap_or(&raw_sig);
    let net = match resolve_validated_tx_network(&state, sig, query.network.as_deref()) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let meta = match resolve_torrent_meta(&state, net, sig, fresh).await {
        Ok(m) => m,
        Err(resp) => return resp,
    };

    let (primary_origin, normalized_host) = resolve_public_origin(
        headers.get("x-iq-host").and_then(|v| v.to_str().ok()),
        headers.get("x-forwarded-host").and_then(|v| v.to_str().ok()),
        headers.get(header::HOST).and_then(|v| v.to_str().ok()),
        headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok()),
    );
    let web_seeds = build_web_seed_urls(
        &primary_origin,
        &normalized_host,
        &meta.source_sig,
        meta.length,
    );
    let announce_url = state
        .bt_public_addr_resolver
        .as_ref()
        .map(|_| format!("{primary_origin}/announce/{sig}"));
    let torrent_bytes =
        encode_bep19_torrent_with_announce(&meta.info_bytes, &web_seeds, announce_url.as_deref());
    let content_len = torrent_bytes.len().to_string();
    let download_name = safe_ascii_torrent_download_name(&meta.name);
    let content_disposition = format!("attachment; filename=\"{download_name}\"");

    let mut res = if method == Method::HEAD {
        (StatusCode::OK, Body::empty()).into_response()
    } else {
        (StatusCode::OK, torrent_bytes).into_response()
    };

    insert_header(res.headers_mut(), "content-type", "application/x-bittorrent");
    insert_header(res.headers_mut(), "content-length", &content_len);
    insert_header(res.headers_mut(), "content-disposition", &content_disposition);
    insert_header(res.headers_mut(), "access-control-allow-origin", "*");
    insert_header(
        res.headers_mut(),
        "access-control-expose-headers",
        "X-IQ-InfoHash, X-IQ-Source-Sig, Content-Disposition",
    );
    insert_header(
        res.headers_mut(),
        "cache-control",
        "public, max-age=31536000, immutable",
    );
    insert_header(res.headers_mut(), "x-iq-infohash", &meta.info_hash_hex);
    insert_header(res.headers_mut(), "x-iq-source-sig", &meta.source_sig);
    insert_header(res.headers_mut(), "x-iq-verified", "true");
    res
}

fn tracker_bencode_response(payload: Vec<u8>) -> Response {
    let mut res = (StatusCode::OK, payload).into_response();
    insert_header(res.headers_mut(), "content-type", "text/plain");
    insert_header(res.headers_mut(), "cache-control", "no-store");
    res
}

async fn bt_announce_handler(
    State(state): State<Arc<AppState>>,
    Path(sig): Path<String>,
    uri: Uri,
) -> Response {
    let net = match resolve_validated_tx_network(&state, &sig, None) {
        Ok(n) => n,
        Err(_) => return tracker_bencode_response(encode_tracker_failure("invalid signature")),
    };

    let raw_query = uri.query().unwrap_or("");
    let Some(requested_info_hash) = parse_announce_info_hash(raw_query) else {
        return tracker_bencode_response(encode_tracker_failure(
            "missing or invalid 20-byte info_hash",
        ));
    };

    let meta = match resolve_torrent_meta(&state, net, &sig, false).await {
        Ok(m) => m,
        Err(_) => {
            return tracker_bencode_response(encode_tracker_failure(
                "could not resolve torrent metadata for signature",
            ));
        }
    };

    if meta.info_hash != requested_info_hash {
        return tracker_bencode_response(encode_tracker_failure(
            "info_hash mismatch for signature",
        ));
    }

    let (peer_v4, peer_v6) = match &state.bt_public_addr_resolver {
        Some(resolver) => resolver.resolve().await,
        None => (None, None),
    };

    tracker_bencode_response(encode_tracker_announce_response(peer_v4, peer_v6, 1800))
}

async fn bt_lookup_handler(
    State(state): State<Arc<AppState>>,
    Path(info_hash_hex): Path<String>,
) -> Response {
    let trimmed = info_hash_hex.trim();
    if trimmed.len() != 40 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return json_error(StatusCode::BAD_REQUEST, "expected 40-char hex info_hash");
    }
    let Ok(decoded) = hex::decode(trimmed) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid hex info_hash");
    };
    let Ok(info_hash): Result<[u8; 20], _> = decoded.try_into() else {
        return json_error(StatusCode::BAD_REQUEST, "invalid info_hash length");
    };

    let Some(meta) = state.bt_registry.get_by_info_hash(&info_hash) else {
        return json_error(StatusCode::NOT_FOUND, "info_hash not found in registry");
    };

    let mut res = (StatusCode::OK, Json(meta.to_lookup_response())).into_response();
    insert_header(res.headers_mut(), "cache-control", "no-store");
    res
}

// ---- GET /meta/{id} ----

async fn meta_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(raw_id): Path<String>,
    Query(query): Query<DataQuery>,
) -> Response {
    let id = raw_id.strip_suffix(".json").unwrap_or(&raw_id);
    let net = match resolve_validated_tx_network(&state, id, query.network.as_deref()) {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let cache_key = format!("{}:{id}", net.as_str());

    match state.cache.is_blocked(id) {
        Ok(Some(blocked)) => {
            state
                .metrics
                .moderation_blocked_451_total
                .fetch_add(1, Ordering::Relaxed);
            return blocked_451_response(id, &blocked.reason);
        }
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        Ok(None) => {}
    }

    let mut raw_meta_str: Option<String> = None;
    if !fresh {
        match state.cache.get_blob(CacheEntryType::Meta, id, &cache_key) {
            Ok(Some(ReadOutcome::Found(bytes))) => {
                if let Ok(s) = String::from_utf8(bytes)
                    && !s.is_empty()
                {
                    raw_meta_str = Some(s);
                }
            }
            Ok(Some(ReadOutcome::PermanentMiss)) => {
                return json_error(StatusCode::NOT_FOUND, "metadata not found");
            }
            Err(CacheError::Blocked451(reason)) => return blocked_451_response(id, &reason),
            _ => {}
        }
        if raw_meta_str.is_none()
            && let Ok(Some(indexed_meta)) = state.cache.get_ref_index_metadata(id, net.as_str())
        {
            raw_meta_str = Some(indexed_meta);
        }
    }

    let metadata_str = match raw_meta_str {
        Some(s) => s,
        None => {
            let outcome = if net == NetworkMode::Solana {
                state.chain.read_solana_metadata(id).await
            } else {
                match load_asset_read_through(&state, net, id, fresh).await {
                    Ok(ReadOutcome::Found(a)) if !a.metadata.is_empty() => {
                        ReadOutcome::Found(a.metadata)
                    }
                    Ok(ReadOutcome::Found(_) | ReadOutcome::PermanentMiss) => {
                        ReadOutcome::PermanentMiss
                    }
                    Ok(ReadOutcome::TransientError(err)) => ReadOutcome::TransientError(err),
                    Err(CacheError::Blocked451(reason)) => return blocked_451_response(id, &reason),
                    Err(err) => {
                        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
                    }
                }
            };
            match outcome {
                ReadOutcome::Found(s) => {
                    let _ = state.cache.write_unless_denied(
                        CacheEntryType::Meta,
                        id,
                        &cache_key,
                        s.as_bytes(),
                    );
                    s
                }
                ReadOutcome::PermanentMiss => {
                    state
                        .cache
                        .record_permanent_miss(CacheEntryType::Meta, &cache_key);
                    return json_error(StatusCode::NOT_FOUND, "metadata not found");
                }
                ReadOutcome::TransientError(err) => {
                    let mut res =
                        json_error(StatusCode::BAD_GATEWAY, format!("upstream rpc error: {err}"));
                    res.headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    return res;
                }
            }
        }
    };

    let raw_meta = serde_json::from_str::<Value>(&metadata_str)
        .unwrap_or_else(|_| Value::String(metadata_str.clone()));
    let raw_proto = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok());
    let safe_proto = match state.verified.evaluate_view_console(raw_proto) {
        Ok((_st, proto)) => proto,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let safe_host = normalize_host_header(headers.get(header::HOST).and_then(|v| v.to_str().ok()))
        .unwrap_or_else(|| "gateway.iqlabs.dev".to_string());
    let base_url = format!("{safe_proto}://{safe_host}");

    let symbol_opt = raw_meta
        .get("symbol")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let filename_stem = raw_meta
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|f| f.rsplit_once('.').map_or(f, |(stem, _)| stem))
        .filter(|s| !s.is_empty());
    let name = symbol_opt.or(filename_stem).unwrap_or("IQ Asset");
    let symbol = symbol_opt.unwrap_or("IQ");
    let description = raw_meta
        .get("description")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("on chain data storage");
    let filetype = raw_meta
        .get("filetype")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("image/png");
    let attributes = raw_meta.get("attributes").cloned().unwrap_or_else(|| {
        json!([
            { "trait_type": "Storage", "value": "On-chain" },
            { "trait_type": "Protocol", "value": "IQLabs" }
        ])
    });
    let image_url = format!("{base_url}/img/{id}.png");
    let external_url = format!("{base_url}/view/{id}");

    let payload = json!({
        "name": name,
        "symbol": symbol,
        "description": description,
        "image": image_url,
        "external_url": external_url,
        "attributes": attributes,
        "properties": {
            "files": [{ "uri": image_url, "type": filetype }],
            "category": "image"
        },
        "metadata": raw_meta,
    });

    let body_bytes = match serde_json::to_vec(&payload) {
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
    insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
    insert_header(res.headers_mut(), "content-digest", &digest);
    insert_header(res.headers_mut(), "etag", &etag);
    insert_header(res.headers_mut(), "x-iq-resolved-id", id);
    insert_header(res.headers_mut(), "x-iq-chain", net.as_str());
    insert_header(res.headers_mut(), "x-iq-verified", "true");
    insert_header(
        res.headers_mut(),
        "cache-control",
        "public, max-age=31536000, immutable",
    );
    res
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
    let is_image_row = kind == "image" || kind == "file";
    let is_soltube_row = obj.get("src").and_then(Value::as_str).is_some()
        && obj.get("poster").and_then(Value::as_str).is_some();

    let wrapped = if is_image_row {
        obj.get("body").and_then(Value::as_str)
    } else if is_soltube_row {
        obj.get("poster").and_then(Value::as_str)
    } else {
        None
    };
    let Some(wrapped) = wrapped else {
        return raw_bytes;
    };

    if let Some((mime, decoded)) = decode_inline_data_url(wrapped, 32 * 1024 * 1024) {
        if is_soltube_row {
            let allowed_poster = matches!(
                mime.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/avif"
            );
            if allowed_poster && sniff_image_mime(&decoded) == Some(mime.as_str()) {
                return decoded;
            }
            return raw_bytes;
        }
        return decoded;
    }

    if is_image_row
        && let Some(rest) = wrapped.strip_prefix("data:")
        && let Some((meta, payload)) = rest.split_once(',')
        && meta.to_ascii_lowercase().starts_with("image/svg+xml")
    {
        return payload.as_bytes().to_vec();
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
    let net = match resolve_validated_tx_network(&state, id, query.network.as_deref()) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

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
    let net = match resolve_validated_tx_network(&state, id, query.network.as_deref()) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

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
    method: Method,
    headers: HeaderMap,
    Path(sig): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    serve_site_request(&state, &method, &headers, &sig, "", &query).await
}

async fn site_path_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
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
    serve_site_request(&state, &method, &headers, &sig, &path, &query).await
}

async fn serve_site_request(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    sig: &str,
    raw_path: &str,
    query: &HashMap<String, String>,
) -> Response {
    let net = match resolve_validated_tx_network(
        state,
        sig,
        query.get("network").map(String::as_str),
    ) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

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
    let site_policy = load_site_policy(state, net, &manifest).await;
    let request_origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());

    let trimmed_path = raw_path.trim_start_matches('/');
    let lookup_path = if trimmed_path.is_empty() {
        manifest.index_path.as_str()
    } else {
        trimmed_path
    };

    let (target_entry, serve_path, direct_found, used_fallback) =
        if let Some(entry) = manifest.files.get(lookup_path) {
            (entry.clone(), lookup_path.to_string(), true, false)
        } else if let Some(ref policy) = site_policy
            && let Some(ref spa_rule) = policy.spa_fallback
        {
            match spa_rule {
                SpaFallbackRule::Enabled(false) => {
                    let mut res = json_error(StatusCode::NOT_FOUND, "site file not found");
                    res.headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    return res;
                }
                SpaFallbackRule::Enabled(true) => {
                    if let Some(idx_entry) = manifest.files.get(&manifest.index_path) {
                        (idx_entry.clone(), manifest.index_path.clone(), false, true)
                    } else {
                        let mut res = json_error(StatusCode::NOT_FOUND, "site file not found");
                        res.headers_mut()
                            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                        return res;
                    }
                }
                SpaFallbackRule::TargetPath(target_p) => {
                    if let Some(entry) = manifest.files.get(target_p) {
                        (entry.clone(), target_p.clone(), false, true)
                    } else {
                        let mut res = json_error(StatusCode::NOT_FOUND, "site file not found");
                        res.headers_mut()
                            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                        return res;
                    }
                }
            }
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

    // PR #40 Verified Chunked /site File Streaming (HTTP 200 / 206 / 416 / 422 + HEAD).
    if let Some(ref chunked) = target_entry.chunked {
        return serve_chunked_site_file(
            state,
            method,
            headers,
            net,
            chunked,
            &serve_path,
            site_policy.as_ref(),
            request_origin,
        )
        .await;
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

    let bytes = match decode_asset_bytes_with_metadata(&file_asset.data, Some(&file_asset.metadata)) {
        Ok(b) => b,
        Err(msg) => {
            let mut res = json_error(StatusCode::UNPROCESSABLE_ENTITY, msg);
            insert_header(res.headers_mut(), "cache-control", "no-store");
            return res;
        }
    };

    // Per-file SHA-256 verification -> HTTP 422 Unprocessable Entity on mismatch!
    // IQ Git Pages trees store `hash = sha256(raw_stored_blob_utf8)` for `iqgit-blob:` entries,
    // while standard manifests store `sha256(decoded_bytes)`. Accept either ONLY when metadata
    // marks an `iqgit-blob:` entry; fail closed on any real tampering.
    if let Some(ref expected_sha) = target_entry.sha256 {
        let hash_matches = verify_sha256(&bytes, expected_sha)
            || (is_iqgit_blob_metadata(&file_asset.metadata)
                && verify_sha256(file_asset.data.as_bytes(), expected_sha));
        if !hash_matches {
            let mut res = json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("sha256 integrity mismatch for {serve_path}"),
            );
            insert_header(res.headers_mut(), "x-iq-verified", "false");
            insert_header(res.headers_mut(), "cache-control", "no-store");
            return res;
        }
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

    let is_svg = mime == "image/svg+xml" || is_svg_payload(&bytes);
    let mut res = if *method == Method::HEAD {
        let mut r = StatusCode::OK.into_response();
        insert_header(r.headers_mut(), "content-length", &bytes.len().to_string());
        r
    } else {
        (StatusCode::OK, bytes).into_response()
    };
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
    if let Some(ref policy) = site_policy {
        apply_site_policy_headers(res.headers_mut(), policy, request_origin, is_svg);
    }
    if used_fallback {
        insert_header(res.headers_mut(), "x-iq-fallback", "true");
    }
    res
}

async fn load_site_policy(
    state: &AppState,
    net: NetworkMode,
    manifest: &SiteManifest,
) -> Option<SitePolicy> {
    let entry = manifest.files.get("_site.json")?;
    if entry.chunked.is_some() {
        return None;
    }
    let asset = match load_asset_read_through(state, net, &entry.id, false).await {
        Ok(ReadOutcome::Found(a)) => a,
        _ => return None,
    };
    let raw = match decode_asset_bytes_with_metadata(&asset.data, Some(&asset.metadata)) {
        Ok(b) => b,
        Err(_) => return None,
    };
    parse_site_policy(&raw)
}

#[allow(clippy::too_many_arguments)]
async fn serve_chunked_site_file(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    net: NetworkMode,
    chunked: &crate::site_chunked::ChunkedSiteFile,
    serve_path: &str,
    site_policy: Option<&SitePolicy>,
    request_origin: Option<&str>,
) -> Response {
    let total_len = usize::try_from(chunked.bytes).unwrap_or(usize::MAX);
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let parsed_range = parse_http_range(range_header, total_len);
    if parsed_range == ParsedRange::Unsatisfiable {
        let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        insert_header(
            res.headers_mut(),
            "content-range",
            &format!("bytes */{}", chunked.bytes),
        );
        insert_header(res.headers_mut(), "cache-control", "no-store");
        return res;
    }

    let mime = mime_type_for_path(serve_path);
    if *method == Method::HEAD {
        let mut res = StatusCode::OK.into_response();
        insert_header(res.headers_mut(), "content-type", mime);
        insert_header(res.headers_mut(), "content-length", &chunked.bytes.to_string());
        insert_header(res.headers_mut(), "accept-ranges", "bytes");
        insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
        insert_header(res.headers_mut(), "x-iq-verified", "true");
        insert_header(res.headers_mut(), "x-iq-resolved-id", &chunked.index.id);
        insert_header(res.headers_mut(), "cache-control", "public, max-age=31536000, immutable");
        if let Some(policy) = site_policy {
            apply_site_policy_headers(res.headers_mut(), policy, request_origin, false);
        }
        return res;
    }

    let (start_u64, end_u64, is_partial) = match parsed_range {
        ParsedRange::Valid { start, end } => (
            u64::try_from(start).unwrap_or(0),
            u64::try_from(end).unwrap_or(0),
            true,
        ),
        ParsedRange::None => (0, chunked.bytes.saturating_sub(1), false),
        ParsedRange::Unsatisfiable => unreachable!(),
    };

    let fetch_raw = |obj_id: String| async move {
        if let Ok(Some(blocked)) = state.cache.is_blocked(&obj_id) {
            return Err(SiteChunkError::new(
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                blocked.reason,
            ));
        }
        match load_asset_read_through(state, net, &obj_id, false).await {
            Ok(ReadOutcome::Found(asset)) => Ok(Some(asset.data)),
            Ok(ReadOutcome::PermanentMiss) => Ok(None),
            Ok(ReadOutcome::TransientError(err)) => {
                Err(SiteChunkError::new(StatusCode::BAD_GATEWAY, err))
            }
            Err(CacheError::Blocked451(reason)) => Err(SiteChunkError::new(
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                reason,
            )),
            Err(err) => Err(SiteChunkError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                err.to_string(),
            )),
        }
    };

    let payload = match read_chunked_site_range(
        chunked,
        start_u64,
        end_u64,
        Some(state.verified_objects.as_ref()),
        fetch_raw,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(err) if err.status == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS => {
            return blocked_451_response(&chunked.index.id, &err.message);
        }
        Err(err) => return json_error(err.status, err.message),
    };

    let digest = rfc9530_sha256_digest(&payload);
    let status = if is_partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let byte_len = payload.len();
    let mut res = (status, payload).into_response();
    insert_header(res.headers_mut(), "content-type", mime);
    insert_header(res.headers_mut(), "content-length", &byte_len.to_string());
    insert_header(res.headers_mut(), "accept-ranges", "bytes");
    insert_header(res.headers_mut(), "content-digest", &digest);
    if is_partial {
        insert_header(
            res.headers_mut(),
            "content-range",
            &format!("bytes {start_u64}-{end_u64}/{}", chunked.bytes),
        );
    } else {
        insert_header(res.headers_mut(), "repr-digest", &digest);
    }
    insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
    insert_header(res.headers_mut(), "x-iq-verified", "true");
    insert_header(res.headers_mut(), "x-iq-resolved-id", &chunked.index.id);
    insert_header(res.headers_mut(), "cache-control", "public, max-age=31536000, immutable");
    if let Some(policy) = site_policy {
        apply_site_policy_headers(res.headers_mut(), policy, request_origin, false);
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

    let bytes = decode_asset_bytes_with_metadata(&asset.data, Some(&asset.metadata))
        .map_err(|msg| (StatusCode::UNPROCESSABLE_ENTITY, msg.to_string()))?;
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
            if let Some(media_src) = media_prewarm_src(&row, &tx_sig) {
                schedule_media_prewarm(Arc::clone(&state), media_src);
            }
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
    kind: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
    fresh: Option<String>,
}

fn should_refresh_head(state: &AppState, key: &str) -> bool {
    let now = Instant::now();
    let mut map = state
        .head_refresh_at
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(last) = map.get(key)
        && now.saturating_duration_since(*last) < HEAD_REFRESH_THROTTLE
    {
        return false;
    }
    map.insert(key.to_string(), now);
    true
}

fn persist_discovered_solana_rows(
    cache: &CacheStore,
    pda: &str,
    discovered: Vec<(String, Value, Option<String>, Option<i64>)>,
) {
    for (tx_sig, row, signer, block_time) in discovered {
        let row_json = serde_json::to_string(&row).unwrap_or_else(|_| "{}".to_string());
        let record = DurableRowRecord {
            network: NetworkMode::Solana.as_str().to_string(),
            dbroot: String::new(),
            table_name: pda.to_string(),
            tx_id: tx_sig,
            signer,
            block_time,
            row_json: row_json.clone(),
        };
        let _ = cache.record_durable_row(&record, pda, &row_json);
    }
}

fn build_solana_table_payload(
    pda: &str,
    kind_filter: Option<&str>,
    before_cursor: Option<&str>,
    limit: usize,
    records: &[DurableRowRecord],
    include_index_fields: bool,
) -> (Value, usize) {
    let mut rows = Vec::with_capacity(records.len());
    let mut signatures = Vec::new();
    let mut seen_sigs = HashSet::new();

    for rec in records {
        let parsed_row = serde_json::from_str::<Value>(&rec.row_json).ok();
        if include_index_fields {
            let candidate = Some(rec.tx_id.trim())
                .filter(|s| is_valid_solana_signature(s))
                .or_else(|| {
                    parsed_row
                        .as_ref()
                        .and_then(|v| v.get("__txSignature"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| is_valid_solana_signature(s))
                });
            if let Some(sig) = candidate
                && seen_sigs.insert(sig.to_string())
            {
                signatures.push(sig.to_string());
            }
        }
        if let Some(row) = parsed_row {
            rows.push(row);
        }
    }

    let row_count = rows.len();
    let next_cursor: Option<String> = if row_count >= limit {
        rows.last()
            .and_then(|v| v.get("__txSignature"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                records
                    .last()
                    .map(|r| r.tx_id.trim())
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
    } else {
        None
    };

    let payload = if include_index_fields {
        json!({
            "tablePda": pda,
            "signatures": signatures,
            "total": signatures.len(),
            "cached": true,
            "before": before_cursor,
            "nextCursor": next_cursor,
            "kind": kind_filter,
            "count": row_count,
            "limit": limit,
            "rows": rows,
        })
    } else {
        json!({
            "tablePda": pda,
            "cached": true,
            "before": before_cursor,
            "nextCursor": next_cursor,
            "kind": kind_filter,
            "count": row_count,
            "limit": limit,
            "rows": rows,
        })
    };
    (payload, row_count)
}

fn spawn_solana_head_refresh(
    state: Arc<AppState>,
    pda: String,
    page_key: String,
    limit: usize,
    include_index_fields: bool,
) {
    if !should_refresh_head(&state, &page_key) {
        return;
    }
    tokio::spawn(async move {
        let state_ref = Arc::clone(&state);
        let pda_ref = pda.clone();
        let page_key_ref = page_key.clone();
        let _ = state
            .inflight_head_refresh
            .run(&page_key, move || async move {
                let known: HashSet<String> = state_ref
                    .cache
                    .list_durable_rows("solana", "", &pda_ref, limit)
                    .map(|recs| recs.into_iter().map(|r| r.tx_id).collect())
                    .unwrap_or_default();
                let Ok(discovered) = state_ref
                    .chain
                    .fetch_recent_solana_table_rows(&pda_ref, limit.min(100), &known)
                    .await
                else {
                    return;
                };
                if discovered.is_empty() {
                    return;
                }
                persist_discovered_solana_rows(&state_ref.cache, &pda_ref, discovered);
                if let Ok(records) = state_ref
                    .cache
                    .list_durable_rows("solana", "", &pda_ref, limit)
                {
                    let (payload, _) = build_solana_table_payload(
                        &pda_ref,
                        None,
                        None,
                        limit,
                        &records,
                        include_index_fields,
                    );
                    if let Ok(bytes) = serde_json::to_vec(&payload) {
                        let _ = state_ref.cache.write_unless_denied(
                            CacheEntryType::Rows,
                            &pda_ref,
                            &page_key_ref,
                            &bytes,
                        );
                    }
                }
            })
            .await;
    });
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
    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let kind_filter = query
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let before_cursor = query
        .before
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let page_key = match (&kind_filter, &before_cursor) {
        (Some(k), Some(b)) => format!("solana:{pda}:kind={k}:before={b}:limit={limit}"),
        (Some(k), None) => format!("solana:{pda}:kind={k}:limit={limit}"),
        (None, Some(b)) => format!("solana:{pda}:before={b}:limit={limit}"),
        (None, None) => format!("solana:{pda}:limit={limit}"),
    };

    // L1 memory or L2 disk head-page hit: trigger throttled background refresh on BOTH tiers!
    if !fresh {
        match state.cache.get_blob(CacheEntryType::Rows, &pda, &page_key) {
            Ok(Some(ReadOutcome::Found(bytes))) => {
                if let Ok(parsed) = serde_json::from_slice::<Value>(&bytes)
                    && parsed.get("cached").is_some()
                    && parsed.get("before").is_some()
                    && parsed.get("nextCursor").is_some()
                {
                    let row_count = parsed
                        .get("rows")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    let _ = state.verified.record_table_page_scan(
                        VerifiedIngestChain::IngestSolana,
                        row_count,
                        row_count,
                        row_count == limit,
                    );
                    if kind_filter.is_none() && before_cursor.is_none() {
                        spawn_solana_head_refresh(
                            Arc::clone(&state),
                            pda,
                            page_key,
                            limit,
                            false,
                        );
                    }
                    return Json(parsed).into_response();
                }
            }
            Err(CacheError::Blocked451(reason)) => return blocked_451_response(&pda, &reason),
            _ => {}
        }
    }

    let existing = match state.cache.list_durable_rows("solana", "", &pda, limit) {
        Ok(r) => r,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    let known: HashSet<String> = existing.iter().map(|r| r.tx_id.clone()).collect();
    if let Ok(discovered) = state
        .chain
        .fetch_recent_solana_table_rows(&pda, limit, &known)
        .await
    {
        persist_discovered_solana_rows(&state.cache, &pda, discovered);
    }

    match state
        .cache
        .list_durable_rows_filtered("solana", "", &pda, kind_filter.as_deref(), limit)
    {
        Ok(records) => {
            let (payload, row_count) = build_solana_table_payload(
                &pda,
                kind_filter.as_deref(),
                before_cursor.as_deref(),
                limit,
                &records,
                false,
            );
            let _ = state.verified.record_table_page_scan(
                VerifiedIngestChain::IngestSolana,
                records.len(),
                row_count,
                records.len() == limit,
            );
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = state
                    .cache
                    .write_unless_denied(CacheEntryType::Rows, &pda, &page_key, &bytes);
            }
            Json(payload).into_response()
        }
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn solana_table_index_handler(
    State(state): State<Arc<AppState>>,
    Path(pda): Path<String>,
    Query(query): Query<RowsQuery>,
) -> Response {
    if !is_valid_solana_pubkey(&pda) {
        return json_error(StatusCode::BAD_REQUEST, "invalid table PDA");
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 10_000);
    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let kind_filter = query
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let page_key = match &kind_filter {
        Some(k) => format!("solana:{pda}:index:kind={k}:limit={limit}"),
        None => format!("solana:{pda}:index:limit={limit}"),
    };

    if !fresh {
        match state.cache.get_blob(CacheEntryType::Rows, &pda, &page_key) {
            Ok(Some(ReadOutcome::Found(bytes))) => {
                if let Ok(parsed) = serde_json::from_slice::<Value>(&bytes)
                    && parsed.get("signatures").and_then(Value::as_array).is_some()
                {
                    let row_count = parsed
                        .get("rows")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    let _ = state.verified.record_table_page_scan(
                        VerifiedIngestChain::IngestSolana,
                        row_count,
                        row_count,
                        row_count == limit,
                    );
                    if kind_filter.is_none() {
                        spawn_solana_head_refresh(Arc::clone(&state), pda, page_key, limit, true);
                    }
                    return Json(parsed).into_response();
                }
            }
            Err(CacheError::Blocked451(reason)) => return blocked_451_response(&pda, &reason),
            _ => {}
        }
    }

    let existing = match state.cache.list_durable_rows("solana", "", &pda, limit) {
        Ok(r) => r,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    let known: HashSet<String> = existing.iter().map(|r| r.tx_id.clone()).collect();
    if let Ok(discovered) = state
        .chain
        .fetch_recent_solana_table_rows(&pda, limit.min(100), &known)
        .await
    {
        persist_discovered_solana_rows(&state.cache, &pda, discovered);
    }

    match state
        .cache
        .list_durable_rows_filtered("solana", "", &pda, kind_filter.as_deref(), limit)
    {
        Ok(records) => {
            let (payload, row_count) = build_solana_table_payload(
                &pda,
                kind_filter.as_deref(),
                None,
                limit,
                &records,
                true,
            );
            let _ = state.verified.record_table_page_scan(
                VerifiedIngestChain::IngestSolana,
                records.len(),
                row_count,
                records.len() == limit,
            );
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = state
                    .cache
                    .write_unless_denied(CacheEntryType::Rows, &pda, &page_key, &bytes);
            }
            Json(payload).into_response()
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

// ---- Structured Query (`POST /v1/query`, `GET /v1/query/stats`) & Blockzilla Backfill ----

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RangeFilterBody {
    min: Option<u64>,
    max: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignedRangeFilterBody {
    min: Option<i64>,
    max: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct V1QueryRequest {
    writers: Option<Vec<String>>,
    tables: Option<Vec<String>>,
    ref_keys: Option<Vec<String>>,
    instructions: Option<Vec<String>>,
    kinds: Option<Vec<String>>,
    slot_range: Option<RangeFilterBody>,
    block_time_range: Option<SignedRangeFilterBody>,
    sort: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
    include_metadata: Option<bool>,
}

async fn v1_query_handler(
    State(state): State<Arc<AppState>>,
    Json(req): Json<V1QueryRequest>,
) -> Response {
    let started = Instant::now();
    if let Some(ref sr) = req.slot_range
        && let (Some(min), Some(max)) = (sr.min, sr.max)
        && min > max
    {
        return json_error(StatusCode::BAD_REQUEST, "slotRange.min cannot exceed slotRange.max");
    }
    if let Some(ref btr) = req.block_time_range
        && let (Some(min), Some(max)) = (btr.min, btr.max)
        && min > max
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "blockTimeRange.min cannot exceed blockTimeRange.max",
        );
    }
    let sort_asc = match req.sort.as_deref() {
        None | Some("slot_desc") => false,
        Some("slot_asc") => true,
        Some(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "sort must be \"slot_desc\" or \"slot_asc\"",
            );
        }
    };
    let offset = match req.cursor.as_deref() {
        None | Some("") => 0,
        Some(raw) => match raw.parse::<usize>() {
            Ok(v) => v,
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "invalid cursor"),
        },
    };
    let clean_vec = |v: Option<Vec<String>>| -> Vec<String> {
        v.unwrap_or_default()
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .take(64)
            .collect()
    };
    let filter = RefQueryFilter {
        writers: clean_vec(req.writers),
        tables: clean_vec(req.tables),
        ref_keys: clean_vec(req.ref_keys),
        instructions: clean_vec(req.instructions),
        kinds: clean_vec(req.kinds),
        slot_min: req.slot_range.as_ref().and_then(|r| r.min),
        slot_max: req.slot_range.as_ref().and_then(|r| r.max),
        block_time_min: req.block_time_range.as_ref().and_then(|r| r.min),
        block_time_max: req.block_time_range.as_ref().and_then(|r| r.max),
        sort_asc,
        limit: req.limit.unwrap_or(50).clamp(1, 200),
        offset,
        include_metadata: req.include_metadata.unwrap_or(false),
    };

    match state.cache.query_ref_index(&filter) {
        Ok((items, next_cursor)) => Json(json!({
            "items": items,
            "count": items.len(),
            "nextCursor": next_cursor,
            "tookMs": u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
        }))
        .into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn v1_query_stats_handler(State(state): State<Arc<AppState>>) -> Response {
    match state.cache.ref_index_stats() {
        Ok(stats) => Json(stats).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn admin_blockzilla_backfill_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<BackfillRequest>,
) -> Response {
    if authenticate_admin_header(state.config.admin_token.as_deref(), &headers).is_none() {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if req.max_blocks == 0 || req.max_blocks > 500_000 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "maxBlocks must be between 1 and 500000",
        );
    }
    let mgr = Arc::clone(&state.blockzilla_backfill);
    let cache = Arc::clone(&state.cache);
    let result = tokio::task::spawn_blocking(move || mgr.run_epoch_backfill(&cache, &req)).await;
    match result {
        Ok(Ok(report)) => Json(json!({ "ok": true, "report": report })).into_response(),
        Ok(Err(msg)) if msg.contains("already running") => json_error(StatusCode::CONFLICT, msg),
        Ok(Err(msg)) if msg.contains("requires building") => {
            json_error(StatusCode::NOT_IMPLEMENTED, msg)
        }
        Ok(Err(msg)) => json_error(StatusCode::BAD_GATEWAY, msg),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn admin_blockzilla_backfill_status_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if authenticate_admin_header(state.config.admin_token.as_deref(), &headers).is_none() {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    Json(state.blockzilla_backfill.snapshot()).into_response()
}

// ---- Stream-to-Disk Media (`GET /media/{id}`), Pre-Warm, Dedup (`GET /dedup/{sha256}`), and In-Process TPU ----

async fn assemble_patch_media_to_disk(
    state: &Arc<AppState>,
    patch_sig: &str,
    patch: IqSessionPatchV1,
    max_bytes: usize,
) -> Result<MediaDiskRecord, MediaError> {
    // 1. Fast path: read base session from verified NVMe staged chunks + selective RPC fallback,
    //    overlaying `patch.patches` onto missing/unlanded indices (ignoring rejectedUnlanded for
    //    patched indices) and requiring all 0..total_chunks to be present.
    if let Some(staged) = state
        .chain
        .try_read_verified_staged_media_with_patches(
            &patch.base_sig,
            Some(&patch.patches),
            Some(patch.total_chunks),
        )
        .await
    {
        let cache = Arc::clone(&state.cache);
        let id_for_disk = patch_sig.to_string();
        let expected_sha = patch.sha256.clone();
        let mime_override = patch.mime.clone();
        let filename = patch.filename.clone();
        let chunk_read_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let chunk_read_failed_bg = Arc::clone(&chunk_read_failed);
        let streamed = tokio::task::spawn_blocking(move || {
            stream_media_chunks_to_disk_verified(
                &cache,
                NetworkMode::Solana.as_str(),
                &id_for_disk,
                (0..staged.total_chunks).map(|i| {
                    staged.read_verified_chunk(i).inspect_err(|_| {
                        chunk_read_failed_bg.store(true, Ordering::Relaxed);
                    })
                }),
                max_bytes,
                Some(&expected_sha),
                mime_override.as_deref(),
                filename,
            )
        })
        .await
        .map_err(|e| {
            MediaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("stream join: {e}"))
        })?;
        if streamed.is_ok() || !chunk_read_failed.load(Ordering::Relaxed) {
            return streamed;
        }
        state.chain.record_staged_stream_tamper_fallback();
    }

    // 2. Fallback: assemble base session from SQLite `session_chunks` / RPC + `patch.patches`.
    let sess = match state
        .chain
        .prepare_solana_patched_media_source(&patch.base_sig, &patch.patches, patch.total_chunks)
        .await
    {
        ReadOutcome::Found(s) => s,
        ReadOutcome::PermanentMiss => {
            return Err(MediaError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "base session incomplete or not found for iq-session-patch-v1",
            ));
        }
        ReadOutcome::TransientError(err) => {
            return Err(MediaError::new(
                StatusCode::BAD_GATEWAY,
                format!("could not read base session: {err}"),
            ));
        }
    };

    let cache = Arc::clone(&state.cache);
    let id_for_disk = patch_sig.to_string();
    let expected_sha = patch.sha256;
    let mime_override = patch.mime;
    let filename = patch.filename;
    let patch_map = patch.patches;
    tokio::task::spawn_blocking(move || {
        stream_media_chunks_to_disk_verified(
            &cache,
            NetworkMode::Solana.as_str(),
            &id_for_disk,
            (0..sess.total_chunks).map(|i| {
                if let Some(patched) = patch_map.get(&i) {
                    return Ok(patched.clone());
                }
                let idx = u32::try_from(i).map_err(|_| {
                    MediaError::new(StatusCode::BAD_GATEWAY, "session chunk index overflow")
                })?;
                cache
                    .read_session_chunk(&sess.session_pda, &sess.writer_pubkey, idx)
                    .map_err(|e| {
                        MediaError::new(
                            StatusCode::BAD_GATEWAY,
                            format!("read session chunk: {e}"),
                        )
                    })?
                    .ok_or_else(|| {
                        MediaError::new(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            format!("missing base session chunk {i}"),
                        )
                    })
            }),
            max_bytes,
            Some(&expected_sha),
            mime_override.as_deref(),
            filename,
        )
    })
    .await
    .map_err(|e| MediaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("stream join: {e}")))?
}

fn chunk0_may_be_patch_manifest(chunk0: &str) -> bool {
    let trimmed = chunk0.trim_start();
    if trimmed.starts_with('{') {
        return true;
    }
    let Some(rest) = trimmed.strip_prefix("data:") else {
        return false;
    };
    let prefix_len = rest.len().min(64);
    let prefix = rest[..prefix_len].to_ascii_lowercase();
    prefix.starts_with("application/json") || prefix.starts_with("application/octet-stream")
}

async fn try_parse_disk_record_patch_manifest(
    rec: &MediaDiskRecord,
    patch_sig: &str,
) -> Option<Result<IqSessionPatchV1, MediaError>> {
    if rec.byte_length == 0
        || usize::try_from(rec.byte_length).unwrap_or(usize::MAX) > MAX_PATCH_MANIFEST_BYTES
    {
        return None;
    }
    let bin_path = rec.bin_path.clone();
    let patch_sig = patch_sig.to_string();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file = std::fs::File::open(&bin_path).ok()?;
        let mut head = [0u8; 64];
        let n = file.read(&mut head).ok()?;
        let head_str = std::str::from_utf8(&head[..n]).ok()?.trim_start();
        if !head_str.starts_with('{') {
            return None;
        }
        let raw_bytes = std::fs::read(&bin_path).ok()?;
        if raw_bytes.len() > MAX_PATCH_MANIFEST_BYTES {
            return None;
        }
        let raw_text = String::from_utf8(raw_bytes).ok()?;
        parse_session_patch_v1(&raw_text, &patch_sig)
    })
    .await
    .ok()
    .flatten()
}

pub(crate) async fn load_media_read_through(
    state: &Arc<AppState>,
    net: NetworkMode,
    id: &str,
) -> Result<MediaDiskRecord, MediaError> {
    let max_bytes = state.config.max_media_bytes();
    let max_mib = state.config.effective_max_media_mib();

    match state.cache.get_media_disk_entry(net.as_str(), id) {
        Ok(Some(rec)) => {
            if net == NetworkMode::Solana
                && let Some(patch_res) = try_parse_disk_record_patch_manifest(&rec, id).await
            {
                // Self-heal a previously cached raw patch JSON entry inside single-flight
                // `inflight_media` so concurrent requests coalesce onto one patch assembly
                // and atomically overwrite the cache entry with the verified patched binary.
                let _ = patch_res?;
            } else {
                if usize::try_from(rec.byte_length).unwrap_or(usize::MAX) > max_bytes {
                    return Err(MediaError::new(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!("media exceeds the {max_mib} MiB limit"),
                    ));
                }
                return Ok(rec);
            }
        }
        Err(CacheError::Blocked451(reason)) => {
            return Err(MediaError::new(
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                reason,
            ));
        }
        Ok(None) | Err(_) => {}
    }

    let flight_key = format!("{}:media:{id}", net.as_str());
    let state_ref = Arc::clone(state);
    let id_owned = id.to_string();

    let (result, _was_waiter) = state
        .inflight_media
        .run(&flight_key, move || async move {
            // Re-check disk inside leader in case a concurrent write just completed,
            // and self-heal if the cached entry is a raw `iq-session-patch-v1` manifest.
            if let Ok(Some(rec)) = state_ref.cache.get_media_disk_entry(net.as_str(), &id_owned) {
                if net == NetworkMode::Solana
                    && let Some(patch_res) =
                        try_parse_disk_record_patch_manifest(&rec, &id_owned).await
                {
                    let patch = patch_res?;
                    return assemble_patch_media_to_disk(&state_ref, &id_owned, patch, max_bytes)
                        .await;
                }
                return Ok(rec);
            }

            // 1. Solana fast-path: Verified Staged Ingest (0 getTransaction chunk reads,
            //    incremental streaming directly from verified staged chunks to disk with
            //    ZERO full-payload String/Vec concat peak).
            if net == NetworkMode::Solana
                && let Some(staged) = state_ref
                    .chain
                    .try_read_verified_staged_media(&id_owned)
                    .await
            {
                let session_dir = staged.session_dir.clone();
                if staged.total_chunks > 0 && staged.total_chunks <= MAX_PATCH_MANIFEST_CHUNKS {
                    let staged_for_patch = staged.clone();
                    let assembled = tokio::task::spawn_blocking(move || -> Option<String> {
                        let first = staged_for_patch.read_verified_chunk(0).ok()?;
                        if !chunk0_may_be_patch_manifest(&first)
                            || first.len() > MAX_PATCH_MANIFEST_BYTES
                        {
                            return None;
                        }
                        let mut buf = String::with_capacity(first.len());
                        buf.push_str(&first);
                        for i in 1..staged_for_patch.total_chunks {
                            let chunk = staged_for_patch.read_verified_chunk(i).ok()?;
                            if buf.len().saturating_add(chunk.len()) > MAX_PATCH_MANIFEST_BYTES {
                                return None;
                            }
                            buf.push_str(&chunk);
                        }
                        Some(buf)
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some(raw_text) = assembled
                        && let Some(patch_res) = parse_session_patch_v1(&raw_text, &id_owned)
                    {
                        let patch = patch_res?;
                        let patched = assemble_patch_media_to_disk(
                            &state_ref,
                            &id_owned,
                            patch,
                            max_bytes,
                        )
                        .await?;
                        let _ = tokio::fs::remove_dir_all(&session_dir).await;
                        return Ok(patched);
                    }
                }

                let cache = Arc::clone(&state_ref.cache);
                let id_for_disk = id_owned.clone();
                let staged_for_stream = staged.clone();
                let chunk_read_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let chunk_read_failed_bg = Arc::clone(&chunk_read_failed);
                let streamed = tokio::task::spawn_blocking(move || {
                    stream_media_chunks_to_disk(
                        &cache,
                        net.as_str(),
                        &id_for_disk,
                        (0..staged_for_stream.total_chunks).map(|i| {
                            staged_for_stream.read_verified_chunk(i).inspect_err(|_| {
                                chunk_read_failed_bg.store(true, Ordering::Relaxed);
                            })
                        }),
                        max_bytes,
                    )
                })
                .await
                .map_err(|e| {
                    MediaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("stream join: {e}"))
                })?;
                if streamed.is_ok() {
                    let _ = tokio::fs::remove_dir_all(&session_dir).await;
                    return streamed;
                }
                if chunk_read_failed.load(Ordering::Relaxed) {
                    state_ref.chain.record_staged_stream_tamper_fallback();
                } else {
                    return streamed;
                }
            }

            // 2. Canonical chain read -> O(1) RAM chunk streaming for Solana session_pda
            //    (0 RPC when chunks are already indexed by Blockzilla R2), or direct stream-to-disk
            //    for inline code_in, send_code linked lists, and EVM assets.
            if net == NetworkMode::Solana {
                match state_ref.chain.prepare_solana_media_source(&id_owned).await {
                    ReadOutcome::Found(SolanaMediaSource::Session(sess)) => {
                        if sess.total_chunks > 0 && sess.total_chunks <= MAX_PATCH_MANIFEST_CHUNKS {
                            let cache = Arc::clone(&state_ref.cache);
                            let sess_for_patch = sess.clone();
                            let assembled = tokio::task::spawn_blocking(move || -> Option<String> {
                                let first = cache
                                    .read_session_chunk(
                                        &sess_for_patch.session_pda,
                                        &sess_for_patch.writer_pubkey,
                                        0,
                                    )
                                    .ok()??;
                                if !chunk0_may_be_patch_manifest(&first)
                                    || first.len() > MAX_PATCH_MANIFEST_BYTES
                                {
                                    return None;
                                }
                                let mut buf = String::with_capacity(first.len());
                                buf.push_str(&first);
                                for i in 1..sess_for_patch.total_chunks {
                                    let idx = u32::try_from(i).ok()?;
                                    let chunk = cache
                                        .read_session_chunk(
                                            &sess_for_patch.session_pda,
                                            &sess_for_patch.writer_pubkey,
                                            idx,
                                        )
                                        .ok()??;
                                    if buf.len().saturating_add(chunk.len())
                                        > MAX_PATCH_MANIFEST_BYTES
                                    {
                                        return None;
                                    }
                                    buf.push_str(&chunk);
                                }
                                Some(buf)
                            })
                            .await
                            .ok()
                            .flatten();
                            if let Some(raw_text) = assembled
                                && let Some(patch_res) =
                                    parse_session_patch_v1(&raw_text, &id_owned)
                            {
                                let patch = patch_res?;
                                return assemble_patch_media_to_disk(
                                    &state_ref,
                                    &id_owned,
                                    patch,
                                    max_bytes,
                                )
                                .await;
                            }
                        }

                        let cache = Arc::clone(&state_ref.cache);
                        let id_for_disk = id_owned.clone();
                        let sess_for_stream = sess.clone();
                        let streamed = tokio::task::spawn_blocking(move || {
                            stream_media_chunks_to_disk(
                                &cache,
                                net.as_str(),
                                &id_for_disk,
                                (0..sess_for_stream.total_chunks).map(|i| {
                                    let idx = u32::try_from(i).map_err(|_| {
                                        MediaError::new(
                                            StatusCode::BAD_GATEWAY,
                                            "session chunk index overflow",
                                        )
                                    })?;
                                    cache
                                        .read_session_chunk(
                                            &sess_for_stream.session_pda,
                                            &sess_for_stream.writer_pubkey,
                                            idx,
                                        )
                                        .map_err(|e| {
                                            MediaError::new(
                                                StatusCode::BAD_GATEWAY,
                                                format!("read session chunk: {e}"),
                                            )
                                        })?
                                        .ok_or_else(|| {
                                            MediaError::new(
                                                StatusCode::BAD_GATEWAY,
                                                format!("missing session chunk {i}"),
                                            )
                                        })
                                }),
                                max_bytes,
                            )
                        })
                        .await
                        .map_err(|e| {
                            MediaError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                format!("stream join: {e}"),
                            )
                        })?;
                        return streamed;
                    }
                    ReadOutcome::Found(SolanaMediaSource::InlineOrAssembled(asset)) => {
                        if let Some(patch_res) = parse_session_patch_v1(&asset.data, &id_owned) {
                            let patch = patch_res?;
                            return assemble_patch_media_to_disk(
                                &state_ref,
                                &id_owned,
                                patch,
                                max_bytes,
                            )
                            .await;
                        }
                        let cache = Arc::clone(&state_ref.cache);
                        let id_for_disk = id_owned.clone();
                        return tokio::task::spawn_blocking(move || {
                            stream_media_to_disk(
                                &cache,
                                net.as_str(),
                                &id_for_disk,
                                &asset.data,
                                max_bytes,
                            )
                        })
                        .await
                        .map_err(|e| {
                            MediaError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                format!("stream join: {e}"),
                            )
                        })?;
                    }
                    ReadOutcome::PermanentMiss => {
                        return Err(MediaError::new(
                            StatusCode::NOT_FOUND,
                            "inscription not found",
                        ));
                    }
                    ReadOutcome::TransientError(err) => {
                        return Err(MediaError::new(
                            StatusCode::BAD_GATEWAY,
                            format!("could not read inscription: {err}"),
                        ));
                    }
                }
            }

            let asset = match state_ref.chain.read_asset(net, &id_owned, None).await {
                ReadOutcome::Found(a) => a,
                ReadOutcome::PermanentMiss => {
                    return Err(MediaError::new(
                        StatusCode::NOT_FOUND,
                        "inscription not found",
                    ));
                }
                ReadOutcome::TransientError(err) => {
                    return Err(MediaError::new(
                        StatusCode::BAD_GATEWAY,
                        format!("could not read inscription: {err}"),
                    ));
                }
            };

            let cache = Arc::clone(&state_ref.cache);
            let id_for_disk = id_owned.clone();
            tokio::task::spawn_blocking(move || {
                stream_media_to_disk(&cache, net.as_str(), &id_for_disk, &asset.data, max_bytes)
            })
            .await
            .map_err(|e| {
                MediaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("stream join: {e}"))
            })?
        })
        .await;

    result
}

fn schedule_media_prewarm(state: Arc<AppState>, id: String) {
    if !is_valid_solana_signature(&id) || state.cache.has_media_on_disk("solana", &id) {
        return;
    }
    match state.prewarm.try_enqueue(&id) {
        PrewarmEnqueue::StartNow => {
            state
                .metrics
                .prewarm_scheduled_total
                .fetch_add(1, Ordering::Relaxed);
            spawn_prewarm_worker(state, id);
        }
        PrewarmEnqueue::Queued => {
            state
                .metrics
                .prewarm_scheduled_total
                .fetch_add(1, Ordering::Relaxed);
        }
        PrewarmEnqueue::Dropped => {
            state
                .metrics
                .prewarm_dropped_total
                .fetch_add(1, Ordering::Relaxed);
        }
        PrewarmEnqueue::Skipped => {}
    }
}

fn spawn_prewarm_worker(state: Arc<AppState>, initial_id: String) {
    tokio::spawn(async move {
        let mut current = Some(initial_id);
        while let Some(id) = current {
            let flight_key = format!("solana:media:{id}");
            let (succeeded, skipped) = if state.cache.has_media_on_disk("solana", &id)
                || state.inflight_media.is_active(&flight_key).await
            {
                (false, true)
            } else {
                match load_media_read_through(&state, NetworkMode::Solana, &id).await {
                    Ok(_) => {
                        state
                            .metrics
                            .prewarm_completed_total
                            .fetch_add(1, Ordering::Relaxed);
                        (true, false)
                    }
                    Err(_) => (false, false),
                }
            };
            current = state.prewarm.finish_and_next(&id, succeeded, skipped);
        }
    });
}

async fn media_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<NetworkQuery>,
) -> Response {
    let net = match resolve_validated_tx_network(&state, &id, query.network.as_deref()) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let media = match load_media_read_through(&state, net, &id).await {
        Ok(rec) => rec,
        Err(err) => {
            if err.status == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS {
                return blocked_451_response(&id, &err.message);
            }
            return json_error(err.status, err.message);
        }
    };

    let Some(repr_digest) = rfc9530_sha256_digest_from_hex(&media.sha256) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "corrupt media digest");
    };
    let total_len = usize::try_from(media.byte_length).unwrap_or(usize::MAX);
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let parsed_range = parse_http_range(range_header, total_len);

    // 416 Range Not Satisfiable: Repr-Digest only, NO Content-Digest / X-IQ-Digest.
    if parsed_range == ParsedRange::Unsatisfiable {
        let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        apply_common_media_headers(res.headers_mut(), &media.mime, &repr_digest);
        insert_header(
            res.headers_mut(),
            "content-range",
            &format!("bytes */{}", media.byte_length),
        );
        insert_header(res.headers_mut(), "cache-control", "no-store");
        return res;
    }

    let etag = format!("\"sha256-{}\"", media.sha256);
    if parsed_range == ParsedRange::None
        && headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|inm| inm.trim() == etag)
    {
        let mut res = StatusCode::NOT_MODIFIED.into_response();
        insert_header(res.headers_mut(), "etag", &etag);
        return res;
    }

    let mut file = match tokio::fs::File::open(&media.bin_path).await {
        Ok(f) => f,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("open media: {err}")),
    };

    match parsed_range {
        ParsedRange::Valid { start, end } => {
            let start_u64 = u64::try_from(start).unwrap_or(0);
            let slice_len = u64::try_from(end.saturating_sub(start).saturating_add(1)).unwrap_or(0);
            if let Err(err) = file.seek(SeekFrom::Start(start_u64)).await {
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("seek media: {err}"));
            }
            let stream = ReaderStream::with_capacity(file.take(slice_len), 64 * 1024);
            let mut res = (StatusCode::PARTIAL_CONTENT, Body::from_stream(stream)).into_response();
            apply_common_media_headers(res.headers_mut(), &media.mime, &repr_digest);
            insert_header(
                res.headers_mut(),
                "content-range",
                &format!("bytes {start}-{end}/{}", media.byte_length),
            );
            insert_header(res.headers_mut(), "content-length", &slice_len.to_string());
            insert_header(
                res.headers_mut(),
                "cache-control",
                "public, max-age=31536000, immutable",
            );
            res
        }
        ParsedRange::None => {
            let stream = ReaderStream::with_capacity(file, 64 * 1024);
            let mut res = (StatusCode::OK, Body::from_stream(stream)).into_response();
            apply_common_media_headers(res.headers_mut(), &media.mime, &repr_digest);
            // Per RFC 9530 Section 3, emit Content-Digest and X-IQ-Digest ONLY on full 200 OK.
            insert_header(res.headers_mut(), "content-digest", &repr_digest);
            insert_header(
                res.headers_mut(),
                "x-iq-digest",
                &format!("sha256={}", media.sha256),
            );
            insert_header(res.headers_mut(), "etag", &etag);
            insert_header(
                res.headers_mut(),
                "content-length",
                &media.byte_length.to_string(),
            );
            insert_header(
                res.headers_mut(),
                "cache-control",
                "public, max-age=31536000, immutable",
            );
            res
        }
        ParsedRange::Unsatisfiable => StatusCode::RANGE_NOT_SATISFIABLE.into_response(),
    }
}

fn apply_common_media_headers(headers: &mut HeaderMap, mime: &str, repr_digest: &str) {
    insert_header(headers, "content-type", mime);
    insert_header(headers, "x-content-type-options", "nosniff");
    insert_header(headers, "content-security-policy", "default-src 'none'; sandbox");
    insert_header(headers, "accept-ranges", "bytes");
    insert_header(headers, "access-control-expose-headers", MEDIA_EXPOSE_HEADERS);
    insert_header(headers, "repr-digest", repr_digest);
}

async fn dedup_handler(
    State(state): State<Arc<AppState>>,
    Path(sha256): Path<String>,
    Query(query): Query<NetworkQuery>,
) -> Response {
    if !is_sha256_hex(&sha256) {
        let mut res = json_error(
            StatusCode::BAD_REQUEST,
            "invalid sha256 hex (expected 64 hexadecimal characters)",
        );
        insert_header(res.headers_mut(), "cache-control", "no-store");
        insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
        return res;
    }

    let net_filter = match query.network.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match parse_network(raw) {
            Ok(net) => Some(net.as_str()),
            Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
        },
        None => None,
    };

    match state.cache.lookup_dedup_entry(&sha256, net_filter) {
        Ok(Some(entry)) => {
            let mut res = (
                StatusCode::OK,
                Json(json!({
                    "found": true,
                    "txSig": entry.tx_sig,
                    "mime": entry.mime,
                    "byteLength": entry.byte_length,
                    "sha256": entry.sha256,
                    "network": entry.network,
                    "indexedAt": entry.indexed_at,
                })),
            )
                .into_response();
            insert_header(
                res.headers_mut(),
                "cache-control",
                "public, max-age=31536000, immutable",
            );
            insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
            res
        }
        Ok(None) => {
            let mut res = (StatusCode::NOT_FOUND, Json(json!({ "found": false }))).into_response();
            insert_header(res.headers_mut(), "cache-control", "no-store");
            insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
            res
        }
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn tpu_health_handler(State(state): State<Arc<AppState>>) -> Response {
    let Some(ref relay) = state.tpu else {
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
    insert_header(res.headers_mut(), "connection", "close");
    res
}

async fn tpu_blast_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(ref relay) = state.tpu else {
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

    let max_bytes = relay.max_body_bytes();
    if let Some(cl) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        && cl > max_bytes
    {
        return tpu_payload_too_large(format!(
            "request body size {cl} exceeds max_body_bytes {max_bytes}"
        ));
    }

    let raw_body = match axum::body::to_bytes(body, max_bytes).await {
        Ok(b) => b,
        Err(_) => {
            return tpu_payload_too_large(format!(
                "request body exceeds max_body_bytes {max_bytes}"
            ));
        }
    };

    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let (status, payload) = relay.blast(content_type, &raw_body).await;
    (status, Json(payload)).into_response()
}
