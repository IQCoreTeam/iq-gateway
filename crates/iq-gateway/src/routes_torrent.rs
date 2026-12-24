use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::cache::{CacheEntryType, CacheError, MediaDiskRecord, ReadOutcome};
use crate::chain::ChainAsset;
use crate::config::NetworkMode;
use crate::media::{extract_media_data_url, parse_session_patch_v1, stream_media_to_disk};
use crate::routes::{
    AppState, DataQuery, allow_fresh_bypass, blocked_451_response, insert_header, json_error,
    load_asset_read_through, resolve_validated_tx_network,
};
use crate::routes_media::{load_media_read_through, try_parse_disk_record_patch_manifest};
use crate::site_chunked::{ChunkedSiteFile, parse_chunk_object_ref, parse_chunked_site_file};
use crate::torrent::{
    TorrentError, TorrentMeta, TorrentSource, build_torrent_meta_from_file, build_web_seed_urls,
    decode_manifest_json_bytes, derive_universal_torrent_filename,
    encode_bep19_torrent_with_announce, encode_tracker_announce_response, encode_tracker_failure,
    looks_like_forever_magnet_manifest, parse_and_verify_v7_manifest, parse_announce_info_hash,
    resolve_public_origin, safe_ascii_torrent_download_name,
};

#[derive(Debug, Clone)]
pub enum TorrentResolveError {
    Blocked451 {
        target: String,
        reason: String,
    },
    Http {
        status: StatusCode,
        message: String,
        no_store: bool,
    },
}

impl TorrentResolveError {
    fn http(status: StatusCode, message: impl Into<String>) -> Self {
        Self::Http {
            status,
            message: message.into(),
            no_store: false,
        }
    }

    fn bad_gateway_no_store(message: impl Into<String>) -> Self {
        Self::Http {
            status: StatusCode::BAD_GATEWAY,
            message: message.into(),
            no_store: true,
        }
    }

    fn into_response(self) -> Response {
        match self {
            Self::Blocked451 { target, reason } => blocked_451_response(&target, &reason),
            Self::Http {
                status,
                message,
                no_store,
            } => {
                let mut res = json_error(status, message);
                if no_store {
                    res.headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                }
                res
            }
        }
    }
}

fn check_sig_blocked(state: &AppState, target: &str) -> Result<(), TorrentResolveError> {
    match state.cache.is_blocked(target) {
        Ok(None) => Ok(()),
        Ok(Some(blocked)) => {
            state
                .metrics
                .moderation_blocked_451_total
                .fetch_add(1, Ordering::Relaxed);
            state.bt_registry.remove_by_sig(target);
            Err(TorrentResolveError::Blocked451 {
                target: target.to_string(),
                reason: blocked.reason,
            })
        }
        Err(err) => Err(TorrentResolveError::http(
            StatusCode::INTERNAL_SERVER_ERROR,
            err.to_string(),
        )),
    }
}

fn check_meta_blocked(state: &AppState, meta: &TorrentMeta) -> Result<(), TorrentResolveError> {
    for target in meta.moderation_sigs() {
        check_sig_blocked(state, target)?;
    }
    Ok(())
}

async fn build_universal_meta_from_disk_record(
    sig: &str,
    rec: MediaDiskRecord,
    raw_metadata: Option<String>,
) -> Result<Arc<TorrentMeta>, TorrentResolveError> {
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
    .map_err(|e| {
        TorrentResolveError::http(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("torrent hash join: {e}"),
        )
    })?
    .map_err(|e| {
        TorrentResolveError::http(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("failed to build torrent from media: {e}"),
        )
    })?;
    Ok(Arc::new(built))
}

