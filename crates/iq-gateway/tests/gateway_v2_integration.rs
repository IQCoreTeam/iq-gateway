use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::State as AxumState;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use flate2::read::GzDecoder;
use iq_gateway::auth::public_reader;
use iq_gateway::cache::{CacheEntryType, CacheError, DurableRowRecord};
use iq_gateway::config::{GatewayConfig, NetworkMode, evm_network_spec};
use iq_gateway::site::{rfc9530_sha256_digest, sandbox_subdomain_label, sha256_etag};
use iq_gateway::verified::{
    SiteRequestDecisionInput, VerifiedCacheWriteDisposition, VerifiedContentKind,
    VerifiedCspPolicy, VerifiedEvmCallKind, VerifiedGateCheckResult, VerifiedHostClass,
    VerifiedIngestChain, VerifiedLookupResolution, VerifiedNotifyDecision, VerifiedPathClass,
    VerifiedRangeOutcome, VerifiedReadPhase, VerifiedRouteTarget, VerifiedTxExecOutcome,
};
use iq_gateway::{AppState, build_router};
use reqwest::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const ADMIN_TOKEN: &str = "super-secret-iq-admin-token-2026";
const VALID_EVM_WALLET_RICH: &str = "0x1111111111111111111111111111111111111111";
const VALID_EVM_WALLET_POOR: &str = "0x2222222222222222222222222222222222222222";
const VALID_EVM_TOKEN: &str = "0x3333333333333333333333333333333333333333";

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

fn make_evm_tx_hash(seed: u8) -> String {
    let mut bytes = [seed; 32];
    for (idx, b) in bytes.iter_mut().enumerate() {
        *b = seed.wrapping_add(u8::try_from(idx).unwrap_or(0));
    }
    format!("0x{}", hex::encode(bytes))
}

#[derive(Default)]
struct MockRpcState {
    sol_txs: Mutex<HashMap<String, Value>>,
    sol_transient_failures_left: Mutex<HashMap<String, usize>>,
    sol_get_tx_calls: AtomicUsize,
    sol_delay_ms: AtomicUsize,
    sol_table_metas: Mutex<HashMap<String, Value>>,
    sol_balances: Mutex<HashMap<String, u64>>,
    sol_spl_balances: Mutex<HashMap<String, String>>,
    evm_txs: Mutex<HashMap<String, Value>>,
    evm_receipts: Mutex<HashMap<String, Value>>,
    evm_table_metas: Mutex<HashMap<String, Value>>,
    evm_erc20_balances: Mutex<HashMap<String, String>>,
}

async fn mock_sol_rpc_handler(
    AxumState(mock): AxumState<Arc<MockRpcState>>,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req
        .get("params")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    match method {
        "getTransaction" => {
            mock.sol_get_tx_calls.fetch_add(1, Ordering::SeqCst);
            let delay = mock.sol_delay_ms.load(Ordering::SeqCst);
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(u64::try_from(delay).unwrap_or(0))).await;
            }
            let sig = params.first().and_then(Value::as_str).unwrap_or("");
            {
                let mut fails = mock.sol_transient_failures_left.lock().await;
                if let Some(left) = fails.get_mut(sig)
                    && *left > 0
                {
                    *left -= 1;
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({ "error": "rate limited" })),
                    )
                        .into_response();
                }
            }
            let map = mock.sol_txs.lock().await;
            let result = map.get(sig).cloned().unwrap_or(Value::Null);
            (
                StatusCode::OK,
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
            )
                .into_response()
        }
        "iq_getTableMeta" => {
            let pda = params.first().and_then(Value::as_str).unwrap_or("");
            let map = mock.sol_table_metas.lock().await;
            let result = map.get(pda).cloned().unwrap_or(Value::Null);
            (
                StatusCode::OK,
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
            )
                .into_response()
        }
        "getBalance" => {
            let wallet = params.first().and_then(Value::as_str).unwrap_or("");
            let map = mock.sol_balances.lock().await;
            let lamports = map.get(wallet).copied().unwrap_or(1_000_000_000);
            (
                StatusCode::OK,
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": { "value": lamports } })),
            )
                .into_response()
        }
        "getTokenAccountsByOwner" => {
            let wallet = params.first().and_then(Value::as_str).unwrap_or("");
            let map = mock.sol_spl_balances.lock().await;
            let amt = map.get(wallet).cloned().unwrap_or_else(|| "0".to_string());
            (
                StatusCode::OK,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "value": [{
                            "account": {
                                "data": {
                                    "parsed": {
                                        "info": {
                                            "tokenAmount": { "amount": amt }
                                        }
                                    }
                                }
                            }
                        }]
                    }
                })),
            )
                .into_response()
        }
        _ => (
            StatusCode::OK,
            Json(json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null })),
        )
            .into_response(),
    }
}

async fn mock_evm_rpc_handler(
    AxumState(mock): AxumState<Arc<MockRpcState>>,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req
        .get("params")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let result = match method {
        "eth_getTransactionByHash" => {
            let hash = params.first().and_then(Value::as_str).unwrap_or("");
            mock.evm_txs
                .lock()
                .await
                .get(hash)
                .cloned()
                .unwrap_or(Value::Null)
        }
        "eth_getTransactionReceipt" => {
            let hash = params.first().and_then(Value::as_str).unwrap_or("");
            mock.evm_receipts
                .lock()
                .await
                .get(hash)
                .cloned()
                .unwrap_or(Value::Null)
        }
        "iq_getTableMeta" => {
            let root = params.first().and_then(Value::as_str).unwrap_or("");
            let table = params.get(1).and_then(Value::as_str).unwrap_or("");
            let key = format!("{root}:{table}");
            mock.evm_table_metas
                .lock()
                .await
                .get(&key)
                .cloned()
                .unwrap_or(Value::Null)
        }
        "eth_getBalance" => json!("0xde0b6b3a7640000"),
        "eth_call" => {
            let data = params
                .first()
                .and_then(|v| v.get("data"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let wallet_suffix = if data.len() >= 40 {
                format!("0x{}", &data[data.len() - 40..])
            } else {
                String::new()
            };
            let bal_hex = mock
                .evm_erc20_balances
                .lock()
                .await
                .get(&wallet_suffix.to_ascii_lowercase())
                .cloned()
                .unwrap_or_else(|| "0x0".to_string());
            json!(bal_hex)
        }
        _ => Value::Null,
    };

    (
        StatusCode::OK,
        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
    )
}

struct TestHarness {
    base_url: String,
    client: Client,
    mock: Arc<MockRpcState>,
    state: Arc<AppState>,
    _tmp_dir: tempfile::TempDir,
}

async fn spawn_harness(
    sandbox_domain: Option<&str>,
    sse_max_per_table: usize,
    sse_max_global: usize,
) -> Result<TestHarness, Box<dyn std::error::Error + Send + Sync>> {
    let mock = Arc::new(MockRpcState::default());

    let mock_router = Router::new()
        .route("/sol", post(mock_sol_rpc_handler))
        .route("/evm", post(mock_evm_rpc_handler))
        .with_state(Arc::clone(&mock));
    let mock_listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_addr = mock_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let tmp_dir = tempfile::tempdir()?;
    let mut evm_rpcs = BTreeMap::new();
    for &net in NetworkMode::evm_networks() {
        evm_rpcs.insert(net, format!("http://{mock_addr}/evm"));
    }

    let cfg = GatewayConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        cache_dir: tmp_dir.path().to_path_buf(),
        max_cache_bytes: 16 * 1024 * 1024,
        admin_token: Some(ADMIN_TOKEN.to_string()),
        site_sandbox_domain: sandbox_domain.map(ToOwned::to_owned),
        solana_rpc_endpoints: vec![format!("http://{mock_addr}/sol")],
        evm_rpc_endpoints: evm_rpcs,
        evm_contract_overrides: BTreeMap::new(),
        default_evm_network: NetworkMode::Sepolia,
        sse_max_per_table,
        sse_max_global,
        version: "2.0.0-test".to_string(),
        ..GatewayConfig::default()
    };

    let state = AppState::new(cfg).await?;
    let app = build_router(Arc::clone(&state));
    let gw_listener = TcpListener::bind("127.0.0.1:0").await?;
    let gw_addr = gw_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(gw_listener, app).await;
    });

    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;

    Ok(TestHarness {
        base_url: format!("http://{gw_addr}"),
        client,
        mock,
        state,
        _tmp_dir: tmp_dir,
    })
}

fn sol_ok_tx(data: &str, accounts: &[&str]) -> Value {
    let keys: Vec<Value> = accounts
        .iter()
        .enumerate()
        .map(|(i, k)| json!({ "pubkey": k, "signer": i == 0 }))
        .collect();
    json!({
        "slot": 400_000_123_u64,
        "blockTime": 1_765_000_000_i64,
        "meta": { "err": Value::Null },
        "transaction": {
            "message": {
                "accountKeys": keys,
                "instructions": []
            }
        },
        "iq": { "data": data, "metadata": "" }
    })
}

