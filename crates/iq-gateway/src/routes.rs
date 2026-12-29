use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use iq_sender::http::{handle_tpu_blast, handle_tpu_health, handle_tpu_rpc, read_bounded_body};
use iq_sender::sink::{
    HANDOFF_MAX_BATCH, HANDOFF_MAX_BODY_BYTES, HandoffBatchPayload, HandoffResponsePayload,
    StageSink, StageableChunk,
};
use iq_sender::tpu::TpuRelay;
use iq_sender::tx_filter::{ChunkStageStore, TxAllowlistFilter, ValidatedTx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::auth::{authenticate_admin_header, authenticate_handoff_header};
use crate::blockzilla::{BackfillRequest, BlockzillaBackfillManager};
use crate::cache::{
    CacheEntryType, CacheError, CacheStore, MediaDiskRecord, ReadOutcome, RefIndexRecord,
    RefQueryFilter,
};
use crate::chain::{
    ChainAsset, ChainClient, decode_asset_bytes, decode_asset_bytes_with_metadata,
    is_iqgit_blob_metadata,
};
use crate::config::{
    GatewayConfig, NetworkMode, is_valid_evm_tx_hash, is_valid_solana_signature, parse_network,
    resolve_network_for_id,
};
use crate::inflight::InflightFetches;
use crate::media::{MediaError, MediaPrewarmQueue, decode_inline_data_url};
use crate::metrics::{GatewayMetrics, server_timing_middleware};
pub use crate::routes_sns::{extract_request_sns_host_label, extract_sns_host_label};
use crate::routes_torrent::TorrentResolveError;
use crate::site::{
    ParsedRange, SiteManifest, classify_content_kind, escape_html, has_file_extension,
    is_safe_site_path, is_sha256_hex, is_svg_payload, mime_type_for_path, normalize_host_header,
    parse_http_range, parse_manifest, rfc9530_sha256_digest, sandbox_subdomain_label, sha256_etag,
    sniff_image_mime, verify_sha256, well_known_subpath,
};
use crate::site_chunked::{
    ChunkedSiteFile, MAX_CODE_IN_OBJECT_BYTES, SiteChunkError, SitePolicy, SpaFallbackRule,
    VerifiedObjectDiskCache, VerifiedSiteChunk, apply_site_policy_headers, decode_code_in_object,
    parse_site_policy, read_chunked_site_range, read_verified_site_chunk, verified_objects_dir,
};
use crate::sse::SseHub;
use crate::torrent::{BtPublicAddrResolver, BtRegistry, TorrentMeta};
use crate::ui;
use crate::verified::{
    SiteRequestDecisionInput, VerifiedControllers, VerifiedHostClass, VerifiedPathClass,
    VerifiedRangeOutcome, cache_control_value, csp_header_value,
};

const HANDOFF_MAX_INFLIGHT: usize = 16;

pub struct AppState {
    pub config: GatewayConfig,
    pub started_at: Instant,
    pub metrics: Arc<GatewayMetrics>,
    pub verified: Arc<VerifiedControllers>,
    pub cache: Arc<CacheStore>,
    pub chain: Arc<ChainClient>,
    pub http_client: reqwest::Client,
    pub inflight_assets: Arc<InflightFetches<ReadOutcome<ChainAsset>>>,
    pub inflight_media: Arc<InflightFetches<Result<MediaDiskRecord, MediaError>>>,
    pub inflight_torrent: Arc<InflightFetches<Result<Arc<TorrentMeta>, TorrentResolveError>>>,
    pub inflight_head_refresh: Arc<InflightFetches<()>>,
    pub inflight_evm_backfill: Arc<InflightFetches<()>>,
    pub head_refresh_at: std::sync::Mutex<HashMap<String, Instant>>,
    pub evm_backfill_abort_at: std::sync::Mutex<HashMap<String, Instant>>,
    pub sns_tls_miss_window: std::sync::Mutex<(Instant, u32)>,
    pub prewarm: Arc<MediaPrewarmQueue>,
    pub sse: Arc<SseHub>,
    pub stage_store: OnceLock<Arc<ChunkStageStore>>,
    stage_store_init_lock: tokio::sync::Mutex<()>,
    pub handoff_sem: Arc<Semaphore>,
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
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .pool_max_idle_per_host(32)
            .build()?;
        let inflight_assets = Arc::new(InflightFetches::new(Arc::clone(&metrics)));
        let inflight_media = Arc::new(InflightFetches::new(Arc::clone(&metrics)));
        let inflight_torrent = Arc::new(InflightFetches::new(Arc::clone(&metrics)));
        let inflight_head_refresh = Arc::new(InflightFetches::new(Arc::clone(&metrics)));
        let inflight_evm_backfill = Arc::new(InflightFetches::new(Arc::clone(&metrics)));
        let prewarm = Arc::new(MediaPrewarmQueue::new());
        let sse = Arc::new(SseHub::new(
            config.sse_max_per_table,
            config.sse_max_global,
            Arc::clone(&metrics),
        ));
        let stage_store = OnceLock::new();
        let tpu_sink: Option<Arc<dyn StageSink>> = match config.staged_chunk_dir.clone() {
            Some(dir) => {
                let store = Arc::new(ChunkStageStore::open(
                    dir,
                    config.tpu.stage_max_files,
                    config.tpu.stage_max_bytes,
                )?);
                let _ = stage_store.set(Arc::clone(&store));
                Some(store as Arc<dyn StageSink>)
            }
            None => None,
        };
        let tpu = TpuRelay::start(&config.tpu, tpu_sink, Arc::clone(&metrics.tpu))
            .await
            .map_err(std::io::Error::other)?;
        let verified_objects = Arc::new(
            VerifiedObjectDiskCache::new(
                verified_objects_dir(&config.cache_dir),
                config.site_chunk_cache_bytes,
            )
            .with_moderation(Arc::clone(&cache)),
        );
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
            http_client,
            inflight_assets,
            inflight_media,
            inflight_torrent,
            inflight_head_refresh,
            inflight_evm_backfill,
            head_refresh_at: std::sync::Mutex::new(HashMap::new()),
            evm_backfill_abort_at: std::sync::Mutex::new(HashMap::new()),
            sns_tls_miss_window: std::sync::Mutex::new((Instant::now(), 0)),
            prewarm,
            sse,
            stage_store,
            stage_store_init_lock: tokio::sync::Mutex::new(()),
            handoff_sem: Arc::new(Semaphore::new(HANDOFF_MAX_INFLIGHT)),
            tpu,
            verified_objects,
            blockzilla_backfill,
            bt_registry,
            bt_public_addr_resolver,
        }))
    }

    pub async fn get_or_open_stage_store(&self) -> Result<Arc<ChunkStageStore>, String> {
        if let Some(store) = self.stage_store.get() {
            return Ok(Arc::clone(store));
        }
        let _guard = self.stage_store_init_lock.lock().await;
        if let Some(store) = self.stage_store.get() {
            return Ok(Arc::clone(store));
        }
        let dir = self
            .config
            .staged_chunk_dir
            .clone()
            .unwrap_or_else(|| self.config.cache_dir.join("staged"));
        let max_files = self.config.tpu.stage_max_files;
        let max_bytes = self.config.tpu.stage_max_bytes;
        let dir_bg = dir.clone();
        let store = tokio::task::spawn_blocking(move || {
            ChunkStageStore::open(dir_bg, max_files, max_bytes)
        })
        .await
        .map_err(|e| format!("stage store open worker failed: {e}"))?
        .map_err(|e| format!("open stage store: {e}"))?;
        let store = Arc::new(store);
        self.chain.enable_stage_dir(dir);
        let _ = self.stage_store.set(Arc::clone(&store));
        Ok(store)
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
        .route(
            "/sns/tls-check",
            get(crate::routes_sns::sns_tls_check_handler),
        )
        .route(
            "/sns/{name}/pointer",
            get(crate::routes_sns::sns_pointer_handler),
        )
        .route(
            "/sns/{domain}/record",
            get(crate::routes_sns::sns_record_handler),
        )
        .route("/data/{id}", get(data_handler))
        .route("/meta/{id}", get(meta_handler))
        .route("/media/{id}", get(crate::routes_media::media_handler))
        .route(
            "/torrent/{sig}",
            get(crate::routes_torrent::torrent_handler)
                .head(crate::routes_torrent::torrent_handler),
        )
        .route(
            "/announce/{sig}",
            get(crate::routes_torrent::bt_announce_handler),
        )
        .route(
            "/bt/lookup/{info_hash}",
            get(crate::routes_torrent::bt_lookup_handler),
        )
        .route("/dedup/{sha256}", get(dedup_handler))
        .route("/tpu/blast", post(tpu_blast_handler))
        .route("/tpu/rpc", post(tpu_rpc_handler))
        .route("/tpu/handoff", post(tpu_handoff_handler))
        .route("/tpu/health", get(tpu_health_handler))
        .route("/img/{id}", get(img_handler))
        .route("/view/{id}", get(view_handler))
        .route(
            "/site/{sig}",
            get(site_root_handler).head(site_root_handler),
        )
        .route(
            "/site/{sig}/",
            get(site_root_handler).head(site_root_handler),
        )
        .route(
            "/site/{sig}/{*path}",
            get(site_path_handler).head(site_path_handler),
        )
        .route("/search", get(search_handler))
        .route("/v1/query", post(v1_query_handler))
        .route("/v1/query/stats", get(v1_query_stats_handler))
        .route(
            "/table/{pda}/notify",
            post(crate::routes_table::solana_notify_handler),
        )
        .route(
            "/table/{root}/{name}/notify",
            post(crate::routes_table::evm_notify_handler),
        )
        .route(
            "/table/{pda}/subscribe",
            get(crate::routes_table::solana_subscribe_handler),
        )
        .route(
            "/table/{root}/{name}/subscribe",
            get(crate::routes_table::evm_subscribe_handler),
        )
        .route(
            "/table/{pda}/rows",
            get(crate::routes_table::solana_rows_handler),
        )
        .route(
            "/table/{pda}/index",
            get(crate::routes_table::solana_table_index_handler),
        )
        .route(
            "/table/{pda}/slice",
            get(crate::routes_table::solana_slice_handler),
        )
        .route(
            "/table/{root}/{name}/rows",
            get(crate::routes_table::evm_rows_handler),
        )
        .route(
            "/gate/{table_pda}/check/{wallet}",
            get(crate::routes_table::solana_gate_handler),
        )
        .route(
            "/gate/{root}/{table}/check/{wallet}",
            get(crate::routes_table::evm_gate_handler),
        )
        .route(
            "/user/{address}/posts",
            get(crate::routes_user::user_posts_handler),
        )
        .route(
            "/user/{address}/profile",
            get(crate::routes_user::user_profile_handler),
        )
        .route(
            "/user/{address}/state",
            get(crate::routes_user::user_state_handler),
        )
        .route(
            "/user/{address}/sessions",
            get(crate::routes_user::user_sessions_handler),
        )
        .route("/cache/snapshot", get(cache_snapshot_handler))
        .route("/cache/manifest.json", get(cache_manifest_handler))
        .route("/cache/info", get(cache_info_handler))
        .route(
            "/admin/block-data",
            get(admin_list_blocked_handler).post(admin_block_data_handler),
        )
        .route("/admin/block-data/{id}", delete(admin_unblock_data_handler))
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
            crate::routes_sns::host_site_routing_middleware,
        ))
        .layer(middleware::from_fn(cors_preserving_site_policy))
        .layer(middleware::from_fn_with_state(
            metrics_for_mw,
            server_timing_middleware,
        ))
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
            "Authorization, Content-Type, Range, If-None-Match, X-Cache-Snapshot-Token, X-Iq-Handoff-Token",
        );
        return res;
    }
    let mut res = next.run(req).await;
    if res.headers().contains_key(header::CONTENT_RANGE) {
        res.headers_mut()
            .entry(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .or_insert(HeaderValue::from_static("Content-Range"));
    }
    let has_site_cors_policy = res
        .headers()
        .get(header::VARY)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("origin"));
    if !has_site_cors_policy
        && !res
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    {
        insert_header(res.headers_mut(), "access-control-allow-origin", "*");
    }
    res
}