async fn resolve_site_torrent(
    state: &Arc<AppState>,
    net: NetworkMode,
    sig: &str,
    root: &Value,
) -> Result<Arc<TorrentMeta>, TorrentResolveError> {
    const BLOCK_BYTES: usize = 256 * 1024;
    const MAX_INFO_BYTES: u64 = 4 * 1024 * 1024;
    let invalid = || {
        TorrentResolveError::http(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid chunked archive torrent metadata",
        )
    };
    let payload = root
        .pointer("/paths/payload.bin/chunked")
        .and_then(parse_chunked_site_file)
        .ok_or_else(invalid)?;
    if net != NetworkMode::Solana
        || payload.chunk_bytes != BLOCK_BYTES
        || root["bytes"].as_u64() != Some(payload.bytes)
        || root.pointer("/paths/payload.bin/id").is_some()
        || !root["sha256"]
            .as_str()
            .is_some_and(crate::site::is_sha256_hex)
    {
        return Err(invalid());
    }
    let torrent = &root["torrent"];
    let info_bytes = torrent["info_bytes"]
        .as_u64()
        .filter(|n| (1..=MAX_INFO_BYTES).contains(n))
        .ok_or_else(invalid)?;
    let hash = torrent["info_hash"].as_str().ok_or_else(invalid)?;
    let index = parse_chunk_object_ref(&torrent["index"]).ok_or_else(invalid)?;
    check_sig_blocked(state, &payload.index.id)?;
    check_sig_blocked(state, &index.id)?;
    let file = ChunkedSiteFile {
        version: 1,
        bytes: info_bytes,
        chunk_bytes: BLOCK_BYTES,
        index,
    };
    let info = crate::routes::read_site_bytes(state, net, &file, 0, info_bytes - 1)
        .await
        .map_err(|error| {
            if error.status == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS {
                TorrentResolveError::Blocked451 {
                    target: file.index.id.clone(),
                    reason: error.message,
                }
            } else {
                TorrentResolveError::http(error.status, error.message)
            }
        })?;
    let mut meta =
        TorrentMeta::from_site_info(sig, payload.bytes, hash, info).ok_or_else(invalid)?;
    meta.site_payload = Some(payload);
    meta.site_info_index_sig = Some(file.index.id);
    let meta = Arc::new(meta);
    check_meta_blocked(state, &meta)?;
    state.bt_registry.insert(Arc::clone(&meta));
    Ok(meta)
}

async fn resolve_torrent_meta_from_asset(
    state: &Arc<AppState>,
    net: NetworkMode,
    sig: &str,
    asset: &ChainAsset,
) -> Result<Arc<TorrentMeta>, TorrentResolveError> {
    let json_bytes_res = decode_manifest_json_bytes(&asset.data, Some(&asset.metadata));
    if let Ok(ref json_bytes) = json_bytes_res {
        if let Ok(root) = serde_json::from_slice::<Value>(json_bytes)
            && root["version"].as_u64() == Some(6)
        {
            return resolve_site_torrent(state, net, sig, &root).await;
        }
        match parse_and_verify_v7_manifest(json_bytes) {
            Ok(verified) => {
                let Some(meta) = TorrentMeta::from_verified_v7(sig, verified) else {
                    return Err(TorrentResolveError::http(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid verified info_hash hex",
                    ));
                };
                check_meta_blocked(state, &meta)?;
                let arc = Arc::new(meta);
                state.bt_registry.insert(Arc::clone(&arc));
                return Ok(arc);
            }
            Err(err) => {
                if !matches!(err, TorrentError::InvalidJson(_))
                    || looks_like_forever_magnet_manifest(json_bytes)
                {
                    return Err(TorrentResolveError::http(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        err.to_string(),
                    ));
                }
            }
        }
    }

    // General media fallback for regular IQ inscriptions (inline data URL, session patch, etc.).
    if parse_session_patch_v1(&asset.data, sig).is_some() {
        let rec = load_media_read_through(state, net, sig)
            .await
            .map_err(|err| TorrentResolveError::http(err.status, err.message))?;
        let arc =
            build_universal_meta_from_disk_record(sig, rec, Some(asset.metadata.clone())).await?;
        check_meta_blocked(state, &arc)?;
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
                TorrentResolveError::http(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("stream join: {e}"),
                )
            })?
            .map_err(|err| TorrentResolveError::http(err.status, err.message))?
        };
        let arc =
            build_universal_meta_from_disk_record(sig, rec, Some(asset.metadata.clone())).await?;
        check_meta_blocked(state, &arc)?;
        state.bt_registry.insert(Arc::clone(&arc));
        return Ok(arc);
    }

    Err(TorrentResolveError::http(
        StatusCode::UNPROCESSABLE_ENTITY,
        "inscription is neither a valid Forever Magnet v7 manifest nor a supported media payload",
    ))
}

