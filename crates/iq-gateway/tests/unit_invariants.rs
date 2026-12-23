use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State as AxumState;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use iq_gateway::auth::constant_time_token_eq;
use iq_gateway::cache::{
    CacheEntryType, CacheStore, DurableRowRecord, TTL_ENS_SECS, TTL_INDEX_SECS, TTL_ROWS_SECS,
    TTL_SNS_SECS, TTL_USER_SECS,
};
use iq_gateway::chain::{EvmRpcError, classify_evm_get_logs_non_range_error};
use iq_gateway::config::{
    DEFAULT_BSC_DEPLOY_BLOCK, DEFAULT_EVM_LOGS_MIN_SPAN, DEFAULT_EVM_LOGS_SPAN, GatewayConfig,
    NetworkMode, evm_network_spec, parse_network, parse_size_bytes,
};
use iq_gateway::metrics::GatewayMetrics;
use iq_gateway::site::{
    RESERVED_GATEWAY_PATHS, is_reserved_gateway_path, is_safe_site_path, is_well_known_path,
    parse_manifest, well_known_subpath,
};
use iq_gateway::verified::VerifiedControllers;
use iq_gateway::{AppState, build_router};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::net::TcpListener;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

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

#[test]
fn test_per_type_ttls_and_network_parsing_and_constant_time_auth() -> TestResult {
    assert_eq!(CacheEntryType::Rows.ttl_secs(), Some(TTL_ROWS_SECS));
    assert_eq!(CacheEntryType::Index.ttl_secs(), Some(TTL_INDEX_SECS));
    assert_eq!(CacheEntryType::Sns.ttl_secs(), Some(TTL_SNS_SECS));
    assert_eq!(CacheEntryType::Ens.ttl_secs(), Some(TTL_ENS_SECS));
    assert_eq!(CacheEntryType::User.ttl_secs(), Some(TTL_USER_SECS));
    assert_eq!(CacheEntryType::Data.ttl_secs(), None);
    assert_eq!(CacheEntryType::Img.ttl_secs(), None);
    assert_eq!(CacheEntryType::Site.ttl_secs(), None);

    assert_eq!(parse_network("solana")?, NetworkMode::Solana);
    assert_eq!(parse_network("sepolia")?, NetworkMode::Sepolia);
    assert_eq!(parse_network("monad")?, NetworkMode::Monad);
    assert_eq!(parse_network("monadTestnet")?, NetworkMode::MonadTestnet);
    assert_eq!(parse_network("robinhood")?, NetworkMode::Robinhood);
    assert_eq!(parse_network("bsc")?, NetworkMode::Bsc);
    assert_eq!(NetworkMode::Bsc.as_str(), "bsc");
    assert!(NetworkMode::Bsc.is_evm());
    assert!(NetworkMode::all_names().contains(&"bsc"));
    assert!(NetworkMode::evm_networks().contains(&NetworkMode::Bsc));
    let unknown_err = parse_network("unknown-chain")
        .err()
        .ok_or("expected unknown network error")?;
    assert!(unknown_err.to_string().contains("bsc"));
    assert!(parse_network("__proto__").is_err());
    assert!(parse_network("constructor").is_err());
    assert!(parse_network("prototype").is_err());

    let bsc_spec = evm_network_spec(NetworkMode::Bsc).ok_or("missing bsc spec")?;
    assert_eq!(bsc_spec.network, NetworkMode::Bsc);
    assert_eq!(bsc_spec.chain_id, 56);
    assert_eq!(bsc_spec.default_rpc, "https://bsc-dataseed.bnbchain.org");
    assert_eq!(
        bsc_spec.contract_address,
        "0x88af59e58C7E5DcbE7cc12972B90cff3fEEF7223"
    );
    assert_eq!(bsc_spec.currency, "BNB");
    assert_eq!(bsc_spec.explorer, "https://bscscan.com");

    assert_eq!(parse_size_bytes("10GB"), Some(10 * 1024 * 1024 * 1024));
    assert_eq!(parse_size_bytes("64MB"), Some(64 * 1024 * 1024));
    assert_eq!(parse_size_bytes("512KB"), Some(512 * 1024));

    assert!(constant_time_token_eq("secret-123", "secret-123"));
    assert!(!constant_time_token_eq("secret-123", "secret-124"));
    assert!(!constant_time_token_eq("secret-123", "secret"));
    assert!(!constant_time_token_eq("", ""));
    Ok(())
}

