use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::State as AxumState;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use iq_gateway::chain::EvmBackfillError;
use iq_gateway::config::{GatewayConfig, NetworkMode, evm_network_spec};
use iq_gateway::evm_abi::{
    SEL_USER_METADATA, SEL_USER_TX_CHAIN_TAIL, TOPIC0_DB_CODE_IN_EVENT, encode_abi_bytes_return,
    encode_code_in_3, encode_db_code_in, encode_send_code, encode_user_inventory_code_in,
    evm_seed_hex,
};
use iq_gateway::{AppState, build_router};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const ADMIN_TOKEN: &str = "evm-parity-admin-secret";
const TEST_SIGNER: &str = "0xAbCdEf0123456789aBcDeF0123456789AbCdEf01";

// Valid 1x1 transparent PNG
const SAMPLE_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn make_evm_tx_hash(seed: u8) -> String {
    let mut bytes = [seed; 32];
    for (idx, b) in bytes.iter_mut().enumerate() {
        *b = seed.wrapping_add(u8::try_from(idx).unwrap_or(0));
    }
    format!("0x{}", hex::encode(bytes))
}

fn pad_topic_address(addr: &str) -> String {
    let raw = addr
        .strip_prefix("0x")
        .or_else(|| addr.strip_prefix("0X"))
        .unwrap_or(addr)
        .to_ascii_lowercase();
    format!("0x{:0>64}", raw)
}

#[derive(Clone)]
enum MockLogsBehavior {
    Normal { max_span: u64 },
    JsonRpcError { code: i64, message: String },
    HttpError { status: u16 },
}

impl Default for MockLogsBehavior {
    fn default() -> Self {
        Self::Normal { max_span: u64::MAX }
    }
}

#[derive(Default)]
struct MockEvmChainState {
    latest_block: AtomicU64,
    get_logs_calls: AtomicUsize,
    get_logs_ranges: Mutex<Vec<(u64, u64)>>,
    logs_behavior: Mutex<MockLogsBehavior>,
    txs: Mutex<HashMap<String, Value>>,
    receipts: Mutex<HashMap<String, Value>>,
    block_timestamps: Mutex<HashMap<u64, i64>>,
    logs: Mutex<Vec<(u64, Value)>>,
    user_metadata: Mutex<HashMap<String, String>>,
    user_tails: Mutex<HashMap<String, String>>,
}

fn parse_hex_u64(raw: &str) -> u64 {
    let stripped = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .unwrap_or(raw.trim());
    u64::from_str_radix(stripped, 16).unwrap_or(0)
}