async fn try_fetch_v7_from_bt_upstream(
    state: &Arc<AppState>,
    sig: &str,
    upstream_base: &str,
) -> Option<Arc<TorrentMeta>> {
    let url = format!("{}/data/{sig}", upstream_base.trim_end_matches('/'));
    let resp = state
        .http_client
        .get(&url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .ok()?;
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
    if check_meta_blocked(state, &meta).is_err() {
        return None;
    }
    let arc = Arc::new(meta);
    state.bt_registry.insert(Arc::clone(&arc));
    Some(arc)
}

async fn fetch_media_from_bt_upstream(
    state: &Arc<AppState>,
    net: NetworkMode,
    sig: &str,
    upstream_base: &str,
) -> Result<MediaDiskRecord, TorrentResolveError> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;

    let max_bytes = state.config.max_media_bytes();
    let url = format!("{}/media/{sig}", upstream_base.trim_end_matches('/'));
    let mut resp = state
        .http_client
        .get(&url)
        .timeout(Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| {
            TorrentResolveError::http(
                StatusCode::BAD_GATEWAY,
                format!("upstream media fetch: {e}"),
            )
        })?;

    if !resp.status().is_success() {
        let code = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        return Err(TorrentResolveError::http(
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
        .map_err(|e| {
            TorrentResolveError::http(StatusCode::BAD_GATEWAY, format!("prepare media write: {e}"))
        })?;

    let mut file = tokio::fs::File::create(&target.bin_tmp_path)
        .await
        .map_err(|e| {
            TorrentResolveError::http(StatusCode::BAD_GATEWAY, format!("create tmp media: {e}"))
        })?;
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;

    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        TorrentResolveError::http(StatusCode::BAD_GATEWAY, format!("read upstream media: {e}"))
    })? {
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        if usize::try_from(total_bytes).unwrap_or(usize::MAX) > max_bytes {
            let _ = tokio::fs::remove_file(&target.bin_tmp_path).await;
            return Err(TorrentResolveError::http(
                StatusCode::PAYLOAD_TOO_LARGE,
                "upstream media exceeds configured max_media_mib",
            ));
        }
        hasher.update(&chunk);
        if let Err(e) = file.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(&target.bin_tmp_path).await;
            return Err(TorrentResolveError::http(
                StatusCode::BAD_GATEWAY,
                format!("write tmp media: {e}"),
            ));
        }
    }
    if let Err(e) = file.flush().await {
        let _ = tokio::fs::remove_file(&target.bin_tmp_path).await;
        return Err(TorrentResolveError::http(
            StatusCode::BAD_GATEWAY,
            format!("flush tmp media: {e}"),
        ));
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
                CacheError::Blocked451(reason) => TorrentResolveError::Blocked451 {
                    target: sig.to_string(),
                    reason,
                },
                other => TorrentResolveError::http(
                    StatusCode::BAD_GATEWAY,
                    format!("commit media: {other}"),
                ),
            }
        })
}

