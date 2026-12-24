use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::cache::{CacheEntryType, CacheError, CacheStore, DurableRowRecord, ReadOutcome};
use crate::chain::{EvmBackfillError, NotifyVerification};
use crate::config::{
    MAX_NOTIFY_BODY_BYTES_HTTP, NetworkMode, is_valid_evm_address, is_valid_evm_tx_hash,
    is_valid_solana_pubkey, is_valid_solana_signature, parse_evm_network,
};
use crate::media::media_prewarm_src;
use crate::routes::{AppState, NetworkQuery, blocked_451_response, insert_header, json_error};
use crate::routes_media::schedule_media_prewarm;
use crate::verified::VerifiedIngestChain;

const HEAD_REFRESH_THROTTLE: Duration = Duration::from_secs(30);
const EVM_BACKFILL_ABORT_THROTTLE: Duration = Duration::from_secs(5 * 60);
const SLICE_MAX: usize = 50;
const SLICE_RPC_CONCURRENCY: usize = 8;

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

pub(crate) async fn solana_notify_handler(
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
            match record_solana_durable_row(&state.cache, &pda, &tx_sig, &row, signer, block_time) {
                Ok(()) => {}
                Err(CacheError::Blocked451(reason)) => {
                    return blocked_451_response(&tx_sig, &reason);
                }
                Err(err) => return json_error(StatusCode::SERVICE_UNAVAILABLE, err.to_string()),
            }
            state
                .cache
                .invalidate_prefix(CacheEntryType::Rows, &format!("solana:{pda}"));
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
            state
                .cache
                .invalidate_prefix(CacheEntryType::Rows, &format!("solana:{pda}"));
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
        NotifyVerification::TransientRpcError(msg) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("upstream rpc error: {msg}"),
        ),
    }
}

