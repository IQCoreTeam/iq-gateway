use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use http_body_util::BodyExt;
use iq_gateway::cache::{
    CacheEntryType, ReadOutcome, TTL_PERMANENT_MISS_SECS, TTL_ROWS_SECS, TTL_SNS_SECS,
};
use iq_gateway::chain::ChainAsset;
use iq_gateway::config::{
    DEFAULT_RPC_HEDGE_DELAY_MS, DEFAULT_SOLANA_RPC, GatewayConfig, NetworkMode, TpuMode,
};
use iq_gateway::tx_filter::{IQLABS_PROGRAM_ID_STR, POST_CHUNK_DISCRIMINATOR};
use iq_gateway::{AppState, build_router};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const DISC_USER_INVENTORY_CODE_IN: [u8; 8] = [81, 177, 5, 122, 213, 125, 21, 238];

fn make_sol_sig(seed: u8) -> String {
    let mut bytes = [seed; 64];
    for (idx, b) in bytes.iter_mut().enumerate() {
        *b = seed.wrapping_add(u8::try_from(idx).unwrap_or(0));
    }
    bs58::encode(bytes).into_string()
}

fn make_sol_pubkey(seed: u8) -> String {
    let mut bytes = [seed; 32];
    for (idx, b) in bytes.iter_mut().enumerate() {
        *b = seed.wrapping_add(u8::try_from(idx).unwrap_or(0));
    }
    bs58::encode(bytes).into_string()
}