async fn mock_evm_rpc(
    AxumState(chain): AxumState<Arc<MockEvmChainState>>,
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
        "eth_blockNumber" => {
            let bn = chain.latest_block.load(Ordering::SeqCst);
            (
                StatusCode::OK,
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": format!("0x{bn:x}") })),
            )
                .into_response()
        }
        "eth_getTransactionByHash" => {
            let hash = params
                .first()
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let res = chain
                .txs
                .lock()
                .await
                .get(&hash)
                .cloned()
                .unwrap_or(Value::Null);
            (
                StatusCode::OK,
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": res })),
            )
                .into_response()
        }
        "eth_getTransactionReceipt" => {
            let hash = params
                .first()
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let res = chain
                .receipts
                .lock()
                .await
                .get(&hash)
                .cloned()
                .unwrap_or(Value::Null);
            (
                StatusCode::OK,
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": res })),
            )
                .into_response()
        }
        "eth_getBlockByNumber" => {
            let bn = params
                .first()
                .and_then(Value::as_str)
                .map(parse_hex_u64)
                .unwrap_or(0);
            let res = chain
                .block_timestamps
                .lock()
                .await
                .get(&bn)
                .map(|ts| json!({ "timestamp": format!("0x{ts:x}") }))
                .unwrap_or(Value::Null);
            (
                StatusCode::OK,
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": res })),
            )
                .into_response()
        }
        "eth_getLogs" => {
            chain.get_logs_calls.fetch_add(1, Ordering::SeqCst);
            let filter = params.first().cloned().unwrap_or(Value::Null);
            let from = filter
                .get("fromBlock")
                .and_then(Value::as_str)
                .map(parse_hex_u64)
                .unwrap_or(0);
            let to = filter
                .get("toBlock")
                .and_then(Value::as_str)
                .map(parse_hex_u64)
                .unwrap_or(0);
            chain.get_logs_ranges.lock().await.push((from, to));

            let behavior = chain.logs_behavior.lock().await.clone();
            match behavior {
                MockLogsBehavior::HttpError { status } => {
                    let st = StatusCode::from_u16(status).unwrap_or(StatusCode::TOO_MANY_REQUESTS);
                    (st, Json(json!({ "error": "http error" }))).into_response()
                }
                MockLogsBehavior::JsonRpcError { code, message } => (
                    StatusCode::OK,
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": code, "message": message }
                    })),
                )
                    .into_response(),
                MockLogsBehavior::Normal { max_span } => {
                    let span = to.saturating_sub(from).saturating_add(1);
                    if span > max_span {
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {
                                    "code": -32005,
                                    "message": "query returned more than 10000 results"
                                }
                            })),
                        )
                            .into_response();
                    }
                    let req_topics = filter
                        .get("topics")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let logs = chain.logs.lock().await;
                    let matched: Vec<Value> = logs
                        .iter()
                        .filter(|(bn, log)| {
                            if *bn < from || *bn > to {
                                return false;
                            }
                            let Some(log_topics) = log.get("topics").and_then(Value::as_array)
                            else {
                                return false;
                            };
                            for (idx, expected) in req_topics.iter().enumerate() {
                                if expected.is_null() {
                                    continue;
                                }
                                let exp_s = expected.as_str().unwrap_or("");
                                let got_s =
                                    log_topics.get(idx).and_then(Value::as_str).unwrap_or("");
                                if !exp_s.eq_ignore_ascii_case(got_s) {
                                    return false;
                                }
                            }
                            true
                        })
                        .map(|(_, log)| log.clone())
                        .collect();
                    (
                        StatusCode::OK,
                        Json(json!({ "jsonrpc": "2.0", "id": id, "result": matched })),
                    )
                        .into_response()
                }
            }
        }
        "eth_call" => {
            let data = params
                .first()
                .and_then(|o| o.get("data"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let result = if data.len() >= 10 + 64 {
                let sel = &data[..10];
                let addr = format!("0x{}", &data[data.len() - 40..]).to_ascii_lowercase();
                let meta_sel = format!("0x{}", hex::encode(SEL_USER_METADATA));
                let tail_sel = format!("0x{}", hex::encode(SEL_USER_TX_CHAIN_TAIL));
                if sel.eq_ignore_ascii_case(&meta_sel) {
                    chain
                        .user_metadata
                        .lock()
                        .await
                        .get(&addr)
                        .map(|s| encode_abi_bytes_return(s.as_bytes()))
                        .unwrap_or_else(|| "0x".to_string())
                } else if sel.eq_ignore_ascii_case(&tail_sel) {
                    chain
                        .user_tails
                        .lock()
                        .await
                        .get(&addr)
                        .map(|s| encode_abi_bytes_return(s.as_bytes()))
                        .unwrap_or_else(|| encode_abi_bytes_return(b""))
                } else {
                    "0x".to_string()
                }
            } else {
                "0x".to_string()
            };
            (
                StatusCode::OK,
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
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

struct EvmParityHarness {
    base_url: String,
    client: Client,
    no_redirect_client: Client,
    bsc: Arc<MockEvmChainState>,
    robinhood: Arc<MockEvmChainState>,
    state: Arc<AppState>,
    _tmp: tempfile::TempDir,
}

async fn spawn_evm_harness(
    bsc_deploy_block: u64,
    logs_span: u64,
    logs_min_span: u64,
) -> Result<EvmParityHarness, Box<dyn std::error::Error + Send + Sync>> {
    let bsc = Arc::new(MockEvmChainState::default());
    let robinhood = Arc::new(MockEvmChainState::default());

    let bsc_router = Router::new()
        .route("/", post(mock_evm_rpc))
        .with_state(Arc::clone(&bsc));
    let bsc_listener = TcpListener::bind("127.0.0.1:0").await?;
    let bsc_addr = bsc_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(bsc_listener, bsc_router).await;
    });

    let rh_router = Router::new()
        .route("/", post(mock_evm_rpc))
        .with_state(Arc::clone(&robinhood));
    let rh_listener = TcpListener::bind("127.0.0.1:0").await?;
    let rh_addr = rh_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(rh_listener, rh_router).await;
    });

    let tmp = tempfile::tempdir()?;
    let mut evm_rpcs = BTreeMap::new();
    for &net in NetworkMode::evm_networks() {
        evm_rpcs.insert(net, format!("http://{rh_addr}/"));
    }
    evm_rpcs.insert(NetworkMode::Bsc, format!("http://{bsc_addr}/"));
    evm_rpcs.insert(NetworkMode::Robinhood, format!("http://{rh_addr}/"));

    let mut deploy_blocks = BTreeMap::new();
    deploy_blocks.insert(NetworkMode::Bsc, bsc_deploy_block);
    deploy_blocks.insert(NetworkMode::Robinhood, 1);

    let cfg = GatewayConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        cache_dir: tmp.path().to_path_buf(),
        max_cache_bytes: 16 * 1024 * 1024,
        admin_token: Some(ADMIN_TOKEN.to_string()),
        evm_rpc_endpoints: evm_rpcs,
        evm_deploy_blocks: deploy_blocks,
        evm_logs_span: logs_span,
        evm_logs_min_span: logs_min_span,
        default_evm_network: NetworkMode::Sepolia,
        version: "2.0.0-evm-parity-test".to_string(),
        ..GatewayConfig::default()
    };

    let state = AppState::new(cfg).await?;
    let app = build_router(Arc::clone(&state));
    let gw_listener = TcpListener::bind("127.0.0.1:0").await?;
    let gw_addr = gw_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(gw_listener, app).await;
    });

    let client = Client::builder().timeout(Duration::from_secs(10)).build()?;
    let no_redirect_client = Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    Ok(EvmParityHarness {
        base_url: format!("http://{gw_addr}"),
        client,
        no_redirect_client,
        bsc,
        robinhood,
        state,
        _tmp: tmp,
    })
}