pub(crate) async fn evm_notify_handler(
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

    let net = match parse_evm_network(query.network.as_deref(), state.config.default_evm_network) {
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
            match state
                .cache
                .record_durable_row(&record, &format!("{root}/{name}"), &row_json)
            {
                Ok(()) => {}
                Err(CacheError::Blocked451(reason)) => {
                    return blocked_451_response(&tx_hash, &reason);
                }
                Err(err) => return json_error(StatusCode::SERVICE_UNAVAILABLE, err.to_string()),
            }
            let table_key = format!("{}:{root}:{name}", net.as_str());
            state
                .cache
                .invalidate_prefix(CacheEntryType::Rows, &table_key);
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
            state
                .cache
                .invalidate_prefix(CacheEntryType::Rows, &table_key);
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
        NotifyVerification::TransientRpcError(msg) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("upstream rpc error: {msg}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RowsQuery {
    network: Option<String>,
    kind: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
    fresh: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SliceQuery {
    sigs: Option<String>,
}

fn hydrate_durable_row(rec: &DurableRowRecord) -> Option<Value> {
    let mut row = serde_json::from_str::<Value>(&rec.row_json).ok()?;
    if let Value::Object(ref mut map) = row {
        map.entry("__txSignature")
            .or_insert_with(|| Value::String(rec.tx_id.clone()));
        if let Some(ref signer) = rec.signer {
            map.entry("__signer")
                .or_insert_with(|| Value::String(signer.clone()));
        }
        if let Some(bt) = rec.block_time {
            map.entry("__blockTime")
                .or_insert_with(|| Value::Number(bt.into()));
        }
    }
    Some(row)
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

fn record_solana_durable_row(
    cache: &CacheStore,
    pda: &str,
    tx_sig: &str,
    row: &Value,
    signer: Option<String>,
    block_time: Option<i64>,
) -> Result<(), CacheError> {
    let row_json = serde_json::to_string(row).unwrap_or_else(|_| "{}".to_string());
    let record = DurableRowRecord {
        network: NetworkMode::Solana.as_str().to_string(),
        dbroot: String::new(),
        table_name: pda.to_string(),
        tx_id: tx_sig.to_string(),
        signer,
        block_time,
        row_json: row_json.clone(),
    };
    cache.record_durable_row(&record, pda, &row_json)
}

fn persist_discovered_solana_rows(
    cache: &CacheStore,
    pda: &str,
    discovered: Vec<(String, Value, Option<String>, Option<i64>)>,
) {
    for (tx_sig, row, signer, block_time) in discovered {
        let _ = record_solana_durable_row(cache, pda, &tx_sig, &row, signer, block_time);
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
    if !should_refresh_head(&state, &pda) {
        return;
    }
    tokio::spawn(async move {
        let state_ref = Arc::clone(&state);
        let pda_ref = pda.clone();
        let page_key_ref = page_key.clone();
        let _ = state
            .inflight_head_refresh
            .run(&pda, move || async move {
                let known: HashSet<String> = state_ref
                    .cache
                    .list_durable_rows("solana", "", &pda_ref, limit.max(100))
                    .map(|recs| recs.into_iter().map(|r| r.tx_id).collect())
                    .unwrap_or_default();
                let Ok(discovered) = state_ref
                    .chain
                    .fetch_recent_solana_table_rows(&pda_ref, limit.min(100), None, &known)
                    .await
                else {
                    return;
                };
                if discovered.is_empty() {
                    return;
                }
                persist_discovered_solana_rows(&state_ref.cache, &pda_ref, discovered);
                state_ref
                    .cache
                    .invalidate_prefix(CacheEntryType::Rows, &format!("solana:{pda_ref}"));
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

async fn serve_solana_table_page(
    state: Arc<AppState>,
    pda: String,
    query: RowsQuery,
    include_index_fields: bool,
) -> Response {
    if !is_valid_solana_pubkey(&pda) {
        return json_error(StatusCode::BAD_REQUEST, "invalid table PDA");
    }
    let limit = if include_index_fields {
        query.limit.unwrap_or(100).clamp(1, 10_000)
    } else {
        query.limit.unwrap_or(50).clamp(1, 100)
    };
    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let kind_filter = query
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let before_cursor = if include_index_fields {
        None
    } else {
        query
            .before
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    let page_key = if include_index_fields {
        match &kind_filter {
            Some(k) => format!("solana:{pda}:index:kind={k}:limit={limit}"),
            None => format!("solana:{pda}:index:limit={limit}"),
        }
    } else {
        match (&kind_filter, &before_cursor) {
            (Some(k), Some(b)) => format!("solana:{pda}:kind={k}:before={b}:limit={limit}"),
            (Some(k), None) => format!("solana:{pda}:kind={k}:limit={limit}"),
            (None, Some(b)) => format!("solana:{pda}:before={b}:limit={limit}"),
            (None, None) => format!("solana:{pda}:limit={limit}"),
        }
    };

    if !fresh {
        match state.cache.get_blob(CacheEntryType::Rows, &pda, &page_key) {
            Ok(Some(ReadOutcome::Found(bytes))) => {
                if let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) {
                    let cache_shape_ok = if include_index_fields {
                        parsed.get("signatures").and_then(Value::as_array).is_some()
                    } else {
                        parsed.get("cached").is_some()
                            && parsed.get("before").is_some()
                            && parsed.get("nextCursor").is_some()
                    };
                    if cache_shape_ok {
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
                                include_index_fields,
                            );
                        }
                        return Json(parsed).into_response();
                    }
                }
            }
            Err(CacheError::Blocked451(reason)) => return blocked_451_response(&pda, &reason),
            _ => {}
        }
    }

    let known_limit = if before_cursor.is_none() {
        limit.max(100)
    } else {
        limit
    };
    let existing = match state.cache.list_durable_rows_filtered(
        "solana",
        "",
        &pda,
        None,
        before_cursor.as_deref(),
        known_limit,
    ) {
        Ok(r) => r,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    let known: HashSet<String> = existing.iter().map(|r| r.tx_id.clone()).collect();
    if let Ok(discovered) = state
        .chain
        .fetch_recent_solana_table_rows(&pda, limit.min(100), before_cursor.as_deref(), &known)
        .await
    {
        if before_cursor.is_none() {
            let mut map = state
                .head_refresh_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(pda.clone(), Instant::now());
        }
        persist_discovered_solana_rows(&state.cache, &pda, discovered);
    }

    match state.cache.list_durable_rows_filtered(
        "solana",
        "",
        &pda,
        kind_filter.as_deref(),
        before_cursor.as_deref(),
        limit,
    ) {
        Ok(records) => {
            let (payload, row_count) = build_solana_table_payload(
                &pda,
                kind_filter.as_deref(),
                before_cursor.as_deref(),
                limit,
                &records,
                include_index_fields,
            );
            let _ = state.verified.record_table_page_scan(
                VerifiedIngestChain::IngestSolana,
                records.len(),
                row_count,
                records.len() == limit,
            );
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ =
                    state
                        .cache
                        .write_unless_denied(CacheEntryType::Rows, &pda, &page_key, &bytes);
            }
            Json(payload).into_response()
        }
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(crate) async fn solana_rows_handler(
    State(state): State<Arc<AppState>>,
    Path(pda): Path<String>,
    Query(query): Query<RowsQuery>,
) -> Response {
    serve_solana_table_page(state, pda, query, false).await
}

pub(crate) async fn solana_table_index_handler(
    State(state): State<Arc<AppState>>,
    Path(pda): Path<String>,
    Query(query): Query<RowsQuery>,
) -> Response {
    serve_solana_table_page(state, pda, query, true).await
}

pub(crate) async fn solana_slice_handler(
    State(state): State<Arc<AppState>>,
    Path(pda): Path<String>,
    Query(query): Query<SliceQuery>,
) -> Response {
    if !is_valid_solana_pubkey(&pda) {
        return json_error(StatusCode::BAD_REQUEST, "invalid table PDA");
    }

    let Some(sigs_raw) = query
        .sigs
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "sigs query parameter required");
    };

    let raw_parts: Vec<&str> = sigs_raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if raw_parts.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "no signatures provided");
    }
    if raw_parts.len() > SLICE_MAX {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("max {SLICE_MAX} signatures per request"),
        );
    }

    let mut requested_sigs = Vec::with_capacity(raw_parts.len());
    let mut seen = HashSet::with_capacity(raw_parts.len());
    for part in raw_parts {
        if !is_valid_solana_signature(part) {
            return json_error(StatusCode::BAD_REQUEST, "invalid Solana signature");
        }
        if seen.insert(part) {
            requested_sigs.push(part.to_string());
        }
    }

    match state.cache.is_blocked(&pda) {
        Ok(Some(blocked)) => {
            state
                .metrics
                .moderation_blocked_451_total
                .fetch_add(1, Ordering::Relaxed);
            return blocked_451_response(&pda, &blocked.reason);
        }
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        Ok(None) => {}
    }

    let mut allowed_sigs = Vec::with_capacity(requested_sigs.len());
    let mut any_blocked = false;
    for sig in &requested_sigs {
        match state.cache.is_blocked(sig) {
            Ok(Some(_)) => {
                any_blocked = true;
                state
                    .metrics
                    .moderation_blocked_451_total
                    .fetch_add(1, Ordering::Relaxed);
            }
            Ok(None) => allowed_sigs.push(sig.clone()),
            Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        }
    }

    let cached_records =
        match state
            .cache
            .get_durable_rows_by_tx_ids("solana", "", &pda, &allowed_sigs)
        {
            Ok(recs) => recs,
            Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        };

    let mut resolved_by_sig: HashMap<String, Value> = HashMap::with_capacity(allowed_sigs.len());
    for rec in &cached_records {
        if let Some(row) = hydrate_durable_row(rec) {
            resolved_by_sig.insert(rec.tx_id.clone(), row);
        }
    }

    let uncached_sigs: Vec<String> = allowed_sigs
        .iter()
        .filter(|sig| !resolved_by_sig.contains_key(*sig))
        .cloned()
        .collect();
    let all_from_cache = uncached_sigs.is_empty();

    if !uncached_sigs.is_empty() {
        let fetched: Vec<(String, NotifyVerification)> = stream::iter(uncached_sigs)
            .map(|sig| {
                let chain = Arc::clone(&state.chain);
                let pda_ref = pda.clone();
                async move {
                    let outcome = chain.verify_solana_notify_tx(&pda_ref, &sig).await;
                    (sig, outcome)
                }
            })
            .buffer_unordered(SLICE_RPC_CONCURRENCY)
            .collect()
            .await;

        let mut transient_err: Option<String> = None;
        for (sig, outcome) in fetched {
            match outcome {
                NotifyVerification::Verified {
                    row,
                    signer,
                    block_time,
                } => {
                    match record_solana_durable_row(
                        &state.cache,
                        &pda,
                        &sig,
                        &row,
                        signer,
                        block_time,
                    ) {
                        Ok(()) => {
                            resolved_by_sig.insert(sig, row);
                        }
                        Err(CacheError::Blocked451(_)) => match state.cache.is_blocked(&pda) {
                            Ok(Some(blocked)) => {
                                return blocked_451_response(&pda, &blocked.reason);
                            }
                            Err(err) => {
                                return json_error(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    err.to_string(),
                                );
                            }
                            Ok(None) => {
                                any_blocked = true;
                            }
                        },
                        Err(err) => {
                            return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
                        }
                    }
                }
                NotifyVerification::Unindexed
                | NotifyVerification::FailedOnChain(_)
                | NotifyVerification::ForeignTable(_) => {}
                NotifyVerification::TransientRpcError(err) => {
                    if transient_err.is_none() {
                        transient_err = Some(err);
                    }
                }
            }
        }

        if let Some(err) = transient_err {
            let mut res = json_error(
                StatusCode::BAD_GATEWAY,
                format!("upstream rpc error: {err}"),
            );
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return res;
        }
    }

    let rows: Vec<Value> = requested_sigs
        .iter()
        .filter_map(|sig| resolved_by_sig.remove(sig))
        .collect();
    let row_count = rows.len();
    let _ = state.verified.record_table_page_scan(
        VerifiedIngestChain::IngestSolana,
        requested_sigs.len(),
        row_count,
        false,
    );

    let mut res = Json(json!({
        "tablePda": pda,
        "rows": rows,
        "count": row_count,
        "cached": all_from_cache,
    }))
    .into_response();
    insert_header(res.headers_mut(), "x-iq-verified", "true");
    let cache_control = if any_blocked || row_count < requested_sigs.len() {
        "no-store"
    } else {
        "public, max-age=60"
    };
    insert_header(res.headers_mut(), "cache-control", cache_control);
    res
}

fn should_skip_aborted_evm_backfill(state: &AppState, key: &str, fresh: bool) -> bool {
    if fresh {
        return false;
    }
    let now = Instant::now();
    let map = state
        .evm_backfill_abort_at
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.get(key)
        .is_some_and(|last| now.saturating_duration_since(*last) < EVM_BACKFILL_ABORT_THROTTLE)
}

fn record_evm_backfill_abort(state: &AppState, key: &str) {
    let mut map = state
        .evm_backfill_abort_at
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.insert(key.to_string(), Instant::now());
}

fn clear_evm_backfill_abort(state: &AppState, key: &str) {
    let mut map = state
        .evm_backfill_abort_at
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.remove(key);
}

fn hydrate_evm_durable_row(rec: &DurableRowRecord) -> Option<Value> {
    let mut row = serde_json::from_str::<Value>(&rec.row_json).ok()?;
    if let Value::Object(ref mut map) = row {
        map.entry("__txHash")
            .or_insert_with(|| Value::String(rec.tx_id.clone()));
        if let Some(ref signer) = rec.signer {
            map.entry("__signer")
                .or_insert_with(|| Value::String(signer.clone()));
        }
        if let Some(bt) = rec.block_time {
            map.entry("__blockTime")
                .or_insert_with(|| Value::Number(bt.into()));
        }
    }
    Some(row)
}

pub(crate) async fn evm_rows_handler(
    State(state): State<Arc<AppState>>,
    Path((root, name)): Path<(String, String)>,
    Query(query): Query<RowsQuery>,
) -> Response {
    let net = match parse_evm_network(query.network.as_deref(), state.config.default_evm_network) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let kind_filter = query
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let before_cursor = query
        .before
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let backfill_key = format!("{}:{root}:{name}", net.as_str());
    if !should_skip_aborted_evm_backfill(&state, &backfill_key, fresh) {
        let state_ref = Arc::clone(&state);
        let root_ref = root.clone();
        let name_ref = name.clone();
        let key_ref = backfill_key.clone();
        let _ = state
            .inflight_evm_backfill
            .run(&backfill_key, move || async move {
                match state_ref
                    .chain
                    .backfill_evm_table_logs(net, &root_ref, &name_ref)
                    .await
                {
                    Ok(res) => {
                        clear_evm_backfill_abort(&state_ref, &key_ref);
                        if res.recorded > 0 {
                            state_ref
                                .cache
                                .invalidate_prefix(CacheEntryType::Rows, &key_ref);
                        }
                    }
                    Err(EvmBackfillError::NonRangeAbort {
                        reason,
                        rpc_message,
                        from_block,
                        to_block,
                        ..
                    }) => {
                        record_evm_backfill_abort(&state_ref, &key_ref);
                        tracing::warn!(
                            network = net.as_str(),
                            dbroot = root_ref,
                            table = name_ref,
                            from_block,
                            to_block,
                            reason,
                            rpc_message,
                            "evm eth_getLogs backfill aborted (non-range error)"
                        );
                    }
                    Err(err) => {
                        tracing::debug!(
                            network = net.as_str(),
                            dbroot = root_ref,
                            table = name_ref,
                            error = %err,
                            "evm eth_getLogs backfill skipped"
                        );
                    }
                }
            })
            .await;
    }

    match state.cache.list_durable_rows_filtered(
        net.as_str(),
        &root,
        &name,
        kind_filter,
        before_cursor,
        limit,
    ) {
        Ok(records) => {
            let rows: Vec<Value> = records.iter().filter_map(hydrate_evm_durable_row).collect();
            let next_cursor = if rows.len() >= limit {
                records.last().map(|r| r.tx_id.clone())
            } else {
                None
            };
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
                "before": before_cursor,
                "nextCursor": next_cursor,
                "rows": rows,
            }))
            .into_response()
        }
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(crate) async fn solana_subscribe_handler(
    State(state): State<Arc<AppState>>,
    Path(pda): Path<String>,
) -> Response {
    if !is_valid_solana_pubkey(&pda) {
        return json_error(StatusCode::BAD_REQUEST, "invalid table PDA");
    }
    let table_key = format!("solana:{pda}");
    let hello = json!({ "type": "connected", "tablePda": pda }).to_string();
    build_sse_response(&state, &table_key, hello)
}

pub(crate) async fn evm_subscribe_handler(
    State(state): State<Arc<AppState>>,
    Path((root, name)): Path<(String, String)>,
    Query(query): Query<NetworkQuery>,
) -> Response {
    let net = match parse_evm_network(query.network.as_deref(), state.config.default_evm_network) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let table_key = format!("{}:{root}:{name}", net.as_str());
    let hello =
        json!({ "type": "connected", "network": net.as_str(), "dbRootId": root, "tableName": name })
            .to_string();
    build_sse_response(&state, &table_key, hello)
}

fn build_sse_response(state: &AppState, table_key: &str, hello_payload: String) -> Response {
    let Some(sub) = state.sse.subscribe(table_key) else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SSE subscriber limit reached",
        );
    };

    let stream =
        futures_util::stream::unfold((Some(hello_payload), sub), |(first, mut sub)| async move {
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
        });

    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(30))
                .text("ping"),
        )
        .into_response()
}

pub(crate) async fn solana_gate_handler(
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

pub(crate) async fn evm_gate_handler(
    State(state): State<Arc<AppState>>,
    Path((root, table, wallet)): Path<(String, String, String)>,
    Query(query): Query<NetworkQuery>,
) -> Response {
    let net = match parse_evm_network(query.network.as_deref(), state.config.default_evm_network) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    if !is_valid_evm_address(&wallet) {
        return json_error(StatusCode::BAD_REQUEST, "invalid EVM wallet address");
    }
    match state
        .chain
        .check_evm_gate(net, &root, &table, &wallet)
        .await
    {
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
