use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::cache::{CacheEntryType, ReadOutcome, TTL_SNS_SECS};
use crate::config::is_valid_solana_signature;
use crate::routes::{AppState, insert_header, json_error, serve_site_request};
use crate::site::{is_safe_site_path, is_well_known_path, normalize_host_header};

const SNS_TLS_MISS_WINDOW: Duration = Duration::from_secs(60);
const SNS_TLS_MISS_LIMIT_PER_WINDOW: u32 = 30;

const TLS_CHECK_STATIC_ALLOWLIST: &[&str] = &[
    "sns.solanainternet.com",
    "gateway.solanainternet.com",
    "weights.solanainternet.com",
    "forevermagnet.solanainternet.com",
    "staging.solanainternet.com",
];

fn is_valid_sns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.contains('.')
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Normalizes a raw SNS name or `<name>.sol` string into a validated lowercase label.
pub(crate) fn normalize_sns_label(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    let label = lower.strip_suffix(".sol").unwrap_or(&lower);
    if !is_valid_sns_label(label) {
        return None;
    }
    Some(label.to_string())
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
    } else {
        let prefix = host_only.strip_suffix(".solanainternet.com")?;
        (prefix, true)
    };
    if !is_valid_sns_label(label) {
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
        if !is_valid_sns_label(label) {
            return None;
        }
    }
    Some(domain.to_string())
}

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

fn sns_cache_control() -> String {
    format!("public, max-age={TTL_SNS_SECS}")
}

fn consume_sns_tls_miss_budget(window: &std::sync::Mutex<(Instant, u32)>) -> bool {
    let now = Instant::now();
    let mut guard = window
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if now.saturating_duration_since(guard.0) >= SNS_TLS_MISS_WINDOW {
        *guard = (now, 1);
        return true;
    }
    if guard.1 >= SNS_TLS_MISS_LIMIT_PER_WINDOW {
        return false;
    }
    guard.1 += 1;
    true
}

async fn resolve_sns_pointer(
    state: &AppState,
    raw_name: &str,
    miss_budget: Option<&std::sync::Mutex<(Instant, u32)>>,
) -> Result<(String, String, bool), (StatusCode, String)> {
    let Some(label) = normalize_sns_label(raw_name) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid SNS domain label".to_string(),
        ));
    };

    let cache_key = format!("solana:sns:txt:{label}");
    if let Ok(Some(cached)) = state
        .cache
        .get_blob(CacheEntryType::Sns, &label, &cache_key)
    {
        match cached {
            ReadOutcome::Found(bytes) => {
                if let Ok(sig) = String::from_utf8(bytes)
                    && is_valid_solana_signature(&sig)
                {
                    return Ok((label, sig, true));
                }
            }
            ReadOutcome::PermanentMiss => {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("SNS TXT pointer not found for {label}.sol"),
                ));
            }
            ReadOutcome::TransientError(_) => {}
        }
    }

    if let Some(budget) = miss_budget
        && !consume_sns_tls_miss_budget(budget)
    {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "SNS TLS lookup miss rate limit exceeded".to_string(),
        ));
    }

    match state.chain.resolve_sns_txt_tree_sig(&label).await {
        ReadOutcome::Found(sig) => {
            let _ = state.cache.write_unless_denied(
                CacheEntryType::Sns,
                &label,
                &cache_key,
                sig.as_bytes(),
            );
            Ok((label, sig, false))
        }
        ReadOutcome::PermanentMiss => {
            state
                .cache
                .record_permanent_miss(CacheEntryType::Sns, &cache_key);
            Err((
                StatusCode::NOT_FOUND,
                format!("SNS TXT pointer not found for {label}.sol"),
            ))
        }
        ReadOutcome::TransientError(err) => Err((
            StatusCode::BAD_GATEWAY,
            format!("upstream rpc error: {err}"),
        )),
    }
}

pub(crate) async fn sns_tls_check_handler(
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
        insert_header(res.headers_mut(), "cache-control", &sns_cache_control());
        return res;
    }

    if let Some(label) = domain.strip_suffix(".sol.site")
        && is_valid_sns_label(label)
    {
        return match resolve_sns_pointer(&state, label, Some(&state.sns_tls_miss_window)).await {
            Ok((norm_label, sig, _)) => {
                let mut res = (
                    StatusCode::OK,
                    Json(json!({
                        "allowed": true,
                        "domain": domain,
                        "sns": format!("{norm_label}.sol"),
                        "treeSig": sig,
                    })),
                )
                    .into_response();
                insert_header(res.headers_mut(), "cache-control", &sns_cache_control());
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

pub(crate) async fn sns_pointer_handler(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    match resolve_sns_pointer(&state, &name, None).await {
        Ok((label, sig, _)) => {
            let mut res = (
                StatusCode::OK,
                Json(json!({
                    "domain": format!("{label}.sol"),
                    "txt": sig,
                    "treeSig": sig,
                })),
            )
                .into_response();
            insert_header(res.headers_mut(), "cache-control", &sns_cache_control());
            res
        }
        Err((status, msg)) => json_error(status, msg),
    }
}

pub(crate) async fn sns_record_handler(
    State(state): State<Arc<AppState>>,
    Path(domain): Path<String>,
) -> Response {
    match resolve_sns_pointer(&state, &domain, None).await {
        Ok((label, sig, cached)) => {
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
            insert_header(res.headers_mut(), "cache-control", &sns_cache_control());
            res
        }
        Err((status, msg)) => json_error(status, msg),
    }
}

pub(crate) async fn host_site_routing_middleware(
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
    let (_, tree_sig, _) = match resolve_sns_pointer(&state, &label, None).await {
        Ok(res) => res,
        Err((status, msg)) => return json_error(status, msg),
    };
    let query = parse_query_map(req.uri());
    let raw_path = path.trim_start_matches('/');
    serve_site_request(&state, &method, req.headers(), &tree_sig, raw_path, &query).await
}