fn encode_borsh_str(out: &mut Vec<u8>, s: &str) {
    let len = u32::try_from(s.len()).unwrap_or(0);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn encode_session_code_in_ix(session_pda: &str, total_chunks: u32) -> String {
    let mut out = Vec::new();
    out.extend_from_slice(&DISC_USER_INVENTORY_CODE_IN);
    encode_borsh_str(&mut out, session_pda);
    encode_borsh_str(&mut out, &format!("{{\"total_chunks\":{total_chunks}}}"));
    out.push(1);
    out.extend_from_slice(&1u64.to_le_bytes());
    out.extend_from_slice(&total_chunks.to_le_bytes());
    bs58::encode(out).into_string()
}

fn encode_post_chunk_ix(index: u32, text: &str) -> String {
    let mut out = Vec::with_capacity(8 + 4 + 4 + text.len() + 2);
    out.extend_from_slice(&POST_CHUNK_DISCRIMINATOR);
    out.extend_from_slice(&index.to_le_bytes());
    encode_borsh_str(&mut out, text);
    out.push(0);
    out.push(0);
    bs58::encode(out).into_string()
}

fn make_post_chunk_tx(sig: &str, writer: &str, session: &str, idx: u32, text: &str) -> Value {
    json!({
        "slot": 500u64 + u64::from(idx),
        "meta": { "err": Value::Null },
        "transaction": {
            "signatures": [sig],
            "message": {
                "header": { "numRequiredSignatures": 1 },
                "accountKeys": [
                    { "pubkey": writer, "signer": true, "writable": true },
                    { "pubkey": session, "signer": false, "writable": true },
                    { "pubkey": IQLABS_PROGRAM_ID_STR, "signer": false, "writable": false }
                ],
                "instructions": [{
                    "programId": IQLABS_PROGRAM_ID_STR,
                    "accounts": [writer, session],
                    "data": encode_post_chunk_ix(idx, text)
                }]
            }
        }
    })
}

fn make_session_header_tx(sig: &str, writer: &str, session: &str, total_chunks: u32) -> Value {
    json!({
        "slot": 700u64,
        "blockTime": 1_796_500_000_i64,
        "meta": { "err": Value::Null },
        "transaction": {
            "signatures": [sig],
            "message": {
                "header": { "numRequiredSignatures": 1 },
                "accountKeys": [
                    { "pubkey": writer, "signer": true, "writable": true },
                    { "pubkey": session, "signer": false, "writable": false },
                    { "pubkey": IQLABS_PROGRAM_ID_STR, "signer": false, "writable": false }
                ],
                "instructions": [{
                    "programId": IQLABS_PROGRAM_ID_STR,
                    "accounts": [writer, session],
                    "data": encode_session_code_in_ix(session, total_chunks)
                }]
            }
        }
    })
}

async fn read_body(
    res: axum::response::Response,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let collected = res.into_body().collect().await?;
    Ok(collected.to_bytes().to_vec())
}

#[test]
fn test_tpu_default_off_helius_and_helius_sole_primary_config() -> TestResult {
    assert_eq!(DEFAULT_RPC_HEDGE_DELAY_MS, 800);
    assert_eq!(GatewayConfig::default().rpc_hedge_delay_ms, 800);

    // 1. HELIUS_API_KEY + public SOLANA_RPC_ENDPOINT + TPU_BLAST_ENABLED:
    //    Helius is sole primary, public RPC demoted to backup, TPU defaults to DEFAULT_SOLANA_RPC.
    let env_demote = BTreeMap::from([
        ("HELIUS_API_KEY", "test-helius-key"),
        ("SOLANA_RPC_ENDPOINT", "https://api.mainnet-beta.solana.com"),
        ("TPU_BLAST_ENABLED", "true"),
    ]);
    let cfg = GatewayConfig::from_env_with(|k| env_demote.get(k).map(|v| (*v).to_string()));
    assert!(cfg.helius_enabled);
    assert_eq!(
        cfg.solana_rpc_endpoints,
        vec!["https://mainnet.helius-rpc.com/?api-key=test-helius-key".to_string()]
    );
    assert_eq!(
        cfg.solana_backup_rpc_url.as_deref(),
        Some("https://api.mainnet-beta.solana.com")
    );
    assert_eq!(cfg.rpc_hedge_delay_ms, 800);
    assert_eq!(
        cfg.tpu.mode,
        TpuMode::Mainnet {
            rpc_url: DEFAULT_SOLANA_RPC.to_string(),
            confirm_mainnet_send: true,
            lookahead_slots: 16,
            prefer_forwards: false,
        }
    );

    // 2. Explicit SOLANA_BACKUP_RPC_URL wins over demoted public RPC, and explicit IQ_TPU_RPC_URL works.
    let env_explicit_backup = BTreeMap::from([
        ("HELIUS_API_KEY", "test-helius-key"),
        ("SOLANA_RPC_ENDPOINT", "https://api.mainnet-beta.solana.com"),
        ("SOLANA_BACKUP_RPC_URL", "https://solana-rpc.publicnode.com"),
        ("IQ_TPU_RPC_URL", "https://custom-tpu.example"),
        ("TPU_BLAST_ENABLED", "true"),
    ]);
    let cfg2 =
        GatewayConfig::from_env_with(|k| env_explicit_backup.get(k).map(|v| (*v).to_string()));
    assert_eq!(cfg2.solana_rpc_endpoints.len(), 1);
    assert_eq!(
        cfg2.solana_backup_rpc_url.as_deref(),
        Some("https://solana-rpc.publicnode.com")
    );
    match &cfg2.tpu.mode {
        TpuMode::Mainnet { rpc_url, .. } => assert_eq!(rpc_url, "https://custom-tpu.example"),
        other => return Err(format!("expected Mainnet TPU mode, got {other:?}").into()),
    }

    // 3. Explicit SOLANA_RPC_ENDPOINTS overrides are preserved alongside Helius.
    let env_custom_pool = BTreeMap::from([
        ("HELIUS_API_KEY", "test-helius-key"),
        (
            "SOLANA_RPC_ENDPOINTS",
            "https://custom-a.example,https://custom-b.example",
        ),
    ]);
    let cfg3 = GatewayConfig::from_env_with(|k| env_custom_pool.get(k).map(|v| (*v).to_string()));
    assert_eq!(
        cfg3.solana_rpc_endpoints,
        vec![
            "https://mainnet.helius-rpc.com/?api-key=test-helius-key".to_string(),
            "https://custom-a.example".to_string(),
            "https://custom-b.example".to_string(),
        ]
    );

    // 4. CLI --tpu-mode mainnet without --tpu-rpc must NEVER inherit Helius from solana_rpc_endpoints.
    let mut cli_cfg = cfg3;
    cli_cfg.apply_cli_args(["--tpu-mode".to_string(), "mainnet".to_string()])?;
    match &cli_cfg.tpu.mode {
        TpuMode::Mainnet { rpc_url, .. } => {
            assert_eq!(rpc_url, DEFAULT_SOLANA_RPC);
            assert!(!rpc_url.contains("helius"));
        }
        other => return Err(format!("expected Mainnet TPU mode, got {other:?}").into()),
    }
    Ok(())
}

#[tokio::test]
async fn test_rpc_429_circuit_breaker_routes_to_backup_without_rehammering() -> TestResult {
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let backup_hits = Arc::new(AtomicUsize::new(0));

    let p_hits = Arc::clone(&primary_hits);
    let primary_router = Router::new().route(
        "/",
        post(move || {
            let p_hits = Arc::clone(&p_hits);
            async move {
                p_hits.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({ "error": { "code": 429, "message": "max usage reached" } })),
                )
            }
        }),
    );

    let b_hits = Arc::clone(&backup_hits);
    let backup_router = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let b_hits = Arc::clone(&b_hits);
            async move {
                b_hits.fetch_add(1, Ordering::SeqCst);
                let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
                let sig = req
                    .pointer("/params/0")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "slot": 100,
                        "blockTime": 1_796_000_000,
                        "meta": { "err": Value::Null },
                        "transaction": {
                            "signatures": [sig],
                            "message": { "accountKeys": [] }
                        },
                        "iq": { "data": format!("backup-served-{sig}"), "metadata": "" }
                    }
                }))
            }
        }),
    );

    let l1 = TcpListener::bind("127.0.0.1:0").await?;
    let primary_addr = l1.local_addr()?;
    let t1 = tokio::spawn(async move {
        let _ = axum::serve(l1, primary_router).await;
    });

    let l2 = TcpListener::bind("127.0.0.1:0").await?;
    let backup_addr = l2.local_addr()?;
    let t2 = tokio::spawn(async move {
        let _ = axum::serve(l2, backup_router).await;
    });

    let tmp = tempfile::tempdir()?;
    let cfg = GatewayConfig {
        cache_dir: tmp.path().to_path_buf(),
        solana_rpc_endpoints: vec![format!("http://{primary_addr}")],
        solana_backup_rpc_url: Some(format!("http://{backup_addr}")),
        rpc_hedge_delay_ms: 800,
        ..GatewayConfig::default()
    };
    let state = AppState::new(cfg).await?;
    let app = build_router(Arc::clone(&state));

    for seed in 10u8..15u8 {
        let sig = make_sol_sig(seed);
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/data/{sig}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        let body = String::from_utf8(read_body(res).await?)?;
        assert!(body.contains("backup-served-"));
    }

    // Call 1 tripped the 60s circuit breaker on primary; calls 2..5 bypassed primary completely.
    assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
    assert_eq!(backup_hits.load(Ordering::SeqCst), 5);

    let health_res = app
        .oneshot(Request::builder().uri("/health").body(Body::empty())?)
        .await?;
    let health: Value = serde_json::from_slice(&read_body(health_res).await?)?;
    assert_eq!(health["rpc"]["hedge"]["backupWins"], 5);

    t1.abort();
    t2.abort();
    Ok(())
}