async fn resolve_torrent_meta_uncached(
    state: &Arc<AppState>,
    net: NetworkMode,
    sig: &str,
    fresh: bool,
) -> Result<Arc<TorrentMeta>, TorrentResolveError> {
    check_sig_blocked(state, sig)?;

    if !fresh && let Some(cached) = state.bt_registry.get_by_sig(sig) {
        check_meta_blocked(state, &cached)?;
        return Ok(cached);
    }

    // 1. If already cached as a streamed media file on disk (e.g. large SolTube MP4 / GGUF),
    //    stream SHA-1 piece hashes directly from disk with zero chain reads and O(1) RAM.
    if !fresh && let Ok(Some(rec)) = state.cache.get_media_disk_entry(net.as_str(), sig) {
        let needs_patch_heal = net == NetworkMode::Solana
            && try_parse_disk_record_patch_manifest(&rec, sig)
                .await
                .is_some();
        if !needs_patch_heal {
            let arc = build_universal_meta_from_disk_record(sig, rec, None).await?;
            check_meta_blocked(state, &arc)?;
            state.bt_registry.insert(Arc::clone(&arc));
            return Ok(arc);
        }
    }

    // 2. Check Data blob cache before hitting RPC so cached manifests and inline assets resolve locally.
    let cache_key = format!("{}:{sig}", net.as_str());
    if !fresh && let Ok(Some(cached)) = state.cache.get_blob(CacheEntryType::Data, sig, &cache_key)
    {
        match cached {
            ReadOutcome::Found(bytes) => {
                if let Ok(asset) = serde_json::from_slice::<ChainAsset>(&bytes) {
                    return resolve_torrent_meta_from_asset(state, net, sig, &asset).await;
                }
            }
            ReadOutcome::PermanentMiss => {
                return Err(TorrentResolveError::http(
                    StatusCode::NOT_FOUND,
                    "asset not found",
                ));
            }
            ReadOutcome::TransientError(err) => {
                return Err(TorrentResolveError::bad_gateway_no_store(format!(
                    "upstream rpc error: {err}"
                )));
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
                            return Err(TorrentResolveError::http(err.status, err.message));
                        }
                    }
                };
                let arc = build_universal_meta_from_disk_record(sig, rec, peek.metadata).await?;
                check_meta_blocked(state, &arc)?;
                state.bt_registry.insert(Arc::clone(&arc));
                return Ok(arc);
            }
            ReadOutcome::PermanentMiss => {
                return Err(TorrentResolveError::http(
                    StatusCode::NOT_FOUND,
                    "asset not found",
                ));
            }
            ReadOutcome::TransientError(err) => {
                if let Some(ref upstream) = state.config.bt_upstream_gateway {
                    if let Some(meta) = try_fetch_v7_from_bt_upstream(state, sig, upstream).await {
                        return Ok(meta);
                    }
                    let rec = fetch_media_from_bt_upstream(state, net, sig, upstream).await?;
                    let arc = build_universal_meta_from_disk_record(sig, rec, None).await?;
                    check_meta_blocked(state, &arc)?;
                    state.bt_registry.insert(Arc::clone(&arc));
                    return Ok(arc);
                }
                return Err(TorrentResolveError::bad_gateway_no_store(format!(
                    "upstream rpc error: {err}"
                )));
            }
            ReadOutcome::Found(_) => {}
        }
    }

    // 4. Small/inline/linked/EVM asset read-through (handles Forever Magnet v7 manifests and inline media).
    let outcome = match load_asset_read_through(state, net, sig, fresh).await {
        Ok(o) => o,
        Err(CacheError::Blocked451(reason)) => {
            return Err(TorrentResolveError::Blocked451 {
                target: sig.to_string(),
                reason,
            });
        }
        Err(err) => {
            return Err(TorrentResolveError::http(
                StatusCode::INTERNAL_SERVER_ERROR,
                err.to_string(),
            ));
        }
    };

    let asset = match outcome {
        ReadOutcome::Found(asset) => asset,
        ReadOutcome::PermanentMiss => {
            return Err(TorrentResolveError::http(
                StatusCode::NOT_FOUND,
                "asset not found",
            ));
        }
        ReadOutcome::TransientError(err) => {
            return Err(TorrentResolveError::bad_gateway_no_store(format!(
                "upstream rpc error: {err}"
            )));
        }
    };

    resolve_torrent_meta_from_asset(state, net, sig, &asset).await
}

