use std::io::SeekFrom;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::cache::{CacheError, MediaDiskRecord, ReadOutcome};
use crate::chain::SolanaMediaSource;
use crate::config::{NetworkMode, is_valid_solana_signature};
use crate::media::{
    IqSessionPatchV1, MAX_PATCH_MANIFEST_BYTES, MAX_PATCH_MANIFEST_CHUNKS, MediaError,
    PrewarmEnqueue, parse_session_patch_v1, sniff_media_mime, stream_media_chunks_to_disk,
    stream_media_chunks_to_disk_verified, stream_media_to_disk,
};
use crate::routes::{
    AppState, NetworkQuery, blocked_451_response, insert_header, json_error,
    load_asset_read_through, resolve_validated_tx_network,
};
use crate::site::{ParsedRange, parse_http_range, rfc9530_sha256_digest_from_hex};

const MEDIA_EXPOSE_HEADERS: &str =
    "Content-Digest, Repr-Digest, X-IQ-Digest, Content-Range, Content-Length, Accept-Ranges";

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
            MediaError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("stream join: {e}"),
            )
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
                        MediaError::new(StatusCode::BAD_GATEWAY, format!("read session chunk: {e}"))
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
    .map_err(|e| {
        MediaError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("stream join: {e}"),
        )
    })?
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

pub(crate) async fn try_parse_disk_record_patch_manifest(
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

    let (result, _was_waiter) = match state
        .inflight_media
        .run(&flight_key, move || async move {
            if let Ok(Some(rec)) = state_ref
                .cache
                .get_media_disk_entry(net.as_str(), &id_owned)
            {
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
                        let patched =
                            assemble_patch_media_to_disk(&state_ref, &id_owned, patch, max_bytes)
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
                    MediaError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("stream join: {e}"),
                    )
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

            if net == NetworkMode::Solana {
                match state_ref.chain.prepare_solana_media_source(&id_owned).await {
                    ReadOutcome::Found(SolanaMediaSource::Session(sess)) => {
                        if sess.total_chunks > 0 && sess.total_chunks <= MAX_PATCH_MANIFEST_CHUNKS {
                            let cache = Arc::clone(&state_ref.cache);
                            let sess_for_patch = sess.clone();
                            let assembled =
                                tokio::task::spawn_blocking(move || -> Option<String> {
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
                                    &state_ref, &id_owned, patch, max_bytes,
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
                                &state_ref, &id_owned, patch, max_bytes,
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

            let asset = match load_asset_read_through(&state_ref, net, &id_owned, false).await {
                Ok(ReadOutcome::Found(a)) => a,
                Ok(ReadOutcome::PermanentMiss) => {
                    return Err(MediaError::new(
                        StatusCode::NOT_FOUND,
                        "inscription not found",
                    ));
                }
                Ok(ReadOutcome::TransientError(err)) => {
                    return Err(MediaError::new(
                        StatusCode::BAD_GATEWAY,
                        format!("could not read inscription: {err}"),
                    ));
                }
                Err(CacheError::Blocked451(reason)) => {
                    return Err(MediaError::new(
                        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                        reason,
                    ));
                }
                Err(err) => {
                    return Err(MediaError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("cache error: {err}"),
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
                MediaError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("stream join: {e}"),
                )
            })?
        })
        .await
    {
        Ok(pair) => pair,
        Err(_) => {
            return Err(MediaError::new(
                StatusCode::BAD_GATEWAY,
                "inflight media fetch aborted",
            ));
        }
    };

    result
}

pub(crate) fn schedule_media_prewarm(state: Arc<AppState>, id: String) {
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

pub(crate) async fn media_handler(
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
        let mime = resolve_served_media_mime(&media).await;
        let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        apply_common_media_headers(res.headers_mut(), mime, &repr_digest);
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
        insert_header(
            res.headers_mut(),
            "cross-origin-resource-policy",
            "cross-origin",
        );
        return res;
    }

    let mime = resolve_served_media_mime(&media).await;
    let mut file = match tokio::fs::File::open(&media.bin_path).await {
        Ok(f) => f,
        Err(err) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("open media: {err}"),
            );
        }
    };

    match parsed_range {
        ParsedRange::Valid { start, end } => {
            let start_u64 = u64::try_from(start).unwrap_or(0);
            let slice_len = u64::try_from(end.saturating_sub(start).saturating_add(1)).unwrap_or(0);
            if let Err(err) = file.seek(SeekFrom::Start(start_u64)).await {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("seek media: {err}"),
                );
            }
            let stream = ReaderStream::with_capacity(file.take(slice_len), 64 * 1024);
            let mut res = (StatusCode::PARTIAL_CONTENT, Body::from_stream(stream)).into_response();
            apply_common_media_headers(res.headers_mut(), mime, &repr_digest);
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
            apply_common_media_headers(res.headers_mut(), mime, &repr_digest);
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

async fn resolve_served_media_mime(media: &MediaDiskRecord) -> &str {
    if media.mime.eq_ignore_ascii_case("application/octet-stream") && media.byte_length >= 4 {
        let mut head = [0u8; 4];
        if let Ok(mut file) = tokio::fs::File::open(&media.bin_path).await
            && file.read_exact(&mut head).await.is_ok()
        {
            return sniff_media_mime(&media.mime, &head);
        }
    }
    &media.mime
}

fn apply_common_media_headers(headers: &mut HeaderMap, mime: &str, repr_digest: &str) {
    insert_header(headers, "content-type", mime);
    insert_header(headers, "x-content-type-options", "nosniff");
    insert_header(
        headers,
        "content-security-policy",
        "default-src 'none'; sandbox",
    );
    insert_header(headers, "cross-origin-resource-policy", "cross-origin");
    insert_header(headers, "accept-ranges", "bytes");
    insert_header(
        headers,
        "access-control-expose-headers",
        MEDIA_EXPOSE_HEADERS,
    );
    insert_header(headers, "repr-digest", repr_digest);
}
