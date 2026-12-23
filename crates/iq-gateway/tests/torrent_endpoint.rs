use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use http_body_util::BodyExt;
use iq_gateway::cache::CacheEntryType;
use iq_gateway::chain::ChainAsset;
use iq_gateway::torrent::{
    IQLABS_SECONDARY_WEB_SEED_MAX_BYTES, encode_bencoded_info_dict, sha1_digest,
};
use iq_gateway::{AppState, GatewayConfig, TpuConfig, TpuMode, build_router};
use serde_json::{Value, json};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn make_sol_sig(seed: u8) -> String {
    let mut bytes = [seed; 64];
    for (idx, b) in bytes.iter_mut().enumerate() {
        *b = seed.wrapping_add(u8::try_from(idx).unwrap_or(0));
    }
    bs58::encode(bytes).into_string()
}

async fn make_test_state()
-> Result<(tempfile::TempDir, Arc<AppState>), Box<dyn std::error::Error + Send + Sync>> {
    let tmp = tempfile::tempdir()?;
    let mut cfg = GatewayConfig::from_env();
    cfg.cache_dir = tmp.path().join("cache");
    cfg.staged_chunk_dir = Some(tmp.path().join("staged"));
    cfg.tpu = TpuConfig {
        mode: TpuMode::Disabled,
        ..TpuConfig::default()
    };
    cfg.solana_rpc_endpoints = vec!["http://127.0.0.1:9".to_string()];
    let state = AppState::new(cfg).await?;
    Ok((tmp, state))
}

fn seed_cached_asset(state: &AppState, sig: &str, data: String, metadata: &str) -> TestResult {
    let asset = ChainAsset {
        id: sig.to_string(),
        chain: "solana".to_string(),
        data,
        metadata: metadata.to_string(),
        signer: None,
        block_time: Some(1_700_000_000),
        slot: Some(123_456),
    };
    let cache_key = format!("solana:{sig}");
    let serialized = serde_json::to_vec(&asset)?;
    state
        .cache
        .write_unless_denied(CacheEntryType::Data, sig, &cache_key, &serialized)?;
    Ok(())
}

fn build_v7_manifest(
    name: &str,
    bytes: u64,
    piece_length: u64,
    source_sig: &str,
) -> (Value, String, Vec<u8>) {
    let piece_count = usize::try_from(bytes.div_ceil(piece_length)).unwrap_or(1);
    let mut pieces = Vec::with_capacity(piece_count * 20);
    for idx in 0..piece_count {
        let seed_str = format!("piece-{idx}");
        pieces.extend_from_slice(&sha1_digest(seed_str.as_bytes()));
    }
    let info_bytes = encode_bencoded_info_dict(bytes, name, piece_length, &pieces);
    let info_hash = hex::encode(sha1_digest(&info_bytes));
    let manifest = json!({
        "version": 7,
        "name": name,
        "bytes": bytes,
        "mime": "application/octet-stream",
        "sourceSig": source_sig,
        "torrent": {
            "info_hash": info_hash,
            "piece_length": piece_length,
            "pieces": BASE64_STD.encode(&pieces),
        }
    });
    (manifest, info_hash, info_bytes)
}

