use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use ed25519_dalek::{Signer, SigningKey};
use iq_gateway::tx_filter::{
    IQLABS_PROGRAM_ID_BYTES, IQLABS_PROGRAM_ID_STR, POST_CHUNK_DISCRIMINATOR,
};
use iq_gateway::{AppState, GatewayConfig, TpuConfig, TpuMode, build_router};
use iq_sender::{HandoffRetryTiming, SenderConfig, SenderState, build_sender_router};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const TEST_HANDOFF_TOKEN: &str = "handoff-secret-42";

#[derive(Default)]
struct HandoffMockRpc {
    statuses: Mutex<HashMap<String, Value>>,
    txs: Mutex<HashMap<String, Value>>,
    sigs_for_addr: Mutex<HashMap<String, Vec<Value>>>,
    status_calls: AtomicUsize,
    get_tx_calls: AtomicUsize,
    last_status_search_history: Mutex<Option<bool>>,
    last_status_batch_len: AtomicUsize,
}

async fn mock_rpc_handler(
    State(state): State<Arc<HandoffMockRpc>>,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!([]));

    let result = match method {
        "getSignatureStatuses" => {
            state.status_calls.fetch_add(1, Ordering::SeqCst);
            let search_hist = params
                .get(1)
                .and_then(|o| o.get("searchTransactionHistory"))
                .and_then(Value::as_bool);
            *state.last_status_search_history.lock().await = search_hist;

            let sigs = params
                .get(0)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            state
                .last_status_batch_len
                .store(sigs.len(), Ordering::SeqCst);
            let map = state.statuses.lock().await;
            let values: Vec<Value> = sigs
                .iter()
                .map(|s| {
                    s.as_str()
                        .and_then(|sig| map.get(sig).cloned())
                        .unwrap_or(Value::Null)
                })
                .collect();
            json!({ "context": { "slot": 42 }, "value": values })
        }
        "getTransaction" => {
            state.get_tx_calls.fetch_add(1, Ordering::SeqCst);
            let sig = params.get(0).and_then(Value::as_str).unwrap_or("");
            state
                .txs
                .lock()
                .await
                .get(sig)
                .cloned()
                .unwrap_or(Value::Null)
        }
        "getSignaturesForAddress" => {
            let addr = params.get(0).and_then(Value::as_str).unwrap_or("");
            let list = state
                .sigs_for_addr
                .lock()
                .await
                .get(addr)
                .cloned()
                .unwrap_or_default();
            Value::Array(list)
        }
        _ => Value::Null,
    };

    (
        StatusCode::OK,
        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
    )
}

fn build_post_chunk_data(index: u32, chunk: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + 4 + 4 + chunk.len() + 2);
    out.extend_from_slice(&POST_CHUNK_DISCRIMINATOR);
    out.extend_from_slice(&index.to_le_bytes());
    let len = u32::try_from(chunk.len()).unwrap_or(0);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(chunk.as_bytes());
    out.extend_from_slice(&[0u8, 0u8]);
    out
}

fn encode_short_u16(out: &mut Vec<u8>, mut val: usize) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
            out.push(byte);
        } else {
            out.push(byte);
            break;
        }
    }
}

fn build_signed_legacy_tx(
    signer: &SigningKey,
    accounts: &[[u8; 32]],
    num_readonly_unsigned: u8,
    ixs: &[(u8, &[u8], &[u8])],
) -> (Vec<u8>, String) {
    let mut msg = vec![1, 0, num_readonly_unsigned];
    encode_short_u16(&mut msg, accounts.len());
    for acct in accounts {
        msg.extend_from_slice(acct);
    }
    msg.extend_from_slice(&[11u8; 32]);
    encode_short_u16(&mut msg, ixs.len());
    for &(prog_idx, acct_idxs, data) in ixs {
        msg.push(prog_idx);
        encode_short_u16(&mut msg, acct_idxs.len());
        msg.extend_from_slice(acct_idxs);
        encode_short_u16(&mut msg, data.len());
        msg.extend_from_slice(data);
    }

    let sig = signer.sign(&msg).to_bytes();
    let mut wire = Vec::with_capacity(1 + 64 + msg.len());
    wire.push(1);
    wire.extend_from_slice(&sig);
    wire.extend_from_slice(&msg);
    (wire, bs58::encode(sig).into_string())
}