#[tokio::test]
async fn test_view_xss_proto_allowlist_and_malformed_host() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let sig = make_sol_sig(1);
    let signer = make_sol_pubkey(1);
    h.mock.sol_txs.lock().await.insert(
        sig.clone(),
        sol_ok_tx("<script>alert('body')</script> & \"quotes\"", &[&signer]),
    );

    let resp = h
        .client
        .get(format!("{}/view/{sig}", h.base_url))
        .header("x-forwarded-proto", "https\"><script>alert(1)</script>")
        .header("host", "evil.com\"><svg onload=alert(2)>")
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let csp = resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("script-src 'none'"));
    assert_eq!(
        resp.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let body = resp.text().await?;
    assert!(!body.contains("<script>"));
    assert!(!body.contains("onload=alert"));
    assert!(body.contains("https://gateway.iqlabs.dev/img/"));
    assert!(body.contains("&lt;script&gt;alert(&#39;body&#39;)&lt;/script&gt;"));

    let http_resp = h
        .client
        .get(format!("{}/view/{sig}", h.base_url))
        .header("x-forwarded-proto", "http")
        .header("host", "gw.example.org:8080")
        .send()
        .await?;
    assert_eq!(http_resp.status(), StatusCode::OK);
    let http_body = http_resp.text().await?;
    assert!(http_body.contains("http://gw.example.org:8080/img/"));
    Ok(())
}