#[allow(clippy::too_many_arguments)]
async fn insert_mock_tx(
    chain: &MockEvmChainState,
    tx_hash: &str,
    to: &str,
    from: &str,
    input: String,
    block_num: u64,
    block_time: i64,
    status_hex: &str,
) {
    let key = tx_hash.to_ascii_lowercase();
    let bn_hex = format!("0x{block_num:x}");
    chain.txs.lock().await.insert(
        key.clone(),
        json!({
            "hash": tx_hash,
            "to": to,
            "from": from,
            "input": input,
            "blockNumber": bn_hex,
        }),
    );
    chain.receipts.lock().await.insert(
        key,
        json!({
            "transactionHash": tx_hash,
            "status": status_hex,
            "blockNumber": bn_hex,
        }),
    );
    chain
        .block_timestamps
        .lock()
        .await
        .insert(block_num, block_time);
}

#[tokio::test]
async fn test_evm_abi_calldata_multichunk_chain_media_img_meta_and_view_parity() -> TestResult {
    let h = spawn_evm_harness(1000, 500, 50).await?;
    let bsc_contract = evm_network_spec(NetworkMode::Bsc)
        .ok_or("missing bsc spec")?
        .contract_address;

    // 1. Build a real 3-tx sendCode linked list carrying a PNG data URL
    let png_data_url = format!("data:image/png;base64,{}", BASE64_STD.encode(SAMPLE_PNG));
    let split1 = png_data_url.len() / 3;
    let split2 = (png_data_url.len() * 2) / 3;
    let part1 = &png_data_url[..split1];
    let part2 = &png_data_url[split1..split2];
    let part3 = &png_data_url[split2..];

    let chunk1 = make_evm_tx_hash(1);
    let chunk2 = make_evm_tx_hash(2);
    let chunk3 = make_evm_tx_hash(3);
    let inv_tx = make_evm_tx_hash(4);

    insert_mock_tx(
        &h.bsc,
        &chunk1,
        bsc_contract,
        TEST_SIGNER,
        encode_send_code(&[part1], "Genesis", 0, 0),
        1010,
        1_770_000_010,
        "0x1",
    )
    .await;
    insert_mock_tx(
        &h.bsc,
        &chunk2,
        bsc_contract,
        TEST_SIGNER,
        encode_send_code(&[part2], &chunk1, 0, 0),
        1011,
        1_770_000_011,
        "0x1",
    )
    .await;
    insert_mock_tx(
        &h.bsc,
        &chunk3,
        bsc_contract,
        TEST_SIGNER,
        encode_send_code(&[part3], &chunk2, 0, 0),
        1012,
        1_770_000_012,
        "0x1",
    )
    .await;
    insert_mock_tx(
        &h.bsc,
        &inv_tx,
        bsc_contract,
        TEST_SIGNER,
        encode_user_inventory_code_in("bsc-pic.png", &chunk3, "image/png", "0", ""),
        1013,
        1_770_000_013,
        "0x1",
    )
    .await;

    // /data/<inv_tx>?network=bsc reconstructs full 3-tx ABI chain
    let data_resp = h
        .client
        .get(format!("{}/data/{inv_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(data_resp.status(), StatusCode::OK);
    let data_json: Value = data_resp.json().await?;
    assert_eq!(data_json["chain"], "bsc");
    assert_eq!(data_json["txHash"], inv_tx);
    assert_eq!(data_json["data"], png_data_url);
    assert_eq!(data_json["blockNumber"], 1013);
    assert_eq!(data_json["blockTime"], 1_770_000_013);
    assert_eq!(data_json["signer"], TEST_SIGNER);

    // /media/<inv_tx>?network=bsc unwraps data:image/png;base64 and serves exact PNG bytes
    let media_resp = h
        .client
        .get(format!("{}/media/{inv_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(media_resp.status(), StatusCode::OK);
    assert_eq!(
        media_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    let media_bytes = media_resp.bytes().await?;
    assert_eq!(media_bytes.as_ref(), SAMPLE_PNG);

    // /img/<inv_tx>?network=bsc serves exact PNG bytes
    let img_resp = h
        .client
        .get(format!("{}/img/{inv_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(img_resp.status(), StatusCode::OK);
    assert_eq!(
        img_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(img_resp.bytes().await?.as_ref(), SAMPLE_PNG);

    // /meta/<inv_tx>?network=bsc preserves ?network=bsc in image & external_url
    let meta_resp = h
        .client
        .get(format!("{}/meta/{inv_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(meta_resp.status(), StatusCode::OK);
    let meta_json: Value = meta_resp.json().await?;
    assert_eq!(meta_json["name"], "bsc-pic");
    let img_url = meta_json["image"].as_str().ok_or("missing meta.image")?;
    let ext_url = meta_json["external_url"]
        .as_str()
        .ok_or("missing meta.external_url")?;
    assert!(
        img_url.ends_with(&format!("/img/{inv_tx}.png?network=bsc")),
        "unexpected meta.image: {img_url}"
    );
    assert!(
        ext_url.ends_with(&format!("/view/{inv_tx}?network=bsc")),
        "unexpected meta.external_url: {ext_url}"
    );

    // /view/<inv_tx>?network=bsc redirects 302 to /img/<inv_tx>?network=bsc
    let view_redir = h
        .no_redirect_client
        .get(format!("{}/view/{inv_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(view_redir.status(), StatusCode::FOUND);
    assert_eq!(
        view_redir
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some(format!("/img/{inv_tx}?network=bsc").as_str())
    );

    // Direct sendCode tx read reconstructs the chunk chain
    let direct_sc = h
        .client
        .get(format!("{}/data/{chunk3}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(direct_sc.status(), StatusCode::OK);
    let direct_sc_json: Value = direct_sc.json().await?;
    assert_eq!(direct_sc_json["data"], png_data_url);

    // 2. Inline codeIn(string,string,string) text inscription + /view HTML preserves ?network=bsc
    let inline_tx = make_evm_tx_hash(5);
    insert_mock_tx(
        &h.bsc,
        &inline_tx,
        bsc_contract,
        TEST_SIGNER,
        encode_code_in_3("hello inline codeIn on bsc", "", "text/plain"),
        1014,
        1_770_000_014,
        "0x1",
    )
    .await;
    let inline_data = h
        .client
        .get(format!("{}/data/{inline_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(inline_data.status(), StatusCode::OK);
    let inline_json: Value = inline_data.json().await?;
    assert_eq!(inline_json["data"], "hello inline codeIn on bsc");

    let view_html_resp = h
        .client
        .get(format!("{}/view/{inline_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(view_html_resp.status(), StatusCode::OK);
    let view_html = view_html_resp.text().await?;
    assert!(view_html.contains(&format!("/view/{inline_tx}?network=bsc")));
    assert!(view_html.contains(&format!("/img/{inline_tx}?network=bsc")));

    // 3. Multi-chunk dbCodeIn wrapping JSON {"kind":"image","body":"data:image/png;base64,..."}
    let row_envelope = json!({
        "kind": "image",
        "body": png_data_url,
        "who": TEST_SIGNER,
    })
    .to_string();
    let mid = row_envelope.len() / 2;
    let db_chunk1 = make_evm_tx_hash(6);
    let db_chunk2 = make_evm_tx_hash(7);
    let db_row_tx = make_evm_tx_hash(8);
    insert_mock_tx(
        &h.bsc,
        &db_chunk1,
        bsc_contract,
        TEST_SIGNER,
        encode_send_code(&[&row_envelope[..mid]], "Genesis", 0, 0),
        1015,
        1_770_000_015,
        "0x1",
    )
    .await;
    insert_mock_tx(
        &h.bsc,
        &db_chunk2,
        bsc_contract,
        TEST_SIGNER,
        encode_send_code(&[&row_envelope[mid..]], &db_chunk1, 0, 0),
        1016,
        1_770_000_016,
        "0x1",
    )
    .await;
    insert_mock_tx(
        &h.bsc,
        &db_row_tx,
        bsc_contract,
        TEST_SIGNER,
        encode_db_code_in(
            "iq6900-codein-feed-v1",
            "global-feed",
            &db_chunk2,
            "{\"total_chunks\":2}",
            "",
        ),
        1017,
        1_770_000_017,
        "0x1",
    )
    .await;
    let db_media = h
        .client
        .get(format!("{}/media/{db_row_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(db_media.status(), StatusCode::OK);
    assert_eq!(db_media.bytes().await?.as_ref(), SAMPLE_PNG);

    let db_img = h
        .client
        .get(format!("{}/img/{db_row_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(db_img.status(), StatusCode::OK);
    assert_eq!(db_img.bytes().await?.as_ref(), SAMPLE_PNG);

    // 4. Reverted chunk in sendCode linked list fails closed (404)
    let reverted_chunk = make_evm_tx_hash(9);
    let broken_inv = make_evm_tx_hash(10);
    insert_mock_tx(
        &h.bsc,
        &reverted_chunk,
        bsc_contract,
        TEST_SIGNER,
        encode_send_code(&["should-not-decode"], "Genesis", 0, 0),
        1018,
        1_770_000_018,
        "0x0",
    )
    .await;
    insert_mock_tx(
        &h.bsc,
        &broken_inv,
        bsc_contract,
        TEST_SIGNER,
        encode_user_inventory_code_in("broken.txt", &reverted_chunk, "text/plain", "0", ""),
        1019,
        1_770_000_019,
        "0x1",
    )
    .await;
    let broken_resp = h
        .client
        .get(format!("{}/data/{broken_inv}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(broken_resp.status(), StatusCode::NOT_FOUND);

    // 5. Real ABI /table/{root}/{name}/notify?network=bsc: accepts matching seeds, rejects wrong table or non-table ABI
    let abi_notify_ok = h
        .client
        .post(format!(
            "{}/table/iq6900-codein-feed-v1/global-feed/notify?network=bsc",
            h.base_url
        ))
        .json(&json!({ "txHash": db_row_tx }))
        .send()
        .await?;
    assert_eq!(abi_notify_ok.status(), StatusCode::OK);

    let abi_notify_wrong_table = h
        .client
        .post(format!(
            "{}/table/iq6900-codein-feed-v1/other-table/notify?network=bsc",
            h.base_url
        ))
        .json(&json!({ "txHash": db_row_tx }))
        .send()
        .await?;
    assert_eq!(abi_notify_wrong_table.status(), StatusCode::FORBIDDEN);

    let abi_notify_inventory_tx = h
        .client
        .post(format!(
            "{}/table/iq6900-codein-feed-v1/global-feed/notify?network=bsc",
            h.base_url
        ))
        .json(&json!({ "txHash": inv_tx }))
        .send()
        .await?;
    assert_eq!(abi_notify_inventory_tx.status(), StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn test_evm_get_logs_backfill_adaptive_halving_resume_and_no_notify() -> TestResult {
    let h = spawn_evm_harness(1000, 500, 50).await?;
    let bsc_contract = evm_network_spec(NetworkMode::Bsc)
        .ok_or("missing bsc spec")?
        .contract_address;
    h.bsc.latest_block.store(1300, Ordering::SeqCst);
    // Reject ranges > 120 blocks with a range-hint -32005 error so span halves to 120 -> 75 -> succeeds
    *h.bsc.logs_behavior.lock().await = MockLogsBehavior::Normal { max_span: 120 };

    let root = "iq6900-codein-feed-v1";
    let table = "global-feed";
    let topic1 = evm_seed_hex(root);
    let topic2 = evm_seed_hex(table);

    // Row 1: inline dbCodeIn at block 1050
    let row1_tx = make_evm_tx_hash(20);
    insert_mock_tx(
        &h.bsc,
        &row1_tx,
        bsc_contract,
        TEST_SIGNER,
        encode_db_code_in(
            root,
            table,
            "",
            "{\"kind\":\"text\",\"body\":\"first bsc log row\"}",
            "",
        ),
        1050,
        1_770_001_050,
        "0x1",
    )
    .await;
    h.bsc.logs.lock().await.push((
        1050,
        json!({
            "address": bsc_contract,
            "blockNumber": format!("0x{:x}", 1050u64),
            "transactionHash": row1_tx,
            "topics": [TOPIC0_DB_CODE_IN_EVENT, topic1, topic2, pad_topic_address(TEST_SIGNER)],
            "data": "0x",
        }),
    ));

    // Row 2: multi-chunk dbCodeIn at block 1250
    let r2_chunk1 = make_evm_tx_hash(21);
    let r2_chunk2 = make_evm_tx_hash(22);
    let row2_tx = make_evm_tx_hash(23);
    insert_mock_tx(
        &h.bsc,
        &r2_chunk1,
        bsc_contract,
        TEST_SIGNER,
        encode_send_code(&["{\"kind\":\"text\",\"body\":\"second "], "Genesis", 0, 0),
        1248,
        1_770_001_248,
        "0x1",
    )
    .await;
    insert_mock_tx(
        &h.bsc,
        &r2_chunk2,
        bsc_contract,
        TEST_SIGNER,
        encode_send_code(&["chunked bsc log row\"}"], &r2_chunk1, 0, 0),
        1249,
        1_770_001_249,
        "0x1",
    )
    .await;
    insert_mock_tx(
        &h.bsc,
        &row2_tx,
        bsc_contract,
        TEST_SIGNER,
        encode_db_code_in(root, table, &r2_chunk2, "{\"total_chunks\":2}", &row1_tx),
        1250,
        1_770_001_250,
        "0x1",
    )
    .await;
    h.bsc.logs.lock().await.push((
        1250,
        json!({
            "address": bsc_contract,
            "blockNumber": format!("0x{:x}", 1250u64),
            "transactionHash": row2_tx,
            "topics": [TOPIC0_DB_CODE_IN_EVENT, topic1, topic2, pad_topic_address(TEST_SIGNER)],
            "data": "0x",
        }),
    ));

    // Query /rows WITHOUT calling /notify!
    let rows_resp = h
        .client
        .get(format!(
            "{}/table/{root}/{table}/rows?network=bsc",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(rows_resp.status(), StatusCode::OK);
    let rows_json: Value = rows_resp.json().await?;
    assert_eq!(rows_json["network"], "bsc");
    assert_eq!(rows_json["count"], 2);
    let rows = rows_json["rows"].as_array().ok_or("missing rows array")?;
    assert_eq!(rows[0]["__txHash"], row2_tx);
    assert_eq!(rows[0]["body"], "second chunked bsc log row");
    assert_eq!(rows[0]["__blockNumber"], 1250);
    assert_eq!(rows[1]["__txHash"], row1_tx);
    assert_eq!(rows[1]["body"], "first bsc log row");

    let calls_after_first = h.bsc.get_logs_calls.load(Ordering::SeqCst);
    assert!(
        calls_after_first >= 4,
        "expected adaptive span halving + chunked scan, got {calls_after_first}"
    );

    // Persisted sync state marks block 1300 complete
    let sync = h
        .state
        .cache
        .get_evm_table_sync_state("bsc", root, table)?
        .ok_or("missing sync state")?;
    assert_eq!(sync.synced_from_block, 1000);
    assert_eq!(sync.synced_to_block, 1300);
    assert!(sync.complete);

    // Second request at same tip performs 0 eth_getLogs calls
    let second_resp = h
        .client
        .get(format!(
            "{}/table/{root}/{table}/rows?network=bsc",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(second_resp.status(), StatusCode::OK);
    assert_eq!(
        h.bsc.get_logs_calls.load(Ordering::SeqCst),
        calls_after_first
    );

    // Advance chain tip to 1310 with row 3 at block 1308 -> incremental resume scans only 1301..=1310
    let row3_tx = make_evm_tx_hash(24);
    insert_mock_tx(
        &h.bsc,
        &row3_tx,
        bsc_contract,
        TEST_SIGNER,
        encode_db_code_in(
            root,
            table,
            "",
            "{\"kind\":\"text\",\"body\":\"third tip row\"}",
            &row2_tx,
        ),
        1308,
        1_770_001_308,
        "0x1",
    )
    .await;
    h.bsc.logs.lock().await.push((
        1308,
        json!({
            "address": bsc_contract,
            "blockNumber": format!("0x{:x}", 1308u64),
            "transactionHash": row3_tx,
            "topics": [TOPIC0_DB_CODE_IN_EVENT, topic1, topic2, pad_topic_address(TEST_SIGNER)],
            "data": "0x",
        }),
    ));
    h.bsc.latest_block.store(1310, Ordering::SeqCst);

    let third_resp = h
        .client
        .get(format!(
            "{}/table/{root}/{table}/rows?network=bsc",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(third_resp.status(), StatusCode::OK);
    let third_json: Value = third_resp.json().await?;
    assert_eq!(third_json["count"], 3);
    assert_eq!(third_json["rows"][0]["__txHash"], row3_tx);
    assert_eq!(
        h.bsc.get_logs_ranges.lock().await.last().copied(),
        Some((1301, 1310))
    );
    Ok(())
}

#[tokio::test]
async fn test_evm_get_logs_bsc_non_range_errors_bail_immediately() -> TestResult {
    let h = spawn_evm_harness(140_027_903, 50_000, 50).await?;
    h.bsc.latest_block.store(140_127_903, Ordering::SeqCst);

    // 1. Public BSC RPC -32005 bare "limit exceeded" -> aborts after EXACTLY 1 eth_getLogs call
    *h.bsc.logs_behavior.lock().await = MockLogsBehavior::JsonRpcError {
        code: -32005,
        message: "limit exceeded".to_string(),
    };
    let err = h
        .state
        .chain
        .backfill_evm_table_logs(NetworkMode::Bsc, "iq6900-codein-feed-v1", "global-feed")
        .await
        .err()
        .ok_or("expected non-range abort")?;
    assert!(matches!(
        err,
        EvmBackfillError::NonRangeAbort {
            reason: "RPC limit exceeded (-32005)",
            rpc_log_calls: 1,
            ..
        }
    ));
    assert_eq!(h.bsc.get_logs_calls.load(Ordering::SeqCst), 1);

    // 2. HTTP /rows hits abort once, returns 200 (never 500), and throttles repeat eth_getLogs
    h.bsc.get_logs_calls.store(0, Ordering::SeqCst);
    let r1 = h
        .client
        .get(format!(
            "{}/table/iq6900-codein-feed-v1/global-feed/rows?network=bsc",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(h.bsc.get_logs_calls.load(Ordering::SeqCst), 1);

    let r2 = h
        .client
        .get(format!(
            "{}/table/iq6900-codein-feed-v1/global-feed/rows?network=bsc",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(
        h.bsc.get_logs_calls.load(Ordering::SeqCst),
        1,
        "aborted table must not thrash RPC on subsequent requests"
    );

    // 3. EIP-4444 pruned history -> immediate bailout (1 call)
    h.bsc.get_logs_calls.store(0, Ordering::SeqCst);
    *h.bsc.logs_behavior.lock().await = MockLogsBehavior::JsonRpcError {
        code: 4444,
        message: "historical data pruned".to_string(),
    };
    let err4444 = h
        .state
        .chain
        .backfill_evm_table_logs(NetworkMode::Bsc, "root2", "tbl2")
        .await
        .err()
        .ok_or("expected 4444 abort")?;
    assert!(matches!(
        err4444,
        EvmBackfillError::NonRangeAbort {
            reason: "pruned history (4444)",
            rpc_log_calls: 1,
            ..
        }
    ));
    assert_eq!(h.bsc.get_logs_calls.load(Ordering::SeqCst), 1);

    // 4. -32601 unsupported + HTTP 429 -> immediate bailout (1 call each)
    h.bsc.get_logs_calls.store(0, Ordering::SeqCst);
    *h.bsc.logs_behavior.lock().await = MockLogsBehavior::JsonRpcError {
        code: -32601,
        message: "the method eth_getLogs does not exist".to_string(),
    };
    let err32601 = h
        .state
        .chain
        .backfill_evm_table_logs(NetworkMode::Bsc, "root3", "tbl3")
        .await
        .err()
        .ok_or("expected -32601 abort")?;
    assert!(matches!(
        err32601,
        EvmBackfillError::NonRangeAbort {
            reason: "eth_getLogs unsupported (-32601)",
            rpc_log_calls: 1,
            ..
        }
    ));

    h.bsc.get_logs_calls.store(0, Ordering::SeqCst);
    *h.bsc.logs_behavior.lock().await = MockLogsBehavior::HttpError { status: 429 };
    let err429 = h
        .state
        .chain
        .backfill_evm_table_logs(NetworkMode::Bsc, "root4", "tbl4")
        .await
        .err()
        .ok_or("expected 429 abort")?;
    assert!(matches!(
        err429,
        EvmBackfillError::NonRangeAbort {
            reason: "RPC rate/auth/method limit",
            rpc_log_calls: 1,
            ..
        }
    ));
    Ok(())
}

#[tokio::test]
async fn test_evm_network_isolated_signer_index_and_profile_parity() -> TestResult {
    let h = spawn_evm_harness(100, 500, 50).await?;
    let shared_contract = evm_network_spec(NetworkMode::Bsc)
        .ok_or("missing bsc spec")?
        .contract_address;
    assert_eq!(
        evm_network_spec(NetworkMode::Robinhood).map(|s| s.contract_address),
        Some(shared_contract)
    );

    let bsc_tx = make_evm_tx_hash(30);
    let rh_tx = make_evm_tx_hash(31);
    insert_mock_tx(
        &h.bsc,
        &bsc_tx,
        shared_contract,
        TEST_SIGNER,
        encode_user_inventory_code_in("bsc-post", "", "text/plain", "0", ""),
        110,
        1_770_002_000,
        "0x1",
    )
    .await;
    insert_mock_tx(
        &h.robinhood,
        &rh_tx,
        shared_contract,
        TEST_SIGNER,
        encode_user_inventory_code_in("rh-post", "", "text/plain", "0", ""),
        210,
        1_770_002_100,
        "0x1",
    )
    .await;

    // Seed distinct per-network userMetadata & userTxChainTail for the same EVM address
    let addr_lower = TEST_SIGNER.to_ascii_lowercase();
    h.bsc.user_metadata.lock().await.insert(
        addr_lower.clone(),
        "{\"handle\":\"nubs-bsc\",\"bio\":\"bnb chain\"}".to_string(),
    );
    h.bsc
        .user_tails
        .lock()
        .await
        .insert(addr_lower.clone(), bsc_tx.clone());
    h.robinhood.user_metadata.lock().await.insert(
        addr_lower.clone(),
        "{\"handle\":\"nubs-rh\",\"bio\":\"robinhood chain\"}".to_string(),
    );
    h.robinhood
        .user_tails
        .lock()
        .await
        .insert(addr_lower.clone(), rh_tx.clone());

    // Read only BSC tx first -> BSC signer index gets bsc_tx, Robinhood stays completely empty!
    let r_bsc = h
        .client
        .get(format!("{}/data/{bsc_tx}?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(r_bsc.status(), StatusCode::OK);

    let posts_bsc_1: Value = h
        .client
        .get(format!(
            "{}/user/{}/posts?network=bsc",
            h.base_url,
            TEST_SIGNER.to_ascii_lowercase()
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(posts_bsc_1["network"], "bsc");
    assert_eq!(posts_bsc_1["count"], 1);
    assert_eq!(posts_bsc_1["txHashes"], json!([bsc_tx]));

    let posts_rh_before: Value = h
        .client
        .get(format!(
            "{}/user/{}/posts?network=robinhood",
            h.base_url,
            TEST_SIGNER.to_ascii_uppercase().replace("0X", "0x")
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(posts_rh_before["network"], "robinhood");
    assert_eq!(posts_rh_before["count"], 0);
    assert_eq!(posts_rh_before["txHashes"], json!([]));

    // Now read Robinhood tx -> each chain sees ONLY its own tx hash (0 cross-chain leak)
    let r_rh = h
        .client
        .get(format!("{}/data/{rh_tx}?network=robinhood", h.base_url))
        .send()
        .await?;
    assert_eq!(r_rh.status(), StatusCode::OK);

    let posts_bsc_2: Value = h
        .client
        .get(format!(
            "{}/user/{TEST_SIGNER}/posts?network=bsc",
            h.base_url
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(posts_bsc_2["txHashes"], json!([bsc_tx]));

    let posts_rh_2: Value = h
        .client
        .get(format!(
            "{}/user/{TEST_SIGNER}/posts?network=robinhood",
            h.base_url
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(posts_rh_2["txHashes"], json!([rh_tx]));

    // User profile & state are network-isolated too
    let prof_bsc: Value = h
        .client
        .get(format!(
            "{}/user/{TEST_SIGNER}/profile?network=bsc",
            h.base_url
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(prof_bsc["network"], "bsc");
    assert_eq!(prof_bsc["handle"], "nubs-bsc");

    let prof_rh: Value = h
        .client
        .get(format!(
            "{}/user/{TEST_SIGNER}/profile?network=robinhood",
            h.base_url
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(prof_rh["network"], "robinhood");
    assert_eq!(prof_rh["handle"], "nubs-rh");

    let state_bsc: Value = h
        .client
        .get(format!(
            "{}/user/{TEST_SIGNER}/state?network=bsc",
            h.base_url
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(state_bsc["txChainTail"], bsc_tx);

    let sess_bsc: Value = h
        .client
        .get(format!(
            "{}/user/{TEST_SIGNER}/sessions?network=bsc",
            h.base_url
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(sess_bsc["sessions"], json!([]));

    // Validation: invalid address & unknown network return 400
    let bad_addr = h
        .client
        .get(format!("{}/user/not-an-addr/posts?network=bsc", h.base_url))
        .send()
        .await?;
    assert_eq!(bad_addr.status(), StatusCode::BAD_REQUEST);

    let bad_net = h
        .client
        .get(format!(
            "{}/user/{TEST_SIGNER}/posts?network=nosuchchain",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(bad_net.status(), StatusCode::BAD_REQUEST);

    // Moderation: blocking bsc_tx purges it from /user/<addr>/posts?network=bsc
    let block_resp = h
        .client
        .post(format!("{}/admin/block-data", h.base_url))
        .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
        .json(&json!({ "id": bsc_tx, "reason": "moderation test" }))
        .send()
        .await?;
    assert_eq!(block_resp.status(), StatusCode::CREATED);

    let posts_bsc_after_block: Value = h
        .client
        .get(format!(
            "{}/user/{TEST_SIGNER}/posts?network=bsc",
            h.base_url
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(posts_bsc_after_block["count"], 0);
    assert_eq!(posts_bsc_after_block["txHashes"], json!([]));
    Ok(())
}

#[tokio::test]
async fn test_bsc_rpc_failover_recovers_from_502_and_non_archive_errors() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Default BSC config exposes primary + 4 public Binance/BNB fallbacks; custom override stays isolated
    let default_cfg = GatewayConfig::default();
    let default_bsc_urls = default_cfg.evm_rpc_urls(NetworkMode::Bsc);
    assert!(
        default_bsc_urls.len() >= 5,
        "expected default BSC RPC pool with fallbacks, got {default_bsc_urls:?}"
    );
    assert_eq!(default_bsc_urls[0], "https://bsc-dataseed.bnbchain.org");
    assert_eq!(
        default_cfg.evm_rpc_url(NetworkMode::Bsc),
        Some("https://bsc-dataseed.bnbchain.org")
    );

    let custom_cfg = GatewayConfig::from_env_with(|k| match k {
        "IQETH_RPC_BSC" => Some("http://127.0.0.1:9991".to_string()),
        "IQETH_BACKUP_RPC_BSC" => Some("http://127.0.0.1:9992, http://127.0.0.1:9991".to_string()),
        _ => None,
    });
    assert_eq!(
        custom_cfg.evm_rpc_urls(NetworkMode::Bsc),
        vec![
            "http://127.0.0.1:9991".to_string(),
            "http://127.0.0.1:9992".to_string()
        ]
    );
    assert_eq!(
        custom_cfg.evm_rpc_url(NetworkMode::Bsc),
        Some("http://127.0.0.1:9991")
    );

    // 2. Live failover: primary BSC RPC alternates HTTP 502 and -32602 non-archive error;
    //    backup mock BSC RPC serves clean null (404) for missing tx and valid data (200) for real tx.
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let primary_hits_clone = Arc::clone(&primary_hits);
    let primary_router = Router::new().route(
        "/",
        post(move || {
            let hits = Arc::clone(&primary_hits_clone);
            async move {
                let n = hits.fetch_add(1, Ordering::SeqCst);
                if n.is_multiple_of(2) {
                    (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": "upstream 502" })),
                    )
                } else {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "error": {
                                "code": -32602,
                                "message": "Archive requests require a personal token."
                            }
                        })),
                    )
                }
            }
        }),
    );
    let primary_listener = TcpListener::bind("127.0.0.1:0").await?;
    let primary_addr = primary_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(primary_listener, primary_router).await;
    });

    let backup_state = Arc::new(MockEvmChainState::default());
    let bsc_contract = evm_network_spec(NetworkMode::Bsc)
        .ok_or("missing bsc spec")?
        .contract_address;
    let chunk_tx = make_evm_tx_hash(200);
    let found_tx = make_evm_tx_hash(201);
    let missing_tx = make_evm_tx_hash(202);
    insert_mock_tx(
        &backup_state,
        &chunk_tx,
        bsc_contract,
        TEST_SIGNER,
        encode_send_code(&["hello bsc failover"], "Genesis", 0, 0),
        142_000_000,
        1_770_100_000,
        "0x1",
    )
    .await;
    insert_mock_tx(
        &backup_state,
        &found_tx,
        bsc_contract,
        TEST_SIGNER,
        encode_user_inventory_code_in("bsc-ok.txt", &chunk_tx, "text/plain", "0", ""),
        142_000_001,
        1_770_100_001,
        "0x1",
    )
    .await;

    let backup_router = Router::new()
        .route("/", post(mock_evm_rpc))
        .with_state(Arc::clone(&backup_state));
    let backup_listener = TcpListener::bind("127.0.0.1:0").await?;
    let backup_addr = backup_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(backup_listener, backup_router).await;
    });

    let tmp = tempfile::tempdir()?;
    let mut evm_rpcs = BTreeMap::new();
    evm_rpcs.insert(
        NetworkMode::Bsc,
        format!("http://{primary_addr}/,http://{backup_addr}/"),
    );

    let cfg = GatewayConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        cache_dir: tmp.path().to_path_buf(),
        max_cache_bytes: 16 * 1024 * 1024,
        admin_token: Some(ADMIN_TOKEN.to_string()),
        evm_rpc_endpoints: evm_rpcs,
        version: "2.0.0-bsc-failover-test".to_string(),
        ..GatewayConfig::default()
    };
    let state = AppState::new(cfg).await?;
    let app = build_router(Arc::clone(&state));
    let gw_listener = TcpListener::bind("127.0.0.1:0").await?;
    let gw_addr = gw_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(gw_listener, app).await;
    });

    let client = Client::builder().timeout(Duration::from_secs(10)).build()?;

    // Missing tx -> primary fails with 502, backup returns null -> clean 404 (not 502!)
    let miss_data = client
        .get(format!("http://{gw_addr}/data/{missing_tx}?network=bsc"))
        .send()
        .await?;
    assert_eq!(miss_data.status(), StatusCode::NOT_FOUND);

    // Media missing tx -> primary fails with -32602 archive error, backup returns null -> clean 404
    let miss_media = client
        .get(format!("http://{gw_addr}/media/{missing_tx}?network=bsc"))
        .send()
        .await?;
    assert_eq!(miss_media.status(), StatusCode::NOT_FOUND);

    // Real tx -> primary fails with 502 / -32602, backup returns tx + receipt -> clean 200 OK
    let ok_data = client
        .get(format!("http://{gw_addr}/data/{found_tx}?network=bsc"))
        .send()
        .await?;
    assert_eq!(ok_data.status(), StatusCode::OK);
    let body: Value = ok_data.json().await?;
    assert_eq!(body["chain"], "bsc");
    assert_eq!(body["data"], "hello bsc failover");
    assert!(
        primary_hits.load(Ordering::SeqCst) >= 3,
        "expected primary RPC to be tried before failover"
    );

    Ok(())
}