#[test]
fn test_bounded_disk_lru_pruning_preserves_durable_row_index() -> TestResult {
    let dir = tempfile::tempdir()?;
    let metrics = Arc::new(GatewayMetrics::new());
    let verified = Arc::new(VerifiedControllers::new(Arc::clone(&metrics)));
    let store = CacheStore::open(dir.path().to_path_buf(), 2048, metrics, verified)?;

    let durable = DurableRowRecord {
        network: "sepolia".to_string(),
        dbroot: "iqchan".to_string(),
        table_name: "general".to_string(),
        tx_id: format!("0x{}", "ab".repeat(32)),
        signer: Some("0x1111111111111111111111111111111111111111".to_string()),
        block_time: Some(1_765_000_000),
        row_json: "{\"body\":\"never pruned\"}".to_string(),
    };
    store.record_durable_row(&durable, "general", "never pruned")?;

    // Write 4 blobs of 800 bytes each (3200 bytes > 2048 max_bytes ceiling)
    for i in 0..4_u8 {
        let payload = vec![b'a' + i; 800];
        let id = format!("blob-{i}");
        store.write_unless_denied(CacheEntryType::Data, &id, &id, &payload)?;
    }

    let stats = store.stats()?;
    assert!(stats.total_bytes <= 2048);
    assert_eq!(stats.durable_rows, 1);

    let rows = store.list_durable_rows("sepolia", "iqchan", "general", 10)?;
    assert_eq!(rows.len(), 1);
    Ok(())
}

#[test]
fn test_manifest_v1_gateway_and_iqoogle_formats_and_path_traversal_guard() -> TestResult {
    let gw_v1 = parse_manifest(&json!({
        "index": { "path": "home.html" },
        "paths": {
            "home.html": { "id": "sig-home" },
            "style.css": { "id": "sig-css" }
        }
    }))?;
    assert_eq!(gw_v1.version, 1);
    assert_eq!(gw_v1.index_path, "home.html");
    assert_eq!(gw_v1.files.len(), 2);

    let iqoogle_v1 = parse_manifest(&json!({
        "index.html": { "txId": "sig-idx" },
        "app.js": { "txId": "sig-js" }
    }))?;
    assert_eq!(iqoogle_v1.version, 1);
    assert_eq!(iqoogle_v1.files.len(), 2);

    assert!(is_safe_site_path("index.html"));
    assert!(is_safe_site_path("assets/logo.svg"));
    assert!(!is_safe_site_path("../etc/passwd"));
    assert!(!is_safe_site_path("foo/%2e%2e/secret"));
    assert!(!is_safe_site_path("a\\b"));
    assert!(!is_safe_site_path("//evil.com/x"));
    assert!(!is_safe_site_path("javascript:alert(1)"));
    Ok(())
}

