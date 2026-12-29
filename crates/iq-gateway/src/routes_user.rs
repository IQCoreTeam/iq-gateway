use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::cache::{CacheEntryType, ReadOutcome};
use crate::config::{is_valid_evm_address, is_valid_solana_pubkey, resolve_network_for_id};
use crate::routes::{AppState, DataQuery, NetworkQuery, json_error};

#[derive(Debug, Deserialize)]
pub(crate) struct UserPostsQuery {
    network: Option<String>,
    limit: Option<usize>,
}

/// `GET /user/{address}/posts`
/// Returns the network-isolated opportunistic signer index (`${network}:${addr_lower}` for EVM),
/// ensuring chains sharing a contract address (such as Robinhood and BSC) never cross-leak.
pub(crate) async fn user_posts_handler(
    State(state): State<Arc<AppState>>,
    Path(address): Path<String>,
    Query(query): Query<UserPostsQuery>,
) -> Response {
    let net = match resolve_network_for_id(
        &address,
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let limit = query.limit.unwrap_or(100).clamp(1, 500);

    if net.is_evm() {
        if !is_valid_evm_address(&address) {
            return json_error(StatusCode::BAD_REQUEST, "invalid address");
        }
        match state
            .cache
            .list_evm_signer_tx_hashes(net.as_str(), &address, limit)
        {
            Ok(hashes) => Json(json!({
                "address": address,
                "network": net.as_str(),
                "txHashes": hashes,
                "count": hashes.len(),
                "note": "opportunistic index",
            }))
            .into_response(),
            Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        }
    } else {
        if !is_valid_solana_pubkey(&address) {
            return json_error(StatusCode::BAD_REQUEST, "invalid address");
        }
        match state.cache.list_solana_signer_sigs(&address, limit) {
            Ok(sigs) => Json(json!({
                "address": address,
                "network": "solana",
                "txHashes": sigs,
                "signatures": sigs,
                "count": sigs.len(),
                "note": "opportunistic index",
            }))
            .into_response(),
            Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        }
    }
}

/// `GET /user/{address}/profile`
/// Reads EVM on-chain `userMetadata(address)` JSON profile scoped by network.
pub(crate) async fn user_profile_handler(
    State(state): State<Arc<AppState>>,
    Path(address): Path<String>,
    Query(query): Query<DataQuery>,
) -> Response {
    let net = match resolve_network_for_id(
        &address,
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };

    if !net.is_evm() {
        if !is_valid_solana_pubkey(&address) {
            return json_error(StatusCode::BAD_REQUEST, "invalid address");
        }
        return Json(json!({
            "address": address,
            "network": "solana",
        }))
        .into_response();
    }

    if !is_valid_evm_address(&address) {
        return json_error(StatusCode::BAD_REQUEST, "invalid address");
    }

    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let addr_lower = address.to_ascii_lowercase();
    let cache_key = format!("{}:profile:{addr_lower}", net.as_str());

    if !fresh
        && let Ok(Some(ReadOutcome::Found(bytes))) =
            state
                .cache
                .get_blob(CacheEntryType::User, &addr_lower, &cache_key)
        && let Ok(parsed) = serde_json::from_slice::<Value>(&bytes)
    {
        return Json(parsed).into_response();
    }

    match state.chain.read_evm_user_state(net, &address).await {
        Ok(user_state) => {
            let mut obj = Map::new();
            obj.insert("address".to_string(), Value::String(address.clone()));
            obj.insert(
                "network".to_string(),
                Value::String(net.as_str().to_string()),
            );
            if let Some(meta_raw) = user_state.metadata {
                match serde_json::from_str::<Value>(&meta_raw) {
                    Ok(Value::Object(parsed_map)) => {
                        for (k, v) in parsed_map {
                            if k != "address" && k != "network" {
                                obj.insert(k, v);
                            }
                        }
                    }
                    _ => {
                        obj.insert("metadata".to_string(), Value::String(meta_raw));
                    }
                }
            }
            let payload = Value::Object(obj);
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = state.cache.write_unless_denied(
                    CacheEntryType::User,
                    &addr_lower,
                    &cache_key,
                    &bytes,
                );
            }
            Json(payload).into_response()
        }
        Err(_) => Json(json!({
            "address": address,
            "network": net.as_str(),
        }))
        .into_response(),
    }
}

/// `GET /user/{address}/state`
/// Reads EVM on-chain `userMetadata(address)` and `userTxChainTail(address)`.
pub(crate) async fn user_state_handler(
    State(state): State<Arc<AppState>>,
    Path(address): Path<String>,
    Query(query): Query<DataQuery>,
) -> Response {
    let net = match resolve_network_for_id(
        &address,
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };

    if !net.is_evm() {
        if !is_valid_solana_pubkey(&address) {
            return json_error(StatusCode::BAD_REQUEST, "invalid address");
        }
        return Json(json!({
            "address": address,
            "network": "solana",
            "metadata": Value::Null,
            "txChainTail": "",
        }))
        .into_response();
    }

    if !is_valid_evm_address(&address) {
        return json_error(StatusCode::BAD_REQUEST, "invalid address");
    }

    let fresh = matches!(query.fresh.as_deref(), Some("1" | "true"));
    let addr_lower = address.to_ascii_lowercase();
    let cache_key = format!("{}:state:{addr_lower}", net.as_str());

    if !fresh
        && let Ok(Some(ReadOutcome::Found(bytes))) =
            state
                .cache
                .get_blob(CacheEntryType::User, &addr_lower, &cache_key)
        && let Ok(parsed) = serde_json::from_slice::<Value>(&bytes)
    {
        return Json(parsed).into_response();
    }

    match state.chain.read_evm_user_state(net, &address).await {
        Ok(user_state) => {
            let payload = json!({
                "address": address,
                "network": net.as_str(),
                "metadata": user_state.metadata,
                "txChainTail": user_state.tx_chain_tail,
            });
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = state.cache.write_unless_denied(
                    CacheEntryType::User,
                    &addr_lower,
                    &cache_key,
                    &bytes,
                );
            }
            Json(payload).into_response()
        }
        Err(err) => {
            let mut res = json_error(
                StatusCode::BAD_GATEWAY,
                format!("failed to fetch user state: {err}"),
            );
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
    }
}

/// `GET /user/{address}/sessions`
pub(crate) async fn user_sessions_handler(
    State(state): State<Arc<AppState>>,
    Path(address): Path<String>,
    Query(query): Query<NetworkQuery>,
) -> Response {
    let net = match resolve_network_for_id(
        &address,
        query.network.as_deref(),
        state.config.default_evm_network,
    ) {
        Ok(n) => n,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string()),
    };

    if net.is_evm() {
        if !is_valid_evm_address(&address) {
            return json_error(StatusCode::BAD_REQUEST, "invalid address");
        }
        Json(json!({
            "sessions": [],
            "network": net.as_str(),
            "note": "sessions not applicable on EVM chains",
        }))
        .into_response()
    } else {
        if !is_valid_solana_pubkey(&address) {
            return json_error(StatusCode::BAD_REQUEST, "invalid address");
        }
        Json(json!({
            "sessions": [],
            "network": "solana",
        }))
        .into_response()
    }
}