pub(crate) fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

pub(crate) fn blocked_451_response(target_id: &str, reason: &str) -> Response {
    let mut res = (
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
        Json(json!({
            "error": "unavailable for legal reasons",
            "id": target_id,
            "reason": reason,
        })),
    )
        .into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

pub(crate) fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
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
    let host_str = normalize_host_header(headers.get(header::HOST).and_then(|v| v.to_str().ok()));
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

pub(crate) async fn load_asset_read_through(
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
    if !fresh && let Some(cached) = state.cache.get_blob(CacheEntryType::Data, id, &cache_key)? {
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
    let (outcome, _was_waiter) = match state
        .inflight_assets
        .run(&cache_key, move || async move {
            chain.read_asset(net, &id_owned, slot_hint).await
        })
        .await
    {
        Ok(pair) => pair,
        Err(_) => (
            ReadOutcome::TransientError("inflight asset fetch aborted".to_string()),
            false,
        ),
    };

    match &outcome {
        ReadOutcome::Found(asset) => {
            if let Ok(serialized) = serde_json::to_vec(asset) {
                state.cache.write_unless_denied(
                    CacheEntryType::Data,
                    id,
                    &cache_key,
                    &serialized,
                )?;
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
pub(crate) struct DataQuery {
    pub(crate) network: Option<String>,
    pub(crate) fresh: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct NetworkQuery {
    pub(crate) network: Option<String>,
}

pub(crate) fn allow_fresh_bypass(
    state: &AppState,
    net: NetworkMode,
    headers: &HeaderMap,
    fresh_param: Option<&str>,
) -> bool {
    if !matches!(fresh_param, Some("1" | "true")) {
        return false;
    }
    if net != NetworkMode::Solana {
        return true;
    }
    authenticate_admin_header(state.config.admin_token.as_deref(), headers).is_some()
}

pub(crate) fn resolve_validated_tx_network(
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
    #[serde(rename = "txHash", skip_serializing_if = "Option::is_none")]
    tx_hash: Option<&'a str>,
    chain: &'a str,
    data: &'a str,
    metadata: &'a str,
    signer: Option<&'a str>,
    block_time: Option<i64>,
    #[serde(rename = "blockTime")]
    block_time_camel: Option<i64>,
    slot: Option<u64>,
    #[serde(rename = "blockNumber", skip_serializing_if = "Option::is_none")]
    block_number: Option<u64>,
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

    let fresh = allow_fresh_bypass(&state, net, &headers, query.fresh.as_deref());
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
                tx_hash: net.is_evm().then_some(asset.id.as_str()),
                chain: &asset.chain,
                data: &asset.data,
                metadata: &asset.metadata,
                signer: asset.signer.as_deref(),
                block_time: asset.block_time,
                block_time_camel: asset.block_time,
                slot: asset.slot,
                block_number: if net.is_evm() { asset.slot } else { None },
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
            insert_header(
                res.headers_mut(),
                "content-type",
                "application/json; charset=utf-8",
            );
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
            let mut res = json_error(
                StatusCode::BAD_GATEWAY,
                format!("upstream rpc error: {err}"),
            );
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
    }
}

// ---- Universal Torrent Resolution, GET/HEAD /torrent/{sig}[.torrent], GET /announce/{sig}, GET /bt/lookup/{info_hash} ----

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
    let fresh = allow_fresh_bypass(&state, net, &headers, query.fresh.as_deref());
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
                    Err(CacheError::Blocked451(reason)) => {
                        return blocked_451_response(id, &reason);
                    }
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
                    let mut res = json_error(
                        StatusCode::BAD_GATEWAY,
                        format!("upstream rpc error: {err}"),
                    );
                    res.headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    return res;
                }
            }
        }
    };

    let raw_meta = serde_json::from_str::<Value>(&metadata_str)
        .unwrap_or_else(|_| Value::String(metadata_str.clone()));
    let raw_proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok());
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
        .or_else(|| raw_meta.get("handle"))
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
        .or_else(|| raw_meta.get("typeField"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("image/png");
    let attributes = raw_meta.get("attributes").cloned().unwrap_or_else(|| {
        json!([
            { "trait_type": "Storage", "value": "On-chain" },
            { "trait_type": "Protocol", "value": "IQLabs" }
        ])
    });
    let net_query = if net.is_evm() {
        format!("?network={}", net.as_str())
    } else {
        String::new()
    };
    let image_url = format!("{base_url}/img/{id}.png{net_query}");
    let external_url = format!("{base_url}/view/{id}{net_query}");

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
    insert_header(
        res.headers_mut(),
        "content-type",
        "application/json; charset=utf-8",
    );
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

    let fresh = allow_fresh_bypass(&state, net, &headers, query.fresh.as_deref());
    let outcome = match load_asset_read_through(&state, net, id, fresh).await {
        Ok(o) => o,
        Err(CacheError::Blocked451(reason)) => return blocked_451_response(id, &reason),
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let asset = match outcome {
        ReadOutcome::Found(a) => a,
        ReadOutcome::PermanentMiss => return json_error(StatusCode::NOT_FOUND, "image not found"),
        ReadOutcome::TransientError(err) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("upstream rpc error: {err}"),
            );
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

    let fresh = allow_fresh_bypass(&state, net, &headers, query.fresh.as_deref());
    let outcome = match load_asset_read_through(&state, net, id, fresh).await {
        Ok(o) => o,
        Err(CacheError::Blocked451(reason)) => return blocked_451_response(id, &reason),
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let asset = match outcome {
        ReadOutcome::Found(a) => a,
        ReadOutcome::PermanentMiss => {
            return json_error(StatusCode::NOT_FOUND, "inscription not found");
        }
        ReadOutcome::TransientError(err) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("upstream rpc error: {err}"),
            );
        }
    };

    let net_query = if net.is_evm() {
        format!("?network={}", net.as_str())
    } else {
        String::new()
    };

    if net.is_evm() {
        let decoded = unwrap_image_envelope(decode_asset_bytes(&asset.data));
        if sniff_image_mime(&decoded).is_some() {
            let mut res = StatusCode::FOUND.into_response();
            insert_header(
                res.headers_mut(),
                "location",
                &format!("/img/{id}{net_query}"),
            );
            insert_header(res.headers_mut(), "cache-control", "no-store");
            return res;
        }
    }

    let raw_proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok());
    let (verified_state, safe_proto) = match state.verified.evaluate_view_console(raw_proto) {
        Ok(pair) => pair,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };

    let safe_host = normalize_host_header(headers.get(header::HOST).and_then(|v| v.to_str().ok()))
        .unwrap_or_else(|| "gateway.iqlabs.dev".to_string());
    let base_url = format!("{safe_proto}://{safe_host}");
    let safe_id = escape_html(&asset.id);
    let safe_chain = escape_html(&asset.chain);
    let safe_signer = escape_html(asset.signer.as_deref().unwrap_or("-"));
    let safe_preview = escape_html(&asset.data);
    let safe_base_url = escape_html(&base_url);
    let safe_net_query = escape_html(&net_query);

    let html = format!(
        "<!DOCTYPE html>\n\
<html lang=\"en\">\n\
<head>\n\
<meta charset=\"utf-8\"/>\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"/>\n\
<title>IQ Gateway Viewer - {safe_id}</title>\n\
<meta property=\"og:title\" content=\"IQ Gateway Inscription\"/>\n\
<meta property=\"og:url\" content=\"{safe_base_url}/view/{safe_id}{safe_net_query}\"/>\n\
<meta property=\"og:image\" content=\"{safe_base_url}/img/{safe_id}{safe_net_query}\"/>\n\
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
    insert_header(
        res.headers_mut(),
        "content-type",
        "text/html; charset=utf-8",
    );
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

pub(crate) async fn serve_site_request(
    state: &Arc<AppState>,
    method: &Method,
    headers: &HeaderMap,
    sig: &str,
    raw_path: &str,
    query: &HashMap<String, String>,
) -> Response {
    let net =
        match resolve_validated_tx_network(state, sig, query.get("network").map(String::as_str)) {
            Ok(n) => n,
            Err(resp) => return resp,
        };

    let normalized_req_path = format!("/{}", raw_path.trim_start_matches('/'));
    if let Some(sub_path) = well_known_subpath(&normalized_req_path) {
        return handle_well_known(state, headers, &sub_path).await;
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
            let mut params = Vec::new();
            if let Some(v) = query.get("v") {
                params.push(format!("v={v}"));
            }
            if net.is_evm() {
                params.push(format!("network={}", net.as_str()));
            }
            if !params.is_empty() {
                location.push('?');
                location.push_str(&params.join("&"));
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
    let is_file_extension_path = has_file_extension(trimmed_path);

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
                    if !is_file_extension_path
                        && let Some(idx_entry) = manifest.files.get(&manifest.index_path)
                    {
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
        } else if !is_file_extension_path && let Some(ref fb) = manifest.fallback {
            let fb_path = manifest
                .fallback_path
                .clone()
                .unwrap_or_else(|| manifest.index_path.clone());
            (fb.clone(), fb_path, false, true)
        } else if !is_file_extension_path
            && manifest.version == 1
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

    let mime = mime_type_for_path(&serve_path);

    // PR #40 Verified Chunked /site File Streaming (HTTP 200 / 206 / 416 / 422 + HEAD).
    if let Some(ref chunked) = target_entry.chunked {
        let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
        let mut res =
            serve_chunked_site_file(state, sig, method, range_header, net, chunked, mime).await;
        if let Some(ref policy) = site_policy {
            let is_svg = mime == "image/svg+xml";
            apply_site_policy_headers(res.headers_mut(), policy, request_origin, is_svg);
            if !res.status().is_success() {
                insert_header(res.headers_mut(), "cache-control", "no-store");
            }
        }
        return res;
    }

    let file_asset = match load_asset_read_through(state, net, &target_entry.id, false).await {
        Ok(ReadOutcome::Found(a)) => a,
        Ok(ReadOutcome::PermanentMiss) => {
            return json_error(StatusCode::NOT_FOUND, "manifest target file not found");
        }
        Ok(ReadOutcome::TransientError(err)) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("upstream rpc error: {err}"),
            );
        }
        Err(CacheError::Blocked451(reason)) => {
            return blocked_451_response(&target_entry.id, &reason);
        }
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let bytes = match decode_asset_bytes_with_metadata(&file_asset.data, Some(&file_asset.metadata))
    {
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
        ParsedRange::Unsatisfiable => Some((
            asset_size_i64.saturating_add(1),
            asset_size_i64.saturating_add(2),
        )),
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
        insert_header(
            res.headers_mut(),
            "cross-origin-resource-policy",
            "cross-origin",
        );
        return res;
    }

    let full_repr_digest = rfc9530_sha256_digest(&bytes);
    let etag = sha256_etag(&bytes);
    let is_svg = content_kind == crate::verified::VerifiedContentKind::ContentSvg;

    if let ParsedRange::Valid { start, end } = parsed_range {
        let Some(slice) = bytes.get(start..=end) else {
            let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            insert_header(
                res.headers_mut(),
                "content-range",
                &format!("bytes */{}", bytes.len()),
            );
            insert_header(res.headers_mut(), "cache-control", "no-store");
            insert_header(
                res.headers_mut(),
                "cross-origin-resource-policy",
                "cross-origin",
            );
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
        insert_header(
            res.headers_mut(),
            "cross-origin-resource-policy",
            "cross-origin",
        );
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
        return res;
    }

    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|inm| inm.trim() == etag)
    {
        let mut res = StatusCode::NOT_MODIFIED.into_response();
        insert_header(res.headers_mut(), "etag", &etag);
        insert_header(
            res.headers_mut(),
            "cross-origin-resource-policy",
            "cross-origin",
        );
        if let Some(ref policy) = site_policy {
            apply_site_policy_headers(res.headers_mut(), policy, request_origin, is_svg);
        }
        return res;
    }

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
    insert_header(
        res.headers_mut(),
        "cross-origin-resource-policy",
        "cross-origin",
    );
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

async fn fetch_site_object(
    state: &AppState,
    net: NetworkMode,
    obj_id: String,
) -> Result<Option<String>, SiteChunkError> {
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
}

pub(crate) async fn read_site_bytes(
    state: &AppState,
    net: NetworkMode,
    file: &ChunkedSiteFile,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, SiteChunkError> {
    if end.saturating_sub(start) >= 4 * 1024 * 1024 {
        return Err(SiteChunkError::new(
            StatusCode::RANGE_NOT_SATISFIABLE,
            "buffered site read exceeds 4 MiB",
        ));
    }
    read_chunked_site_range(file, start, end, Some(&state.verified_objects), |obj_id| {
        fetch_site_object(state, net, obj_id)
    })
    .await
}

pub(crate) async fn read_site_chunk(
    state: &AppState,
    net: NetworkMode,
    file: &ChunkedSiteFile,
    chunk_idx: usize,
) -> Result<VerifiedSiteChunk, SiteChunkError> {
    read_verified_site_chunk(file, chunk_idx, Some(&state.verified_objects), |obj_id| {
        fetch_site_object(state, net, obj_id)
    })
    .await
}

fn site_window_end(file: &ChunkedSiteFile, start: u64, end: u64) -> u64 {
    let size = file.chunk_bytes as u64;
    end.min(start.saturating_add(size - 1 - start % size))
}

async fn serve_chunked_site_file(
    state: &Arc<AppState>,
    manifest_id: &str,
    method: &Method,
    range_header: Option<&str>,
    net: NetworkMode,
    chunked: &ChunkedSiteFile,
    mime: &str,
) -> Response {
    let error_response = |mut res: Response| {
        insert_header(res.headers_mut(), "cache-control", "no-store");
        insert_header(
            res.headers_mut(),
            "cross-origin-resource-policy",
            "cross-origin",
        );
        res
    };
    if chunked.bytes == 0 || !(1..=MAX_CODE_IN_OBJECT_BYTES).contains(&chunked.chunk_bytes) {
        return error_response(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid chunked site descriptor",
        ));
    }
    let total_len = usize::try_from(chunked.bytes).unwrap_or(usize::MAX);
    let (start, end, is_partial) = match parse_http_range(range_header, total_len) {
        ParsedRange::Unsatisfiable => {
            let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            insert_header(
                res.headers_mut(),
                "content-range",
                &format!("bytes */{}", chunked.bytes),
            );
            return error_response(res);
        }
        ParsedRange::Valid { start, end } if *method != Method::HEAD => {
            (start as u64, end as u64, true)
        }
        _ => (0, chunked.bytes.saturating_sub(1), false),
    };
    let byte_len = end - start + 1;
    let mut res = if *method == Method::HEAD {
        StatusCode::OK.into_response()
    } else {
        let first_end = if byte_len <= MAX_CODE_IN_OBJECT_BYTES as u64 {
            end
        } else {
            site_window_end(chunked, start, end)
        };
        let first = match read_site_bytes(state, net, chunked, start, first_end).await {
            Ok(bytes) => bytes,
            Err(err) if err.status == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS => {
                return error_response(blocked_451_response(&chunked.index.id, &err.message));
            }
            Err(err) => return error_response(json_error(err.status, err.message)),
        };
        if first_end == end {
            let digest = rfc9530_sha256_digest(&first);
            let mut res = first.into_response();
            insert_header(res.headers_mut(), "content-digest", &digest);
            if !is_partial {
                insert_header(res.headers_mut(), "repr-digest", &digest);
            }
            res
        } else {
            let tail = stream::try_unfold(
                (
                    Arc::clone(state),
                    manifest_id.to_owned(),
                    chunked.clone(),
                    first_end + 1,
                ),
                move |(state, manifest_id, file, offset)| async move {
                    if offset > end {
                        return Ok::<_, std::io::Error>(None);
                    }
                    if !matches!(state.cache.is_blocked(&manifest_id), Ok(None)) {
                        return Err(std::io::Error::other("site manifest no longer available"));
                    }
                    let last = site_window_end(&file, offset, end);
                    let bytes = read_site_bytes(&state, net, &file, offset, last)
                        .await
                        .map_err(|err| std::io::Error::other(err.message))?;
                    Ok(Some((bytes, (state, manifest_id, file, last + 1))))
                },
            );
            Body::from_stream(stream::once(async move { Ok(first) }).chain(tail)).into_response()
        }
    };
    insert_header(res.headers_mut(), "content-type", mime);
    insert_header(res.headers_mut(), "content-length", &byte_len.to_string());
    insert_header(res.headers_mut(), "accept-ranges", "bytes");
    if is_partial {
        *res.status_mut() = StatusCode::PARTIAL_CONTENT;
        insert_header(
            res.headers_mut(),
            "content-range",
            &format!("bytes {start}-{end}/{}", chunked.bytes),
        );
    }
    insert_header(res.headers_mut(), "x-content-type-options", "nosniff");
    insert_header(
        res.headers_mut(),
        "cross-origin-resource-policy",
        "cross-origin",
    );
    insert_header(res.headers_mut(), "x-iq-verified", "true");
    insert_header(res.headers_mut(), "x-iq-resolved-id", &chunked.index.id);
    insert_header(
        res.headers_mut(),
        "cache-control",
        "public, max-age=31536000, immutable",
    );
    res
}

fn legacy_magnet_manifest(asset: &ChainAsset) -> Option<Value> {
    let metadata: Value = serde_json::from_str(&asset.metadata).ok()?;
    match (
        metadata.get("filename")?.as_str()?,
        metadata.get("filetype")?.as_str()?,
    ) {
        ("forever-magnet-manifest.json", "text/plain")
        | (
            "forever-magnet-web-seed.json" | "forever-magnet-torrent-site.json",
            "application/json",
        ) => {
            let raw = decode_code_in_object(&asset.data).ok()?;
            serde_json::from_slice(&raw).ok()
        }
        _ => None,
    }
}

pub(crate) async fn load_site_manifest(
    state: &AppState,
    net: NetworkMode,
    sig: &str,
) -> Result<SiteManifest, (StatusCode, String)> {
    let manifest_key = format!("{}:{sig}", net.as_str());
    if let Ok(Some(ReadOutcome::Found(bytes))) =
        state
            .cache
            .get_blob(CacheEntryType::Site, sig, &manifest_key)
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
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("upstream rpc error: {err}"),
            ));
        }
        Err(CacheError::Blocked451(reason)) => {
            return Err((StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS, reason));
        }
        Err(err) => return Err((StatusCode::INTERNAL_SERVER_ERROR, err.to_string())),
    };

    let bytes = decode_asset_bytes_with_metadata(&asset.data, Some(&asset.metadata))
        .map_err(|msg| (StatusCode::UNPROCESSABLE_ENTITY, msg.to_string()))?;
    let raw_json: Value = serde_json::from_slice(&bytes)
        .ok()
        .or_else(|| legacy_magnet_manifest(&asset))
        .ok_or_else(|| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "manifest is not valid JSON".to_string(),
            )
        })?;
    let manifest =
        parse_manifest(&raw_json).map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;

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
    match state
        .cache
        .search_catalog(q, query.kind.as_deref(), query.network.as_deref(), limit)
    {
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

// ---- /cache/snapshot, /cache/manifest.json, /cache/info ----

async fn cache_snapshot_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let Some(admin) = authenticate_admin_header(state.config.admin_token.as_deref(), &headers)
    else {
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
            insert_header(
                res.headers_mut(),
                "content-type",
                "application/json; charset=utf-8",
            );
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
    let Some(admin) = authenticate_admin_header(state.config.admin_token.as_deref(), &headers)
    else {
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
        Ok(entry) => {
            state.bt_registry.remove_by_sig(target);
            (
                StatusCode::CREATED,
                Json(json!({ "ok": true, "blocked": entry })),
            )
                .into_response()
        }
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn admin_unblock_data_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(admin) = authenticate_admin_header(state.config.admin_token.as_deref(), &headers)
    else {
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
        return json_error(
            StatusCode::BAD_REQUEST,
            "slotRange.min cannot exceed slotRange.max",
        );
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

    let net_filter = match query
        .network
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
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
    handle_tpu_health(state.tpu.as_deref())
}

async fn tpu_blast_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    handle_tpu_blast(state.tpu.as_deref(), &headers, body).await
}

async fn tpu_rpc_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    handle_tpu_rpc(state.tpu.as_deref(), &headers, body).await
}

async fn tpu_handoff_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(expected_token) = state.config.handoff_token.as_deref() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "handoff endpoint is disabled (configure IQ_HANDOFF_TOKEN to enable)",
        );
    };
    if !authenticate_handoff_header(expected_token, &headers) {
        return json_error(StatusCode::UNAUTHORIZED, "invalid or missing handoff token");
    }

    let Ok(_permit) = Arc::clone(&state.handoff_sem).try_acquire_owned() else {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "handoff saturated: too many concurrent requests",
        );
    };

    if let Some(ct) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        let media_type = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !media_type.is_empty() && media_type != "application/json" {
            return json_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported Content-Type: expected application/json",
            );
        }
    }

    let raw_body = match read_bounded_body(&headers, body, HANDOFF_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(msg) => {
            let mut res = json_error(StatusCode::PAYLOAD_TOO_LARGE, msg);
            res.headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("close"));
            return res;
        }
    };

    let parsed: HandoffBatchPayload = match serde_json::from_slice(&raw_body) {
        Ok(req) => req,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("invalid handoff JSON body: {e}"),
            );
        }
    };

    if parsed.transactions.is_empty() || parsed.transactions.len() > HANDOFF_MAX_BATCH {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "transactions batch must contain between 1 and {HANDOFF_MAX_BATCH} items (got {})",
                parsed.transactions.len()
            ),
        );
    }

    let mut rejected = 0usize;
    let mut decoded_entries: Vec<(String, Bytes)> = Vec::with_capacity(parsed.transactions.len());
    for item in parsed.transactions {
        match BASE64_STD.decode(item.raw_tx.trim()) {
            Ok(raw) => {
                decoded_entries.push((item.signature.trim().to_string(), Bytes::from(raw)));
            }
            Err(_) => {
                rejected += 1;
            }
        }
    }

    let filter = TxAllowlistFilter::default_iqlabs();
    let raws: Vec<Bytes> = decoded_entries.iter().map(|(_, r)| r.clone()).collect();
    let validations = if raws.len() >= 16 {
        match tokio::task::spawn_blocking(move || filter.validate_each(&raws)).await {
            Ok(v) => v,
            Err(e) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("transaction verification worker failed: {e}"),
                );
            }
        }
    } else {
        filter.validate_each(&raws)
    };

    let mut locally_verified: Vec<(Bytes, ValidatedTx)> = Vec::with_capacity(decoded_entries.len());
    let mut seen_sigs: HashSet<String> = HashSet::with_capacity(decoded_entries.len());
    for ((claimed_sig, raw), res) in decoded_entries.into_iter().zip(validations) {
        match res {
            Ok(validated) if validated.tx_sig_bs58 == claimed_sig => {
                if seen_sigs.insert(validated.tx_sig_bs58.clone()) {
                    locally_verified.push((raw, validated));
                }
            }
            _ => {
                rejected += 1;
            }
        }
    }

    if locally_verified.is_empty() {
        return (
            StatusCode::OK,
            Json(HandoffResponsePayload {
                rejected,
                ..HandoffResponsePayload::default()
            }),
        )
            .into_response();
    }

    let unique_sigs: Vec<String> = locally_verified
        .iter()
        .map(|(_, meta)| meta.tx_sig_bs58.clone())
        .collect();

    let confirmed_flags = match state.chain.check_confirmed_signatures(&unique_sigs).await {
        Ok(flags) => flags,
        Err(err) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("failed verifying transaction statuses via Solana RPC: {err}"),
            );
        }
    };

    let mut accepted = 0usize;
    let mut unconfirmed_signatures = Vec::new();
    let mut stage_items: Vec<StageableChunk> = Vec::new();
    for ((raw, meta), confirmed) in locally_verified.into_iter().zip(confirmed_flags) {
        if confirmed {
            accepted += 1;
            if let Some(post_chunk) = meta.post_chunk {
                stage_items.push(StageableChunk {
                    signature: meta.tx_sig_bs58,
                    raw_tx: raw,
                    post_chunk,
                });
            }
        } else {
            unconfirmed_signatures.push(meta.tx_sig_bs58);
        }
    }
    let unconfirmed = unconfirmed_signatures.len();

    let staged = if stage_items.is_empty() {
        0
    } else {
        let store = match state.get_or_open_stage_store().await {
            Ok(s) => s,
            Err(e) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed opening gateway stage store: {e}"),
                );
            }
        };
        let stats = match tokio::task::spawn_blocking(move || store.on_verified_batch(&stage_items))
            .await
        {
            Ok(s) => s,
            Err(e) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("chunk staging worker failed: {e}"),
                );
            }
        };
        if stats.staged > 0 {
            state
                .metrics
                .tpu
                .txs_staged_total
                .fetch_add(u64::try_from(stats.staged).unwrap_or(0), Ordering::Relaxed);
        }
        stats.staged
    };

    (
        StatusCode::OK,
        Json(HandoffResponsePayload {
            accepted,
            staged,
            unconfirmed,
            rejected,
            rpc_calls: 1,
            unconfirmed_signatures,
        }),
    )
        .into_response()
}