#[tokio::test]
async fn test_sse_live_notify_push_and_site_path_traversal_400() -> TestResult {
    let pda = make_sol_pubkey(95);
    let signer = make_sol_pubkey(96);
    let tx_sig = make_sol_sig(95);

    let tx_sig_clone = tx_sig.clone();
    let pda_clone = pda.clone();
    let signer_clone = signer.clone();
    let mock_router = Router::new().route(
        "/sol",
        post(
            move |AxumState(()): AxumState<()>, Json(req): Json<Value>| {
                let tx_sig = tx_sig_clone.clone();
                let pda = pda_clone.clone();
                let signer = signer_clone.clone();
                async move {
                    let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
                    let sig = req
                        .pointer("/params/0")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let result = if sig == tx_sig {
                        json!({
                            "slot": 1_u64,
                            "blockTime": 1_765_000_000_i64,
                            "meta": { "err": Value::Null },
                            "transaction": {
                                "message": {
                                    "accountKeys": [
                                        { "pubkey": signer, "signer": true },
                                        { "pubkey": pda, "signer": false }
                                    ],
                                    "instructions": []
                                }
                            },
                            "iq": { "data": "{\"msg\":\"live sse hello\"}", "metadata": "" }
                        })
                    } else {
                        Value::Null
                    };
                    (
                        StatusCode::OK,
                        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                    )
                        .into_response()
                }
            },
        ),
    );

    let mock_listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_addr = mock_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let tmp_dir = tempfile::tempdir()?;
    let cfg = GatewayConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        cache_dir: tmp_dir.path().to_path_buf(),
        max_cache_bytes: 8 * 1024 * 1024,
        admin_token: Some("tok".to_string()),
        site_sandbox_domain: None,
        solana_rpc_endpoints: vec![format!("http://{mock_addr}/sol")],
        evm_rpc_endpoints: BTreeMap::new(),
        evm_contract_overrides: BTreeMap::new(),
        default_evm_network: NetworkMode::Sepolia,
        sse_max_per_table: 4,
        sse_max_global: 16,
        version: "2.0.0-test".to_string(),
        ..GatewayConfig::default()
    };

    let state = AppState::new(cfg).await?;
    let app = build_router(state);
    let gw_listener = TcpListener::bind("127.0.0.1:0").await?;
    let gw_addr = gw_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(gw_listener, app).await;
    });

    let client = Client::builder().timeout(Duration::from_secs(5)).build()?;

    // 1. Encoded traversal and backslash paths on /site/:sig/* return 400
    let trav_resp = client
        .get(format!(
            "http://{gw_addr}/site/{tx_sig}/assets/%252e%252e/secret"
        ))
        .send()
        .await?;
    assert_eq!(trav_resp.status(), StatusCode::BAD_REQUEST);

    let backslash_resp = client
        .get(format!("http://{gw_addr}/site/{tx_sig}/assets%5Csecret"))
        .send()
        .await?;
    assert_eq!(backslash_resp.status(), StatusCode::BAD_REQUEST);

    // 2. Open SSE stream, read hello event, trigger /notify, receive live row event!
    let mut sse_resp = client
        .get(format!("http://{gw_addr}/table/{pda}/subscribe"))
        .send()
        .await?;
    assert_eq!(sse_resp.status(), StatusCode::OK);

    let first_chunk = sse_resp.chunk().await?.ok_or("missing sse hello chunk")?;
    let first_text = std::str::from_utf8(&first_chunk)?;
    assert!(first_text.contains("event: hello"));

    let notify_resp = client
        .post(format!("http://{gw_addr}/table/{pda}/notify"))
        .json(&json!({ "txSignature": tx_sig }))
        .send()
        .await?;
    assert_eq!(notify_resp.status(), StatusCode::OK);

    let row_chunk = tokio::time::timeout(Duration::from_secs(3), sse_resp.chunk())
        .await??
        .ok_or("missing sse row chunk")?;
    let row_text = std::str::from_utf8(&row_chunk)?;
    assert!(row_text.contains("event: row"));
    assert!(row_text.contains("live sse hello"));
    Ok(())
}