fn build_code_in_finalized_tx_json(writer: &str, session_pda: &str, total_chunks: u32) -> Value {
    let disc: [u8; 8] = [81, 177, 5, 122, 213, 125, 21, 238];
    let metadata = json!({ "total_chunks": total_chunks }).to_string();
    let mut data = Vec::new();
    data.extend_from_slice(&disc);
    data.extend_from_slice(&(u32::try_from(session_pda.len()).unwrap_or(0)).to_le_bytes());
    data.extend_from_slice(session_pda.as_bytes());
    data.extend_from_slice(&(u32::try_from(metadata.len()).unwrap_or(0)).to_le_bytes());
    data.extend_from_slice(metadata.as_bytes());
    data.push(1); // Some(SessionFinalize)
    data.extend_from_slice(&1u64.to_le_bytes());
    data.extend_from_slice(&total_chunks.to_le_bytes());

    json!({
        "slot": 100,
        "blockTime": 1_765_000_000_i64,
        "meta": { "err": Value::Null },
        "transaction": {
            "message": {
                "accountKeys": [
                    { "pubkey": writer, "signer": true, "writable": true },
                    { "pubkey": session_pda, "signer": false, "writable": true },
                    { "pubkey": IQLABS_PROGRAM_ID_STR, "signer": false, "writable": false }
                ],
                "instructions": [
                    {
                        "programId": IQLABS_PROGRAM_ID_STR,
                        "accounts": [writer, session_pda],
                        "data": bs58::encode(&data).into_string()
                    }
                ]
            }
        }
    })
}

fn make_sol_sig(seed: u8) -> String {
    let mut b = [seed; 64];
    for (i, byte) in b.iter_mut().enumerate() {
        *byte = seed.wrapping_add(u8::try_from(i).unwrap_or(0));
    }
    bs58::encode(b).into_string()
}

struct GatewayHarness {
    base_url: String,
    client: Client,
    mock: Arc<HandoffMockRpc>,
    state: Arc<AppState>,
    _cache_dir: tempfile::TempDir,
    _stage_dir: Option<tempfile::TempDir>,
}

async fn spawn_plain_gateway(
    handoff_token: Option<String>,
    explicit_stage_dir: bool,
) -> Result<GatewayHarness, Box<dyn std::error::Error + Send + Sync>> {
    let mock = Arc::new(HandoffMockRpc::default());
    let mock_router = Router::new()
        .route("/sol", post(mock_rpc_handler))
        .with_state(Arc::clone(&mock));
    let mock_listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_addr = mock_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let cache_dir = tempfile::tempdir()?;
    let stage_dir = if explicit_stage_dir {
        Some(tempfile::tempdir()?)
    } else {
        None
    };

    let cfg = GatewayConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        cache_dir: cache_dir.path().to_path_buf(),
        max_cache_bytes: 16 * 1024 * 1024,
        staged_chunk_dir: stage_dir.as_ref().map(|d| d.path().to_path_buf()),
        tpu: TpuConfig::default(), // TpuMode::Disabled (TPU_BLAST_ENABLED=false)
        handoff_token,
        solana_rpc_endpoints: vec![format!("http://{mock_addr}/sol")],
        ..GatewayConfig::default()
    };

    let state = AppState::new(cfg).await?;
    let app = build_router(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let gw_addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = Client::builder().timeout(Duration::from_secs(10)).build()?;
    Ok(GatewayHarness {
        base_url: format!("http://{gw_addr}"),
        client,
        mock,
        state,
        _cache_dir: cache_dir,
        _stage_dir: stage_dir,
    })
}