#[tokio::test]
async fn test_table_non_row_negative_cache_high_water_cursor_iq_owner_check_and_pda_throttle()
-> TestResult {
    #[derive(Default)]
    struct TableMock {
        account_info_calls: AtomicUsize,
        gsfa_calls: AtomicUsize,
        gsfa_untils: Mutex<Vec<Option<String>>>,
        get_tx_sigs: Mutex<Vec<String>>,
        owners: Mutex<HashMap<String, Option<String>>>,
        sigs: Mutex<HashMap<String, Vec<Value>>>,
        txs: Mutex<HashMap<String, Value>>,
    }

    let mock = Arc::new(TableMock::default());
    let router = Router::new()
        .route(
            "/",
            post(|AxumState(m): AxumState<Arc<TableMock>>, Json(req): Json<Value>| async move {
                let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                let params = req
                    .get("params")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let result = match method {
                    "getAccountInfo" => {
                        m.account_info_calls.fetch_add(1, Ordering::SeqCst);
                        let pda = params.first().and_then(Value::as_str).unwrap_or("");
                        match m.owners.lock().await.get(pda).cloned().flatten() {
                            Some(owner) => json!({
                                "value": { "owner": owner, "lamports": 1, "data": ["", "base64"] }
                            }),
                            None => json!({ "value": Value::Null }),
                        }
                    }
                    "getSignaturesForAddress" => {
                        m.gsfa_calls.fetch_add(1, Ordering::SeqCst);
                        let pda = params.first().and_then(Value::as_str).unwrap_or("");
                        let until = params
                            .get(1)
                            .and_then(|o| o.get("until"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        m.gsfa_untils.lock().await.push(until);
                        // Intentionally return full list even when `until` is passed so we verify
                        // both the `until` cursor parameter AND SQLite non-row negative caching.
                        Value::Array(m.sigs.lock().await.get(pda).cloned().unwrap_or_default())
                    }
                    "getTransaction" => {
                        let sig = params.first().and_then(Value::as_str).unwrap_or("");
                        m.get_tx_sigs.lock().await.push(sig.to_string());
                        m.txs.lock().await.get(sig).cloned().unwrap_or(Value::Null)
                    }
                    _ => Value::Null,
                };
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }),
        )
        .with_state(Arc::clone(&mock));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let tmp = tempfile::tempdir()?;
    let cfg = GatewayConfig {
        cache_dir: tmp.path().to_path_buf(),
        solana_rpc_endpoints: vec![format!("http://{addr}")],
        ..GatewayConfig::default()
    };
    let state = AppState::new(cfg).await?;
    let app = build_router(Arc::clone(&state));

    // A. Non-IQ PDA (e.g. System Program) rejected after 1 cached getAccountInfo; 0 getSignaturesForAddress!
    let system_pda = "11111111111111111111111111111111";
    mock.owners.lock().await.insert(
        system_pda.to_string(),
        Some("NativeLoader1111111111111111111111111111111".to_string()),
    );
    mock.sigs.lock().await.insert(
        system_pda.to_string(),
        vec![json!({ "signature": make_sol_sig(1), "err": Value::Null })],
    );

    let res_sys1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{system_pda}/rows"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_sys1.status(), StatusCode::OK);
    let sys_body: Value = serde_json::from_slice(&read_body(res_sys1).await?)?;
    assert_eq!(sys_body["count"], 0);
    assert_eq!(mock.account_info_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mock.gsfa_calls.load(Ordering::SeqCst), 0);

    // Second hit with ?fresh=1 still hits cached owner rejection (0 extra RPC calls).
    let res_sys2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{system_pda}/rows?fresh=1"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_sys2.status(), StatusCode::OK);
    assert_eq!(mock.account_info_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mock.gsfa_calls.load(Ordering::SeqCst), 0);

    // B. IQ-owned PDA with 1 non-row sig, 1 err sig, and 1 valid row sig:
    let iq_pda = make_sol_pubkey(60);
    let signer = make_sol_pubkey(61);
    let non_row_sig = make_sol_sig(62);
    let failed_sig = make_sol_sig(63);
    let row_sig = make_sol_sig(64);
    mock.owners
        .lock()
        .await
        .insert(iq_pda.clone(), Some(IQLABS_PROGRAM_ID_STR.to_string()));
    mock.sigs.lock().await.insert(
        iq_pda.clone(),
        vec![
            json!({ "signature": non_row_sig, "err": Value::Null }),
            json!({ "signature": failed_sig, "err": { "InstructionError": [0, "Custom"] } }),
            json!({ "signature": row_sig, "err": Value::Null }),
        ],
    );
    // non_row_sig references the PDA but contains no decodable IQ row payload
    mock.txs.lock().await.insert(
        non_row_sig.clone(),
        json!({
            "slot": 200,
            "blockTime": 1_796_000_200,
            "meta": { "err": Value::Null },
            "transaction": {
                "message": {
                    "accountKeys": [
                        { "pubkey": signer, "signer": true },
                        { "pubkey": iq_pda, "signer": false }
                    ],
                    "instructions": []
                }
            }
        }),
    );
    mock.txs.lock().await.insert(
        row_sig.clone(),
        json!({
            "slot": 199,
            "blockTime": 1_796_000_100,
            "meta": { "err": Value::Null },
            "transaction": {
                "message": {
                    "accountKeys": [
                        { "pubkey": signer, "signer": true },
                        { "pubkey": iq_pda, "signer": false }
                    ],
                    "instructions": []
                }
            },
            "iq": { "data": "{\"title\":\"verified-row\"}", "metadata": "" }
        }),
    );

    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{iq_pda}/rows?limit=50"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(r1.status(), StatusCode::OK);
    let r1_body: Value = serde_json::from_slice(&read_body(r1).await?)?;
    assert_eq!(r1_body["count"], 1);
    assert_eq!(mock.get_tx_sigs.lock().await.len(), 2);

    // Refresh with ?fresh=1: must pass high-water `until = non_row_sig` AND make ZERO new getTransaction calls!
    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{iq_pda}/rows?limit=50&fresh=1"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(r2.status(), StatusCode::OK);
    let untils = mock.gsfa_untils.lock().await.clone();
    assert_eq!(untils.len(), 2);
    assert_eq!(untils[0], None);
    assert_eq!(untils[1].as_deref(), Some(non_row_sig.as_str()));
    assert_eq!(
        mock.get_tx_sigs.lock().await.len(),
        2,
        "non-row signature must NEVER be re-fetched via getTransaction"
    );

    // C. Per-PDA head_refresh_at throttle: warm cached pages for limit=50, limit=20, and /index,
    //    reset head_refresh_at, then hit all 3 page keys -> at most 1 background head refresh total!
    for uri in [
        format!("/table/{iq_pda}/rows?limit=20"),
        format!("/table/{iq_pda}/index?limit=50"),
    ] {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty())?)
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
    }
    let before_throttle = mock.gsfa_calls.load(Ordering::SeqCst);
    {
        let mut guard = state
            .head_refresh_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clear();
    }
    for uri in [
        format!("/table/{iq_pda}/rows?limit=50"),
        format!("/table/{iq_pda}/rows?limit=20"),
        format!("/table/{iq_pda}/index?limit=50"),
    ] {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty())?)
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        mock.gsfa_calls.load(Ordering::SeqCst) - before_throttle,
        1,
        "head_refresh_at must throttle per table_pda across distinct limit/index page keys"
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn test_gtfa_threshold_gate_limit_1000_succeeded_filter_and_429_skip_fallback() -> TestResult
{
    struct GtfaMock {
        gtfa_calls: AtomicUsize,
        gtfa_limits: Mutex<Vec<Option<u64>>>,
        gtfa_status_filters: Mutex<Vec<Option<String>>>,
        gsfa_calls: AtomicUsize,
        chunk_get_tx_calls: AtomicUsize,
        gtfa_return_429: AtomicUsize,
        header_txs: Mutex<HashMap<String, Value>>,
        session_chunks: Mutex<HashMap<String, Vec<(String, Value)>>>,
        chunk_txs: Mutex<HashMap<String, Value>>,
    }

    let mock = Arc::new(GtfaMock {
        gtfa_calls: AtomicUsize::new(0),
        gtfa_limits: Mutex::new(Vec::new()),
        gtfa_status_filters: Mutex::new(Vec::new()),
        gsfa_calls: AtomicUsize::new(0),
        chunk_get_tx_calls: AtomicUsize::new(0),
        gtfa_return_429: AtomicUsize::new(0),
        header_txs: Mutex::new(HashMap::new()),
        session_chunks: Mutex::new(HashMap::new()),
        chunk_txs: Mutex::new(HashMap::new()),
    });

    let router = Router::new()
        .route(
            "/helius-rpc.com",
            post(|AxumState(m): AxumState<Arc<GtfaMock>>, Json(req): Json<Value>| async move {
                let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                let params = req
                    .get("params")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                match method {
                    "getTransactionsForAddress" => {
                        m.gtfa_calls.fetch_add(1, Ordering::SeqCst);
                        let opts = params.get(1);
                        m.gtfa_limits
                            .lock()
                            .await
                            .push(opts.and_then(|o| o.get("limit")).and_then(Value::as_u64));
                        m.gtfa_status_filters.lock().await.push(
                            opts.and_then(|o| o.pointer("/filters/status"))
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned),
                        );
                        if m.gtfa_return_429.load(Ordering::SeqCst) > 0 {
                            return (
                                StatusCode::TOO_MANY_REQUESTS,
                                Json(json!({ "error": { "code": 429, "message": "max usage reached" } })),
                            )
                                .into_response();
                        }
                        let pda = params.first().and_then(Value::as_str).unwrap_or("");
                        let txs: Vec<Value> = m
                            .session_chunks
                            .lock()
                            .await
                            .get(pda)
                            .map(|list| list.iter().map(|(_, tx)| tx.clone()).collect())
                            .unwrap_or_default();
                        (
                            StatusCode::OK,
                            Json(json!({ "jsonrpc": "2.0", "id": id, "result": { "data": txs } })),
                        )
                            .into_response()
                    }
                    "getSignaturesForAddress" => {
                        m.gsfa_calls.fetch_add(1, Ordering::SeqCst);
                        let pda = params.first().and_then(Value::as_str).unwrap_or("");
                        let entries: Vec<Value> = m
                            .session_chunks
                            .lock()
                            .await
                            .get(pda)
                            .map(|list| {
                                list.iter()
                                    .map(|(sig, _)| json!({ "signature": sig, "err": Value::Null }))
                                    .collect()
                            })
                            .unwrap_or_default();
                        (
                            StatusCode::OK,
                            Json(json!({ "jsonrpc": "2.0", "id": id, "result": entries })),
                        )
                            .into_response()
                    }
                    "getTransaction" => {
                        let sig = params.first().and_then(Value::as_str).unwrap_or("");
                        if let Some(hdr) = m.header_txs.lock().await.get(sig).cloned() {
                            return (
                                StatusCode::OK,
                                Json(json!({ "jsonrpc": "2.0", "id": id, "result": hdr })),
                            )
                                .into_response();
                        }
                        m.chunk_get_tx_calls.fetch_add(1, Ordering::SeqCst);
                        let tx = m
                            .chunk_txs
                            .lock()
                            .await
                            .get(sig)
                            .cloned()
                            .unwrap_or(Value::Null);
                        (
                            StatusCode::OK,
                            Json(json!({ "jsonrpc": "2.0", "id": id, "result": tx })),
                        )
                            .into_response()
                    }
                    _ => (
                        StatusCode::OK,
                        Json(json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null })),
                    )
                        .into_response(),
                }
            }),
        )
        .with_state(Arc::clone(&mock));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let tmp = tempfile::tempdir()?;
    let cfg = GatewayConfig {
        cache_dir: tmp.path().to_path_buf(),
        helius_enabled: true,
        solana_rpc_endpoints: vec![format!("http://{addr}/helius-rpc.com")],
        ..GatewayConfig::default()
    };
    let state = AppState::new(cfg).await?;
    let writer = make_sol_pubkey(70);

    // 1. Small session (9 chunks < 10): MUST skip gTFA and fetch via standard RPC.
    let small_session = make_sol_pubkey(71);
    let small_hdr_sig = make_sol_sig(71);
    mock.header_txs.lock().await.insert(
        small_hdr_sig.clone(),
        make_session_header_tx(&small_hdr_sig, &writer, &small_session, 9),
    );
    let mut small_chunks = Vec::new();
    for i in 0..9u32 {
        let csig = make_sol_sig(80 + u8::try_from(i).unwrap_or(0));
        let tx = make_post_chunk_tx(&csig, &writer, &small_session, i, &format!("c{i}"));
        mock.chunk_txs.lock().await.insert(csig.clone(), tx.clone());
        small_chunks.push((csig, tx));
    }
    mock.session_chunks
        .lock()
        .await
        .insert(small_session.clone(), small_chunks);

    let small_res = state
        .chain
        .read_asset(NetworkMode::Solana, &small_hdr_sig, None)
        .await;
    assert!(matches!(small_res, ReadOutcome::Found(ref a) if a.data == "c0c1c2c3c4c5c6c7c8"));
    assert_eq!(mock.gtfa_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mock.gsfa_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mock.chunk_get_tx_calls.load(Ordering::SeqCst), 9);

    // 2. Session with 10 chunks (>= 10): MUST call gTFA with limit=1000 & filters.status="succeeded"
    //    and make ZERO chunk getTransaction calls.
    let big_session = make_sol_pubkey(72);
    let big_hdr_sig = make_sol_sig(72);
    mock.header_txs.lock().await.insert(
        big_hdr_sig.clone(),
        make_session_header_tx(&big_hdr_sig, &writer, &big_session, 10),
    );
    let mut big_chunks = Vec::new();
    for i in 0..10u32 {
        let csig = make_sol_sig(100 + u8::try_from(i).unwrap_or(0));
        let tx = make_post_chunk_tx(&csig, &writer, &big_session, i, &format!("b{i}"));
        mock.chunk_txs.lock().await.insert(csig.clone(), tx.clone());
        big_chunks.push((csig, tx));
    }
    mock.session_chunks
        .lock()
        .await
        .insert(big_session.clone(), big_chunks);

    let big_res = state
        .chain
        .read_asset(NetworkMode::Solana, &big_hdr_sig, None)
        .await;
    assert!(matches!(big_res, ReadOutcome::Found(ref a) if a.data == "b0b1b2b3b4b5b6b7b8b9"));
    assert_eq!(mock.gtfa_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mock.gtfa_limits.lock().await.as_slice(), &[Some(1000)]);
    assert_eq!(
        mock.gtfa_status_filters.lock().await.as_slice(),
        &[Some("succeeded".to_string())]
    );
    assert_eq!(mock.chunk_get_tx_calls.load(Ordering::SeqCst), 9);

    // 3. gTFA 429 on sole Helius endpoint MUST skip 10x-cost getTransaction fallback!
    mock.gtfa_return_429.store(1, Ordering::SeqCst);
    let rl_session = make_sol_pubkey(73);
    let rl_hdr_sig = make_sol_sig(73);
    mock.header_txs.lock().await.insert(
        rl_hdr_sig.clone(),
        make_session_header_tx(&rl_hdr_sig, &writer, &rl_session, 12),
    );
    let gsfa_before = mock.gsfa_calls.load(Ordering::SeqCst);
    let chunk_tx_before = mock.chunk_get_tx_calls.load(Ordering::SeqCst);
    let rl_res = state
        .chain
        .read_asset(NetworkMode::Solana, &rl_hdr_sig, None)
        .await;
    assert!(matches!(rl_res, ReadOutcome::TransientError(_)));
    assert_eq!(
        mock.gtfa_calls.load(Ordering::SeqCst),
        2,
        "429 on sole Helius endpoint must trip cooldown after 1 attempt without 4x retry storm"
    );
    assert_eq!(
        mock.gsfa_calls.load(Ordering::SeqCst),
        gsfa_before,
        "429 on gTFA must not fall back to getSignaturesForAddress on same 429'd Helius endpoint"
    );
    assert_eq!(
        mock.chunk_get_tx_calls.load(Ordering::SeqCst),
        chunk_tx_before,
        "429 on gTFA must not fall back to getTransaction on same 429'd Helius endpoint"
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn test_immutable_solana_fresh_admin_gate_ttls_and_gate_meta_guard() -> TestResult {
    assert_eq!(TTL_ROWS_SECS, 300);
    assert_eq!(TTL_SNS_SECS, 1800);
    assert_eq!(TTL_PERMANENT_MISS_SECS, 300);

    let get_tx_calls = Arc::new(AtomicUsize::new(0));
    let gate_meta_calls = Arc::new(AtomicUsize::new(0));
    let backup_calls = Arc::new(AtomicUsize::new(0));

    let gtx = Arc::clone(&get_tx_calls);
    let gmc = Arc::clone(&gate_meta_calls);
    let primary_router = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let gtx = Arc::clone(&gtx);
            let gmc = Arc::clone(&gmc);
            async move {
                let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "getTransaction" => {
                        gtx.fetch_add(1, Ordering::SeqCst);
                        let sig = req.pointer("/params/0").and_then(Value::as_str).unwrap_or("");
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "slot": 900,
                                "blockTime": 1_796_900_000,
                                "meta": { "err": Value::Null },
                                "transaction": { "signatures": [sig], "message": { "accountKeys": [] } },
                                "iq": { "data": "refreshed-by-admin", "metadata": "{\"title\":\"refreshed\"}" }
                            }
                        }))
                    }
                    "iq_getTableMeta" => {
                        gmc.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "Method not found" }
                        }))
                    }
                    _ => Json(json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null })),
                }
            }
        }),
    );

    let bcalls = Arc::clone(&backup_calls);
    let backup_router = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let bcalls = Arc::clone(&bcalls);
            async move {
                bcalls.fetch_add(1, Ordering::SeqCst);
                let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "Method not found" }
                }))
            }
        }),
    );

    let l1 = TcpListener::bind("127.0.0.1:0").await?;
    let primary_addr = l1.local_addr()?;
    let t1 = tokio::spawn(async move {
        let _ = axum::serve(l1, primary_router).await;
    });

    let l2 = TcpListener::bind("127.0.0.1:0").await?;
    let backup_addr = l2.local_addr()?;
    let t2 = tokio::spawn(async move {
        let _ = axum::serve(l2, backup_router).await;
    });

    let tmp = tempfile::tempdir()?;
    let cfg = GatewayConfig {
        cache_dir: tmp.path().to_path_buf(),
        admin_token: Some("hardened-admin-secret".to_string()),
        solana_rpc_endpoints: vec![format!("http://{primary_addr}")],
        solana_backup_rpc_url: Some(format!("http://{backup_addr}")),
        rpc_hedge_delay_ms: 800,
        ..GatewayConfig::default()
    };
    let state = AppState::new(cfg).await?;
    let app = build_router(Arc::clone(&state));

    // Seed cached immutable Solana data URL asset + meta + SNS pointer.
    let sig = make_sol_sig(150);
    let cache_key = format!("solana:{sig}");
    let cached_asset = ChainAsset {
        id: sig.clone(),
        chain: "solana".to_string(),
        data: "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==".to_string(),
        metadata: "{\"title\":\"cached-meta\"}".to_string(),
        signer: Some(make_sol_pubkey(151)),
        block_time: Some(1_796_000_000),
        slot: Some(123),
    };
    state.cache.write_unless_denied(
        CacheEntryType::Data,
        &sig,
        &cache_key,
        &serde_json::to_vec(&cached_asset)?,
    )?;
    state.cache.write_unless_denied(
        CacheEntryType::Meta,
        &sig,
        &cache_key,
        b"{\"title\":\"cached-meta\"}",
    )?;
    state.cache.write_unless_denied(
        CacheEntryType::Sns,
        "cachedsite",
        "solana:sns:txt:cachedsite",
        sig.as_bytes(),
    )?;

    // 1. Unauthenticated and wrong-token ?fresh=1 MUST be ignored on all 5 immutable Solana routes!
    for uri in [
        format!("/data/{sig}?fresh=1"),
        format!("/meta/{sig}?fresh=1"),
        format!("/img/{sig}?fresh=1"),
        format!("/view/{sig}?fresh=1"),
        format!("/torrent/{sig}?fresh=1"),
    ] {
        let res_no_auth = app
            .clone()
            .oneshot(Request::builder().uri(&uri).body(Body::empty())?)
            .await?;
        assert_eq!(res_no_auth.status(), StatusCode::OK, "uri={uri}");

        let res_bad_auth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&uri)
                    .header(header::AUTHORIZATION, "Bearer wrong-token")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(res_bad_auth.status(), StatusCode::OK, "uri={uri}");
    }
    assert_eq!(
        get_tx_calls.load(Ordering::SeqCst),
        0,
        "unauthenticated or wrong-token ?fresh=1 must never hit RPC on immutable Solana routes"
    );

    // 2. Valid ADMIN_TOKEN allows ?fresh=1 cache bypass.
    let admin_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/data/{sig}?fresh=1"))
                .header(header::AUTHORIZATION, "Bearer hardened-admin-secret")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(admin_res.status(), StatusCode::OK);
    let admin_body = String::from_utf8(read_body(admin_res).await?)?;
    assert!(admin_body.contains("refreshed-by-admin"));
    assert_eq!(get_tx_calls.load(Ordering::SeqCst), 1);

    // 3. SNS route Cache-Control reflects raised TTL_SNS_SECS (1800s).
    let sns_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sns/cachedsite/record")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(sns_res.status(), StatusCode::OK);
    assert_eq!(
        sns_res
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=1800")
    );

    // 4. check_solana_gate latches -32601 Method not found once without backup hedge spam.
    let gate_pda = make_sol_pubkey(160);
    let wallet = make_sol_pubkey(161);
    for _ in 0..3 {
        let g_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/gate/{gate_pda}/check/{wallet}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(g_res.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(
        gate_meta_calls.load(Ordering::SeqCst),
        1,
        "unsupported iq_getTableMeta must latch after first -32601"
    );
    assert_eq!(
        backup_calls.load(Ordering::SeqCst),
        0,
        "unsupported iq_getTableMeta must not hedge to backup RPC"
    );

    t1.abort();
    t2.abort();
    Ok(())
}