#[tokio::test]
async fn torrent_endpoint_serves_verified_bep19_for_sig_and_dot_torrent() -> TestResult {
    let (_tmp, state) = make_test_state().await?;
    let manifest_sig = make_sol_sig(11);
    let source_sig = make_sol_sig(22);
    let (manifest, expected_info_hash, expected_info_bytes) =
        build_v7_manifest("TempleOS.ISO", 17_350_656, 2_097_152, &source_sig);

    // Store as raw base64, matching real Forever Magnet v7 on-chain payloads.
    let raw_b64 = BASE64_STD.encode(serde_json::to_vec(&manifest)?);
    seed_cached_asset(
        &state,
        &manifest_sig,
        raw_b64,
        r#"{"filename":"forever-magnet-manifest.json","filetype":"text/plain"}"#,
    )?;

    let app = build_router(Arc::clone(&state));

    // Request with .torrent suffix and X-IQ-Host header.
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/torrent/{manifest_sig}.torrent"))
        .header("x-iq-host", "gateway.solanainternet.com")
        .header("x-forwarded-proto", "https")
        .body(Body::empty())?;
    let res = app.clone().oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/x-bittorrent")
    );
    assert_eq!(
        res.headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok()),
        Some("attachment; filename=\"TempleOS.ISO.torrent\"")
    );
    assert_eq!(
        res.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
    assert_eq!(
        res.headers()
            .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .and_then(|v| v.to_str().ok()),
        Some("X-IQ-InfoHash, X-IQ-Source-Sig, Content-Disposition")
    );
    assert_eq!(
        res.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=31536000, immutable")
    );
    assert_eq!(
        res.headers()
            .get("x-iq-infohash")
            .and_then(|v| v.to_str().ok()),
        Some(expected_info_hash.as_str())
    );
    assert_eq!(
        res.headers()
            .get("x-iq-source-sig")
            .and_then(|v| v.to_str().ok()),
        Some(source_sig.as_str())
    );
    assert_eq!(
        res.headers()
            .get("x-iq-verified")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );

    let body = res.into_body().collect().await?.to_bytes();
    let expected_url1 = format!("https://gateway.solanainternet.com/media/{source_sig}");
    let expected_url2 = format!("https://gateway.iqlabs.dev/media/{source_sig}");
    let mut expected_torrent = Vec::new();
    expected_torrent.extend_from_slice(b"d4:info");
    expected_torrent.extend_from_slice(&expected_info_bytes);
    expected_torrent.extend_from_slice(b"8:url-listl");
    expected_torrent
        .extend_from_slice(format!("{}:{expected_url1}", expected_url1.len()).as_bytes());
    expected_torrent
        .extend_from_slice(format!("{}:{expected_url2}", expected_url2.len()).as_bytes());
    expected_torrent.extend_from_slice(b"ee");
    assert_eq!(body.as_ref(), expected_torrent.as_slice());

    // Request without .torrent suffix on localhost must return identical info dict and http localhost url-list only.
    let req_local = Request::builder()
        .method(Method::GET)
        .uri(format!("/torrent/{manifest_sig}"))
        .header(header::HOST, "127.0.0.1:18791")
        .body(Body::empty())?;
    let res_local = app.clone().oneshot(req_local).await?;
    assert_eq!(res_local.status(), StatusCode::OK);
    let local_body = res_local.into_body().collect().await?.to_bytes();
    let local_str = String::from_utf8_lossy(&local_body);
    assert!(local_str.contains(&format!("http://127.0.0.1:18791/media/{source_sig}")));
    assert!(!local_str.contains("gateway.iqlabs.dev"));

    // HEAD request returns 200 OK with empty body and exact Content-Length.
    let req_head = Request::builder()
        .method(Method::HEAD)
        .uri(format!("/torrent/{manifest_sig}.torrent"))
        .header("x-iq-host", "gateway.solanainternet.com")
        .body(Body::empty())?;
    let res_head = app.oneshot(req_head).await?;
    assert_eq!(res_head.status(), StatusCode::OK);
    assert_eq!(
        res_head
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some(expected_torrent.len().to_string().as_str())
    );
    assert_eq!(
        res_head
            .headers()
            .get("x-iq-infohash")
            .and_then(|v| v.to_str().ok()),
        Some(expected_info_hash.as_str())
    );
    let head_body = res_head.into_body().collect().await?.to_bytes();
    assert!(head_body.is_empty());

    Ok(())
}

#[tokio::test]
async fn torrent_endpoint_omits_iqlabs_web_seed_for_files_over_100_mib() -> TestResult {
    let (_tmp, state) = make_test_state().await?;
    let manifest_sig = make_sol_sig(33);
    let source_sig = make_sol_sig(44);
    let large_bytes = IQLABS_SECONDARY_WEB_SEED_MAX_BYTES + 1024;
    let (manifest, expected_info_hash, _) = build_v7_manifest(
        "LFM2-350M-Q4_K_M.gguf",
        large_bytes,
        16_777_216,
        &source_sig,
    );
    seed_cached_asset(
        &state,
        &manifest_sig,
        serde_json::to_string(&manifest)?,
        "{}",
    )?;

    let app = build_router(Arc::clone(&state));
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/torrent/{manifest_sig}.torrent"))
        .header(header::HOST, "gateway.solanainternet.com")
        .body(Body::empty())?;
    let res = app.oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()
            .get("x-iq-infohash")
            .and_then(|v| v.to_str().ok()),
        Some(expected_info_hash.as_str())
    );
    let body = res.into_body().collect().await?.to_bytes();
    let body_lossy = String::from_utf8_lossy(&body);
    assert!(body_lossy.contains(&format!(
        "https://gateway.solanainternet.com/media/{source_sig}"
    )));
    assert!(!body_lossy.contains("gateway.iqlabs.dev"));

    Ok(())
}

#[tokio::test]
async fn torrent_endpoint_rejects_tampered_hash_non_v7_invalid_sig_and_missing() -> TestResult {
    let (_tmp, state) = make_test_state().await?;
    let source_sig = make_sol_sig(55);

    // 1. Tampered info_hash -> 422
    let tampered_sig = make_sol_sig(66);
    let (mut tampered_manifest, _, _) = build_v7_manifest("bad.iso", 4096, 2048, &source_sig);
    tampered_manifest["torrent"]["info_hash"] = json!("ffffffffffffffffffffffffffffffffffffffff");
    seed_cached_asset(
        &state,
        &tampered_sig,
        serde_json::to_string(&tampered_manifest)?,
        "{}",
    )?;

    // 2. Non-v7 manifest -> 422
    let non_v7_sig = make_sol_sig(77);
    seed_cached_asset(
        &state,
        &non_v7_sig,
        json!({"version": 6, "name": "old.bin"}).to_string(),
        "{}",
    )?;

    // 3. PermanentMiss -> 404
    let missing_sig = make_sol_sig(88);
    state
        .cache
        .record_permanent_miss(CacheEntryType::Data, &format!("solana:{missing_sig}"));

    let app = build_router(Arc::clone(&state));

    let res_tampered = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{tampered_sig}.torrent"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_tampered.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let res_non_v7 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{non_v7_sig}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_non_v7.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let res_invalid = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/torrent/not-a-valid-sig.torrent")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_invalid.status(), StatusCode::BAD_REQUEST);

    let res_missing = app
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{missing_sig}.torrent"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_missing.status(), StatusCode::NOT_FOUND);

    Ok(())
}