#[tokio::test]
async fn test_tpu_handoff_verification_zero_rpc_rejects_dedup_and_confirmed_staging() -> TestResult
{
    // Plain read/cache gateway with TPU_BLAST_ENABLED=false AND IQ_HANDOFF_TOKEN configured
    // (no explicit IQ_STAGED_CHUNK_DIR, verifying lazy non-blocking stage store open).
    let h = spawn_plain_gateway(Some(TEST_HANDOFF_TOKEN.to_string()), false).await?;
    let auth_header = format!("Bearer {TEST_HANDOFF_TOKEN}");
    assert!(h.state.tpu.is_none());
    assert_eq!(
        h.client
            .get(format!("{}/tpu/health", h.base_url))
            .send()
            .await?
            .status(),
        StatusCode::NOT_IMPLEMENTED
    );

    let signer = SigningKey::from_bytes(&[21u8; 32]);
    let payer = signer.verifying_key().to_bytes();
    let payer_bs58 = bs58::encode(payer).into_string();
    let session = [64u8; 32];
    let session_pda = bs58::encode(session).into_string();

    let payload_bytes = b"handoff-verified-video-bytes-0123456789";
    let data_url = format!(
        "data:video/mp4;name=handoff.mp4;base64,{}",
        BASE64_STD.encode(payload_bytes)
    );
    let chunk0 = build_post_chunk_data(0, &data_url);
    let (valid_tx, valid_sig) = build_signed_legacy_tx(
        &signer,
        &[payer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &chunk0)],
    );

    // 1. Tampered bytes / bad Ed25519 signature -> rejected with rpc_calls == 0
    let mut tampered = valid_tx.clone();
    if let Some(last) = tampered.last_mut() {
        *last ^= 0x01;
    }
    let r_bad_sig: Value = h
        .client
        .post(format!("{}/tpu/handoff", h.base_url))
        .header("authorization", &auth_header)
        .json(&json!({
            "transactions": [{ "signature": valid_sig, "rawTx": BASE64_STD.encode(&tampered) }]
        }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(r_bad_sig["rejected"], 1);
    assert_eq!(r_bad_sig["accepted"], 0);
    assert_eq!(r_bad_sig["staged"], 0);
    assert_eq!(r_bad_sig["unconfirmed"], 0);
    assert_eq!(r_bad_sig["rpc_calls"], 0);
    assert_eq!(h.mock.status_calls.load(Ordering::SeqCst), 0);

    // 2. Non-IQ tx (SystemProgram) + invalid base64 + mismatched signature -> rejected with rpc_calls == 0
    let (sys_tx, sys_sig) =
        build_signed_legacy_tx(&signer, &[payer, [0u8; 32]], 1, &[(1, &[0], &[2, 0, 0, 0])]);
    let r_non_iq: Value = h
        .client
        .post(format!("{}/tpu/handoff", h.base_url))
        .header("authorization", &auth_header)
        .json(&json!({
            "transactions": [
                { "signature": sys_sig, "rawTx": BASE64_STD.encode(&sys_tx) },
                { "signature": valid_sig, "rawTx": "!!!not-base64!!!" },
                { "signature": make_sol_sig(99), "rawTx": BASE64_STD.encode(&valid_tx) }
            ]
        }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(r_non_iq["rejected"], 3);
    assert_eq!(r_non_iq["rpc_calls"], 0);
    assert_eq!(h.mock.status_calls.load(Ordering::SeqCst), 0);

    // 3. Valid signed IQ tx where mock RPC returns null -> unconfirmed == 1, staged == 0
    let r_null: Value = h
        .client
        .post(format!("{}/tpu/handoff", h.base_url))
        .header("authorization", &auth_header)
        .json(&json!({
            "transactions": [{ "signature": valid_sig, "rawTx": BASE64_STD.encode(&valid_tx) }]
        }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(r_null["unconfirmed"], 1);
    assert_eq!(r_null["staged"], 0);
    assert_eq!(r_null["accepted"], 0);
    assert_eq!(r_null["rejected"], 0);
    assert_eq!(r_null["rpc_calls"], 1);
    assert_eq!(r_null["unconfirmed_signatures"], json!([valid_sig]));
    assert_eq!(*h.mock.last_status_search_history.lock().await, Some(true));
    assert!(h.state.stage_store.get().is_none());

    // 4. Valid signed IQ tx where mock RPC returns {"err": ...} -> unconfirmed == 1, staged == 0
    h.mock.statuses.lock().await.insert(
        valid_sig.clone(),
        json!({ "err": { "InstructionError": [0, "Custom"] }, "confirmationStatus": "confirmed" }),
    );
    let r_err: Value = h
        .client
        .post(format!("{}/tpu/handoff", h.base_url))
        .header("authorization", &auth_header)
        .json(&json!({
            "transactions": [{ "signature": valid_sig, "rawTx": BASE64_STD.encode(&valid_tx) }]
        }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(r_err["unconfirmed"], 1);
    assert_eq!(r_err["staged"], 0);
    assert_eq!(r_err["rpc_calls"], 1);
    assert!(h.state.stage_store.get().is_none());

    // 5. Intra-batch deduplication: 5 copies of 1 confirmed PostChunk tx -> accepted == 1, staged == 1, metrics += 1!
    h.mock.statuses.lock().await.insert(
        valid_sig.clone(),
        json!({ "err": Value::Null, "confirmationStatus": "confirmed" }),
    );
    let status_calls_before = h.mock.status_calls.load(Ordering::SeqCst);
    let staged_metric_before = h.state.metrics.tpu.txs_staged_total.load(Ordering::Relaxed);
    let dup_batch: Vec<Value> = (0..5)
        .map(|_| json!({ "signature": valid_sig, "rawTx": BASE64_STD.encode(&valid_tx) }))
        .collect();
    let r_ok: Value = h
        .client
        .post(format!("{}/tpu/handoff", h.base_url))
        .header("authorization", &auth_header)
        .json(&json!({ "transactions": dup_batch }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(r_ok["accepted"], 1);
    assert_eq!(r_ok["staged"], 1);
    assert_eq!(r_ok["unconfirmed"], 0);
    assert_eq!(r_ok["rejected"], 0);
    assert_eq!(r_ok["rpc_calls"], 1);
    assert!(r_ok.get("unconfirmed_signatures").is_none());
    assert_eq!(
        h.mock.status_calls.load(Ordering::SeqCst),
        status_calls_before + 1
    );
    assert_eq!(h.mock.last_status_batch_len.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.state.metrics.tpu.txs_staged_total.load(Ordering::Relaxed),
        staged_metric_before + 1
    );

    // Chunk is actually staged in gateway's stage store AND readable via GET /media/{src_sig} with 0 chunk getTx calls!
    let store = h
        .state
        .stage_store
        .get()
        .ok_or("expected stage store to be opened")?;
    let staged_bytes = std::fs::read(store.dir().join(&session_pda).join("0.tx"))?;
    assert_eq!(staged_bytes, valid_tx);

    let src_sig = make_sol_sig(77);
    h.mock.txs.lock().await.insert(
        src_sig.clone(),
        build_code_in_finalized_tx_json(&payer_bs58, &session_pda, 1),
    );
    h.mock.sigs_for_addr.lock().await.insert(
        session_pda.clone(),
        vec![json!({
            "signature": valid_sig,
            "err": Value::Null,
            "confirmationStatus": "confirmed"
        })],
    );
    let media_resp = h
        .client
        .get(format!("{}/media/{src_sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(media_resp.status(), StatusCode::OK);
    let body = media_resp.bytes().await?;
    assert_eq!(body.as_ref(), payload_bytes);
    assert_eq!(h.mock.get_tx_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.state.chain.staged_ingest_snapshot().verified, 1);

    // 6. Mixed batch -> 1 batched RPC call handles everything cleanly
    let chunk1 = build_post_chunk_data(1, "second-chunk");
    let (tx1, sig1) = build_signed_legacy_tx(
        &signer,
        &[payer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &chunk1)],
    );
    let chunk2 = build_post_chunk_data(2, "unconfirmed-chunk");
    let (tx2, sig2) = build_signed_legacy_tx(
        &signer,
        &[payer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &chunk2)],
    );
    h.mock.statuses.lock().await.insert(
        sig1.clone(),
        json!({ "err": Value::Null, "confirmationStatus": "finalized" }),
    );
    let mixed_before = h.mock.status_calls.load(Ordering::SeqCst);
    let r_mixed: Value = h
        .client
        .post(format!("{}/tpu/handoff", h.base_url))
        .header("authorization", &auth_header)
        .json(&json!({
            "transactions": [
                { "signature": sys_sig, "rawTx": BASE64_STD.encode(&sys_tx) },
                { "signature": sig1, "rawTx": BASE64_STD.encode(&tx1) },
                { "signature": sig2, "rawTx": BASE64_STD.encode(&tx2) },
                { "signature": valid_sig, "rawTx": BASE64_STD.encode(&tampered) }
            ]
        }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(r_mixed["accepted"], 1);
    assert_eq!(r_mixed["staged"], 1);
    assert_eq!(r_mixed["unconfirmed"], 1);
    assert_eq!(r_mixed["rejected"], 2);
    assert_eq!(r_mixed["rpc_calls"], 1);
    assert_eq!(r_mixed["unconfirmed_signatures"], json!([sig2]));
    assert_eq!(h.mock.status_calls.load(Ordering::SeqCst), mixed_before + 1);
    assert!(store.dir().join(&session_pda).join("1.tx").is_file());
    assert!(!store.dir().join(&session_pda).join("2.tx").exists());
    Ok(())
}

#[tokio::test]
async fn test_tpu_handoff_fail_closed_auth_bounds_and_429_saturation() -> TestResult {
    let payload = json!({
        "transactions": [{ "signature": make_sol_sig(1), "rawTx": "AAAA" }]
    });

    // 1. Default gateway with IQ_HANDOFF_TOKEN unset MUST fail closed with 503 and 0 RPC calls!
    let h_disabled = spawn_plain_gateway(None, false).await?;
    let disabled_resp = h_disabled
        .client
        .post(format!("{}/tpu/handoff", h_disabled.base_url))
        .json(&payload)
        .send()
        .await?;
    assert_eq!(disabled_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(h_disabled.mock.status_calls.load(Ordering::SeqCst), 0);
    assert!(h_disabled.state.stage_store.get().is_none());

    // 2. Enabled with IQ_HANDOFF_TOKEN -> enforces constant-time bearer / header auth
    let h = spawn_plain_gateway(Some(TEST_HANDOFF_TOKEN.to_string()), true).await?;

    assert_eq!(
        h.client
            .post(format!("{}/tpu/handoff", h.base_url))
            .json(&payload)
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.client
            .post(format!("{}/tpu/handoff", h.base_url))
            .header("authorization", "Bearer wrong-token")
            .json(&payload)
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.client
            .post(format!("{}/tpu/handoff", h.base_url))
            .header("x-iq-handoff-token", "wrong-token")
            .json(&payload)
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );

    assert_eq!(
        h.client
            .post(format!("{}/tpu/handoff", h.base_url))
            .header("authorization", format!("Bearer {TEST_HANDOFF_TOKEN}"))
            .json(&payload)
            .send()
            .await?
            .status(),
        StatusCode::OK
    );

    assert_eq!(
        h.client
            .post(format!("{}/tpu/handoff", h.base_url))
            .header("x-iq-handoff-token", TEST_HANDOFF_TOKEN)
            .json(&payload)
            .send()
            .await?
            .status(),
        StatusCode::OK
    );

    // Empty batch -> 400
    assert_eq!(
        h.client
            .post(format!("{}/tpu/handoff", h.base_url))
            .header("authorization", format!("Bearer {TEST_HANDOFF_TOKEN}"))
            .json(&json!({ "transactions": [] }))
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    // > 256 batch -> 400
    let too_many: Vec<Value> = (0..257)
        .map(|i| json!({ "signature": format!("s{i}"), "rawTx": "AA==" }))
        .collect();
    assert_eq!(
        h.client
            .post(format!("{}/tpu/handoff", h.base_url))
            .header("authorization", format!("Bearer {TEST_HANDOFF_TOKEN}"))
            .json(&json!({ "transactions": too_many }))
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    // > 512 KiB body -> 413 Payload Too Large + Connection: close
    let big = vec![b' '; 512 * 1024 + 64];
    let big_req = Request::builder()
        .method("POST")
        .uri("/tpu/handoff")
        .header("authorization", format!("Bearer {TEST_HANDOFF_TOKEN}"))
        .header("content-type", "application/json")
        .header("content-length", big.len().to_string())
        .body(Body::from(big))?;
    let big_resp = build_router(Arc::clone(&h.state)).oneshot(big_req).await?;
    assert_eq!(big_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        big_resp
            .headers()
            .get("connection")
            .and_then(|v| v.to_str().ok()),
        Some("close")
    );

    // Saturated concurrency semaphore -> 429 Too Many Requests
    let mut held = Vec::new();
    while let Ok(permit) = Arc::clone(&h.state.handoff_sem).try_acquire_owned() {
        held.push(permit);
    }
    assert_eq!(
        h.client
            .post(format!("{}/tpu/handoff", h.base_url))
            .header("authorization", format!("Bearer {TEST_HANDOFF_TOKEN}"))
            .json(&payload)
            .send()
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(held);
    Ok(())
}

#[tokio::test]
async fn test_gateway_swqos_identity_cli_and_env() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let seed = [81u8; 32];
    let sk = SigningKey::from_bytes(&seed);
    let pk = sk.verifying_key().to_bytes();
    let expected_pubkey = bs58::encode(pk).into_string();
    let mut kp64 = [0u8; 64];
    kp64[..32].copy_from_slice(&seed);
    kp64[32..64].copy_from_slice(&pk);
    let kp_path = tmp.path().join("gateway-swqos.json");
    std::fs::write(&kp_path, serde_json::to_string(&kp64.to_vec())?)?;

    let kp_str = kp_path.to_string_lossy().into_owned();
    let env_map = BTreeMap::from([
        ("TPU_BLAST_ENABLED", "false"),
        ("TPU_IDENTITY_KEYPAIR_PATH", kp_str.as_str()),
        ("IQ_HANDOFF_TOKEN", "gw-handoff-tok"),
    ]);
    let cfg_env = GatewayConfig::from_env_with(|k| env_map.get(k).map(|v| (*v).to_string()));
    assert_eq!(cfg_env.tpu.mode, TpuMode::Disabled);
    assert_eq!(
        cfg_env.tpu.identity_keypair_path.as_deref(),
        Some(kp_path.as_path())
    );
    assert_eq!(cfg_env.handoff_token.as_deref(), Some("gw-handoff-tok"));

    let cache_dir = tempfile::tempdir()?;
    let mut cfg = GatewayConfig {
        cache_dir: cache_dir.path().to_path_buf(),
        ..GatewayConfig::default()
    };
    cfg.apply_cli_args([
        "--tpu-mode".to_string(),
        "local-mock".to_string(),
        "--tpu-identity-keypair".to_string(),
        kp_str,
    ])?;
    let state = AppState::new(cfg).await?;
    let resp = build_router(Arc::clone(&state))
        .oneshot(Request::builder().uri("/tpu/health").body(Body::empty())?)
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = http_body_util::BodyExt::collect(resp.into_body())
        .await?
        .to_bytes();
    let health: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(health["swqos_identity_configured"], true);
    assert_eq!(
        health["quic_identity_pubkey"].as_str(),
        Some(expected_pubkey.as_str())
    );
    if let Some(ref tpu) = state.tpu {
        tpu.shutdown();
    }
    Ok(())
}

#[tokio::test]
async fn test_e2e_standalone_iq_sender_remote_handoff_to_plain_iq_gateway() -> TestResult {
    let token = "e2e-option2-secret".to_string();
    let gw = spawn_plain_gateway(Some(token.clone()), true).await?;
    assert!(gw.state.tpu.is_none());

    let sender_cfg = SenderConfig {
        bind_addr: "127.0.0.1:0".to_string(),
        tpu: TpuConfig {
            mode: TpuMode::LocalMock { validators: 2 },
            endpoints: 2,
            fanout: 2,
            ..TpuConfig::default()
        },
        handoff_url: Some(format!("{}/tpu/handoff", gw.base_url)),
        handoff_token: Some(token),
        version: "2.0.0-e2e".to_string(),
    };
    let fast_timing = HandoffRetryTiming {
        initial_delay: Duration::from_millis(20),
        retry_backoff: Duration::from_millis(25),
        max_attempts: 4,
    };
    let sender_state = SenderState::new_with_handoff_timing(&sender_cfg, fast_timing).await?;
    let sender_app = build_sender_router(Arc::clone(&sender_state));
    let sender_listener = TcpListener::bind("127.0.0.1:0").await?;
    let sender_addr = sender_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(sender_listener, sender_app).await;
    });

    let signer = SigningKey::from_bytes(&[91u8; 32]);
    let writer = signer.verifying_key().to_bytes();
    let writer_bs58 = bs58::encode(writer).into_string();
    let session = [44u8; 32];
    let session_pda = bs58::encode(session).into_string();

    let raw_media = b"option2-standalone-iq-sender-to-plain-gateway-zero-chunk-rpc-media!";
    let data_url = format!(
        "data:application/octet-stream;name=e2e.bin;base64,{}",
        BASE64_STD.encode(raw_media)
    );
    let mid = data_url.len() / 2;
    let c0 = build_post_chunk_data(0, &data_url[..mid]);
    let c1 = build_post_chunk_data(1, &data_url[mid..]);
    let (tx0, sig0) = build_signed_legacy_tx(
        &signer,
        &[writer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &c0)],
    );
    let (tx1, sig1) = build_signed_legacy_tx(
        &signer,
        &[writer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &c1)],
    );

    let src_sig = make_sol_sig(123);
    // Start with ONLY sig0 confirmed; sig1 confirms later to verify real retry in E2E!
    gw.mock.statuses.lock().await.insert(
        sig0.clone(),
        json!({ "err": Value::Null, "confirmationStatus": "confirmed" }),
    );
    gw.mock.txs.lock().await.insert(
        src_sig.clone(),
        build_code_in_finalized_tx_json(&writer_bs58, &session_pda, 2),
    );
    gw.mock.sigs_for_addr.lock().await.insert(
        session_pda.clone(),
        vec![
            json!({ "signature": sig0, "err": Value::Null, "confirmationStatus": "confirmed" }),
            json!({ "signature": sig1, "err": Value::Null, "confirmationStatus": "finalized" }),
        ],
    );

    let send_resp = gw
        .client
        .post(format!("http://{sender_addr}/"))
        .json(&json!([
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "sendTransaction",
                "params": [BASE64_STD.encode(&tx0), { "encoding": "base64" }]
            },
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "sendTransaction",
                "params": [BASE64_STD.encode(&tx1), { "encoding": "base64" }]
            }
        ]))
        .send()
        .await?;
    assert_eq!(send_resp.status(), StatusCode::OK);
    let send_json: Value = send_resp.json().await?;
    let arr = send_json.as_array().ok_or("expected batch response")?;
    assert_eq!(arr[0]["result"].as_str(), Some(sig0.as_str()));
    assert_eq!(arr[1]["result"].as_str(), Some(sig1.as_str()));

    let stage_root = gw
        .state
        .stage_store
        .get()
        .ok_or("expected gateway stage store")?
        .dir()
        .to_path_buf();
    let p0 = stage_root.join(&session_pda).join("0.tx");
    let p1 = stage_root.join(&session_pda).join("1.tx");

    // Wait for first chunk to stage while second is still unconfirmed
    for _ in 0..40 {
        if p0.is_file() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(p0.is_file());
    assert!(!p1.exists());

    // Now confirm sig1 on Solana mock RPC; RemoteHandoffSink retry stages chunk 1 automatically!
    gw.mock.statuses.lock().await.insert(
        sig1.clone(),
        json!({ "err": Value::Null, "confirmationStatus": "finalized" }),
    );
    for _ in 0..60 {
        if p1.is_file() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(std::fs::read(&p0)?, tx0);
    assert_eq!(std::fs::read(&p1)?, tx1);

    let media_resp = gw
        .client
        .get(format!("{}/media/{src_sig}", gw.base_url))
        .send()
        .await?;
    assert_eq!(media_resp.status(), StatusCode::OK);
    assert_eq!(media_resp.bytes().await?.as_ref(), raw_media);
    assert_eq!(gw.mock.get_tx_calls.load(Ordering::SeqCst), 1);
    assert_eq!(gw.state.chain.staged_ingest_snapshot().verified, 1);

    let sender_health: Value = gw
        .client
        .get(format!("http://{sender_addr}/tpu/health"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(sender_health["handoff_enabled"], true);
    assert_eq!(sender_health["handoff_sent"], 2);
    assert_eq!(sender_health["handoff_errors"], 0);

    if let Some(ref tpu) = sender_state.tpu {
        tpu.shutdown();
    }
    Ok(())
}