async fn resolve_torrent_meta(
    state: &Arc<AppState>,
    net: NetworkMode,
    sig: &str,
    fresh: bool,
) -> Result<Arc<TorrentMeta>, Response> {
    if let Err(err) = check_sig_blocked(state, sig) {
        return Err(err.into_response());
    }

    if !fresh && let Some(cached) = state.bt_registry.get_by_sig(sig) {
        return match check_meta_blocked(state, &cached) {
            Ok(()) => Ok(cached),
            Err(err) => Err(err.into_response()),
        };
    }

    let flight_key = format!("{}:torrent:{sig}:fresh={fresh}", net.as_str());
    let state_ref = Arc::clone(state);
    let sig_owned = sig.to_string();
    let res = match state
        .inflight_torrent
        .run(&flight_key, move || async move {
            resolve_torrent_meta_uncached(&state_ref, net, &sig_owned, fresh).await
        })
        .await
    {
        Ok((val, _)) => val,
        Err(_) => Err(TorrentResolveError::bad_gateway_no_store(
            "inflight torrent metadata resolution aborted",
        )),
    };

    let meta = res.map_err(TorrentResolveError::into_response)?;
    if let Err(err) = check_meta_blocked(state, &meta) {
        return Err(err.into_response());
    }
    Ok(meta)
}

pub(crate) async fn torrent_handler(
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

    let fresh = allow_fresh_bypass(&state, net, &headers, query.fresh.as_deref());
    let meta = match resolve_torrent_meta(&state, net, sig, fresh).await {
        Ok(m) => m,
        Err(resp) => return resp,
    };

    let (primary_origin, normalized_host) = resolve_public_origin(
        headers.get("x-iq-host").and_then(|v| v.to_str().ok()),
        headers
            .get("x-forwarded-host")
            .and_then(|v| v.to_str().ok()),
        headers.get(header::HOST).and_then(|v| v.to_str().ok()),
        headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok()),
    );
    let web_seeds = match meta.source {
        TorrentSource::Media => build_web_seed_urls(
            &primary_origin,
            &normalized_host,
            &meta.source_sig,
            meta.length,
        ),
        TorrentSource::ChunkedSite => vec![format!(
            "{}{}",
            primary_origin,
            meta.source.path(&meta.source_sig)
        )],
    };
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

    insert_header(
        res.headers_mut(),
        "content-type",
        "application/x-bittorrent",
    );
    insert_header(res.headers_mut(), "content-length", &content_len);
    insert_header(
        res.headers_mut(),
        "content-disposition",
        &content_disposition,
    );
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
    insert_header(
        res.headers_mut(),
        "vary",
        "Host, X-IQ-Host, X-Forwarded-Host, X-Forwarded-Proto",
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

pub(crate) async fn bt_announce_handler(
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

    if check_sig_blocked(&state, &sig).is_err() {
        return tracker_bencode_response(encode_tracker_failure(
            "content unavailable for legal reasons",
        ));
    }

    let meta = match resolve_torrent_meta(&state, net, &sig, false).await {
        Ok(m) => m,
        Err(resp) => {
            if resp.status() == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS {
                return tracker_bencode_response(encode_tracker_failure(
                    "content unavailable for legal reasons",
                ));
            }
            return tracker_bencode_response(encode_tracker_failure(
                "could not resolve torrent metadata for signature",
            ));
        }
    };

    if check_meta_blocked(&state, &meta).is_err() {
        return tracker_bencode_response(encode_tracker_failure(
            "content unavailable for legal reasons",
        ));
    }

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

pub(crate) async fn bt_lookup_handler(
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

    if let Err(err) = check_meta_blocked(&state, &meta) {
        return err.into_response();
    }

    let mut res = (StatusCode::OK, Json(meta.to_lookup_response())).into_response();
    insert_header(res.headers_mut(), "cache-control", "no-store");
    res
}