#[tokio::test]
async fn torrent_endpoint_sets_vary_and_sanitizes_malicious_host_headers() -> TestResult {
    let (_tmp, state) = make_test_state().await?;
    let app = build_router(Arc::clone(&state));

    let manifest_sig = make_sol_sig(77);
    let source_sig = make_sol_sig(78);
    let (manifest_json, _info_hash, _info_bytes) =
        build_v7_manifest("safe.bin", 65_536, 32_768, &source_sig);
    seed_cached_asset(&state, &manifest_sig, manifest_json.to_string(), "{}")?;

    // Send a poisoned X-IQ-Host with path injection and invalid port; must fall back cleanly.
    let res = app
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{manifest_sig}.torrent"))
                .header("x-iq-host", "evil.example/hijack:99999")
                .header("x-forwarded-host", "bad..host")
                .header("host", "gateway.solanainternet.com")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let vary = res
        .headers()
        .get("vary")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(vary.contains("Host"));
    assert!(vary.contains("X-IQ-Host"));
    assert!(vary.contains("X-Forwarded-Host"));
    assert!(vary.contains("X-Forwarded-Proto"));

    let body = res.into_body().collect().await?.to_bytes();
    let body_str = String::from_utf8_lossy(&body);
    assert!(!body_str.contains("evil.example"));
    assert!(!body_str.contains("bad..host"));
    assert!(body_str.contains(&format!(
        "https://gateway.solanainternet.com/media/{source_sig}"
    )));
    Ok(())
}

#[tokio::test]
async fn bt_lookup_into_verified_meta_rejects_mismatched_fields_and_invalid_source_sig()
-> TestResult {
    use iq_gateway::torrent::BtLookupResponse;

    let source_sig = make_sol_sig(81);
    let piece_hash = sha1_digest(b"hello world");
    let info_bytes = encode_bencoded_info_dict(11, "hello.txt", 16_384, &piece_hash);
    let info_hash = sha1_digest(&info_bytes);
    let info_hash_hex = hex::encode(info_hash);
    let info_b64 = BASE64_STD.encode(&info_bytes);

    let valid = BtLookupResponse {
        source: iq_gateway::torrent::TorrentSource::Media,
        sig: source_sig.clone(),
        source_sig: source_sig.clone(),
        name: "hello.txt".to_string(),
        length: 11,
        piece_length: 16_384,
        info_hash: info_hash_hex.clone(),
        info_bytes_base64: info_b64.clone(),
    };
    assert!(valid.clone().into_verified_meta(&info_hash).is_some());

    // Tampered length must fail closed.
    let mut bad_len = valid.clone();
    bad_len.length = 999_999;
    assert!(bad_len.into_verified_meta(&info_hash).is_none());

    // Tampered piece_length must fail closed.
    let mut bad_piece_len = valid.clone();
    bad_piece_len.piece_length = 1;
    assert!(bad_piece_len.into_verified_meta(&info_hash).is_none());

    // Path traversal / non-Solana source_sig must fail closed.
    let mut bad_sig = valid;
    bad_sig.source_sig = "../admin/block-data".to_string();
    assert!(bad_sig.into_verified_meta(&info_hash).is_none());

    Ok(())
}

#[tokio::test]
async fn inflight_aborted_leader_returns_error_without_panicking_waiters() -> TestResult {
    let metrics = Arc::new(iq_gateway::metrics::GatewayMetrics::new());
    let inflight = Arc::new(iq_gateway::inflight::InflightFetches::<u64>::new(metrics));

    let inflight_leader = Arc::clone(&inflight);
    let inflight_waiter = Arc::clone(&inflight);

    let leader = tokio::spawn(async move {
        inflight_leader
            .run("abort:key", || async {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                std::panic::resume_unwind(Box::new("simulated leader failure"))
            })
            .await
    });

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let waiter_res = inflight_waiter.run("abort:key", || async { 7u64 }).await;
    assert_eq!(waiter_res, Err(iq_gateway::inflight::InflightAborted));
    let leader_res = leader.await?;
    assert_eq!(leader_res, Err(iq_gateway::inflight::InflightAborted));
    assert_eq!(inflight.active_count().await, 0);
    Ok(())
}