#[test]
fn test_bsc_env_overrides_and_deploy_block_defaults() -> TestResult {
    let default_cfg = GatewayConfig::default();
    assert_eq!(
        default_cfg.evm_rpc_url(NetworkMode::Bsc),
        Some("https://bsc-dataseed.bnbchain.org")
    );
    assert_eq!(
        default_cfg.evm_contract_address(NetworkMode::Bsc),
        Some("0x88af59e58C7E5DcbE7cc12972B90cff3fEEF7223")
    );
    assert_eq!(
        default_cfg.evm_deploy_block(NetworkMode::Bsc),
        Some(DEFAULT_BSC_DEPLOY_BLOCK)
    );
    assert_eq!(
        default_cfg.evm_deploy_block(NetworkMode::Bsc),
        Some(140_027_903)
    );

    let env_map: BTreeMap<&str, &str> = BTreeMap::from([
        ("IQETH_RPC_ENDPOINT", "https://fallback-evm.example"),
        ("IQETH_RPC_BSC", "https://bsc-custom.example/rpc"),
        ("IQETH_DEPLOY_BLOCK_BSC", "145000000"),
        ("IQETH_DEPLOY_BLOCK_SEPOLIA", "7000000"),
        ("IQETH_DEFAULT_NETWORK", "bsc"),
    ]);
    let cfg = GatewayConfig::from_env_with(|k| env_map.get(k).map(|v| (*v).to_string()));
    assert_eq!(
        cfg.evm_rpc_url(NetworkMode::Bsc),
        Some("https://bsc-custom.example/rpc")
    );
    assert_eq!(
        cfg.evm_rpc_url(NetworkMode::Robinhood),
        Some("https://fallback-evm.example")
    );
    assert_eq!(cfg.evm_deploy_block(NetworkMode::Bsc), Some(145_000_000));
    assert_eq!(cfg.evm_deploy_block(NetworkMode::Sepolia), Some(7_000_000));
    assert_eq!(cfg.default_evm_network, NetworkMode::Bsc);

    // Invalid non-numeric deploy block keeps built-in BSC default.
    let bad_env: BTreeMap<&str, &str> =
        BTreeMap::from([("IQETH_DEPLOY_BLOCK_BSC", "not-a-number")]);
    let bad_cfg = GatewayConfig::from_env_with(|k| bad_env.get(k).map(|v| (*v).to_string()));
    assert_eq!(
        bad_cfg.evm_deploy_block(NetworkMode::Bsc),
        Some(140_027_903)
    );
    assert_eq!(default_cfg.evm_logs_span, DEFAULT_EVM_LOGS_SPAN);
    assert_eq!(default_cfg.evm_logs_min_span, DEFAULT_EVM_LOGS_MIN_SPAN);

    let span_env: BTreeMap<&str, &str> =
        BTreeMap::from([("IQETH_LOGS_SPAN", "10000"), ("IQETH_LOGS_MIN_SPAN", "25")]);
    let span_cfg = GatewayConfig::from_env_with(|k| span_env.get(k).map(|v| (*v).to_string()));
    assert_eq!(span_cfg.evm_logs_span, 10_000);
    assert_eq!(span_cfg.evm_logs_min_span, 25);

    // Zero or invalid spans keep defaults.
    let zero_env: BTreeMap<&str, &str> =
        BTreeMap::from([("IQETH_LOGS_SPAN", "0"), ("IQETH_LOGS_MIN_SPAN", "0")]);
    let zero_cfg = GatewayConfig::from_env_with(|k| zero_env.get(k).map(|v| (*v).to_string()));
    assert_eq!(zero_cfg.evm_logs_span, DEFAULT_EVM_LOGS_SPAN);
    assert_eq!(zero_cfg.evm_logs_min_span, DEFAULT_EVM_LOGS_MIN_SPAN);

    // Non-range error classifier rules (BSC -32005, EIP-4444, -32601, rate/auth vs range hints).
    assert_eq!(
        classify_evm_get_logs_non_range_error(&EvmRpcError {
            code: Some(-32005),
            http_status: None,
            message: "limit exceeded".to_string(),
        }),
        Some("RPC limit exceeded (-32005)")
    );
    assert_eq!(
        classify_evm_get_logs_non_range_error(&EvmRpcError {
            code: Some(-32005),
            http_status: None,
            message: "query returned more than 10000 results".to_string(),
        }),
        None
    );
    assert_eq!(
        classify_evm_get_logs_non_range_error(&EvmRpcError {
            code: Some(4444),
            http_status: None,
            message: "history pruned".to_string(),
        }),
        Some("pruned history (4444)")
    );
    assert_eq!(
        classify_evm_get_logs_non_range_error(&EvmRpcError {
            code: Some(-32601),
            http_status: None,
            message: "method not found".to_string(),
        }),
        Some("eth_getLogs unsupported (-32601)")
    );
    assert_eq!(
        classify_evm_get_logs_non_range_error(&EvmRpcError {
            code: None,
            http_status: Some(429),
            message: "evm rpc http 429".to_string(),
        }),
        Some("RPC rate/auth/method limit")
    );
    assert_eq!(
        classify_evm_get_logs_non_range_error(&EvmRpcError {
            code: Some(-32000),
            http_status: None,
            message: "block range is too wide".to_string(),
        }),
        None
    );
    Ok(())
}

#[test]
fn well_known_reservation_blocks_encoded_case_and_slash_variants() {
    assert!(RESERVED_GATEWAY_PATHS.contains(&"/.well-known"));

    for reserved in [
        "/.well-known",
        "/.well-known/",
        "/.well-known/acme-challenge/token123",
        "/.WELL-KNOWN/acme-challenge/token123",
        "/.Well-Known/security.txt",
        "//.well-known/acme-challenge/token123",
        "\\.well-known\\security.txt",
        "/%2ewell-known/acme-challenge/token123",
        "/%2e%77ell-known/security.txt",
        "/%252ewell-known/acme-challenge/token123",
        "/.well-known/%ZZbad",
    ] {
        assert!(
            is_well_known_path(reserved),
            "expected is_well_known_path to match {reserved}"
        );
        assert!(
            is_reserved_gateway_path(reserved),
            "expected is_reserved_gateway_path to match {reserved}"
        );
    }

    assert_eq!(
        well_known_subpath("/.WELL-KNOWN/acme-challenge/token123").as_deref(),
        Some("acme-challenge/token123")
    );
    assert_eq!(
        well_known_subpath("/%252ewell-known/security.txt").as_deref(),
        Some("security.txt")
    );

    for tenant in [
        "/",
        "/index.html",
        "/.well-known-other/file.txt",
        "/assets/.well-known/info.json",
        "/%ZZinvalid",
    ] {
        assert!(
            !is_well_known_path(tenant),
            "expected is_well_known_path NOT to match {tenant}"
        );
        assert!(
            !is_reserved_gateway_path(tenant),
            "expected is_reserved_gateway_path NOT to match {tenant}"
        );
    }
}