#[tokio::test]
async fn test_img_unwraps_envelope_and_sandboxes_svg_with_csp() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let signer = make_sol_pubkey(2);

    // 1x1 valid PNG wrapped in {kind: "image", body: "data:image/png;base64,..."}
    let png_bytes: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R',
    ];
    let png_sig = make_sol_sig(2);
    let png_envelope = json!({
        "kind": "image",
        "body": format!("data:image/png;base64,{}", BASE64_STD.encode(png_bytes)),
        "who": signer,
    })
    .to_string();
    h.mock
        .sol_txs
        .lock()
        .await
        .insert(png_sig.clone(), sol_ok_tx(&png_envelope, &[&signer]));

    let png_resp = h
        .client
        .get(format!("{}/img/{png_sig}.png", h.base_url))
        .send()
        .await?;
    assert_eq!(png_resp.status(), StatusCode::OK);
    assert_eq!(
        png_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(png_resp.bytes().await?.as_ref(), png_bytes);

    // Raw SVG with inline script must carry sandboxed CSP + nosniff
    let svg_sig = make_sol_sig(3);
    let svg_payload = "<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
    h.mock
        .sol_txs
        .lock()
        .await
        .insert(svg_sig.clone(), sol_ok_tx(svg_payload, &[&signer]));

    let svg_resp = h
        .client
        .get(format!("{}/img/{svg_sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(svg_resp.status(), StatusCode::OK);
    assert_eq!(
        svg_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/svg+xml")
    );
    assert_eq!(
        svg_resp
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(
        svg_resp
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    Ok(())
}

#[tokio::test]
async fn test_notify_64k_cap_returns_413_without_hitting_rpc() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let pda = make_sol_pubkey(10);
    let big_body = "x".repeat(65_537);

    let sol_resp = h
        .client
        .post(format!("{}/table/{pda}/notify", h.base_url))
        .header("content-type", "application/json")
        .body(big_body.clone())
        .send()
        .await?;
    assert_eq!(sol_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let evm_resp = h
        .client
        .post(format!(
            "{}/table/myroot/posts/notify?network=sepolia",
            h.base_url
        ))
        .header("content-type", "application/json")
        .body(big_body)
        .send()
        .await?;
    assert_eq!(evm_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(h.mock.sol_get_tx_calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn test_snapshot_auth_wal_safe_tar_gz_and_manifest() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let sig = make_sol_sig(12);
    let signer = make_sol_pubkey(12);
    h.mock
        .sol_txs
        .lock()
        .await
        .insert(sig.clone(), sol_ok_tx("hello snapshot world", &[&signer]));

    let data_res = h
        .client
        .get(format!("{}/data/{sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(data_res.status(), StatusCode::OK);

    // Unauthenticated snapshot -> 401
    let unauth = h
        .client
        .get(format!("{}/cache/snapshot", h.base_url))
        .send()
        .await?;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Wrong bearer -> 401
    let bad_auth = h
        .client
        .get(format!("{}/cache/snapshot", h.base_url))
        .header("authorization", "Bearer wrong-token")
        .send()
        .await?;
    assert_eq!(bad_auth.status(), StatusCode::UNAUTHORIZED);

    // Authenticated snapshot -> 200 valid tar.gz containing consistent VACUUM INTO cache.db and no -wal/-shm
    let ok_snap = h
        .client
        .get(format!("{}/cache/snapshot", h.base_url))
        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
        .send()
        .await?;
    assert_eq!(ok_snap.status(), StatusCode::OK);
    assert_eq!(
        ok_snap
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/gzip")
    );
    let archive_bytes = ok_snap.bytes().await?;

    let mut archive = tar::Archive::new(GzDecoder::new(archive_bytes.as_ref()));
    let mut saw_db = false;
    let mut saw_wal_or_shm = false;
    let unpack_dir = tempfile::tempdir()?;
    for entry_res in archive.entries()? {
        let mut entry = entry_res?;
        let path_str = entry.path()?.to_string_lossy().to_string();
        if path_str == "cache.db" {
            saw_db = true;
            let mut db_bytes = Vec::new();
            entry.read_to_end(&mut db_bytes)?;
            std::fs::write(unpack_dir.path().join("cache.db"), db_bytes)?;
        }
        if path_str.ends_with("-wal") || path_str.ends_with("-shm") {
            saw_wal_or_shm = true;
        }
    }
    assert!(saw_db);
    assert!(!saw_wal_or_shm);

    let unpacked_conn = rusqlite::Connection::open(unpack_dir.path().join("cache.db"))?;
    let integrity: String = unpacked_conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    assert_eq!(integrity, "ok");
    let count: i64 =
        unpacked_conn.query_row("SELECT COUNT(*) FROM cache_entries", [], |r| r.get(0))?;
    assert!(count >= 1);

    // Manifest JSON returns exact SHA-256 digests
    let manifest_resp = h
        .client
        .get(format!("{}/cache/manifest.json", h.base_url))
        .send()
        .await?;
    assert_eq!(manifest_resp.status(), StatusCode::OK);
    let manifest: Value = manifest_resp.json().await?;
    assert_eq!(manifest.get("version").and_then(Value::as_u64), Some(2));
    let entries = manifest
        .get("entries")
        .and_then(Value::as_array)
        .ok_or("missing entries array")?;
    assert!(!entries.is_empty());
    let first_sha = entries
        .first()
        .and_then(|e| e.get("sha256"))
        .and_then(Value::as_str)
        .unwrap_or("");
    assert_eq!(first_sha.len(), 64);
    Ok(())
}

#[tokio::test]
async fn test_invalid_network_returns_400_for_prototype_and_unknown_values() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let sig = make_sol_sig(15);

    for bad_net in ["__proto__", "constructor", "toString", "evilnet"] {
        let r = h
            .client
            .get(format!("{}/data/{sig}?network={bad_net}", h.base_url))
            .send()
            .await?;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        let g = h
            .client
            .get(format!(
                "{}/gate/root1/board1/check/{VALID_EVM_WALLET_RICH}?network={bad_net}",
                h.base_url
            ))
            .send()
            .await?;
        assert_eq!(g.status(), StatusCode::BAD_REQUEST);

        let s = h
            .client
            .get(format!("{}/search?q=hello&network={bad_net}", h.base_url))
            .send()
            .await?;
        assert_eq!(s.status(), StatusCode::BAD_REQUEST);
    }
    Ok(())
}

#[tokio::test]
async fn test_evm_token_address_gate_and_bigint_u128_thresholds() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;

    // Threshold > 2^53 - 1 using `tokenAddress` (the exact field live `main` ignored!)
    h.mock.evm_table_metas.lock().await.insert(
        "iqchan:gated".to_string(),
        json!({
            "gate": {
                "tokenAddress": VALID_EVM_TOKEN,
                "amount": "1000000000000000000000",
                "gateType": 0
            }
        }),
    );
    // Rich wallet holds 2 * 10^21 wei = 0x6c6b935b8bbd400000
    h.mock.evm_erc20_balances.lock().await.insert(
        VALID_EVM_WALLET_RICH.to_ascii_lowercase(),
        "0x00000000000000000000000000000000000000000000006c6b935b8bbd400000".to_string(),
    );
    // Poor wallet holds 5 * 10^20 wei = 0x1b1ae4d6e2ef500000
    h.mock.evm_erc20_balances.lock().await.insert(
        VALID_EVM_WALLET_POOR.to_ascii_lowercase(),
        "0x00000000000000000000000000000000000000000000001b1ae4d6e2ef500000".to_string(),
    );

    let rich_resp = h
        .client
        .get(format!(
            "{}/gate/iqchan/gated/check/{VALID_EVM_WALLET_RICH}?network=monad",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(rich_resp.status(), StatusCode::OK);
    let rich_json: Value = rich_resp.json().await?;
    assert_eq!(
        rich_json.get("meetsGate").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        rich_json.get("tokenAddress").and_then(Value::as_str),
        Some(VALID_EVM_TOKEN)
    );
    assert_eq!(
        rich_json.get("gateResult").and_then(Value::as_str),
        Some("GateBigIntSafeAllowed")
    );

    let poor_resp = h
        .client
        .get(format!(
            "{}/gate/iqchan/gated/check/{VALID_EVM_WALLET_POOR}?network=monad",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(poor_resp.status(), StatusCode::OK);
    let poor_json: Value = poor_resp.json().await?;
    assert_eq!(
        poor_json.get("meetsGate").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        poor_json.get("gateResult").and_then(Value::as_str),
        Some("GateDenied")
    );

    // Solana SPL BigInt u64 threshold > 2^53 - 1
    let sol_table = make_sol_pubkey(20);
    let sol_mint = make_sol_pubkey(21);
    let sol_wallet = make_sol_pubkey(22);
    h.mock.sol_table_metas.lock().await.insert(
        sol_table.clone(),
        json!({ "gate": { "mint": sol_mint, "amount": "9007199254740995" } }),
    );
    h.mock
        .sol_balances
        .lock()
        .await
        .insert(sol_wallet.clone(), 50_000_000);
    h.mock
        .sol_spl_balances
        .lock()
        .await
        .insert(sol_wallet.clone(), "18014398509481990".to_string());

    let sol_gate_resp = h
        .client
        .get(format!(
            "{}/gate/{sol_table}/check/{sol_wallet}",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(sol_gate_resp.status(), StatusCode::OK);
    let sol_gate_json: Value = sol_gate_resp.json().await?;
    assert_eq!(
        sol_gate_json.get("meetsGate").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        sol_gate_json.get("gateResult").and_then(Value::as_str),
        Some("GateBigIntSafeAllowed")
    );
    Ok(())
}

#[tokio::test]
async fn test_solana_and_evm_notify_fail_closed_and_index_fts5() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let target_pda = make_sol_pubkey(30);
    let foreign_pda = make_sol_pubkey(31);
    let signer = make_sol_pubkey(32);

    // 1. Solana meta.err != null -> 400
    let failed_sig = make_sol_sig(30);
    h.mock.sol_txs.lock().await.insert(
        failed_sig.clone(),
        json!({
            "meta": { "err": { "InstructionError": [0, "Custom"] } },
            "transaction": { "message": { "accountKeys": [signer, target_pda] } },
            "iq": { "data": "{\"body\":\"should never index\"}" }
        }),
    );
    let r_err = h
        .client
        .post(format!("{}/table/{target_pda}/notify", h.base_url))
        .json(&json!({ "txSignature": failed_sig, "row": { "body": "spoofed" } }))
        .send()
        .await?;
    assert_eq!(r_err.status(), StatusCode::BAD_REQUEST);

    // 2. Solana foreign table -> 403
    let foreign_sig = make_sol_sig(31);
    h.mock.sol_txs.lock().await.insert(
        foreign_sig.clone(),
        sol_ok_tx("{\"body\":\"foreign\"}", &[&signer, &foreign_pda]),
    );
    let r_foreign = h
        .client
        .post(format!("{}/table/{target_pda}/notify", h.base_url))
        .json(&json!({ "txSignature": foreign_sig }))
        .send()
        .await?;
    assert_eq!(r_foreign.status(), StatusCode::FORBIDDEN);

    // 3. Solana valid tx -> 200, indexed into durable_row_index + FTS5 (ignoring body.row!)
    let good_sig = make_sol_sig(32);
    h.mock.sol_txs.lock().await.insert(
        good_sig.clone(),
        sol_ok_tx(
            "{\"body\":\"verified quantum beacon\"}",
            &[&signer, &target_pda],
        ),
    );
    let r_ok = h
        .client
        .post(format!("{}/table/{target_pda}/notify", h.base_url))
        .json(&json!({ "txSignature": good_sig, "row": { "body": "spoofed_body" } }))
        .send()
        .await?;
    assert_eq!(r_ok.status(), StatusCode::OK);
    let r_ok_json: Value = r_ok.json().await?;
    assert_eq!(r_ok_json.get("cached").and_then(Value::as_bool), Some(true));

    // Verify FTS5 search finds the chain-decoded row and NOT the spoofed body
    let search_good = h
        .client
        .get(format!("{}/search?q=quantum+beacon", h.base_url))
        .send()
        .await?;
    assert_eq!(search_good.status(), StatusCode::OK);
    let search_json: Value = search_good.json().await?;
    assert_eq!(search_json.get("count").and_then(Value::as_u64), Some(1));

    let search_spoof = h
        .client
        .get(format!("{}/search?q=spoofed_body", h.base_url))
        .send()
        .await?;
    let spoof_json: Value = search_spoof.json().await?;
    assert_eq!(spoof_json.get("count").and_then(Value::as_u64), Some(0));

    // 4. EVM notify verification (reverted 400, wrong tx.to 403, valid 200)
    let sepolia_contract = evm_network_spec(NetworkMode::Sepolia)
        .ok_or("missing sepolia spec")?
        .contract_address;
    let evm_reverted = make_evm_tx_hash(40);
    h.mock.evm_txs.lock().await.insert(
        evm_reverted.clone(),
        json!({
            "to": sepolia_contract,
            "from": VALID_EVM_WALLET_RICH,
            "iq": { "dbRootId": "app1", "tableName": "chat", "fnName": "dbCodeIn", "data": "{\"msg\":\"reverted\"}" }
        }),
    );
    h.mock
        .evm_receipts
        .lock()
        .await
        .insert(evm_reverted.clone(), json!({ "status": "0x0" }));
    let evm_r_400 = h
        .client
        .post(format!(
            "{}/table/app1/chat/notify?network=sepolia",
            h.base_url
        ))
        .json(&json!({ "txHash": evm_reverted }))
        .send()
        .await?;
    assert_eq!(evm_r_400.status(), StatusCode::BAD_REQUEST);

    let evm_wrong_to = make_evm_tx_hash(41);
    h.mock.evm_txs.lock().await.insert(
        evm_wrong_to.clone(),
        json!({
            "to": "0x9999999999999999999999999999999999999999",
            "from": VALID_EVM_WALLET_RICH,
            "iq": { "dbRootId": "app1", "tableName": "chat", "fnName": "dbCodeIn", "data": "{\"msg\":\"evil\"}" }
        }),
    );
    h.mock
        .evm_receipts
        .lock()
        .await
        .insert(evm_wrong_to.clone(), json!({ "status": "0x1" }));
    let evm_r_403 = h
        .client
        .post(format!(
            "{}/table/app1/chat/notify?network=sepolia",
            h.base_url
        ))
        .json(&json!({ "txHash": evm_wrong_to }))
        .send()
        .await?;
    assert_eq!(evm_r_403.status(), StatusCode::FORBIDDEN);

    let evm_good = make_evm_tx_hash(42);
    h.mock.evm_txs.lock().await.insert(
        evm_good.clone(),
        json!({
            "to": sepolia_contract,
            "from": VALID_EVM_WALLET_RICH,
            "iq": { "dbRootId": "app1", "tableName": "chat", "fnName": "dbInstructionCodeIn", "data": "{\"msg\":\"monad_verified_entry\"}" }
        }),
    );
    h.mock
        .evm_receipts
        .lock()
        .await
        .insert(evm_good.clone(), json!({ "status": "0x1" }));
    let evm_r_200 = h
        .client
        .post(format!(
            "{}/table/app1/chat/notify?network=sepolia",
            h.base_url
        ))
        .json(&json!({ "txHash": evm_good }))
        .send()
        .await?;
    assert_eq!(evm_r_200.status(), StatusCode::OK);
    let rows_resp = h
        .client
        .get(format!(
            "{}/table/app1/chat/rows?network=sepolia",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(rows_resp.status(), StatusCode::OK);
    let rows_json: Value = rows_resp.json().await?;
    assert_eq!(rows_json.get("count").and_then(Value::as_u64), Some(1));
    Ok(())
}

#[tokio::test]
async fn test_zero_transient_error_poisoning_and_single_flight_coalescing() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let signer = make_sol_pubkey(50);

    // 1. First request encounters HTTP 429 transient error -> 502 no-store, NEVER poisoned!
    let transient_sig = make_sol_sig(50);
    h.mock
        .sol_transient_failures_left
        .lock()
        .await
        .insert(transient_sig.clone(), 1);
    h.mock.sol_txs.lock().await.insert(
        transient_sig.clone(),
        sol_ok_tx("healed payload", &[&signer]),
    );

    let first = h
        .client
        .get(format!("{}/data/{transient_sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(first.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        first
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let second = h
        .client
        .get(format!("{}/data/{transient_sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(second.status(), StatusCode::OK);
    let body_json: Value = second.json().await?;
    assert_eq!(
        body_json.get("data").and_then(Value::as_str),
        Some("healed payload")
    );

    // 2. Single-flight coalescing: 8 concurrent cold requests -> exactly 1 RPC call!
    let sf_sig = make_sol_sig(51);
    h.mock
        .sol_txs
        .lock()
        .await
        .insert(sf_sig.clone(), sol_ok_tx("coalesced bytes", &[&signer]));
    h.mock.sol_get_tx_calls.store(0, Ordering::SeqCst);
    h.mock.sol_delay_ms.store(80, Ordering::SeqCst);

    let mut handles = Vec::new();
    for _ in 0..8 {
        let client = h.client.clone();
        let url = format!("{}/data/{sf_sig}", h.base_url);
        handles.push(tokio::spawn(async move { client.get(url).send().await }));
    }
    for handle in handles {
        let resp = handle.await??;
        assert_eq!(resp.status(), StatusCode::OK);
    }
    h.mock.sol_delay_ms.store(0, Ordering::SeqCst);
    assert_eq!(h.mock.sol_get_tx_calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn test_manifest_v2_404_fallback_422_range_206_416_and_mime_types() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let signer = make_sol_pubkey(60);

    let md_bytes = b"# IQ Gateway Rust v2\nHello Range World!";
    let md_sha = hex::encode(Sha256::digest(md_bytes));
    let md_sig = make_sol_sig(61);
    let fb_sig = make_sol_sig(62);
    let bad_sha_sig = make_sol_sig(63);
    let svg_sig = make_sol_sig(64);
    let otf_sig = make_sol_sig(65);
    let avif_sig = make_sol_sig(66);
    let webmanifest_sig = make_sol_sig(67);
    let manifest_with_fb_sig = make_sol_sig(68);
    let manifest_no_fb_sig = make_sol_sig(69);

    {
        let mut txs = h.mock.sol_txs.lock().await;
        txs.insert(
            md_sig.clone(),
            sol_ok_tx(std::str::from_utf8(md_bytes)?, &[&signer]),
        );
        txs.insert(
            fb_sig.clone(),
            sol_ok_tx("<html><body>fallback page</body></html>", &[&signer]),
        );
        txs.insert(
            bad_sha_sig.clone(),
            sol_ok_tx("corrupted bytes", &[&signer]),
        );
        txs.insert(
            svg_sig.clone(),
            sol_ok_tx("<svg><script>alert(1)</script></svg>", &[&signer]),
        );
        txs.insert(otf_sig.clone(), sol_ok_tx("OTTOfontdata", &[&signer]));
        txs.insert(avif_sig.clone(), sol_ok_tx("avifdata", &[&signer]));
        txs.insert(
            webmanifest_sig.clone(),
            sol_ok_tx("{\"name\":\"IQ\"}", &[&signer]),
        );

        let manifest_with_fb = json!({
            "version": 2,
            "index": { "path": "readme.md" },
            "paths": {
                "readme.md": { "id": md_sig, "sha256": md_sha },
                "corrupt.txt": { "id": bad_sha_sig, "sha256": "0000000000000000000000000000000000000000000000000000000000000000" },
                "icon.svg": { "id": svg_sig },
                "font.otf": { "id": otf_sig },
                "hero.avif": { "id": avif_sig },
                "app.webmanifest": { "id": webmanifest_sig }
            },
            "fallback": { "id": fb_sig, "path": "404.html" }
        })
        .to_string();
        txs.insert(
            manifest_with_fb_sig.clone(),
            sol_ok_tx(&manifest_with_fb, &[&signer]),
        );

        let manifest_no_fb = json!({
            "version": 2,
            "index": { "path": "readme.md" },
            "paths": {
                "readme.md": { "id": md_sig, "sha256": md_sha }
            }
        })
        .to_string();
        txs.insert(
            manifest_no_fb_sig.clone(),
            sol_ok_tx(&manifest_no_fb, &[&signer]),
        );
    }

    // 1. .md MIME + valid SHA-256 verification
    let md_resp = h
        .client
        .get(format!(
            "{}/site/{manifest_with_fb_sig}/readme.md",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(md_resp.status(), StatusCode::OK);
    assert_eq!(
        md_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(
        md_resp
            .headers()
            .get("x-iq-verified")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );

    // 2. .otf, .avif, .webmanifest MIME types
    for (file, expected_mime) in [
        ("font.otf", "font/otf"),
        ("hero.avif", "image/avif"),
        ("app.webmanifest", "application/manifest+json"),
    ] {
        let r = h
            .client
            .get(format!("{}/site/{manifest_with_fb_sig}/{file}", h.base_url))
            .send()
            .await?;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            r.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some(expected_mime)
        );
    }

    // 3. SVG in /site carries sandboxed CSP
    let svg_resp = h
        .client
        .get(format!(
            "{}/site/{manifest_with_fb_sig}/icon.svg",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(svg_resp.status(), StatusCode::OK);
    assert_eq!(
        svg_resp
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );

    // 4. SHA-256 mismatch -> 422 Unprocessable Entity
    let corrupt_resp = h
        .client
        .get(format!(
            "{}/site/{manifest_with_fb_sig}/corrupt.txt",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(corrupt_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        corrupt_resp
            .headers()
            .get("x-iq-verified")
            .and_then(|v| v.to_str().ok()),
        Some("false")
    );

    // 5. Manifest v2 fallback.id -> 200 with X-IQ-Fallback: true
    let fb_resp = h
        .client
        .get(format!(
            "{}/site/{manifest_with_fb_sig}/missing/route",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(fb_resp.status(), StatusCode::OK);
    assert_eq!(
        fb_resp
            .headers()
            .get("x-iq-fallback")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert!(fb_resp.text().await?.contains("fallback page"));

    // 6. Manifest v2 WITHOUT fallback -> 404 Not Found
    let miss_resp = h
        .client
        .get(format!(
            "{}/site/{manifest_no_fb_sig}/does-not-exist",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(miss_resp.status(), StatusCode::NOT_FOUND);

    // 7. RFC 7233 Range 206 + Repr-Digest (full file) & Content-Digest (slice)
    let r206 = h
        .client
        .get(format!(
            "{}/site/{manifest_with_fb_sig}/readme.md",
            h.base_url
        ))
        .header("range", "bytes=0-4")
        .send()
        .await?;
    assert_eq!(r206.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r206.headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes 0-4/{}", md_bytes.len()).as_str())
    );
    assert_eq!(
        r206.headers()
            .get("repr-digest")
            .and_then(|v| v.to_str().ok()),
        Some(rfc9530_sha256_digest(md_bytes).as_str())
    );
    let slice_bytes = r206.bytes().await?;
    assert_eq!(slice_bytes.as_ref(), &md_bytes[0..=4]);

    // 8. Unsatisfiable Range -> 416 Range Not Satisfiable + no-store
    let r416 = h
        .client
        .get(format!(
            "{}/site/{manifest_with_fb_sig}/readme.md",
            h.base_url
        ))
        .header("range", "bytes=999-1005")
        .send()
        .await?;
    assert_eq!(r416.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        r416.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    Ok(())
}

#[tokio::test]
async fn test_data_content_digest_etag_304_and_http_451_moderation_lifecycle() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let sig = make_sol_sig(70);
    let signer = make_sol_pubkey(70);
    h.mock
        .sol_txs
        .lock()
        .await
        .insert(sig.clone(), sol_ok_tx("verifiable content", &[&signer]));

    let res = h
        .client
        .get(format!("{}/data/{sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let etag = res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .ok_or("missing etag")?
        .to_string();
    let digest = res
        .headers()
        .get("content-digest")
        .and_then(|v| v.to_str().ok())
        .ok_or("missing content-digest")?
        .to_string();
    assert_eq!(
        res.headers()
            .get("x-iq-resolved-id")
            .and_then(|v| v.to_str().ok()),
        Some(sig.as_str())
    );
    assert_eq!(
        res.headers()
            .get("x-iq-chain")
            .and_then(|v| v.to_str().ok()),
        Some("solana")
    );
    assert_eq!(
        res.headers()
            .get("x-iq-verified")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let body_bytes = res.bytes().await?;
    assert_eq!(digest, rfc9530_sha256_digest(&body_bytes));
    assert_eq!(etag, sha256_etag(&body_bytes));

    // Conditional GET -> 304 Not Modified
    let r304 = h
        .client
        .get(format!("{}/data/{sig}", h.base_url))
        .header("if-none-match", &etag)
        .send()
        .await?;
    assert_eq!(r304.status(), StatusCode::NOT_MODIFIED);

    // Block via /admin/block-data (unauth -> 401, auth -> 201)
    let unauth_block = h
        .client
        .post(format!("{}/admin/block-data", h.base_url))
        .json(&json!({ "id": sig, "reason": "dmca" }))
        .send()
        .await?;
    assert_eq!(unauth_block.status(), StatusCode::UNAUTHORIZED);

    let block_ok = h
        .client
        .post(format!("{}/admin/block-data", h.base_url))
        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
        .json(&json!({ "id": sig, "reason": "legal takedown" }))
        .send()
        .await?;
    assert_eq!(block_ok.status(), StatusCode::CREATED);

    // Blocked content returns HTTP 451
    let r451 = h
        .client
        .get(format!("{}/data/{sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(r451.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);

    // Race-free write_unless_denied refuses to repopulate cache while blocked
    let write_res = h.state.cache.write_unless_denied(
        CacheEntryType::Data,
        &sig,
        &format!("solana:{sig}"),
        b"late-flight-payload",
    );
    assert!(matches!(write_res, Err(CacheError::Blocked451(_))));

    // List & unblock -> 200 again
    let list_resp = h
        .client
        .get(format!("{}/admin/block-data", h.base_url))
        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
        .send()
        .await?;
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json: Value = list_resp.json().await?;
    assert_eq!(list_json.get("count").and_then(Value::as_u64), Some(1));

    let unblock = h
        .client
        .delete(format!("{}/admin/block-data/{sig}", h.base_url))
        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
        .send()
        .await?;
    assert_eq!(unblock.status(), StatusCode::OK);

    let after_unblock = h
        .client
        .get(format!("{}/data/{sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(after_unblock.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn test_origin_sandbox_302_pre_redirect_451_and_well_known_bypass() -> TestResult {
    let h = spawn_harness(Some("sites.iq.local"), 8, 32).await?;
    let signer = make_sol_pubkey(80);
    let site_sig = make_sol_sig(80);
    let page_sig = make_sol_sig(81);

    {
        let mut txs = h.mock.sol_txs.lock().await;
        txs.insert(
            page_sig.clone(),
            sol_ok_tx("<h1>sandboxed</h1>", &[&signer]),
        );
        let manifest = json!({
            "version": 2,
            "index": { "path": "index.html" },
            "paths": { "index.html": { "id": page_sig } }
        })
        .to_string();
        txs.insert(site_sig.clone(), sol_ok_tx(&manifest, &[&signer]));
    }

    // 1. Apex host -> 302 redirect to lowercase RFC 4648 base32 sandbox subdomain
    let expected_label = sandbox_subdomain_label(&site_sig);
    let redir = h
        .client
        .get(format!("{}/site/{site_sig}/index.html?v=42", h.base_url))
        .header("host", "gateway.iq.local")
        .send()
        .await?;
    assert_eq!(redir.status(), StatusCode::FOUND);
    assert_eq!(
        redir
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some(format!("https://{expected_label}.sites.iq.local/index.html?v=42").as_str())
    );

    // 2. Request already on sandbox host serves 200 directly
    let direct = h
        .client
        .get(format!("{}/site/{site_sig}/index.html", h.base_url))
        .header("host", format!("{expected_label}.sites.iq.local"))
        .send()
        .await?;
    assert_eq!(direct.status(), StatusCode::OK);
    assert!(direct.text().await?.contains("sandboxed"));

    // 3. /.well-known/* unconditionally bypasses sandbox redirect and tenant routing
    let wk_root = h
        .client
        .get(format!("{}/.well-known/acme-challenge/abc", h.base_url))
        .header("host", "demo.sol.site")
        .send()
        .await?;
    assert_eq!(wk_root.status(), StatusCode::OK);
    let wk_site = h
        .client
        .get(format!(
            "{}/site/{site_sig}/.well-known/security.txt",
            h.base_url
        ))
        .header("host", "gateway.iq.local")
        .send()
        .await?;
    assert_eq!(wk_site.status(), StatusCode::OK);

    // 4. Pre-redirect HTTP 451: blocked site MUST return 451, NOT 302!
    let block = h
        .client
        .post(format!("{}/admin/block-data", h.base_url))
        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
        .json(&json!({ "id": site_sig, "reason": "blocked site" }))
        .send()
        .await?;
    assert_eq!(block.status(), StatusCode::CREATED);

    let pre_redir_451 = h
        .client
        .get(format!("{}/site/{site_sig}/index.html", h.base_url))
        .header("host", "gateway.iq.local")
        .send()
        .await?;
    assert_eq!(
        pre_redir_451.status(),
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
    );
    assert!(pre_redir_451.headers().get("location").is_none());
    Ok(())
}

#[tokio::test]
async fn test_metrics_server_timing_search_caps_and_bounded_sse_hub() -> TestResult {
    let h = spawn_harness(None, 2, 3).await?;

    // 1. Server-Timing header + /metrics Prometheus format + /health
    let health = h
        .client
        .get(format!("{}/health", h.base_url))
        .send()
        .await?;
    assert_eq!(health.status(), StatusCode::OK);
    let st = health
        .headers()
        .get("server-timing")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(st.starts_with("total;dur="));

    let metrics_resp = h
        .client
        .get(format!("{}/metrics", h.base_url))
        .send()
        .await?;
    assert_eq!(metrics_resp.status(), StatusCode::OK);
    let metrics_text = metrics_resp.text().await?;
    assert!(metrics_text.contains("iq_gateway_http_requests_total"));
    assert!(metrics_text.contains("iq_gateway_verified_transitions_total"));

    // 2. Search length (> 256) and token count (> 16) caps return 400
    let too_long = "a".repeat(257);
    let r_long = h
        .client
        .get(format!("{}/search?q={too_long}", h.base_url))
        .send()
        .await?;
    assert_eq!(r_long.status(), StatusCode::BAD_REQUEST);

    let too_many_tokens = (0..17)
        .map(|i| format!("tok{i}"))
        .collect::<Vec<_>>()
        .join("+");
    let r_tokens = h
        .client
        .get(format!("{}/search?q={too_many_tokens}", h.base_url))
        .send()
        .await?;
    assert_eq!(r_tokens.status(), StatusCode::BAD_REQUEST);

    // 3. Bounded SSE hub: per-table cap=2, global cap=3 -> 503 when exceeded
    let pda_a = make_sol_pubkey(90);
    let pda_b = make_sol_pubkey(91);

    let s1 = h
        .client
        .get(format!("{}/table/{pda_a}/subscribe", h.base_url))
        .send()
        .await?;
    assert_eq!(s1.status(), StatusCode::OK);
    let s2 = h
        .client
        .get(format!("{}/table/{pda_a}/subscribe", h.base_url))
        .send()
        .await?;
    assert_eq!(s2.status(), StatusCode::OK);

    // 3rd subscriber on table A exceeds per-table cap -> 503
    let s3_full = h
        .client
        .get(format!("{}/table/{pda_a}/subscribe", h.base_url))
        .send()
        .await?;
    assert_eq!(s3_full.status(), StatusCode::SERVICE_UNAVAILABLE);

    // 1st subscriber on table B succeeds (global = 3)
    let s4 = h
        .client
        .get(format!("{}/table/{pda_b}/subscribe", h.base_url))
        .send()
        .await?;
    assert_eq!(s4.status(), StatusCode::OK);

    // 2nd subscriber on table B exceeds global cap -> 503
    let s5_global_full = h
        .client
        .get(format!("{}/table/{pda_b}/subscribe", h.base_url))
        .send()
        .await?;
    assert_eq!(s5_global_full.status(), StatusCode::SERVICE_UNAVAILABLE);

    drop(s1);
    drop(s2);
    drop(s4);
    Ok(())
}

#[tokio::test]
async fn test_all_four_gen_rust_state_machines_conformance() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let v = &h.state.verified;

    // 1. txv1_read_machine: Solana multi-chunk + missing ALT + failed tx + EVM ABI + BigInt gate
    let sol_ok = v.verify_solana_read_walk(
        2,
        true,
        true,
        &[
            VerifiedTxExecOutcome::TxConfirmedOk,
            VerifiedTxExecOutcome::TxConfirmedOk,
        ],
    )?;
    assert_eq!(sol_ok.phase, VerifiedReadPhase::ReadReassembled);
    assert_eq!(
        sol_ok.alt_resolution,
        VerifiedLookupResolution::AltResolvedComplete
    );
    assert_eq!(
        sol_ok.cache_disposition,
        VerifiedCacheWriteDisposition::CacheStoreVerified
    );

    let sol_missing_alt = v.verify_solana_read_walk(1, true, false, &[])?;
    assert_eq!(
        sol_missing_alt.phase,
        VerifiedReadPhase::ReadFailedTransient
    );
    assert_eq!(
        sol_missing_alt.alt_resolution,
        VerifiedLookupResolution::AltMissingLookups
    );
    assert_eq!(
        sol_missing_alt.cache_disposition,
        VerifiedCacheWriteDisposition::CacheSkipTransientError
    );

    let (evm_ok, path_idx, data_idx) = v.verify_evm_read_walk(
        2,
        VerifiedEvmCallKind::EvmDbInstructionCodeIn,
        &[
            VerifiedTxExecOutcome::TxConfirmedOk,
            VerifiedTxExecOutcome::TxConfirmedOk,
        ],
    )?;
    assert_eq!(path_idx, 3);
    assert_eq!(data_idx, 4);
    assert_eq!(evm_ok.phase, VerifiedReadPhase::ReadReassembled);

    let gate_ok = v.verify_bigint_token_gate(1_u128 << 60, (1_u128 << 60) + 1)?;
    assert_eq!(gate_ok, VerifiedGateCheckResult::GateBigIntSafeAllowed);
    let gate_denied = v.verify_bigint_token_gate(1_u128 << 60, (1_u128 << 60) - 1)?;
    assert_eq!(gate_denied, VerifiedGateCheckResult::GateDenied);

    // 2. cache_lifecycle_machine: single-flight + admin 451 denial + WAL-safe snapshot exclusivity
    let reader = public_reader();
    let sf_state = v.verify_key_single_flight_write(
        &reader,
        3,
        iq_gateway::verified::VerifiedEntryKind::KindRowsCompactRef,
        false,
        None,
        10,
    )?;
    assert!(sf_state.entry_compact_ref);
    assert_eq!(sf_state.rpc_calls_issued, 1);

    let mut admin_headers = HeaderMap::new();
    admin_headers.insert(
        axum::http::header::AUTHORIZATION,
        axum::http::HeaderValue::from_str(&format!("Bearer {ADMIN_TOKEN}"))?,
    );
    let admin = iq_gateway::auth::authenticate_admin_header(Some(ADMIN_TOKEN), &admin_headers)
        .ok_or("admin auth failed")?;
    let snap_begin = v.try_begin_snapshot(&admin, 5000)?;
    assert_eq!(snap_begin.active_snapshots, 1);
    assert!(!snap_begin.raw_wal_copy_used);
    assert!(v.try_begin_snapshot(&admin, 5000).is_err());
    let snap_stream = v.mark_snapshot_streaming(&admin)?;
    assert!(snap_stream.vacuum_completed);
    let snap_done = v.complete_snapshot(&admin)?;
    assert_eq!(snap_done.active_snapshots, 0);

    // 3. site_routing_machine: traversal 400, well-known, Manifest v2 Range 206/416, SVG CSP, proto allowlist
    let trav = v.evaluate_site_request(SiteRequestDecisionInput {
        host: VerifiedHostClass::HostSolSiteTenant,
        path: VerifiedPathClass::PathUnsafeTraversal,
        manifest_ver: 2,
        direct_found: false,
        spa_fallback: false,
        version_query: false,
        kind: VerifiedContentKind::ContentStaticAsset,
        range: None,
        asset_size: 10,
    })?;
    assert_eq!(trav.route_target, VerifiedRouteTarget::TargetBlocked400);
    assert_eq!(trav.http_status, 400);

    let r206 = v.evaluate_site_request(SiteRequestDecisionInput {
        host: VerifiedHostClass::HostSandboxSubdomain,
        path: VerifiedPathClass::PathSiteAsset,
        manifest_ver: 2,
        direct_found: true,
        spa_fallback: false,
        version_query: true,
        kind: VerifiedContentKind::ContentSvg,
        range: Some((0, 4)),
        asset_size: 10,
    })?;
    assert_eq!(r206.http_status, 206);
    assert_eq!(
        r206.range_outcome,
        VerifiedRangeOutcome::RangeSatisfiable206
    );
    assert_eq!(r206.csp_header, VerifiedCspPolicy::CspSvgSandbox);

    let (_view_st, safe_proto) = v.evaluate_view_console(Some("javascript:alert(1)"))?;
    assert_eq!(safe_proto, "https");

    // 4. notify_and_index_machine: 413 cap, unverified rejection, verified ingest, cursor preservation
    let n413 = v.evaluate_notify_oversize(70_000)?;
    assert_eq!(
        n413.last_decision,
        VerifiedNotifyDecision::NotifyRejected413
    );
    assert_eq!(n413.last_http_status, 413);

    let scan = v.record_table_page_scan(VerifiedIngestChain::IngestSolana, 5, 2, true)?;
    assert!(scan.next_cursor_present);

    let ingested =
        v.evaluate_notify_chain_proof(VerifiedIngestChain::IngestEvm, 256, true, true, true, true)?;
    assert_eq!(
        ingested.last_decision,
        VerifiedNotifyDecision::NotifyAcceptedIndexed
    );
    assert!(ingested.next_cursor_present);
    assert_eq!(ingested.unverified_writes, 0);
    assert!(!ingested.body_row_trusted);

    let snap = v.snapshot();
    assert!(snap.transitions_executed >= 20);
    Ok(())
}

#[tokio::test]
async fn test_table_slice_validation_ordering_dedup_and_cap() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let pda = make_sol_pubkey(110);

    // 1. Invalid table PDA -> 400
    let bad_pda = h
        .client
        .get(format!(
            "{}/table/not-a-valid-pda/slice?sigs={}",
            h.base_url,
            make_sol_sig(1)
        ))
        .send()
        .await?;
    assert_eq!(bad_pda.status(), StatusCode::BAD_REQUEST);
    let bad_pda_json: Value = bad_pda.json().await?;
    assert_eq!(
        bad_pda_json.get("error").and_then(Value::as_str),
        Some("invalid table PDA")
    );

    // 2. Missing sigs query parameter -> 400 with exact upstream error shape
    let missing_sigs = h
        .client
        .get(format!("{}/table/{pda}/slice", h.base_url))
        .send()
        .await?;
    assert_eq!(missing_sigs.status(), StatusCode::BAD_REQUEST);
    let missing_json: Value = missing_sigs.json().await?;
    assert_eq!(
        missing_json.get("error").and_then(Value::as_str),
        Some("sigs query parameter required")
    );

    // 3. Empty sigs query parameter -> 400
    let empty_sigs = h
        .client
        .get(format!("{}/table/{pda}/slice?sigs=", h.base_url))
        .send()
        .await?;
    assert_eq!(empty_sigs.status(), StatusCode::BAD_REQUEST);
    let empty_json: Value = empty_sigs.json().await?;
    assert_eq!(
        empty_json.get("error").and_then(Value::as_str),
        Some("sigs query parameter required")
    );

    // 4. Commas-only sigs -> 400 "no signatures provided"
    let commas_sigs = h
        .client
        .get(format!("{}/table/{pda}/slice?sigs=,,,", h.base_url))
        .send()
        .await?;
    assert_eq!(commas_sigs.status(), StatusCode::BAD_REQUEST);
    let commas_json: Value = commas_sigs.json().await?;
    assert_eq!(
        commas_json.get("error").and_then(Value::as_str),
        Some("no signatures provided")
    );

    // 5. Invalid Solana signature -> 400
    let bad_sig = h
        .client
        .get(format!(
            "{}/table/{pda}/slice?sigs={},not-a-valid-sig",
            h.base_url,
            make_sol_sig(2)
        ))
        .send()
        .await?;
    assert_eq!(bad_sig.status(), StatusCode::BAD_REQUEST);
    let bad_sig_json: Value = bad_sig.json().await?;
    assert_eq!(
        bad_sig_json.get("error").and_then(Value::as_str),
        Some("invalid Solana signature")
    );

    // 6. More than SLICE_MAX (50) signatures -> 400 without hitting RPC
    let fifty_one: Vec<String> = (100u8..151u8).map(make_sol_sig).collect();
    let over_cap = h
        .client
        .get(format!(
            "{}/table/{pda}/slice?sigs={}",
            h.base_url,
            fifty_one.join(",")
        ))
        .send()
        .await?;
    assert_eq!(over_cap.status(), StatusCode::BAD_REQUEST);
    let over_cap_json: Value = over_cap.json().await?;
    assert_eq!(
        over_cap_json.get("error").and_then(Value::as_str),
        Some("max 50 signatures per request")
    );
    assert_eq!(h.mock.sol_get_tx_calls.load(Ordering::SeqCst), 0);

    // 7. Exactly SLICE_MAX (50) cached rows returned in exact requested order
    let mut fifty_sigs = Vec::with_capacity(50);
    for idx in 0u8..50u8 {
        let sig = make_sol_sig(160u8.wrapping_add(idx));
        let row_json = json!({
            "__txSignature": sig,
            "seq": idx,
            "kind": "video",
        })
        .to_string();
        h.state.cache.record_durable_row(
            &DurableRowRecord {
                network: "solana".to_string(),
                dbroot: String::new(),
                table_name: pda.clone(),
                tx_id: sig.clone(),
                signer: None,
                block_time: Some(1_765_000_000 + i64::from(idx)),
                row_json: row_json.clone(),
            },
            &pda,
            &row_json,
        )?;
        fifty_sigs.push(sig);
    }

    let reversed: Vec<String> = fifty_sigs.iter().rev().cloned().collect();
    let cap_ok = h
        .client
        .get(format!(
            "{}/table/{pda}/slice?sigs={}",
            h.base_url,
            reversed.join(",")
        ))
        .send()
        .await?;
    assert_eq!(cap_ok.status(), StatusCode::OK);
    let cap_json: Value = cap_ok.json().await?;
    assert_eq!(
        cap_json.get("tablePda").and_then(Value::as_str),
        Some(pda.as_str())
    );
    assert_eq!(cap_json.get("count").and_then(Value::as_u64), Some(50));
    assert_eq!(cap_json.get("cached").and_then(Value::as_bool), Some(true));
    let cap_rows = cap_json
        .get("rows")
        .and_then(Value::as_array)
        .ok_or("missing rows")?;
    assert_eq!(cap_rows.len(), 50);
    for (pos, expected_sig) in reversed.iter().enumerate() {
        assert_eq!(
            cap_rows[pos].get("__txSignature").and_then(Value::as_str),
            Some(expected_sig.as_str())
        );
    }

    // 8. Duplicate signatures are deduplicated while preserving first-seen order
    let dup_query = format!(
        "{},{},{},{},{}",
        fifty_sigs[7], fifty_sigs[2], fifty_sigs[7], fifty_sigs[19], fifty_sigs[2]
    );
    let dup_resp = h
        .client
        .get(format!("{}/table/{pda}/slice?sigs={dup_query}", h.base_url))
        .send()
        .await?;
    assert_eq!(dup_resp.status(), StatusCode::OK);
    let dup_json: Value = dup_resp.json().await?;
    assert_eq!(dup_json.get("count").and_then(Value::as_u64), Some(3));
    let dup_sigs: Vec<&str> = dup_json["rows"]
        .as_array()
        .ok_or("missing rows")?
        .iter()
        .filter_map(|r| r.get("__txSignature").and_then(Value::as_str))
        .collect();
    assert_eq!(
        dup_sigs,
        vec![
            fifty_sigs[7].as_str(),
            fifty_sigs[2].as_str(),
            fifty_sigs[19].as_str()
        ]
    );
    assert_eq!(h.mock.sol_get_tx_calls.load(Ordering::SeqCst), 0);

    // 9. OpenAPI schema exposes /table/{pda}/slice
    let openapi: Value = h
        .client
        .get(format!("{}/openapi.json", h.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert!(openapi["paths"].get("/table/{pda}/slice").is_some());
    Ok(())
}

#[tokio::test]
async fn test_table_slice_cache_hit_chain_fallback_headers_and_transient_error() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let table_pda = make_sol_pubkey(120);
    let other_pda = make_sol_pubkey(121);
    let signer = make_sol_pubkey(122);
    let video_src = make_sol_sig(129);

    // Cached row without embedded __txSignature (verifies hydration for Blockzilla-style records)
    let sig_cached = make_sol_sig(123);
    let cached_raw = json!({
        "src": make_sol_sig(128),
        "title": "Cached SolTube Video",
        "who": signer,
    })
    .to_string();
    h.state.cache.record_durable_row(
        &DurableRowRecord {
            network: "solana".to_string(),
            dbroot: String::new(),
            table_name: table_pda.clone(),
            tx_id: sig_cached.clone(),
            signer: Some(signer.clone()),
            block_time: Some(1_765_000_111),
            row_json: cached_raw.clone(),
        },
        &table_pda,
        &cached_raw,
    )?;

    // Uncached valid row in mock RPC referencing table_pda
    let sig_rpc = make_sol_sig(124);
    let rpc_row_str = json!({
        "src": video_src,
        "title": "Chain Fallback Video",
        "who": signer,
    })
    .to_string();
    h.mock.sol_txs.lock().await.insert(
        sig_rpc.clone(),
        sol_ok_tx(&rpc_row_str, &[&signer, &table_pda]),
    );

    // Foreign-table row (does not reference table_pda -> must be omitted)
    let sig_foreign = make_sol_sig(125);
    h.mock.sol_txs.lock().await.insert(
        sig_foreign.clone(),
        sol_ok_tx("{\"title\":\"Wrong Table\"}", &[&signer, &other_pda]),
    );

    // Failed on-chain tx (meta.err != null -> must be omitted)
    let sig_failed = make_sol_sig(126);
    h.mock.sol_txs.lock().await.insert(
        sig_failed.clone(),
        json!({
            "meta": { "err": { "InstructionError": [0, "Custom"] } },
            "transaction": { "message": { "accountKeys": [signer, table_pda] } },
            "iq": { "data": "{\"title\":\"Failed Tx\"}" }
        }),
    );

    // Unindexed tx (absent from mock RPC -> omitted)
    let sig_unindexed = make_sol_sig(127);

    // Mixed cache hit + chain fallback, with sig_rpc requested BEFORE sig_cached
    let first = h
        .client
        .get(format!(
            "{}/table/{table_pda}/slice?sigs={sig_rpc},{sig_foreign},{sig_cached},{sig_failed},{sig_unindexed}",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(
        first
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
    assert_eq!(
        first
            .headers()
            .get("x-iq-verified")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(
        first
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let first_json: Value = first.json().await?;
    assert_eq!(first_json["tablePda"], table_pda);
    assert_eq!(first_json["cached"], false);
    assert_eq!(first_json["count"], 2);
    let rows = first_json["rows"].as_array().ok_or("missing rows")?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["__txSignature"], sig_rpc);
    assert_eq!(rows[0]["title"], "Chain Fallback Video");
    assert_eq!(rows[0]["src"], video_src);
    assert_eq!(rows[1]["__txSignature"], sig_cached);
    assert_eq!(rows[1]["__signer"], signer);
    assert_eq!(rows[1]["__blockTime"], 1_765_000_111);
    assert_eq!(rows[1]["title"], "Cached SolTube Video");
    // Exactly 4 RPC calls (sig_cached was served from durable cache)
    assert_eq!(h.mock.sol_get_tx_calls.load(Ordering::SeqCst), 4);

    // Second call for [sig_cached, sig_rpc] hits durable cache with 0 RPC calls and max-age=60
    let second = h
        .client
        .get(format!(
            "{}/table/{table_pda}/slice?sigs={sig_cached},{sig_rpc}",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(
        second
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=60")
    );
    let second_json: Value = second.json().await?;
    assert_eq!(second_json["cached"], true);
    assert_eq!(second_json["count"], 2);
    assert_eq!(second_json["rows"][0]["__txSignature"], sig_cached);
    assert_eq!(second_json["rows"][1]["__txSignature"], sig_rpc);
    assert_eq!(h.mock.sol_get_tx_calls.load(Ordering::SeqCst), 4);

    // Transient RPC 429 fails closed with 502 no-store and recovers on retry
    let sig_flaky = make_sol_sig(130);
    h.mock.sol_txs.lock().await.insert(
        sig_flaky.clone(),
        sol_ok_tx("{\"title\":\"Recovered Row\"}", &[&signer, &table_pda]),
    );
    h.mock
        .sol_transient_failures_left
        .lock()
        .await
        .insert(sig_flaky.clone(), 1);
    let flaky_502 = h
        .client
        .get(format!(
            "{}/table/{table_pda}/slice?sigs={sig_flaky}",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(flaky_502.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        flaky_502
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let flaky_ok = h
        .client
        .get(format!(
            "{}/table/{table_pda}/slice?sigs={sig_flaky}",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(flaky_ok.status(), StatusCode::OK);
    let flaky_json: Value = flaky_ok.json().await?;
    assert_eq!(flaky_json["count"], 1);
    assert_eq!(flaky_json["rows"][0]["title"], "Recovered Row");
    Ok(())
}

#[tokio::test]
async fn test_table_slice_fail_closed_moderation_on_pda_and_individual_sig() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;
    let table_pda = make_sol_pubkey(140);
    let signer = make_sol_pubkey(141);
    let sig_a = make_sol_sig(142);
    let sig_b = make_sol_sig(143);
    let sig_c = make_sol_sig(144);
    let sig_uncached_blocked = make_sol_sig(145);

    for (sig, title) in [
        (&sig_a, "Row A"),
        (&sig_b, "Row B"),
        (&sig_c, "Row C"),
        (&sig_uncached_blocked, "Row D Blocked Before Read"),
    ] {
        h.mock.sol_txs.lock().await.insert(
            sig.clone(),
            sol_ok_tx(
                &json!({ "title": title }).to_string(),
                &[&signer, &table_pda],
            ),
        );
    }

    // Warm sig_a, sig_b, sig_c into durable cache via /slice
    let warm = h
        .client
        .get(format!(
            "{}/table/{table_pda}/slice?sigs={sig_a},{sig_b},{sig_c}",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(warm.status(), StatusCode::OK);
    let warm_json: Value = warm.json().await?;
    assert_eq!(warm_json["count"], 3);
    let rpc_after_warm = h.mock.sol_get_tx_calls.load(Ordering::SeqCst);

    // 1. Block individual cached sig_b and uncached sig_uncached_blocked
    for target in [&sig_b, &sig_uncached_blocked] {
        let blk = h
            .client
            .post(format!("{}/admin/block-data", h.base_url))
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .json(&json!({ "id": target, "reason": "moderation test" }))
            .send()
            .await?;
        assert_eq!(blk.status(), StatusCode::CREATED);
    }

    // Batch slice omits sig_b and sig_uncached_blocked without touching RPC, preserving [sig_a, sig_c]
    let filtered = h
        .client
        .get(format!(
            "{}/table/{table_pda}/slice?sigs={sig_a},{sig_b},{sig_uncached_blocked},{sig_c}",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(filtered.status(), StatusCode::OK);
    assert_eq!(
        filtered
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let filtered_json: Value = filtered.json().await?;
    assert_eq!(filtered_json["count"], 2);
    let filtered_sigs: Vec<&str> = filtered_json["rows"]
        .as_array()
        .ok_or("missing rows")?
        .iter()
        .filter_map(|r| r.get("__txSignature").and_then(Value::as_str))
        .collect();
    assert_eq!(filtered_sigs, vec![sig_a.as_str(), sig_c.as_str()]);
    assert_eq!(
        h.mock.sol_get_tx_calls.load(Ordering::SeqCst),
        rpc_after_warm
    );

    // Single blocked sig never leaks and never hits RPC
    let single_blocked = h
        .client
        .get(format!(
            "{}/table/{table_pda}/slice?sigs={sig_b}",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(single_blocked.status(), StatusCode::OK);
    assert_eq!(
        single_blocked
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let single_json: Value = single_blocked.json().await?;
    assert_eq!(single_json["count"], 0);
    assert_eq!(single_json["rows"], json!([]));
    assert_eq!(
        h.mock.sol_get_tx_calls.load(Ordering::SeqCst),
        rpc_after_warm
    );

    // 2. Block the entire table PDA -> HTTP 451 no-store with 0 RPC calls
    let blk_pda = h
        .client
        .post(format!("{}/admin/block-data", h.base_url))
        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
        .json(&json!({ "id": table_pda, "reason": "table blocked" }))
        .send()
        .await?;
    assert_eq!(blk_pda.status(), StatusCode::CREATED);

    let pda_451 = h
        .client
        .get(format!(
            "{}/table/{table_pda}/slice?sigs={sig_a},{sig_c}",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(pda_451.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    assert_eq!(
        pda_451
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let pda_451_json: Value = pda_451.json().await?;
    assert_eq!(pda_451_json["id"], table_pda);
    assert_eq!(pda_451_json["reason"], "table blocked");
    assert_eq!(
        h.mock.sol_get_tx_calls.load(Ordering::SeqCst),
        rpc_after_warm
    );

    // 3. Unblock table PDA -> non-blocked rows recover cleanly via chain fallback, sig_b stays suppressed
    let unblk_pda = h
        .client
        .delete(format!("{}/admin/block-data/{table_pda}", h.base_url))
        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
        .send()
        .await?;
    assert_eq!(unblk_pda.status(), StatusCode::OK);

    let recovered = h
        .client
        .get(format!(
            "{}/table/{table_pda}/slice?sigs={sig_a},{sig_b},{sig_c}",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(recovered.status(), StatusCode::OK);
    let recovered_json: Value = recovered.json().await?;
    assert_eq!(recovered_json["count"], 2);
    let recovered_sigs: Vec<&str> = recovered_json["rows"]
        .as_array()
        .ok_or("missing rows")?
        .iter()
        .filter_map(|r| r.get("__txSignature").and_then(Value::as_str))
        .collect();
    assert_eq!(recovered_sigs, vec![sig_a.as_str(), sig_c.as_str()]);
    Ok(())
}

#[tokio::test]
async fn test_bsc_health_and_network_routing_parity() -> TestResult {
    let h = spawn_harness(None, 8, 32).await?;

    // 1. /health chains includes "bsc"
    let health_resp = h
        .client
        .get(format!("{}/health", h.base_url))
        .send()
        .await?;
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health_json: Value = health_resp.json().await?;
    let chains: Vec<&str> = health_json["chains"]
        .as_array()
        .ok_or("missing chains array")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(chains.contains(&"bsc"), "chains missing bsc: {chains:?}");

    // 2. ?network=bsc resolves /data/{txHash} via BSC RPC
    let bsc_contract = evm_network_spec(NetworkMode::Bsc)
        .ok_or("missing bsc spec")?
        .contract_address;
    let bsc_data_tx = make_evm_tx_hash(71);
    h.mock.evm_txs.lock().await.insert(
        bsc_data_tx.clone(),
        json!({
            "to": bsc_contract,
            "from": VALID_EVM_WALLET_RICH,
            "iq": { "data": "hello bsc mainnet", "metadata": "{\"chain\":\"bsc\"}" }
        }),
    );
    h.mock
        .evm_receipts
        .lock()
        .await
        .insert(bsc_data_tx.clone(), json!({ "status": "0x1" }));

    let data_resp = h
        .client
        .get(format!("{}/data/{bsc_data_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(data_resp.status(), StatusCode::OK);
    let data_json: Value = data_resp.json().await?;
    assert_eq!(data_json["data"], "hello bsc mainnet");

    // 3. /table/{root}/{table}/notify?network=bsc enforces BSC contract address and indexes rows
    let bsc_wrong_to = make_evm_tx_hash(72);
    h.mock.evm_txs.lock().await.insert(
        bsc_wrong_to.clone(),
        json!({
            "to": "0x9999999999999999999999999999999999999999",
            "from": VALID_EVM_WALLET_RICH,
            "iq": { "dbRootId": "bscapp", "tableName": "board", "fnName": "dbCodeIn", "data": "{\"msg\":\"wrong_contract\"}" }
        }),
    );
    h.mock
        .evm_receipts
        .lock()
        .await
        .insert(bsc_wrong_to.clone(), json!({ "status": "0x1" }));
    let wrong_to_resp = h
        .client
        .post(format!(
            "{}/table/bscapp/board/notify?network=bsc",
            h.base_url
        ))
        .json(&json!({ "txHash": bsc_wrong_to }))
        .send()
        .await?;
    assert_eq!(wrong_to_resp.status(), StatusCode::FORBIDDEN);

    let bsc_good_row = make_evm_tx_hash(73);
    h.mock.evm_txs.lock().await.insert(
        bsc_good_row.clone(),
        json!({
            "to": bsc_contract,
            "from": VALID_EVM_WALLET_RICH,
            "iq": { "dbRootId": "bscapp", "tableName": "board", "fnName": "dbInstructionCodeIn", "data": "{\"msg\":\"bsc_verified_row\"}" }
        }),
    );
    h.mock
        .evm_receipts
        .lock()
        .await
        .insert(bsc_good_row.clone(), json!({ "status": "0x1" }));
    let notify_resp = h
        .client
        .post(format!(
            "{}/table/bscapp/board/notify?network=bsc",
            h.base_url
        ))
        .json(&json!({ "txHash": bsc_good_row }))
        .send()
        .await?;
    assert_eq!(notify_resp.status(), StatusCode::OK);

    let rows_resp = h
        .client
        .get(format!(
            "{}/table/bscapp/board/rows?network=bsc",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(rows_resp.status(), StatusCode::OK);
    let rows_json: Value = rows_resp.json().await?;
    assert_eq!(rows_json["count"], 1);

    // 4. /dedup/{sha256}?network=bsc accepts bsc (404 unindexed) and rejects unknown networks (400)
    let dummy_sha = "a".repeat(64);
    let dedup_bsc = h
        .client
        .get(format!("{}/dedup/{dummy_sha}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(dedup_bsc.status(), StatusCode::NOT_FOUND);

    let dedup_bad = h
        .client
        .get(format!(
            "{}/dedup/{dummy_sha}?network=notachain",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(dedup_bad.status(), StatusCode::BAD_REQUEST);
    let bad_body = dedup_bad.text().await?;
    assert!(
        bad_body.contains("bsc"),
        "error body missing bsc: {bad_body}"
    );

    Ok(())
}
