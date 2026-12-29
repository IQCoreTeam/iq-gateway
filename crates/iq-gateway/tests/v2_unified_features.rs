use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use ed25519_dalek::{Signer, SigningKey};
use iq_gateway::media::{
    MediaEncoding, MediaError, MediaPrewarmQueue, PrewarmEnqueue, decode_into_writer,
    encode_base128, encode_z85, stream_chunks_into_writer, stream_media_chunks_to_disk,
};
use iq_gateway::site::rfc9530_sha256_digest;
use iq_gateway::tx_filter::{
    COMPUTE_BUDGET_PROGRAM_ID_BYTES, COMPUTE_BUDGET_PROGRAM_ID_STR, IQLABS_PROGRAM_ID_BYTES,
    IQLABS_PROGRAM_ID_STR, POST_CHUNK_DISCRIMINATOR, V0_MESSAGE_PREFIX, V1_VERSION_BYTE,
};
use iq_gateway::{AppState, GatewayConfig, NetworkMode, TpuConfig, TpuMode, build_router};
use reqwest::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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

fn write_short_u16(out: &mut Vec<u8>, mut val: u16) {
    loop {
        let mut elem = (val & 0x7f) as u8;
        val >>= 7;
        if val == 0 {
            out.push(elem);
            break;
        }
        elem |= 0x80;
        out.push(elem);
    }
}

fn build_post_chunk_data(index: u32, chunk: &str) -> Vec<u8> {
    let mut data = Vec::with_capacity(8 + 4 + 4 + chunk.len() + 2);
    data.extend_from_slice(&POST_CHUNK_DISCRIMINATOR);
    data.extend_from_slice(&index.to_le_bytes());
    data.extend_from_slice(&u32::try_from(chunk.len()).unwrap_or(0).to_le_bytes());
    data.extend_from_slice(chunk.as_bytes());
    data.push(0); // method
    data.push(0); // decode_break
    data
}

fn build_signed_v1_tx(
    signer: &SigningKey,
    accounts: &[[u8; 32]],
    readonly_unsigned: u8,
    instructions: &[(u8, &[u8], &[u8])],
) -> (Vec<u8>, String) {
    let mut msg = Vec::with_capacity(512);
    msg.push(V1_VERSION_BYTE);
    msg.push(1); // num_required_signatures
    msg.push(0); // num_readonly_signed
    msg.push(readonly_unsigned);
    let config_mask: u32 = (1 << 2) | (1 << 3);
    msg.extend_from_slice(&config_mask.to_le_bytes());
    msg.extend_from_slice(&[7u8; 32]); // blockhash
    msg.push(u8::try_from(instructions.len()).unwrap_or(0));
    msg.push(u8::try_from(accounts.len()).unwrap_or(0));
    for acct in accounts {
        msg.extend_from_slice(acct);
    }
    msg.extend_from_slice(&200_000u32.to_le_bytes());
    msg.extend_from_slice(&(32u32 * 1024 * 1024).to_le_bytes());
    for &(prog_idx, ix_accts, ix_data) in instructions {
        msg.push(prog_idx);
        msg.push(u8::try_from(ix_accts.len()).unwrap_or(0));
        msg.extend_from_slice(&u16::try_from(ix_data.len()).unwrap_or(0).to_le_bytes());
    }
    for &(_, ix_accts, ix_data) in instructions {
        msg.extend_from_slice(ix_accts);
        msg.extend_from_slice(ix_data);
    }
    let sig = signer.sign(&msg).to_bytes();
    msg.extend_from_slice(&sig);
    (msg, bs58::encode(sig).into_string())
}

fn build_signed_legacy_tx(
    signer: &SigningKey,
    accounts: &[[u8; 32]],
    readonly_unsigned: u8,
    instructions: &[(u8, &[u8], &[u8])],
) -> (Vec<u8>, String) {
    let mut msg = Vec::with_capacity(512);
    msg.push(1);
    msg.push(0);
    msg.push(readonly_unsigned);
    write_short_u16(&mut msg, u16::try_from(accounts.len()).unwrap_or(0));
    for acct in accounts {
        msg.extend_from_slice(acct);
    }
    msg.extend_from_slice(&[9u8; 32]); // blockhash
    write_short_u16(&mut msg, u16::try_from(instructions.len()).unwrap_or(0));
    for &(prog_idx, ix_accts, ix_data) in instructions {
        msg.push(prog_idx);
        write_short_u16(&mut msg, u16::try_from(ix_accts.len()).unwrap_or(0));
        msg.extend_from_slice(ix_accts);
        write_short_u16(&mut msg, u16::try_from(ix_data.len()).unwrap_or(0));
        msg.extend_from_slice(ix_data);
    }
    let sig = signer.sign(&msg).to_bytes();
    let mut wire = Vec::with_capacity(1 + 64 + msg.len());
    write_short_u16(&mut wire, 1);
    wire.extend_from_slice(&sig);
    wire.extend_from_slice(&msg);
    (wire, bs58::encode(sig).into_string())
}

fn encode_binary_bundle(txs: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for tx in txs {
        out.extend_from_slice(&u16::try_from(tx.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(tx);
    }
    out
}

fn build_code_in_finalized_tx_json(
    writer_pubkey: &str,
    session_pda: &str,
    total_chunks: u32,
) -> Value {
    let meta = json!({
        "filetype": "video/mp4",
        "method": 0,
        "total_chunks": total_chunks,
    })
    .to_string();
    let mut ix_data = Vec::new();
    ix_data.extend_from_slice(&DISC_USER_INVENTORY_CODE_IN);
    ix_data.extend_from_slice(&u32::try_from(session_pda.len()).unwrap_or(0).to_le_bytes());
    ix_data.extend_from_slice(session_pda.as_bytes());
    ix_data.extend_from_slice(&u32::try_from(meta.len()).unwrap_or(0).to_le_bytes());
    ix_data.extend_from_slice(meta.as_bytes());
    ix_data.push(1); // Some(SessionFinalize)
    ix_data.extend_from_slice(&0u64.to_le_bytes()); // seq
    ix_data.extend_from_slice(&total_chunks.to_le_bytes());

    let inventory = make_sol_pubkey(201);
    let receiver = make_sol_pubkey(202);
    let sys_prog = "11111111111111111111111111111111";

    json!({
        "slot": 500_000_001u64,
        "blockTime": 1_765_100_000i64,
        "meta": { "err": Value::Null },
        "transaction": {
            "message": {
                "accountKeys": [
                    { "pubkey": writer_pubkey, "signer": true },
                    { "pubkey": inventory, "signer": false },
                    { "pubkey": sys_prog, "signer": false },
                    { "pubkey": receiver, "signer": false },
                    { "pubkey": session_pda, "signer": false },
                    { "pubkey": IQLABS_PROGRAM_ID_STR, "signer": false }
                ],
                "instructions": [
                    {
                        "programId": IQLABS_PROGRAM_ID_STR,
                        "accounts": [writer_pubkey, inventory, sys_prog, receiver, session_pda],
                        "data": bs58::encode(&ix_data).into_string()
                    }
                ]
            }
        }
    })
}

fn sol_ok_tx(data: &str, accounts: &[&str]) -> Value {
    let keys: Vec<Value> = accounts
        .iter()
        .enumerate()
        .map(|(i, k)| json!({ "pubkey": k, "signer": i == 0 }))
        .collect();
    json!({
        "slot": 400_000_200u64,
        "blockTime": 1_765_100_010i64,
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

#[derive(Default)]
struct UnifiedMockRpc {
    txs: Mutex<HashMap<String, Value>>,
    sigs_for_addr: Mutex<HashMap<String, Vec<Value>>>,
    sig_statuses: Mutex<HashMap<String, Value>>,
    get_tx_calls: AtomicUsize,
    gsfa_calls: AtomicUsize,
    status_calls: AtomicUsize,
}

async fn mock_rpc_handler(
    AxumState(mock): AxumState<Arc<UnifiedMockRpc>>,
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
        "getTransaction" => {
            mock.get_tx_calls.fetch_add(1, Ordering::SeqCst);
            let sig = params.first().and_then(Value::as_str).unwrap_or("");
            mock.txs
                .lock()
                .await
                .get(sig)
                .cloned()
                .unwrap_or(Value::Null)
        }
        "eth_getTransactionByHash" => {
            mock.get_tx_calls.fetch_add(1, Ordering::SeqCst);
            let hash = params.first().and_then(Value::as_str).unwrap_or("");
            mock.txs
                .lock()
                .await
                .get(hash)
                .cloned()
                .unwrap_or(Value::Null)
        }
        "eth_getTransactionReceipt" => {
            let hash = params.first().and_then(Value::as_str).unwrap_or("");
            if mock.txs.lock().await.contains_key(hash) {
                json!({ "status": "0x1", "blockNumber": "0x100" })
            } else {
                Value::Null
            }
        }
        "getAccountInfo" => {
            let addr = params.first().and_then(Value::as_str).unwrap_or("");
            if mock.sigs_for_addr.lock().await.contains_key(addr) {
                json!({
                    "value": {
                        "owner": iq_gateway::tx_filter::IQLABS_PROGRAM_ID_STR,
                        "lamports": 1,
                        "data": ["", "base64"]
                    }
                })
            } else {
                json!({ "value": Value::Null })
            }
        }
        "getSignaturesForAddress" => {
            mock.gsfa_calls.fetch_add(1, Ordering::SeqCst);
            let addr = params.first().and_then(Value::as_str).unwrap_or("");
            let list = mock
                .sigs_for_addr
                .lock()
                .await
                .get(addr)
                .cloned()
                .unwrap_or_default();
            Value::Array(list)
        }
        "getSignatureStatuses" => {
            mock.status_calls.fetch_add(1, Ordering::SeqCst);
            let sigs = params
                .first()
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let map = mock.sig_statuses.lock().await;
            let vals: Vec<Value> = sigs
                .iter()
                .map(|s| {
                    s.as_str()
                        .and_then(|k| map.get(k).cloned())
                        .unwrap_or(Value::Null)
                })
                .collect();
            json!({ "value": vals })
        }
        _ => Value::Null,
    };

    (
        StatusCode::OK,
        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
    )
}

struct UnifiedHarness {
    base_url: String,
    client: Client,
    mock: Arc<UnifiedMockRpc>,
    state: Arc<AppState>,
    _cache_dir: tempfile::TempDir,
    _stage_dir: tempfile::TempDir,
}

async fn spawn_unified(
    tpu_mode: TpuMode,
    enable_stage: bool,
    max_media_mib: u64,
    existing_cache_dir: Option<PathBuf>,
) -> Result<UnifiedHarness, Box<dyn std::error::Error + Send + Sync>> {
    let mock = Arc::new(UnifiedMockRpc::default());
    let mock_router = Router::new()
        .route("/sol", post(mock_rpc_handler))
        .route("/evm", post(mock_rpc_handler))
        .with_state(Arc::clone(&mock));
    let mock_listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_addr = mock_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let cache_tmp = tempfile::tempdir()?;
    let stage_tmp = tempfile::tempdir()?;
    let cache_path = existing_cache_dir.unwrap_or_else(|| cache_tmp.path().to_path_buf());

    let cfg = GatewayConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        cache_dir: cache_path,
        max_cache_bytes: 32 * 1024 * 1024,
        max_media_mib,
        staged_chunk_dir: enable_stage.then(|| stage_tmp.path().to_path_buf()),
        tpu: TpuConfig {
            mode: tpu_mode,
            endpoints: 2,
            fanout: 2,
            ..TpuConfig::default()
        },
        admin_token: Some("unified-admin-token".to_string()),
        solana_rpc_endpoints: vec![format!("http://{mock_addr}/sol")],
        evm_rpc_endpoints: BTreeMap::from([(
            NetworkMode::Sepolia,
            format!("http://{mock_addr}/evm"),
        )]),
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

    Ok(UnifiedHarness {
        base_url: format!("http://{gw_addr}"),
        client,
        mock,
        state,
        _cache_dir: cache_tmp,
        _stage_dir: stage_tmp,
    })
}

#[test]
fn test_program_id_constants_cli_safety_gate_and_prewarm_bounds() -> TestResult {
    assert_eq!(
        bs58::encode(IQLABS_PROGRAM_ID_BYTES).into_string(),
        IQLABS_PROGRAM_ID_STR
    );
    assert_eq!(
        bs58::encode(COMPUTE_BUDGET_PROGRAM_ID_BYTES).into_string(),
        COMPUTE_BUDGET_PROGRAM_ID_STR
    );

    // CLI --tpu-mode mainnet defaults to confirm_mainnet_send = false (dry-run safety gate).
    let mut cfg = GatewayConfig::default();
    cfg.apply_cli_args([
        "--tpu-mode".to_string(),
        "mainnet".to_string(),
        "--stage-dir".to_string(),
        "/tmp/iq-stage-test".to_string(),
        "--max-media-mib".to_string(),
        "256".to_string(),
    ])?;
    assert_eq!(cfg.max_media_mib, 256);
    assert_eq!(
        cfg.staged_chunk_dir,
        Some(PathBuf::from("/tmp/iq-stage-test"))
    );
    assert!(matches!(
        cfg.tpu.mode,
        TpuMode::Mainnet {
            confirm_mainnet_send: false,
            ..
        }
    ));

    // Only explicit --confirm-mainnet-send with --tpu-mode mainnet enables live mainnet QUIC sending.
    cfg.apply_cli_args(["--confirm-mainnet-send".to_string()])?;
    assert!(matches!(
        cfg.tpu.mode,
        TpuMode::Mainnet {
            confirm_mainnet_send: true,
            ..
        }
    ));

    // Contradictory CLI safety combinations MUST fail closed with Err!
    let mut dry_conflict = GatewayConfig::default();
    assert!(
        dry_conflict
            .apply_cli_args([
                "--tpu-mode".to_string(),
                "mainnet-dry-run".to_string(),
                "--confirm-mainnet-send".to_string(),
            ])
            .is_err()
    );
    let mut mock_conflict = GatewayConfig::default();
    assert!(
        mock_conflict
            .apply_cli_args([
                "--tpu-mode".to_string(),
                "local-mock".to_string(),
                "--confirm-mainnet-send".to_string(),
            ])
            .is_err()
    );
    let mut disabled_conflict = GatewayConfig::default();
    assert!(
        disabled_conflict
            .apply_cli_args(["--confirm-mainnet-send".to_string()])
            .is_err()
    );

    // Pre-warm queue strictly enforces 2 active + 8 pending = 10 max; 11th drops cleanly.
    let q = MediaPrewarmQueue::new();
    assert_eq!(q.try_enqueue("sig0"), PrewarmEnqueue::StartNow);
    assert_eq!(q.try_enqueue("sig1"), PrewarmEnqueue::StartNow);
    assert_eq!(q.try_enqueue("sig0"), PrewarmEnqueue::Skipped);
    for i in 2..10 {
        assert_eq!(q.try_enqueue(&format!("sig{i}")), PrewarmEnqueue::Queued);
    }
    assert_eq!(q.try_enqueue("sig_overflow"), PrewarmEnqueue::Dropped);
    assert_eq!(q.stats().active, 2);
    assert_eq!(q.stats().pending, 8);
    assert_eq!(q.stats().dropped, 1);
    assert_eq!(
        q.finish_and_next("sig0", true, false),
        Some("sig2".to_string())
    );
    Ok(())
}

#[tokio::test]
async fn test_inprocess_tpu_quic_blast_filter_403_dedup_disabled_and_dryrun() -> TestResult {
    // 1. Disabled mode returns 501 Not Implemented on /tpu/health and /tpu/blast.
    let h_off = spawn_unified(TpuMode::Disabled, false, 100, None).await?;
    assert_eq!(
        h_off
            .client
            .get(format!("{}/tpu/health", h_off.base_url))
            .send()
            .await?
            .status(),
        StatusCode::NOT_IMPLEMENTED
    );
    assert_eq!(
        h_off
            .client
            .post(format!("{}/tpu/blast", h_off.base_url))
            .send()
            .await?
            .status(),
        StatusCode::NOT_IMPLEMENTED
    );

    // 2. LocalMock in-process QUIC mode (ZERO sidecar hop!).
    let h = spawn_unified(TpuMode::LocalMock { validators: 2 }, true, 100, None).await?;
    let health_resp = h
        .client
        .get(format!("{}/tpu/health", h.base_url))
        .send()
        .await?;
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health_json: Value = health_resp.json().await?;
    assert_eq!(
        health_json.get("mode").and_then(Value::as_str),
        Some("local-mock")
    );
    assert_eq!(
        health_json.get("inProcess").and_then(Value::as_bool),
        Some(true)
    );
    assert!(
        health_json
            .get("leaders_warmed")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 2
    );

    let signer = SigningKey::from_bytes(&[42u8; 32]);
    let payer = signer.verifying_key().to_bytes();
    let session = [99u8; 32];

    // Valid txv1 post_chunk + ComputeBudget helper
    let chunk0_data = build_post_chunk_data(0, "hello-v1-chunk");
    let (v1_tx, _) = build_signed_v1_tx(
        &signer,
        &[
            payer,
            session,
            IQLABS_PROGRAM_ID_BYTES,
            COMPUTE_BUDGET_PROGRAM_ID_BYTES,
        ],
        2,
        &[
            (3, &[], &[2, 0x40, 0x0d, 0x03, 0x00]),
            (2, &[0, 1], &chunk0_data),
        ],
    );
    // Valid legacy post_chunk
    let chunk1_data = build_post_chunk_data(1, "hello-legacy-chunk");
    let (legacy_tx, _) = build_signed_legacy_tx(
        &signer,
        &[payer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &chunk1_data)],
    );

    let bundle = encode_binary_bundle(&[&v1_tx, &legacy_tx]);
    let ok_resp = h
        .client
        .post(format!("{}/tpu/blast", h.base_url))
        .header("content-type", "application/octet-stream")
        .body(bundle.clone())
        .send()
        .await?;
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_json: Value = ok_resp.json().await?;
    assert_eq!(ok_json.get("txs_blasted").and_then(Value::as_u64), Some(2));
    assert_eq!(ok_json.get("txs_staged").and_then(Value::as_u64), Some(2));
    assert!(
        ok_json
            .get("mock_leaders_received")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 4
    );

    // Immediate duplicate resend -> suppressed by RecentSigDedup (txs_deduped == 2, txs_blasted == 0).
    let dup_resp = h
        .client
        .post(format!("{}/tpu/blast", h.base_url))
        .header("content-type", "application/octet-stream")
        .body(bundle)
        .send()
        .await?;
    assert_eq!(dup_resp.status(), StatusCode::OK);
    let dup_json: Value = dup_resp.json().await?;
    assert_eq!(dup_json.get("txs_deduped").and_then(Value::as_u64), Some(2));
    assert_eq!(dup_json.get("txs_blasted").and_then(Value::as_u64), Some(0));

    // Reject SystemProgram transfer with 403 Forbidden
    let (sys_tx, _) =
        build_signed_legacy_tx(&signer, &[payer, [0u8; 32]], 1, &[(1, &[0], &[2, 0, 0, 0])]);
    let sys_resp = h
        .client
        .post(format!("{}/tpu/blast", h.base_url))
        .json(&json!({ "txs": [BASE64_STD.encode(&sys_tx)] }))
        .send()
        .await?;
    assert_eq!(sys_resp.status(), StatusCode::FORBIDDEN);
    let sys_json: Value = sys_resp.json().await?;
    assert_eq!(
        sys_json.get("reason").and_then(Value::as_str),
        Some("NonAllowlistedProgram")
    );

    // Reject v0 ALT tx (0x80 message prefix) with 403 Forbidden
    let mut v0_wire = vec![1u8];
    v0_wire.extend_from_slice(&[0u8; 64]);
    v0_wire.push(V0_MESSAGE_PREFIX);
    v0_wire.extend_from_slice(&[1, 0, 0, 1]);
    let v0_resp = h
        .client
        .post(format!("{}/tpu/blast", h.base_url))
        .json(&json!({ "txs": [BASE64_STD.encode(&v0_wire)] }))
        .send()
        .await?;
    assert_eq!(v0_resp.status(), StatusCode::FORBIDDEN);
    let v0_json: Value = v0_resp.json().await?;
    assert_eq!(
        v0_json.get("reason").and_then(Value::as_str),
        Some("V0AltUnsupported")
    );

    // Reject ComputeBudget-only tx (no IQLabs instruction) with 403 Forbidden
    let (cb_only_tx, _) = build_signed_legacy_tx(
        &signer,
        &[payer, COMPUTE_BUDGET_PROGRAM_ID_BYTES],
        1,
        &[(1, &[], &[2, 0x40, 0x0d, 0x03, 0x00])],
    );
    let cb_resp = h
        .client
        .post(format!("{}/tpu/blast", h.base_url))
        .json(&json!({ "txs": [BASE64_STD.encode(&cb_only_tx)] }))
        .send()
        .await?;
    assert_eq!(cb_resp.status(), StatusCode::FORBIDDEN);
    let cb_json: Value = cb_resp.json().await?;
    assert_eq!(
        cb_json.get("reason").and_then(Value::as_str),
        Some("NoIqlabsInstruction")
    );

    // Reject unsupported Content-Type with 415 Unsupported Media Type
    let ct_resp = h
        .client
        .post(format!("{}/tpu/blast", h.base_url))
        .header("content-type", "text/plain")
        .body("not-a-tx")
        .send()
        .await?;
    assert_eq!(ct_resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Accept valid JSON batch {"txs": ["<base64>"]} -> 200 OK
    let chunk2_data = build_post_chunk_data(2, "json-batch-ok");
    let (json_tx, _) = build_signed_legacy_tx(
        &signer,
        &[payer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &chunk2_data)],
    );
    let json_ok = h
        .client
        .post(format!("{}/tpu/blast", h.base_url))
        .json(&json!({ "txs": [BASE64_STD.encode(&json_tx)] }))
        .send()
        .await?;
    assert_eq!(json_ok.status(), StatusCode::OK);
    let json_ok_body: Value = json_ok.json().await?;
    assert_eq!(
        json_ok_body.get("txs_blasted").and_then(Value::as_u64),
        Some(1)
    );

    // Reject tampered Ed25519 signature with 403 Forbidden
    let mut bad_sig_tx = v1_tx.clone();
    if let Some(last) = bad_sig_tx.last_mut() {
        *last ^= 0x01;
    }
    let bad_sig_resp = h
        .client
        .post(format!("{}/tpu/blast", h.base_url))
        .json(&json!({ "txs": [BASE64_STD.encode(&bad_sig_tx)] }))
        .send()
        .await?;
    assert_eq!(bad_sig_resp.status(), StatusCode::FORBIDDEN);
    let bad_sig_json: Value = bad_sig_resp.json().await?;
    assert_eq!(
        bad_sig_json.get("reason").and_then(Value::as_str),
        Some("InvalidSignature")
    );

    // Reject > 4 MiB body with 413 Payload Too Large (verified directly against Router without TCP loopback RST race).
    let big = vec![0u8; 4 * 1024 * 1024 + 64];
    let big_req = Request::builder()
        .method("POST")
        .uri("/tpu/blast")
        .header("content-type", "application/octet-stream")
        .header("content-length", big.len().to_string())
        .body(Body::from(big))?;
    let big_resp = build_router(Arc::clone(&h.state)).oneshot(big_req).await?;
    assert_eq!(big_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Confirm zero invalid txs reached mock leaders
    let health_after: Value = h
        .client
        .get(format!("{}/tpu/health", h.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        health_after
            .get("total_mock_invalid")
            .and_then(Value::as_u64),
        Some(0)
    );

    if let Some(ref tpu) = h.state.tpu {
        tpu.shutdown();
    }

    // 3. Mainnet dry-run safety gate: validates 403 on bad tx, blasts 0 datagrams on valid tx!
    let h_dry = spawn_unified(
        TpuMode::Mainnet {
            rpc_url: "http://127.0.0.1:1".to_string(),
            confirm_mainnet_send: false,
            lookahead_slots: 16,
            prefer_forwards: false,
        },
        true,
        100,
        None,
    )
    .await?;
    let dry_ok = h_dry
        .client
        .post(format!("{}/tpu/blast", h_dry.base_url))
        .json(&json!({ "txs": [BASE64_STD.encode(&v1_tx)] }))
        .send()
        .await?;
    assert_eq!(dry_ok.status(), StatusCode::OK);
    let dry_json: Value = dry_ok.json().await?;
    assert_eq!(
        dry_json.get("mode").and_then(Value::as_str),
        Some("mainnet-dry-run")
    );
    assert_eq!(dry_json.get("txs_blasted").and_then(Value::as_u64), Some(0));
    assert_eq!(dry_json.get("txs_staged").and_then(Value::as_u64), Some(0));
    if let Some(ref tpu) = h_dry.state.tpu {
        tpu.shutdown();
    }
    Ok(())
}

#[tokio::test]
async fn test_end_to_end_tpu_stage_notify_prewarm_zero_chunk_reads_media_206_dedup_and_poster()
-> TestResult {
    let h = spawn_unified(TpuMode::LocalMock { validators: 2 }, true, 100, None).await?;
    let signer = SigningKey::from_bytes(&[77u8; 32]);
    let writer_bytes = signer.verifying_key().to_bytes();
    let writer_bs58 = bs58::encode(writer_bytes).into_string();
    let session_bytes = [88u8; 32];
    let session_pda = bs58::encode(session_bytes).into_string();

    // Build a realistic binary MP4 payload (> 2 KiB) split across 4 signed chunks (2 v1 + 2 legacy).
    let mut mp4_bytes = Vec::with_capacity(2400);
    mp4_bytes.extend_from_slice(&[
        0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2',
    ]);
    for i in 0..2388u32 {
        mp4_bytes.push((i % 251) as u8);
    }
    let expected_sha256 = hex::encode(Sha256::digest(&mp4_bytes));
    let expected_repr_digest = rfc9530_sha256_digest(&mp4_bytes);
    let data_url = format!(
        "data:video/mp4;name=clip.mp4;base64,{}",
        BASE64_STD.encode(&mp4_bytes)
    );

    let part_size = data_url.len().div_ceil(4);
    let mut chunk_txs = Vec::new();
    let mut chunk_sigs = Vec::new();
    for i in 0..4usize {
        let start = i * part_size;
        let end = ((i + 1) * part_size).min(data_url.len());
        let piece = &data_url[start..end];
        let ix_data = build_post_chunk_data(u32::try_from(i).unwrap_or(0), piece);
        let (raw, sig) = if i < 2 {
            build_signed_v1_tx(
                &signer,
                &[writer_bytes, session_bytes, IQLABS_PROGRAM_ID_BYTES],
                1,
                &[(2, &[0, 1], &ix_data)],
            )
        } else {
            build_signed_legacy_tx(
                &signer,
                &[writer_bytes, session_bytes, IQLABS_PROGRAM_ID_BYTES],
                1,
                &[(2, &[0, 1], &ix_data)],
            )
        };
        chunk_txs.push(raw);
        chunk_sigs.push(sig);
    }

    // 1. Blast all 4 chunk txs through in-process /tpu/blast -> QUIC + atomic staging!
    let refs: Vec<&[u8]> = chunk_txs.iter().map(Vec::as_slice).collect();
    let blast_resp = h
        .client
        .post(format!("{}/tpu/blast", h.base_url))
        .header("content-type", "application/octet-stream")
        .body(encode_binary_bundle(&refs))
        .send()
        .await?;
    assert_eq!(blast_resp.status(), StatusCode::OK);
    let blast_json: Value = blast_resp.json().await?;
    assert_eq!(
        blast_json.get("txs_staged").and_then(Value::as_u64),
        Some(4)
    );

    // 2. Register finalized code_in header tx + confirm 3 chunk sigs in gSFA and 1 via getSignatureStatuses fallback!
    let src_sig = make_sol_sig(111);
    h.mock.txs.lock().await.insert(
        src_sig.clone(),
        build_code_in_finalized_tx_json(&writer_bs58, &session_pda, 4),
    );
    h.mock.sigs_for_addr.lock().await.insert(
        session_pda.clone(),
        chunk_sigs[..3]
            .iter()
            .map(|s| json!({ "signature": s, "err": Value::Null, "confirmationStatus": "finalized" }))
            .collect(),
    );
    h.mock.sig_statuses.lock().await.insert(
        chunk_sigs[3].clone(),
        json!({ "err": Value::Null, "confirmationStatus": "confirmed" }),
    );

    // 3. Register SolTube video row with PNG poster on a table PDA and trigger POST /table/:pda/notify!
    let table_pda = make_sol_pubkey(112);
    let row_sig = make_sol_sig(113);
    let png_bytes: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R',
    ];
    let soltube_row = json!({
        "src": src_sig,
        "title": "Unified Native Rust Demo",
        "poster": format!("data:image/png;base64,{}", BASE64_STD.encode(png_bytes)),
        "dur": 12,
        "res": 720,
        "size": mp4_bytes.len()
    })
    .to_string();
    h.mock.txs.lock().await.insert(
        row_sig.clone(),
        sol_ok_tx(&soltube_row, &[&writer_bs58, &table_pda]),
    );

    let notify_resp = h
        .client
        .post(format!("{}/table/{table_pda}/notify", h.base_url))
        .json(&json!({ "txSignature": row_sig }))
        .send()
        .await?;
    assert_eq!(notify_resp.status(), StatusCode::OK);

    // Wait for non-blocking background pre-warm to finish promoting staged chunks to disk!
    for _ in 0..100 {
        if h.state.cache.has_media_on_disk("solana", &src_sig) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(h.state.cache.has_media_on_disk("solana", &src_sig));

    // Verify 0 getTransaction chunk reads (only 1 for row_sig notify + 1 for src_sig header = 2 total)!
    assert_eq!(h.mock.get_tx_calls.load(Ordering::SeqCst), 2);
    assert_eq!(h.mock.gsfa_calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.mock.status_calls.load(Ordering::SeqCst), 1);
    let staged_snap = h.state.chain.staged_ingest_snapshot();
    assert_eq!(staged_snap.verified, 1);
    assert_eq!(staged_snap.total_chunks_verified, 4);
    assert_eq!(staged_snap.get_transaction_chunk_reads, 0);

    // 4. GET /media/:src_sig (200 OK) serves straight from disk with exact RFC 9530 headers!
    let r200 = h
        .client
        .get(format!("{}/media/{src_sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(r200.status(), StatusCode::OK);
    assert_eq!(
        r200.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("video/mp4")
    );
    assert_eq!(
        r200.headers()
            .get("repr-digest")
            .and_then(|v| v.to_str().ok()),
        Some(expected_repr_digest.as_str())
    );
    assert_eq!(
        r200.headers()
            .get("content-digest")
            .and_then(|v| v.to_str().ok()),
        Some(expected_repr_digest.as_str())
    );
    assert_eq!(
        r200.headers()
            .get("x-iq-digest")
            .and_then(|v| v.to_str().ok()),
        Some(format!("sha256={expected_sha256}").as_str())
    );
    assert_eq!(
        r200.headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(
        r200.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(r200.bytes().await?.as_ref(), mp4_bytes.as_slice());
    assert_eq!(h.mock.get_tx_calls.load(Ordering::SeqCst), 2);

    // 5. GET /media/:src_sig Range 206 -> Repr-Digest YES, Content-Digest NO, X-IQ-Digest NO!
    let r206 = h
        .client
        .get(format!("{}/media/{src_sig}", h.base_url))
        .header("range", "bytes=0-63")
        .send()
        .await?;
    assert_eq!(r206.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r206.headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes 0-63/{}", mp4_bytes.len()).as_str())
    );
    assert_eq!(
        r206.headers()
            .get("repr-digest")
            .and_then(|v| v.to_str().ok()),
        Some(expected_repr_digest.as_str())
    );
    assert!(r206.headers().get("content-digest").is_none());
    assert!(r206.headers().get("x-iq-digest").is_none());
    assert_eq!(r206.bytes().await?.as_ref(), &mp4_bytes[..64]);

    // 6. GET /media/:src_sig invalid Range 416 -> Repr-Digest YES, Content-Digest NO, X-IQ-Digest NO!
    let r416 = h
        .client
        .get(format!("{}/media/{src_sig}", h.base_url))
        .header("range", "bytes=99999-100000")
        .send()
        .await?;
    assert_eq!(r416.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        r416.headers()
            .get("repr-digest")
            .and_then(|v| v.to_str().ok()),
        Some(expected_repr_digest.as_str())
    );
    assert!(r416.headers().get("content-digest").is_none());
    assert!(r416.headers().get("x-iq-digest").is_none());
    assert_eq!(
        r416.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    // 7. GET /dedup/:sha256 -> 400 invalid, 404 unknown, 200 canonical hit!
    let d400 = h
        .client
        .get(format!("{}/dedup/not-a-sha256", h.base_url))
        .send()
        .await?;
    assert_eq!(d400.status(), StatusCode::BAD_REQUEST);

    let d404 = h
        .client
        .get(format!("{}/dedup/{}", h.base_url, "f".repeat(64)))
        .send()
        .await?;
    assert_eq!(d404.status(), StatusCode::NOT_FOUND);

    let d200 = h
        .client
        .get(format!("{}/dedup/{expected_sha256}", h.base_url))
        .send()
        .await?;
    assert_eq!(d200.status(), StatusCode::OK);
    let d200_json: Value = d200.json().await?;
    assert_eq!(d200_json.get("found").and_then(Value::as_bool), Some(true));
    assert_eq!(
        d200_json.get("txSig").and_then(Value::as_str),
        Some(src_sig.as_str())
    );
    assert_eq!(
        d200_json.get("mime").and_then(Value::as_str),
        Some("video/mp4")
    );
    assert_eq!(
        d200_json.get("byteLength").and_then(Value::as_u64),
        Some(u64::try_from(mp4_bytes.len()).unwrap_or(0))
    );

    // 8. Zo's SolTube poster serving on GET /img/:row_sig -> decodes PNG poster frame!
    let poster_resp = h
        .client
        .get(format!("{}/img/{row_sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(poster_resp.status(), StatusCode::OK);
    assert_eq!(
        poster_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(poster_resp.bytes().await?.as_ref(), png_bytes);

    // Mislabeled SolTube poster (claims image/png, actually plain text) must NOT be unwrapped as PNG!
    let bad_poster_sig = make_sol_sig(114);
    let bad_soltube_row = json!({
        "src": src_sig,
        "title": "Forged Poster",
        "poster": format!("data:image/png;base64,{}", BASE64_STD.encode(b"definitely-not-a-png")),
        "dur": 5
    })
    .to_string();
    h.mock.txs.lock().await.insert(
        bad_poster_sig.clone(),
        sol_ok_tx(&bad_soltube_row, &[&writer_bs58, &table_pda]),
    );
    let bad_poster_resp = h
        .client
        .get(format!("{}/img/{bad_poster_sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(bad_poster_resp.status(), StatusCode::OK);
    assert_ne!(
        bad_poster_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );

    // Invalid network parameter on /dedup/:sha256 -> 400 Bad Request
    let d_bad_net = h
        .client
        .get(format!(
            "{}/dedup/{expected_sha256}?network=__proto__",
            h.base_url
        ))
        .send()
        .await?;
    assert_eq!(d_bad_net.status(), StatusCode::BAD_REQUEST);

    // 9. Blocking media via /admin/block-data purges .bin + .meta.json + content_dedup and returns HTTP 451!
    let block_media = h
        .client
        .post(format!("{}/admin/block-data", h.base_url))
        .header("authorization", "Bearer unified-admin-token")
        .json(&json!({ "id": src_sig, "reason": "media takedown" }))
        .send()
        .await?;
    assert_eq!(block_media.status(), StatusCode::CREATED);
    let r451 = h
        .client
        .get(format!("{}/media/{src_sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(r451.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    let dedup_after_451 = h
        .client
        .get(format!("{}/dedup/{expected_sha256}", h.base_url))
        .send()
        .await?;
    assert_eq!(dedup_after_451.status(), StatusCode::NOT_FOUND);

    if let Some(ref tpu) = h.state.tpu {
        tpu.shutdown();
    }
    Ok(())
}

#[tokio::test]
async fn test_staged_ingest_rejects_tampered_and_unlanded_chunks_without_poisoning() -> TestResult {
    let h = spawn_unified(TpuMode::Disabled, true, 100, None).await?;
    let signer = SigningKey::from_bytes(&[55u8; 32]);
    let writer_bytes = signer.verifying_key().to_bytes();
    let writer_bs58 = bs58::encode(writer_bytes).into_string();
    let session_bytes = [66u8; 32];
    let session_pda = bs58::encode(session_bytes).into_string();

    let payload = format!(
        "data:video/mp4;base64,{}",
        BASE64_STD.encode(b"valid-video-bytes")
    );
    let ix_data = build_post_chunk_data(0, &payload);
    let (mut raw_tx, tx_sig) = build_signed_v1_tx(
        &signer,
        &[writer_bytes, session_bytes, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &ix_data)],
    );

    // 1. Tamper 1 byte in staged chunk on disk -> MUST reject (rejected_tampered >= 1) and NOT cache!
    let stage_root = h
        .state
        .config
        .staged_chunk_dir
        .as_ref()
        .ok_or("missing stage dir")?;
    let sess_dir = stage_root.join(&session_pda);
    std::fs::create_dir_all(&sess_dir)?;
    if let Some(last) = raw_tx.last_mut() {
        *last ^= 0xff;
    }
    std::fs::write(sess_dir.join("0.tx"), &raw_tx)?;

    let src_tampered = make_sol_sig(140);
    h.mock.txs.lock().await.insert(
        src_tampered.clone(),
        build_code_in_finalized_tx_json(&writer_bs58, &session_pda, 1),
    );
    h.mock.sigs_for_addr.lock().await.insert(
        session_pda.clone(),
        vec![json!({ "signature": tx_sig, "err": Value::Null, "confirmationStatus": "finalized" })],
    );

    let r_tamp = h
        .client
        .get(format!("{}/media/{src_tampered}", h.base_url))
        .send()
        .await?;
    assert_ne!(r_tamp.status(), StatusCode::OK);
    assert!(!h.state.cache.has_media_on_disk("solana", &src_tampered));
    assert!(h.state.chain.staged_ingest_snapshot().rejected_tampered >= 1);

    // 2. Valid signature on disk, but unlanded on Solana -> MUST reject (rejected_unlanded >= 1)!
    let (good_tx, good_sig) = build_signed_v1_tx(
        &signer,
        &[writer_bytes, session_bytes, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &ix_data)],
    );
    std::fs::write(sess_dir.join("0.tx"), &good_tx)?;
    h.mock
        .sigs_for_addr
        .lock()
        .await
        .insert(session_pda.clone(), Vec::new());

    let src_unlanded = make_sol_sig(141);
    h.mock.txs.lock().await.insert(
        src_unlanded.clone(),
        build_code_in_finalized_tx_json(&writer_bs58, &session_pda, 1),
    );
    let r_unlanded = h
        .client
        .get(format!("{}/media/{src_unlanded}", h.base_url))
        .send()
        .await?;
    assert_ne!(r_unlanded.status(), StatusCode::OK);
    assert!(!h.state.cache.has_media_on_disk("solana", &src_unlanded));
    assert!(h.state.chain.staged_ingest_snapshot().rejected_unlanded >= 1);
    assert_ne!(good_sig, "");

    // 3. Wrong writer (signed by attacker keypair instead of pointer.writer_pubkey) -> rejected_mismatch!
    let attacker = SigningKey::from_bytes(&[91u8; 32]);
    let attacker_bytes = attacker.verifying_key().to_bytes();
    let (wrong_writer_tx, wrong_writer_sig) = build_signed_v1_tx(
        &attacker,
        &[attacker_bytes, session_bytes, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &ix_data)],
    );
    std::fs::write(sess_dir.join("0.tx"), &wrong_writer_tx)?;
    h.mock.sigs_for_addr.lock().await.insert(
        session_pda.clone(),
        vec![json!({ "signature": wrong_writer_sig, "err": Value::Null, "confirmationStatus": "finalized" })],
    );
    let src_wrong_writer = make_sol_sig(142);
    h.mock.txs.lock().await.insert(
        src_wrong_writer.clone(),
        build_code_in_finalized_tx_json(&writer_bs58, &session_pda, 1),
    );
    let r_wrong_writer = h
        .client
        .get(format!("{}/media/{src_wrong_writer}", h.base_url))
        .send()
        .await?;
    assert_ne!(r_wrong_writer.status(), StatusCode::OK);
    assert!(!h.state.cache.has_media_on_disk("solana", &src_wrong_writer));
    assert!(h.state.chain.staged_ingest_snapshot().rejected_mismatch >= 1);

    // 4. Symlinked session_dir pointing outside stage_dir -> MUST be rejected cleanly!
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir()?;
        std::fs::write(outside.path().join("0.tx"), &good_tx)?;
        let sym_session_bytes = [71u8; 32];
        let sym_session_pda = bs58::encode(sym_session_bytes).into_string();
        std::os::unix::fs::symlink(outside.path(), stage_root.join(&sym_session_pda))?;
        let src_symlink = make_sol_sig(143);
        h.mock.txs.lock().await.insert(
            src_symlink.clone(),
            build_code_in_finalized_tx_json(&writer_bs58, &sym_session_pda, 1),
        );
        let prev_mismatch = h.state.chain.staged_ingest_snapshot().rejected_mismatch;
        let r_sym = h
            .client
            .get(format!("{}/media/{src_symlink}", h.base_url))
            .send()
            .await?;
        assert_ne!(r_sym.status(), StatusCode::OK);
        assert!(h.state.chain.staged_ingest_snapshot().rejected_mismatch > prev_mismatch);
    }
    Ok(())
}

#[tokio::test]
async fn test_compact_codecs_hls_media_limits_and_disk_head_page_refresh() -> TestResult {
    // Use 1 MiB max media limit to test configurable IQ_MAX_MEDIA_MIB enforcement.
    let shared_cache = tempfile::tempdir()?;
    let h = spawn_unified(
        TpuMode::Disabled,
        false,
        1,
        Some(shared_cache.path().to_path_buf()),
    )
    .await?;
    let signer = make_sol_pubkey(160);

    // 1. base128 video/mp4
    let raw_b128 = b"base128-binary-payload-\x00\xff\x7f\x80-ok";
    let sig_b128 = make_sol_sig(161);
    let url_b128 = format!("data:video/mp4;base128,{}", encode_base128(raw_b128));
    h.mock
        .txs
        .lock()
        .await
        .insert(sig_b128.clone(), sol_ok_tx(&url_b128, &[&signer]));
    let r_b128 = h
        .client
        .get(format!("{}/media/{sig_b128}", h.base_url))
        .send()
        .await?;
    assert_eq!(r_b128.status(), StatusCode::OK);
    assert_eq!(r_b128.bytes().await?.as_ref(), raw_b128);

    // 2. z85 audio/mpeg
    let raw_z85 = b"z85-audio-payload-\x01\x02\xfe\xff-end";
    let sig_z85 = make_sol_sig(162);
    let url_z85 = format!("data:audio/mpeg;z85,{}", encode_z85(raw_z85));
    h.mock
        .txs
        .lock()
        .await
        .insert(sig_z85.clone(), sol_ok_tx(&url_z85, &[&signer]));
    let r_z85 = h
        .client
        .get(format!("{}/media/{sig_z85}", h.base_url))
        .send()
        .await?;
    assert_eq!(r_z85.status(), StatusCode::OK);
    assert_eq!(
        r_z85
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("audio/mpeg")
    );
    assert_eq!(r_z85.bytes().await?.as_ref(), raw_z85);

    // 3. Passive HLS (.m3u8 + .ts) with strict sandbox CSP + nosniff + Range 206
    let m3u8_body = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
    let sig_m3u8 = make_sol_sig(163);
    h.mock.txs.lock().await.insert(
        sig_m3u8.clone(),
        sol_ok_tx(
            &format!(
                "data:application/vnd.apple.mpegurl;base64,{}",
                BASE64_STD.encode(m3u8_body)
            ),
            &[&signer],
        ),
    );
    let r_m3u8 = h
        .client
        .get(format!("{}/media/{sig_m3u8}", h.base_url))
        .send()
        .await?;
    assert_eq!(r_m3u8.status(), StatusCode::OK);
    assert_eq!(
        r_m3u8
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/vnd.apple.mpegurl")
    );
    assert_eq!(
        r_m3u8
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(r_m3u8.bytes().await?.as_ref(), m3u8_body);

    let ts_bytes = vec![0x47u8; 376];
    let sig_ts = make_sol_sig(164);
    h.mock.txs.lock().await.insert(
        sig_ts.clone(),
        sol_ok_tx(
            &format!("data:video/mp2t;base64,{}", BASE64_STD.encode(&ts_bytes)),
            &[&signer],
        ),
    );
    let r_ts = h
        .client
        .get(format!("{}/media/{sig_ts}", h.base_url))
        .header("range", "bytes=0-187")
        .send()
        .await?;
    assert_eq!(r_ts.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r_ts.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("video/mp2t")
    );
    assert!(r_ts.headers().get("repr-digest").is_some());
    assert!(r_ts.headers().get("content-digest").is_none());
    assert_eq!(r_ts.bytes().await?.len(), 188);

    // 4. Active content (SVG / HTML) rejected on /media/:id with 415; oversize rejected with 413!
    let sig_svg = make_sol_sig(165);
    h.mock.txs.lock().await.insert(
        sig_svg.clone(),
        sol_ok_tx(
            &format!("data:image/svg+xml;base64,{}", BASE64_STD.encode(b"<svg/>")),
            &[&signer],
        ),
    );
    assert_eq!(
        h.client
            .get(format!("{}/media/{sig_svg}", h.base_url))
            .send()
            .await?
            .status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    let sig_big = make_sol_sig(166);
    let over_1mib = vec![0xABu8; 1024 * 1024 + 64];
    h.mock.txs.lock().await.insert(
        sig_big.clone(),
        sol_ok_tx(
            &format!("data:video/mp4;base64,{}", BASE64_STD.encode(&over_1mib)),
            &[&signer],
        ),
    );
    assert_eq!(
        h.client
            .get(format!("{}/media/{sig_big}", h.base_url))
            .send()
            .await?
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );

    // Non-canonical base64 trailing bits ("AB==" has non-zero low 4 bits) -> 422 Unprocessable Entity!
    let sig_noncanon = make_sol_sig(167);
    h.mock.txs.lock().await.insert(
        sig_noncanon.clone(),
        sol_ok_tx("data:video/mp4;base64,AB==", &[&signer]),
    );
    assert_eq!(
        h.client
            .get(format!("{}/media/{sig_noncanon}", h.base_url))
            .send()
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // 5. Zo's Disk Head-Page Refresh: populate head page on disk in instance 1, then boot instance 2
    //    on the same cache_dir (cold memory -> disk promote) and confirm unseen chain row is caught up!
    let table_pda = make_sol_pubkey(170);
    let row1_sig = make_sol_sig(171);
    let row2_sig = make_sol_sig(172);
    h.mock.txs.lock().await.insert(
        row1_sig.clone(),
        sol_ok_tx("{\"title\":\"row-one\"}", &[&signer, &table_pda]),
    );
    h.mock.sigs_for_addr.lock().await.insert(
        table_pda.clone(),
        vec![
            json!({ "signature": row1_sig, "err": Value::Null, "confirmationStatus": "finalized" }),
        ],
    );

    let rows_initial: Value = h
        .client
        .get(format!("{}/table/{table_pda}/rows", h.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(rows_initial.get("count").and_then(Value::as_u64), Some(1));

    // Boot fresh gateway instance on same disk cache dir (empty L1 memory, head page on disk!).
    let h2 = spawn_unified(
        TpuMode::Disabled,
        false,
        100,
        Some(shared_cache.path().to_path_buf()),
    )
    .await?;
    h2.mock.txs.lock().await.insert(
        row2_sig.clone(),
        sol_ok_tx(
            "{\"title\":\"row-two-without-notify\"}",
            &[&signer, &table_pda],
        ),
    );
    h2.mock.sigs_for_addr.lock().await.insert(
        table_pda.clone(),
        vec![
            json!({ "signature": row2_sig, "err": Value::Null, "confirmationStatus": "finalized" }),
            json!({ "signature": row1_sig, "err": Value::Null, "confirmationStatus": "finalized" }),
        ],
    );

    // First request hits disk cache promote (count=1) AND triggers out-of-band head refresh!
    let promoted: Value = h2
        .client
        .get(format!("{}/table/{table_pda}/rows", h2.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(promoted.get("count").and_then(Value::as_u64), Some(1));

    // Wait briefly for background disk-promote refresh to ingest row 2!
    let mut saw_two = false;
    for _ in 0..100 {
        let refreshed: Value = h2
            .client
            .get(format!("{}/table/{table_pda}/rows", h2.base_url))
            .send()
            .await?
            .json()
            .await?;
        if refreshed.get("count").and_then(Value::as_u64) == Some(2) {
            saw_two = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_two,
        "disk-promoted head page failed to catch up unseen on-chain row"
    );

    // 6. Verify /health exposes media, prewarm, stagedIngest, and tpu metadata cleanly.
    let health: Value = h2
        .client
        .get(format!("{}/health", h2.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert!(health.pointer("/media/maxMediaMib").is_some());
    assert!(health.pointer("/media/prewarm").is_some());
    assert!(health.pointer("/media/stagedIngest").is_some());
    assert!(health.pointer("/tpu/mode").is_some());

    Ok(())
}

fn split_misaligned_chunks(input: &str, sizes: &[usize]) -> Vec<String> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    let mut step = 0usize;
    while offset < input.len() {
        let len = sizes[step % sizes.len()].max(1);
        let end = (offset + len).min(input.len());
        out.push(input[offset..end].to_string());
        offset = end;
        step += 1;
    }
    out
}

#[tokio::test]
async fn test_incremental_chunked_streaming_base64_z85_base128_split_headers_and_451() -> TestResult
{
    // 1. Multi-chunk streaming across base64, z85, and base128 with > 48 KiB payloads,
    //    split headers ("da", "ta:video/", ...), and deliberately misaligned prime chunk sizes.
    let h = spawn_unified(TpuMode::LocalMock { validators: 2 }, true, 1, None).await?;
    let max_bytes = 1024 * 1024;
    let prime_splits = [2usize, 3, 5, 7, 11, 13, 17, 19, 23, 1009, 4099];

    let payloads: &[(MediaEncoding, &str, usize)] = &[
        (MediaEncoding::Base64, "base64", 130_003),
        (MediaEncoding::Z85, "z85", 130_007),
        (MediaEncoding::Base128, "base128", 130_009),
    ];

    for (idx, &(encoding, enc_name, len)) in payloads.iter().enumerate() {
        let mut raw_bytes = Vec::with_capacity(len);
        for i in 0..len {
            raw_bytes.push(((i * 37 + idx * 19 + 7) % 256) as u8);
        }
        let expected_sha256 = hex::encode(Sha256::digest(&raw_bytes));
        let encoded = match encoding {
            MediaEncoding::Base64 => BASE64_STD.encode(&raw_bytes),
            MediaEncoding::Z85 => encode_z85(&raw_bytes),
            MediaEncoding::Base128 => encode_base128(&raw_bytes),
        };
        let data_url = format!("data:video/mp4;name=clip_{idx}.mp4;{enc_name},{encoded}");
        let pieces = split_misaligned_chunks(&data_url, &prime_splits);
        assert!(pieces.len() > 20);

        // Compare direct single-shot decode_into_writer vs incremental chunked disk streaming.
        let mut single_shot = Vec::new();
        let (single_len, single_sha) =
            decode_into_writer(encoding, &encoded, max_bytes, &mut single_shot)
                .map_err(|e| format!("decode_into_writer failed: {}", e.message))?;
        assert_eq!(single_shot, raw_bytes);
        assert_eq!(single_len, u64::try_from(len).unwrap_or(0));
        assert_eq!(single_sha, expected_sha256);

        let sig = make_sol_sig(u8::try_from(180 + idx).unwrap_or(180));
        let record = stream_media_chunks_to_disk(
            &h.state.cache,
            "solana",
            &sig,
            pieces.into_iter().map(Ok::<String, MediaError>),
            max_bytes,
        )
        .map_err(|e| format!("chunked stream {enc_name} failed: {}", e.message))?;

        assert_eq!(record.mime, "video/mp4");
        assert_eq!(record.byte_length, u64::try_from(len).unwrap_or(0));
        assert_eq!(record.sha256, expected_sha256);
        let on_disk = std::fs::read(&record.bin_path)?;
        assert_eq!(on_disk, raw_bytes);
    }

    // 2. JSON envelope {"meta":{"v":2},"body":"data:audio/mpeg;z85,..."} split across tiny chunks!
    let json_audio: Vec<u8> = (0..5003usize).map(|i| ((i * 13) % 256) as u8).collect();
    let json_audio_sha = hex::encode(Sha256::digest(&json_audio));
    let json_envelope = format!(
        "{{\"meta\":{{\"v\":2,\"tags\":[\"a\",\"b\"]}},\"body\":\"data:audio/mpeg;z85,{}\"}}",
        encode_z85(&json_audio)
    );
    let json_pieces = split_misaligned_chunks(&json_envelope, &[1, 2, 3, 7, 13, 31]);
    let mut mem_out = Vec::new();
    let (j_mime, j_len, j_sha, written_buf) = stream_chunks_into_writer(
        json_pieces.into_iter().map(Ok::<String, MediaError>),
        max_bytes,
        || Ok(std::mem::take(&mut mem_out)),
    )
    .map_err(|e| format!("json envelope chunk stream failed: {}", e.message))?;
    assert_eq!(j_mime, "audio/mpeg");
    assert_eq!(j_len, u64::try_from(json_audio.len()).unwrap_or(0));
    assert_eq!(j_sha, json_audio_sha);
    assert_eq!(written_buf, json_audio);

    // 3. End-to-end staged-ingest via /tpu/blast -> GET /media/:src_sig with split headers
    //    and misaligned chunks for z85 and base128 (0 getTransaction chunk reads!).
    let signer = SigningKey::from_bytes(&[83u8; 32]);
    let writer_bytes = signer.verifying_key().to_bytes();
    let writer_bs58 = bs58::encode(writer_bytes).into_string();

    for (codec_idx, &(enc_name, seed_byte)) in
        [("z85", 190u8), ("base128", 191u8)].iter().enumerate()
    {
        let session_bytes = [seed_byte; 32];
        let session_pda = bs58::encode(session_bytes).into_string();
        let payload_bytes: Vec<u8> = (0..4099usize)
            .map(|i| ((i * 29 + codec_idx * 17 + 3) % 256) as u8)
            .collect();
        let expected_sha = hex::encode(Sha256::digest(&payload_bytes));
        let data_url = if enc_name == "z85" {
            format!(
                "data:video/mp4;name=staged.mp4;z85,{}",
                encode_z85(&payload_bytes)
            )
        } else {
            format!(
                "data:video/mp4;name=staged.mp4;base128,{}",
                encode_base128(&payload_bytes)
            )
        };
        // Split header across chunks 0..3 and payload across remaining misaligned chunks.
        let chunk_slices = split_misaligned_chunks(&data_url, &[4, 9, 11, 701, 709, 719, 727, 733]);
        let mut raw_txs = Vec::with_capacity(chunk_slices.len());
        let mut sigs = Vec::with_capacity(chunk_slices.len());
        for (i, piece) in chunk_slices.iter().enumerate() {
            let ix_data = build_post_chunk_data(u32::try_from(i).unwrap_or(0), piece);
            let (raw, sig) = build_signed_v1_tx(
                &signer,
                &[writer_bytes, session_bytes, IQLABS_PROGRAM_ID_BYTES],
                1,
                &[(2, &[0, 1], &ix_data)],
            );
            raw_txs.push(raw);
            sigs.push(sig);
        }

        let refs: Vec<&[u8]> = raw_txs.iter().map(Vec::as_slice).collect();
        let blast_resp = h
            .client
            .post(format!("{}/tpu/blast", h.base_url))
            .header("content-type", "application/octet-stream")
            .body(encode_binary_bundle(&refs))
            .send()
            .await?;
        assert_eq!(blast_resp.status(), StatusCode::OK);

        let src_sig = make_sol_sig(seed_byte);
        h.mock.txs.lock().await.insert(
            src_sig.clone(),
            build_code_in_finalized_tx_json(
                &writer_bs58,
                &session_pda,
                u32::try_from(chunk_slices.len()).unwrap_or(0),
            ),
        );
        h.mock.sigs_for_addr.lock().await.insert(
            session_pda.clone(),
            sigs.iter()
                .map(|s| {
                    json!({ "signature": s, "err": Value::Null, "confirmationStatus": "finalized" })
                })
                .collect(),
        );

        let prev_get_tx = h.mock.get_tx_calls.load(Ordering::SeqCst);
        let resp = h
            .client
            .get(format!("{}/media/{src_sig}", h.base_url))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("x-iq-digest")
                .and_then(|v| v.to_str().ok()),
            Some(format!("sha256={expected_sha}").as_str())
        );
        assert_eq!(resp.bytes().await?.as_ref(), payload_bytes.as_slice());
        // Exactly 1 getTransaction call (src_sig header only; 0 chunk getTransaction calls!).
        assert_eq!(h.mock.get_tx_calls.load(Ordering::SeqCst) - prev_get_tx, 1);
    }

    // 4. Incremental IQ_MAX_MEDIA_MIB cap (1 MiB) and HTTP 451 write_unless_denied enforcement.
    let over_cap = vec![0xCDu8; 1024 * 1024 + 17];
    let over_url = format!("data:video/mp4;z85,{}", encode_z85(&over_cap));
    let over_sig = make_sol_sig(192);
    let over_res = stream_media_chunks_to_disk(
        &h.state.cache,
        "solana",
        &over_sig,
        split_misaligned_chunks(&over_url, &[5, 7, 16_384])
            .into_iter()
            .map(Ok::<String, MediaError>),
        max_bytes,
    );
    let over_err = match over_res {
        Ok(_) => return Err("oversized chunk stream should have failed with 413".into()),
        Err(err) => err,
    };
    assert_eq!(over_err.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!h.state.cache.has_media_on_disk("solana", &over_sig));

    let blocked_sig = make_sol_sig(193);
    let block_resp = h
        .client
        .post(format!("{}/admin/block-data", h.base_url))
        .header("authorization", "Bearer unified-admin-token")
        .json(&json!({ "id": blocked_sig, "reason": "staged 451 deny" }))
        .send()
        .await?;
    assert_eq!(block_resp.status(), StatusCode::CREATED);
    let denied_url = format!(
        "data:video/mp4;base64,{}",
        BASE64_STD.encode(b"blocked-video")
    );
    let denied_res = stream_media_chunks_to_disk(
        &h.state.cache,
        "solana",
        &blocked_sig,
        split_misaligned_chunks(&denied_url, &[3, 5, 7])
            .into_iter()
            .map(Ok::<String, MediaError>),
        max_bytes,
    );
    let denied_err = match denied_res {
        Ok(_) => return Err("blocked chunk stream should have failed with 451".into()),
        Err(err) => err,
    };
    assert_eq!(denied_err.status, StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    assert!(!h.state.cache.has_media_on_disk("solana", &blocked_sig));

    if let Some(ref tpu) = h.state.tpu {
        tpu.shutdown();
    }
    Ok(())
}

#[tokio::test]
async fn test_content_dedup_composite_pk_solana_evm_coexistence_legacy_migration_and_451_purge()
-> TestResult {
    // 1. Seed a legacy SQLite cache.db using the old single-column `sha256 TEXT PRIMARY KEY`.
    let legacy_dir = tempfile::tempdir()?;
    let db_path = legacy_dir.path().join("cache.db");
    let legacy_sha_sol = hex::encode(Sha256::digest(b"legacy-solana-blob"));
    let legacy_sha_evm_upper =
        hex::encode(Sha256::digest(b"legacy-sepolia-blob")).to_ascii_uppercase();
    let legacy_sha_evm = legacy_sha_evm_upper.to_ascii_lowercase();
    let legacy_sol_sig = make_sol_sig(210);
    let legacy_evm_hash = format!("0x{}", "ab".repeat(32));

    {
        let conn = rusqlite::Connection::open(&db_path)?;
        conn.execute_batch(
            "
            CREATE TABLE content_dedup (
                sha256 TEXT PRIMARY KEY,
                network TEXT NOT NULL,
                tx_sig TEXT NOT NULL,
                mime TEXT NOT NULL,
                byte_length INTEGER NOT NULL,
                indexed_at INTEGER NOT NULL
            );
            CREATE INDEX idx_content_dedup_network ON content_dedup(network);
            ",
        )?;
        conn.execute(
            "INSERT INTO content_dedup(sha256, network, tx_sig, mime, byte_length, indexed_at)
             VALUES (?1, 'solana', ?2, 'video/mp4', 1234, 1700000001)",
            rusqlite::params![legacy_sha_sol, legacy_sol_sig],
        )?;
        conn.execute(
            "INSERT INTO content_dedup(sha256, network, tx_sig, mime, byte_length, indexed_at)
             VALUES (?1, 'sepolia', ?2, 'image/png', 567, 1700000002)",
            rusqlite::params![legacy_sha_evm_upper, legacy_evm_hash],
        )?;

        // Confirm legacy PK before migration (sha256 pk=1, network pk=0).
        let mut stmt = conn.prepare("PRAGMA table_info(content_dedup)")?;
        let pk_info: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(5)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(pk_info.iter().any(|(c, pk)| c == "sha256" && *pk == 1));
        assert!(pk_info.iter().any(|(c, pk)| c == "network" && *pk == 0));
    }

    // 2. Boot gateway on the legacy DB -> automatic atomic migration to PRIMARY KEY (sha256, network).
    let h = spawn_unified(
        TpuMode::Disabled,
        false,
        100,
        Some(legacy_dir.path().to_path_buf()),
    )
    .await?;

    {
        let conn = rusqlite::Connection::open(&db_path)?;
        let mut stmt = conn.prepare("PRAGMA table_info(content_dedup)")?;
        let pk_info: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(5)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(pk_info.iter().any(|(c, pk)| c == "sha256" && *pk == 1));
        assert!(pk_info.iter().any(|(c, pk)| c == "network" && *pk == 2));
    }

    // Legacy rows survived migration losslessly (including uppercase -> lowercase normalization).
    let leg_sol: Value = h
        .client
        .get(format!(
            "{}/dedup/{legacy_sha_sol}?network=solana",
            h.base_url
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(leg_sol.get("found").and_then(Value::as_bool), Some(true));
    assert_eq!(
        leg_sol.get("txSig").and_then(Value::as_str),
        Some(legacy_sol_sig.as_str())
    );
    let leg_evm: Value = h
        .client
        .get(format!(
            "{}/dedup/{legacy_sha_evm}?network=sepolia",
            h.base_url
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(leg_evm.get("found").and_then(Value::as_bool), Some(true));
    assert_eq!(
        leg_evm.get("txSig").and_then(Value::as_str),
        Some(legacy_evm_hash.as_str())
    );

    // 3. Coexistence: stream IDENTICAL media bytes on both Solana AND Sepolia (EVM)!
    let shared_bytes = b"identical-cross-chain-media-payload-0123456789abcdef";
    let shared_sha = hex::encode(Sha256::digest(shared_bytes));
    let shared_data_url = format!("data:video/mp4;base64,{}", BASE64_STD.encode(shared_bytes));

    let sol_sig = make_sol_sig(211);
    let sol_signer = make_sol_pubkey(212);
    let evm_hash = format!("0x{}", "cd".repeat(32));

    h.mock
        .txs
        .lock()
        .await
        .insert(sol_sig.clone(), sol_ok_tx(&shared_data_url, &[&sol_signer]));
    h.mock.txs.lock().await.insert(
        evm_hash.clone(),
        json!({
            "hash": evm_hash,
            "from": "0x1111111111111111111111111111111111111111",
            "iq": { "fnName": "dbCodeIn", "data": shared_data_url }
        }),
    );

    let r_sol = h
        .client
        .get(format!("{}/media/{sol_sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(r_sol.status(), StatusCode::OK);
    assert_eq!(r_sol.bytes().await?.as_ref(), shared_bytes);

    let r_evm = h
        .client
        .get(format!("{}/media/{evm_hash}?network=sepolia", h.base_url))
        .send()
        .await?;
    assert_eq!(r_evm.status(), StatusCode::OK);
    assert_eq!(r_evm.bytes().await?.as_ref(), shared_bytes);

    // Both (shared_sha, "solana") and (shared_sha, "sepolia") MUST coexist!
    let d_sol = h
        .client
        .get(format!("{}/dedup/{shared_sha}?network=solana", h.base_url))
        .send()
        .await?;
    assert_eq!(d_sol.status(), StatusCode::OK);
    let d_sol_json: Value = d_sol.json().await?;
    assert_eq!(
        d_sol_json.get("network").and_then(Value::as_str),
        Some("solana")
    );
    assert_eq!(
        d_sol_json.get("txSig").and_then(Value::as_str),
        Some(sol_sig.as_str())
    );

    let d_evm = h
        .client
        .get(format!("{}/dedup/{shared_sha}?network=sepolia", h.base_url))
        .send()
        .await?;
    assert_eq!(d_evm.status(), StatusCode::OK);
    let d_evm_json: Value = d_evm.json().await?;
    assert_eq!(
        d_evm_json.get("network").and_then(Value::as_str),
        Some("sepolia")
    );
    assert_eq!(
        d_evm_json.get("txSig").and_then(Value::as_str),
        Some(evm_hash.as_str())
    );

    // Unfiltered /dedup/:sha256 returns 200; unrelated network returns 404; invalid network returns 400.
    assert_eq!(
        h.client
            .get(format!("{}/dedup/{shared_sha}", h.base_url))
            .send()
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        h.client
            .get(format!("{}/dedup/{shared_sha}?network=monad", h.base_url))
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        h.client
            .get(format!("{}/dedup/{shared_sha}?network=bogus", h.base_url))
            .send()
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    // 4. HTTP 451 moderation purge: blocking Solana tx removes ONLY the Solana dedup row,
    //    preserving the Sepolia row; blocking Sepolia tx purges the remaining row!
    let block_sol = h
        .client
        .post(format!("{}/admin/block-data", h.base_url))
        .header("authorization", "Bearer unified-admin-token")
        .json(&json!({ "id": sol_sig, "reason": "solana takedown" }))
        .send()
        .await?;
    assert_eq!(block_sol.status(), StatusCode::CREATED);

    assert_eq!(
        h.client
            .get(format!("{}/dedup/{shared_sha}?network=solana", h.base_url))
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let d_evm_still = h
        .client
        .get(format!("{}/dedup/{shared_sha}?network=sepolia", h.base_url))
        .send()
        .await?;
    assert_eq!(d_evm_still.status(), StatusCode::OK);
    let d_evm_still_json: Value = d_evm_still.json().await?;
    assert_eq!(
        d_evm_still_json.get("txSig").and_then(Value::as_str),
        Some(evm_hash.as_str())
    );
    // Unfiltered lookup automatically returns the remaining unblocked Sepolia row!
    let d_any_after_sol_block: Value = h
        .client
        .get(format!("{}/dedup/{shared_sha}", h.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        d_any_after_sol_block.get("network").and_then(Value::as_str),
        Some("sepolia")
    );

    // Now block the Sepolia tx as well -> both networks purged, unfiltered /dedup returns 404.
    let block_evm = h
        .client
        .post(format!("{}/admin/block-data", h.base_url))
        .header("authorization", "Bearer unified-admin-token")
        .json(&json!({ "id": evm_hash, "reason": "evm takedown" }))
        .send()
        .await?;
    assert_eq!(block_evm.status(), StatusCode::CREATED);
    assert_eq!(
        h.client
            .get(format!("{}/dedup/{shared_sha}?network=sepolia", h.base_url))
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        h.client
            .get(format!("{}/dedup/{shared_sha}", h.base_url))
            .send()
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    // 5. Re-open gateway on the migrated DB to prove migration check is idempotent.
    let h2 = spawn_unified(
        TpuMode::Disabled,
        false,
        100,
        Some(legacy_dir.path().to_path_buf()),
    )
    .await?;
    assert_eq!(
        h2.client
            .get(format!(
                "{}/dedup/{legacy_sha_sol}?network=solana",
                h2.base_url
            ))
            .send()
            .await?
            .status(),
        StatusCode::OK
    );
    Ok(())
}

#[tokio::test]
async fn resigned_unlanded_chunk_selective_rpc_fallback() -> TestResult {
    let h = spawn_unified(TpuMode::LocalMock { validators: 2 }, true, 100, None).await?;
    let signer = SigningKey::from_bytes(&[91u8; 32]);
    let writer_bytes = signer.verifying_key().to_bytes();
    let writer_bs58 = bs58::encode(writer_bytes).into_string();
    let session_bytes = [92u8; 32];
    let session_pda = bs58::encode(session_bytes).into_string();

    let mut payload = Vec::with_capacity(2048);
    payload.extend_from_slice(b"GGUF\x03\x00\x00\x00");
    for i in 0..2040u32 {
        payload.push((i % 251) as u8);
    }
    let data_url = format!(
        "data:application/octet-stream;name=model.gguf;base64,{}",
        BASE64_STD.encode(&payload)
    );
    let part_size = data_url.len().div_ceil(4);
    let mut chunk_pieces = Vec::new();
    let mut chunk_txs = Vec::new();
    let mut chunk_sigs = Vec::new();
    let mut chunk_ix_datas = Vec::new();
    for i in 0..4usize {
        let start = i * part_size;
        let end = ((i + 1) * part_size).min(data_url.len());
        let piece = data_url[start..end].to_string();
        let ix_data = build_post_chunk_data(u32::try_from(i).unwrap_or(0), &piece);
        let (raw, sig) = build_signed_v1_tx(
            &signer,
            &[writer_bytes, session_bytes, IQLABS_PROGRAM_ID_BYTES],
            1,
            &[(2, &[0, 1], &ix_data)],
        );
        chunk_pieces.push(piece);
        chunk_txs.push(raw);
        chunk_sigs.push(sig);
        chunk_ix_datas.push(ix_data);
    }

    // Build a resigned-but-unlanded duplicate for chunk index 2 (different blockhash -> different sig)
    // and stage it instead of chunk_sigs[2], simulating a blaster resign overwriting 2.tx while the
    // original chunk_sigs[2] landed on-chain.
    let (resigned_raw_2, resigned_sig_2) = build_signed_legacy_tx(
        &signer,
        &[writer_bytes, session_bytes, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &chunk_ix_datas[2])],
    );
    assert_ne!(resigned_sig_2, chunk_sigs[2]);
    let mut staged_txs = chunk_txs.clone();
    staged_txs[2] = resigned_raw_2;

    let refs: Vec<&[u8]> = staged_txs.iter().map(Vec::as_slice).collect();
    let blast_resp = h
        .client
        .post(format!("{}/tpu/blast", h.base_url))
        .header("content-type", "application/octet-stream")
        .body(encode_binary_bundle(&refs))
        .send()
        .await?;
    assert_eq!(blast_resp.status(), StatusCode::OK);

    let src_sig = make_sol_sig(211);
    h.mock.txs.lock().await.insert(
        src_sig.clone(),
        build_code_in_finalized_tx_json(&writer_bs58, &session_pda, 4),
    );
    // All 4 original chunk_sigs landed on-chain (resigned_sig_2 did NOT land).
    h.mock.sigs_for_addr.lock().await.insert(
        session_pda.clone(),
        chunk_sigs
            .iter()
            .map(|s| json!({ "signature": s, "err": Value::Null, "confirmationStatus": "finalized" }))
            .collect(),
    );
    // Register ONLY chunk 2's canonical post_chunk tx JSON on mock RPC (chunks 0, 1, 3 are NOT on mock RPC,
    // proving they are read strictly from NVMe staged files with 0 getTransaction calls!).
    let chunk2_rpc_tx = json!({
        "slot": 420_002,
        "blockTime": 1_760_000_002i64,
        "meta": { "err": Value::Null },
        "transaction": {
            "message": {
                "accountKeys": [
                    { "pubkey": writer_bs58, "signer": true, "writable": true },
                    { "pubkey": session_pda, "signer": false, "writable": true },
                    { "pubkey": IQLABS_PROGRAM_ID_STR, "signer": false, "writable": false }
                ],
                "instructions": [{
                    "programId": IQLABS_PROGRAM_ID_STR,
                    "accounts": [writer_bs58, session_pda],
                    "data": bs58::encode(&chunk_ix_datas[2]).into_string()
                }]
            }
        }
    });
    h.mock
        .txs
        .lock()
        .await
        .insert(chunk_sigs[2].clone(), chunk2_rpc_tx);

    let r206 = h
        .client
        .get(format!("{}/media/{src_sig}", h.base_url))
        .header("range", "bytes=0-15")
        .send()
        .await?;
    assert_eq!(r206.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r206.headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes 0-15/{}", payload.len()).as_str())
    );
    assert_eq!(r206.bytes().await?.as_ref(), &payload[..16]);

    // Exactly 2 getTransaction calls total: 1 for src_sig + 1 selective fallback for chunk 2!
    assert_eq!(h.mock.get_tx_calls.load(Ordering::SeqCst), 2);
    let snap = h.state.chain.staged_ingest_snapshot();
    assert_eq!(snap.verified, 1);
    assert_eq!(snap.fallbacks, 0);
    assert_eq!(snap.rejected_unlanded, 0);
    assert_eq!(snap.total_chunks_verified, 4);
    assert_eq!(snap.get_transaction_chunk_reads, 1);
    Ok(())
}

#[tokio::test]
async fn inflight_client_drop_does_not_wedge() -> TestResult {
    let metrics = Arc::new(iq_gateway::metrics::GatewayMetrics::new());
    let inflight = Arc::new(iq_gateway::inflight::InflightFetches::<u64>::new(metrics));
    let completed = Arc::new(AtomicUsize::new(0));
    let completed_bg = Arc::clone(&completed);

    // Simulate a Cloudflare 60s timeout dropping the leader's HTTP handler future mid-flight.
    let timed_out = tokio::time::timeout(
        Duration::from_millis(30),
        inflight.run("media:qwen", move || async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            completed_bg.fetch_add(1, Ordering::SeqCst);
            42u64
        }),
    )
    .await;
    assert!(timed_out.is_err(), "caller future should time out and drop");
    assert_eq!(
        inflight.active_count().await,
        1,
        "detached leader still running"
    );

    // Wait for detached leader to finish; slot must clear cleanly and never stay wedged.
    for _ in 0..50 {
        if inflight.active_count().await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(completed.load(Ordering::SeqCst), 1);
    assert_eq!(inflight.active_count().await, 0);

    // Subsequent request for the same key must execute cleanly (not hang on a dead slot).
    let (val, was_coalesced) = inflight.run("media:qwen", || async { 99u64 }).await?;
    assert_eq!(val, 99);
    assert!(!was_coalesced);
    assert_eq!(inflight.active_count().await, 0);
    Ok(())
}

#[tokio::test]
async fn iq_session_patch_v1_overlays_missing_staged_chunks_and_fails_closed_on_sha256_mismatch()
-> TestResult {
    use sha2::{Digest, Sha256};

    let h = spawn_unified(TpuMode::Disabled, true, 100, None).await?;
    let signer = SigningKey::from_bytes(&[107u8; 32]);
    let writer_bytes = signer.verifying_key().to_bytes();
    let writer_bs58 = bs58::encode(writer_bytes).into_string();
    let base_session_bytes = [108u8; 32];
    let base_session_pda = bs58::encode(base_session_bytes).into_string();

    // Build a 4-chunk base session where chunk 2 failed to land on Solana (missing from chain + disk).
    let raw_binary: Vec<u8> =
        b"GGUF\x03\x00\x00\x00patched-qwen35-model-weights-payload-verified-100pct".to_vec();
    let expected_sha256 = hex::encode(Sha256::digest(&raw_binary));
    let full_data_url = format!(
        "data:application/octet-stream;name=Huihui-Qwen3.5-0.8B-abliterated.Q4_K_M.gguf;base64,{}",
        BASE64_STD.encode(&raw_binary)
    );
    let chunk_size = full_data_url.len().div_ceil(4);
    let chunks: Vec<String> = full_data_url
        .as_bytes()
        .chunks(chunk_size)
        .map(|c| String::from_utf8(c.to_vec()))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(chunks.len(), 4);

    let stage_root = h
        .state
        .config
        .staged_chunk_dir
        .as_ref()
        .ok_or("missing stage dir")?;
    let base_sess_dir = stage_root.join(&base_session_pda);
    std::fs::create_dir_all(&base_sess_dir)?;

    let mut landed_entries = Vec::new();
    for (idx, chunk_text) in chunks.iter().enumerate() {
        if idx == 2 {
            // Simulate unlanded/missing chunk 2!
            continue;
        }
        let ix_data = build_post_chunk_data(idx as u32, chunk_text);
        let (raw_tx, tx_sig) = build_signed_v1_tx(
            &signer,
            &[writer_bytes, base_session_bytes, IQLABS_PROGRAM_ID_BYTES],
            1,
            &[(2, &[0, 1], &ix_data)],
        );
        std::fs::write(base_sess_dir.join(format!("{idx}.tx")), &raw_tx)?;
        landed_entries.push(json!({
            "signature": tx_sig,
            "err": Value::Null,
            "confirmationStatus": "finalized"
        }));
    }

    let base_sig = make_sol_sig(190);
    h.mock.txs.lock().await.insert(
        base_sig.clone(),
        build_code_in_finalized_tx_json(&writer_bs58, &base_session_pda, 4),
    );
    h.mock
        .sigs_for_addr
        .lock()
        .await
        .insert(base_session_pda.clone(), landed_entries);

    // 1. Happy path: `iq-session-patch-v1` wrapped in `data:application/json;name=...;base64,...`
    let patch_sig = make_sol_sig(191);
    let patch_json = json!({
        "type": "iq-session-patch-v1",
        "baseSig": base_sig,
        "filename": "Huihui-Qwen3.5-0.8B-abliterated.Q4_K_M.gguf",
        "mime": "application/octet-stream",
        "totalChunks": 4,
        "sha256": expected_sha256,
        "patches": {
            "2": chunks[2]
        }
    })
    .to_string();
    let wrapped_patch = format!(
        "data:application/json;name=qwen35-0.8b-patch.json;base64,{}",
        BASE64_STD.encode(patch_json.as_bytes())
    );
    h.mock.txs.lock().await.insert(
        patch_sig.clone(),
        json!({
            "slot": 480_100_000u64,
            "blockTime": 1_765_000_100i64,
            "meta": { "err": Value::Null },
            "transaction": {
                "message": {
                    "accountKeys": [{ "pubkey": writer_bs58, "signer": true }],
                    "instructions": []
                }
            },
            "iq": {
                "data": wrapped_patch,
                "metadata": "{}"
            }
        }),
    );

    let res = h
        .client
        .get(format!("{}/media/{patch_sig}", h.base_url))
        .header("range", "bytes=0-15")
        .send()
        .await?;
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res.headers()
            .get("content-range")
            .ok_or("missing content-range")?
            .to_str()?,
        format!("bytes 0-15/{}", raw_binary.len())
    );
    let body = res.bytes().await?;
    assert_eq!(&body[..], &raw_binary[..16]);
    assert!(h.state.cache.has_media_on_disk("solana", &patch_sig));
    let dedup = h
        .state
        .cache
        .lookup_dedup_entry(&expected_sha256, Some("solana"))?
        .ok_or("expected dedup entry for patched media")?;
    assert_eq!(dedup.tx_sig, patch_sig);
    assert_eq!(dedup.mime, "application/octet-stream");

    // 2. Fail-closed SHA-256 mismatch -> MUST return 422 and NOT cache!
    let bad_patch_sig = make_sol_sig(192);
    let bad_patch_json = json!({
        "type": "iq-session-patch-v1",
        "baseSig": base_sig,
        "filename": "Huihui-Qwen3.5-0.8B-abliterated.Q4_K_M.gguf",
        "mime": "application/octet-stream",
        "totalChunks": 4,
        "sha256": "f".repeat(64),
        "patches": {
            "2": chunks[2]
        }
    })
    .to_string();
    h.mock.txs.lock().await.insert(
        bad_patch_sig.clone(),
        json!({
            "slot": 480_100_001u64,
            "blockTime": 1_765_000_101i64,
            "meta": { "err": Value::Null },
            "transaction": {
                "message": {
                    "accountKeys": [{ "pubkey": writer_bs58, "signer": true }],
                    "instructions": []
                }
            },
            "iq": {
                "data": bad_patch_json,
                "metadata": "{}"
            }
        }),
    );

    let bad_res = h
        .client
        .get(format!("{}/media/{bad_patch_sig}", h.base_url))
        .send()
        .await?;
    assert_eq!(bad_res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!h.state.cache.has_media_on_disk("solana", &bad_patch_sig));

    // 3. Multi-chunk staged session wrapped in `data:application/octet-stream;name=patch.json;base64,...`
    //    AND `data:application/json;name=patch.json;base64,...` MUST trigger `iq-session-patch-v1`
    //    BEFORE `stream_media_chunks_to_disk` commits the raw JSON!
    for (idx_case, mime_prefix) in [(0u8, "application/octet-stream"), (1u8, "application/json")] {
        let patch_sess_bytes = [120u8 + idx_case; 32];
        let patch_sess_pda = bs58::encode(patch_sess_bytes).into_string();
        let patch_sess_dir = stage_root.join(&patch_sess_pda);
        std::fs::create_dir_all(&patch_sess_dir)?;

        let wrapped_staged = format!(
            "data:{mime_prefix};name=patch.json;base64,{}",
            BASE64_STD.encode(patch_json.as_bytes())
        );
        let p_chunk_size = wrapped_staged.len().div_ceil(3);
        let p_chunks: Vec<String> = wrapped_staged
            .as_bytes()
            .chunks(p_chunk_size)
            .map(|c| String::from_utf8(c.to_vec()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut p_landed = Vec::new();
        for (ci, c_text) in p_chunks.iter().enumerate() {
            let ix_data = build_post_chunk_data(ci as u32, c_text);
            let (raw_tx, tx_sig) = build_signed_v1_tx(
                &signer,
                &[writer_bytes, patch_sess_bytes, IQLABS_PROGRAM_ID_BYTES],
                1,
                &[(2, &[0, 1], &ix_data)],
            );
            std::fs::write(patch_sess_dir.join(format!("{ci}.tx")), &raw_tx)?;
            p_landed.push(json!({
                "signature": tx_sig,
                "err": Value::Null,
                "confirmationStatus": "finalized"
            }));
        }
        let staged_patch_sig = make_sol_sig(193 + idx_case);
        h.mock.txs.lock().await.insert(
            staged_patch_sig.clone(),
            build_code_in_finalized_tx_json(&writer_bs58, &patch_sess_pda, p_chunks.len() as u32),
        );
        h.mock
            .sigs_for_addr
            .lock()
            .await
            .insert(patch_sess_pda.clone(), p_landed);

        let res_staged = h
            .client
            .get(format!("{}/media/{staged_patch_sig}", h.base_url))
            .header("range", "bytes=0-15")
            .send()
            .await?;
        assert_eq!(res_staged.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            res_staged
                .headers()
                .get("content-range")
                .ok_or("missing content-range")?
                .to_str()?,
            format!("bytes 0-15/{}", raw_binary.len())
        );
        let body_staged = res_staged.bytes().await?;
        assert_eq!(&body_staged[..], &raw_binary[..16]);
    }

    // 4. Self-heal a previously cached raw patch JSON entry on disk (e.g. from older gateway):
    //    pre-populate disk cache for `stale_patch_sig` with raw `patch_json` bytes as
    //    `application/octet-stream`, then GET `/media/{stale_patch_sig}` and assert it
    //    assembles the verified GGUF and overwrites the cache entry atomically.
    let stale_patch_sig = make_sol_sig(195);
    let stale_data_url = format!(
        "data:application/octet-stream;name=patch.json;base64,{}",
        BASE64_STD.encode(patch_json.as_bytes())
    );
    iq_gateway::media::stream_media_to_disk(
        &h.state.cache,
        "solana",
        &stale_patch_sig,
        &stale_data_url,
        100 * 1024 * 1024,
    )
    .map_err(|e| e.message)?;
    let before = h
        .state
        .cache
        .get_media_disk_entry("solana", &stale_patch_sig)?
        .ok_or("expected stale cached patch json")?;
    assert_eq!(before.byte_length as usize, patch_json.len());

    let res_healed = h
        .client
        .get(format!("{}/media/{stale_patch_sig}", h.base_url))
        .header("range", "bytes=0-15")
        .send()
        .await?;
    assert_eq!(res_healed.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res_healed
            .headers()
            .get("content-range")
            .ok_or("missing content-range")?
            .to_str()?,
        format!("bytes 0-15/{}", raw_binary.len())
    );
    let body_healed = res_healed.bytes().await?;
    assert_eq!(&body_healed[..], &raw_binary[..16]);

    let after = h
        .state
        .cache
        .get_media_disk_entry("solana", &stale_patch_sig)?
        .ok_or("expected healed media entry")?;
    assert_eq!(after.byte_length as usize, raw_binary.len());
    assert_eq!(after.sha256, expected_sha256);
    Ok(())
}

#[tokio::test]
async fn test_tpu_rpc_single_and_batch_isolation_encodings_dedup_staging_and_health() -> TestResult
{
    let h = spawn_unified(TpuMode::LocalMock { validators: 2 }, true, 100, None).await?;

    // 1. /tpu/health exposes json_rpc_batch + rpc_endpoint alongside backwards-compatible fields.
    let health_resp = h
        .client
        .get(format!("{}/tpu/health", h.base_url))
        .send()
        .await?;
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health_json: Value = health_resp.json().await?;
    assert_eq!(health_json.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(
        health_json.get("enabled").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        health_json.get("mode").and_then(Value::as_str),
        Some("local-mock")
    );
    assert_eq!(
        health_json.get("json_rpc_batch").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        health_json.get("rpc_endpoint").and_then(Value::as_str),
        Some("/tpu/rpc")
    );

    // 2. /openapi.json documents POST /tpu/rpc.
    let openapi: Value = h
        .client
        .get(format!("{}/openapi.json", h.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert!(openapi.pointer("/paths/~1tpu~1rpc/post").is_some());

    let signer = SigningKey::from_bytes(&[55u8; 32]);
    let payer = signer.verifying_key().to_bytes();
    let session = [66u8; 32];
    let session_pda = bs58::encode(session).into_string();

    // 3. Single sendTransaction (explicit base64 + Solana config fields) -> accepted, dispatched, staged.
    let chunk0 = build_post_chunk_data(0, "rpc-single-b64");
    let (tx0, sig0) = build_signed_v1_tx(
        &signer,
        &[
            payer,
            session,
            IQLABS_PROGRAM_ID_BYTES,
            COMPUTE_BUDGET_PROGRAM_ID_BYTES,
        ],
        2,
        &[
            (3, &[], &[2, 0x40, 0x0d, 0x03, 0x00]),
            (2, &[0, 1], &chunk0),
        ],
    );
    let single_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "sendTransaction",
            "params": [
                BASE64_STD.encode(&tx0),
                {
                    "encoding": "base64",
                    "skipPreflight": true,
                    "maxRetries": 0,
                    "preflightCommitment": "processed"
                }
            ]
        }))
        .send()
        .await?;
    assert_eq!(single_resp.status(), StatusCode::OK);
    let single_json: Value = single_resp.json().await?;
    assert_eq!(
        single_json.get("jsonrpc").and_then(Value::as_str),
        Some("2.0")
    );
    assert_eq!(single_json.get("id").and_then(Value::as_u64), Some(1));
    assert_eq!(
        single_json.get("result").and_then(Value::as_str),
        Some(sig0.as_str())
    );
    assert!(single_json.get("error").is_none());

    // Verify write-through chunk staging wrote <stage_dir>/<session_pda>/0.tx.
    let staged_0 = std::fs::read(h._stage_dir.path().join(&session_pda).join("0.tx"))?;
    assert_eq!(staged_0, tx0);

    let health_after_single: Value = h
        .client
        .get(format!("{}/tpu/health", h.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        health_after_single
            .get("total_txs_blasted")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        health_after_single
            .get("total_txs_staged")
            .and_then(Value::as_u64),
        Some(1)
    );
    let received_after_single = health_after_single
        .get("total_mock_received")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    assert!(received_after_single >= 2);

    // 4. Immediate duplicate resend -> deduped cleanly, still returns result: <sig0>.
    let dup_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": "dup-1",
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&tx0)]
        }))
        .send()
        .await?;
    assert_eq!(dup_resp.status(), StatusCode::OK);
    let dup_json: Value = dup_resp.json().await?;
    assert_eq!(dup_json.get("id").and_then(Value::as_str), Some("dup-1"));
    assert_eq!(
        dup_json.get("result").and_then(Value::as_str),
        Some(sig0.as_str())
    );
    let health_after_dup: Value = h
        .client
        .get(format!("{}/tpu/health", h.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        health_after_dup
            .get("total_txs_deduped")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        health_after_dup
            .get("total_mock_received")
            .and_then(Value::as_u64),
        Some(received_after_single)
    );

    // 5. Explicit base58 encoding + omitted encoding auto-fallback (both base64 and base58).
    let chunk1 = build_post_chunk_data(1, "rpc-single-b58-explicit");
    let (tx1, sig1) = build_signed_legacy_tx(
        &signer,
        &[payer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &chunk1)],
    );
    let b58_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "sendTransaction",
            "params": [bs58::encode(&tx1).into_string(), { "encoding": "base58" }]
        }))
        .send()
        .await?;
    assert_eq!(b58_resp.status(), StatusCode::OK);
    let b58_json: Value = b58_resp.json().await?;
    assert_eq!(
        b58_json.get("result").and_then(Value::as_str),
        Some(sig1.as_str())
    );

    let chunk2 = build_post_chunk_data(2, "rpc-single-b58-default");
    let (tx2, sig2) = build_signed_legacy_tx(
        &signer,
        &[payer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &chunk2)],
    );
    let b58_auto_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "sendTransaction",
            "params": [bs58::encode(&tx2).into_string()]
        }))
        .send()
        .await?;
    assert_eq!(b58_auto_resp.status(), StatusCode::OK);
    let b58_auto_json: Value = b58_auto_resp.json().await?;
    assert_eq!(
        b58_auto_json.get("result").and_then(Value::as_str),
        Some(sig2.as_str())
    );

    // 6. Mixed batch array preserving request order and batch isolation.
    let chunk3 = build_post_chunk_data(3, "rpc-batch-valid-v1");
    let (tx3, sig3) = build_signed_v1_tx(
        &signer,
        &[
            payer,
            session,
            IQLABS_PROGRAM_ID_BYTES,
            COMPUTE_BUDGET_PROGRAM_ID_BYTES,
        ],
        2,
        &[
            (3, &[], &[2, 0x40, 0x0d, 0x03, 0x00]),
            (2, &[0, 1], &chunk3),
        ],
    );
    let chunk4 = build_post_chunk_data(4, "rpc-batch-valid-legacy");
    let (tx4, sig4) = build_signed_legacy_tx(
        &signer,
        &[payer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &chunk4)],
    );
    let (sys_tx, _) =
        build_signed_legacy_tx(&signer, &[payer, [0u8; 32]], 1, &[(1, &[0], &[2, 0, 0, 0])]);
    let mut v0_wire = vec![1u8];
    v0_wire.extend_from_slice(&[0u8; 64]);
    v0_wire.push(V0_MESSAGE_PREFIX);
    v0_wire.extend_from_slice(&[1, 0, 0, 1]);
    let mut bad_sig_tx = tx3.clone();
    if let Some(last) = bad_sig_tx.last_mut() {
        *last ^= 0x01;
    }
    let (cb_only_tx, _) = build_signed_legacy_tx(
        &signer,
        &[payer, COMPUTE_BUDGET_PROGRAM_ID_BYTES],
        1,
        &[(1, &[], &[2, 0x40, 0x0d, 0x03, 0x00])],
    );
    let oversized_tx = vec![0x01u8; 4097];

    let batch_req = json!([
        {
            "jsonrpc": "2.0",
            "id": 10,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&tx3), { "encoding": "base64" }]
        },
        {
            "jsonrpc": "2.0",
            "id": "acc",
            "method": "getAccountInfo",
            "params": [IQLABS_PROGRAM_ID_STR]
        },
        {
            "jsonrpc": "2.0",
            "id": 12,
            "method": "getBalance",
            "params": [IQLABS_PROGRAM_ID_STR]
        },
        {
            "jsonrpc": "2.0",
            "id": 13,
            "method": "getLatestBlockhash",
            "params": []
        },
        {
            "jsonrpc": "2.0",
            "id": 14,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&sys_tx), { "encoding": "base64" }]
        },
        {
            "jsonrpc": "2.0",
            "id": 15,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&v0_wire), { "encoding": "base64" }]
        },
        {
            "jsonrpc": "2.0",
            "id": 16,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&bad_sig_tx), { "encoding": "base64" }]
        },
        {
            "jsonrpc": "2.0",
            "id": 17,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&cb_only_tx), { "encoding": "base64" }]
        },
        {
            "jsonrpc": "2.0",
            "id": 18,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&oversized_tx), { "encoding": "base64" }]
        },
        {
            "jsonrpc": "1.0",
            "id": 19,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&tx4)]
        },
        {
            "jsonrpc": "2.0",
            "id": "legacy-b58",
            "method": "sendTransaction",
            "params": [bs58::encode(&tx4).into_string(), { "encoding": "base58" }]
        },
        {
            "jsonrpc": "2.0",
            "id": Value::Null,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&tx3), { "encoding": "base64" }]
        }
    ]);

    let batch_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .json(&batch_req)
        .send()
        .await?;
    assert_eq!(batch_resp.status(), StatusCode::OK);
    let batch_val: Value = batch_resp.json().await?;
    let batch_arr = batch_val
        .as_array()
        .ok_or("expected JSON-RPC batch array")?;
    assert_eq!(batch_arr.len(), 12);

    // Item 0: valid v1 IQ tx
    assert_eq!(batch_arr[0].get("id").and_then(Value::as_u64), Some(10));
    assert_eq!(
        batch_arr[0].get("result").and_then(Value::as_str),
        Some(sig3.as_str())
    );
    assert!(batch_arr[0].get("error").is_none());

    // Items 1..=3: disallowed read methods -> -32601 with exact message
    assert_eq!(batch_arr[1].get("id").and_then(Value::as_str), Some("acc"));
    assert_eq!(
        batch_arr[1].pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );
    assert_eq!(
        batch_arr[1]
            .pointer("/error/message")
            .and_then(Value::as_str),
        Some("Method not found (send-only TPU endpoint)")
    );
    assert_eq!(
        batch_arr[2].pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );
    assert_eq!(
        batch_arr[3].pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );

    // Item 4: non-IQ program -> -32003 NonAllowlistedProgram
    assert_eq!(batch_arr[4].get("id").and_then(Value::as_u64), Some(14));
    assert_eq!(
        batch_arr[4].pointer("/error/code").and_then(Value::as_i64),
        Some(-32003)
    );
    assert_eq!(
        batch_arr[4]
            .pointer("/error/data/reason")
            .and_then(Value::as_str),
        Some("NonAllowlistedProgram")
    );

    // Item 5: v0 ALT -> -32003 V0AltUnsupported
    assert_eq!(
        batch_arr[5].pointer("/error/code").and_then(Value::as_i64),
        Some(-32003)
    );
    assert_eq!(
        batch_arr[5]
            .pointer("/error/data/reason")
            .and_then(Value::as_str),
        Some("V0AltUnsupported")
    );

    // Item 6: bad Ed25519 signature -> -32003 InvalidSignature
    assert_eq!(
        batch_arr[6].pointer("/error/code").and_then(Value::as_i64),
        Some(-32003)
    );
    assert_eq!(
        batch_arr[6]
            .pointer("/error/data/reason")
            .and_then(Value::as_str),
        Some("InvalidSignature")
    );

    // Item 7: ComputeBudget-only -> -32003 NoIqlabsInstruction
    assert_eq!(
        batch_arr[7].pointer("/error/code").and_then(Value::as_i64),
        Some(-32003)
    );
    assert_eq!(
        batch_arr[7]
            .pointer("/error/data/reason")
            .and_then(Value::as_str),
        Some("NoIqlabsInstruction")
    );

    // Item 8: oversized -> -32003 OversizedTransaction
    assert_eq!(
        batch_arr[8].pointer("/error/code").and_then(Value::as_i64),
        Some(-32003)
    );
    assert_eq!(
        batch_arr[8]
            .pointer("/error/data/reason")
            .and_then(Value::as_str),
        Some("OversizedTransaction")
    );

    // Item 9: jsonrpc != "2.0" -> -32600
    assert_eq!(batch_arr[9].get("id").and_then(Value::as_u64), Some(19));
    assert_eq!(
        batch_arr[9].pointer("/error/code").and_then(Value::as_i64),
        Some(-32600)
    );

    // Item 10: valid legacy IQ tx in base58
    assert_eq!(
        batch_arr[10].get("id").and_then(Value::as_str),
        Some("legacy-b58")
    );
    assert_eq!(
        batch_arr[10].get("result").and_then(Value::as_str),
        Some(sig4.as_str())
    );

    // Item 11: duplicate of item 0 within same batch -> deduped cleanly, still returns result: <sig3>
    assert_eq!(batch_arr[11].get("id"), Some(&Value::Null));
    assert_eq!(
        batch_arr[11].get("result").and_then(Value::as_str),
        Some(sig3.as_str())
    );

    // Verify both valid batch txs were staged on disk and zero invalid txs reached mock leaders.
    assert_eq!(
        std::fs::read(h._stage_dir.path().join(&session_pda).join("3.tx"))?,
        tx3
    );
    assert_eq!(
        std::fs::read(h._stage_dir.path().join(&session_pda).join("4.tx"))?,
        tx4
    );

    // 7. Parallel rayon batch path (>= 16 valid txs in one JSON-RPC batch).
    let mut par_items = Vec::with_capacity(20);
    let mut par_sigs = Vec::with_capacity(20);
    for idx in 0..20u32 {
        let data = build_post_chunk_data(100 + idx, &format!("par-chunk-{idx}"));
        let (tx, sig) = build_signed_legacy_tx(
            &signer,
            &[payer, session, IQLABS_PROGRAM_ID_BYTES],
            1,
            &[(2, &[0, 1], &data)],
        );
        par_sigs.push(sig);
        par_items.push(json!({
            "jsonrpc": "2.0",
            "id": idx + 100,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&tx), { "encoding": "base64" }]
        }));
    }
    let par_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .json(&Value::Array(par_items))
        .send()
        .await?;
    assert_eq!(par_resp.status(), StatusCode::OK);
    let par_val: Value = par_resp.json().await?;
    let par_arr = par_val.as_array().ok_or("expected parallel batch array")?;
    assert_eq!(par_arr.len(), 20);
    for (i, expected_sig) in par_sigs.iter().enumerate() {
        assert_eq!(
            par_arr[i].get("id").and_then(Value::as_u64),
            Some((i as u64) + 100)
        );
        assert_eq!(
            par_arr[i].get("result").and_then(Value::as_str),
            Some(expected_sig.as_str())
        );
    }

    let health_final: Value = h
        .client
        .get(format!("{}/tpu/health", h.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        health_final
            .get("total_mock_invalid")
            .and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(
        health_final
            .get("total_txs_blasted")
            .and_then(Value::as_u64),
        Some(25)
    );
    assert_eq!(
        health_final
            .get("total_txs_deduped")
            .and_then(Value::as_u64),
        Some(2)
    );

    if let Some(ref tpu) = h.state.tpu {
        tpu.shutdown();
    }
    Ok(())
}

#[tokio::test]
async fn test_tpu_rpc_error_limits_disabled_and_dryrun() -> TestResult {
    // 1. Disabled TPU returns HTTP 503 Service Unavailable cleanly for SDK fallback.
    let h_off = spawn_unified(TpuMode::Disabled, false, 100, None).await?;
    let off_resp = h_off
        .client
        .post(format!("{}/tpu/rpc", h_off.base_url))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "sendTransaction",
            "params": ["AAAA"]
        }))
        .send()
        .await?;
    assert_eq!(off_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let off_json: Value = off_resp.json().await?;
    assert_eq!(
        off_json.pointer("/error/code").and_then(Value::as_i64),
        Some(-32005)
    );

    // 2. Enabled LocalMock: empty batch, batch > 512, invalid JSON, bad Content-Type, > 4 MiB body, bad encoding.
    let h = spawn_unified(TpuMode::LocalMock { validators: 2 }, true, 100, None).await?;

    // Empty array -> 400 + -32600
    let empty_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .json(&json!([]))
        .send()
        .await?;
    assert_eq!(empty_resp.status(), StatusCode::BAD_REQUEST);
    let empty_json: Value = empty_resp.json().await?;
    assert_eq!(
        empty_json.pointer("/error/code").and_then(Value::as_i64),
        Some(-32600)
    );

    // Batch > 512 (513 entries) -> 400 + -32600
    let too_many: Vec<Value> = (0..513)
        .map(|i| {
            json!({
                "jsonrpc": "2.0",
                "id": i,
                "method": "sendTransaction",
                "params": ["AAAA"]
            })
        })
        .collect();
    let over_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .json(&Value::Array(too_many))
        .send()
        .await?;
    assert_eq!(over_resp.status(), StatusCode::BAD_REQUEST);
    let over_json: Value = over_resp.json().await?;
    assert_eq!(
        over_json.pointer("/error/code").and_then(Value::as_i64),
        Some(-32600)
    );

    // Malformed JSON -> 400 + -32700 Parse error
    let parse_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .header("content-type", "application/json")
        .body("{not valid json")
        .send()
        .await?;
    assert_eq!(parse_resp.status(), StatusCode::BAD_REQUEST);
    let parse_json: Value = parse_resp.json().await?;
    assert_eq!(
        parse_json.pointer("/error/code").and_then(Value::as_i64),
        Some(-32700)
    );

    // Unsupported Content-Type -> 415
    let ct_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .header("content-type", "text/plain")
        .body("{}")
        .send()
        .await?;
    assert_eq!(ct_resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Unsupported encoding -> 200 with -32602 Invalid params
    let enc_resp = h
        .client
        .post(format!("{}/tpu/rpc", h.base_url))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "sendTransaction",
            "params": ["AAAA", { "encoding": "jsonParsed" }]
        }))
        .send()
        .await?;
    assert_eq!(enc_resp.status(), StatusCode::OK);
    let enc_json: Value = enc_resp.json().await?;
    assert_eq!(
        enc_json.pointer("/error/code").and_then(Value::as_i64),
        Some(-32602)
    );

    // > 4 MiB body -> 413 Payload Too Large (verified via Router oneshot)
    let big = vec![b' '; 4 * 1024 * 1024 + 64];
    let big_req = Request::builder()
        .method("POST")
        .uri("/tpu/rpc")
        .header("content-type", "application/json")
        .header("content-length", big.len().to_string())
        .body(Body::from(big))?;
    let big_resp = build_router(Arc::clone(&h.state)).oneshot(big_req).await?;
    assert_eq!(big_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    if let Some(ref tpu) = h.state.tpu {
        tpu.shutdown();
    }

    // 3. Mainnet dry-run safety gate: validates + enforces method allowlist, sends 0 datagrams & stages 0 files.
    let h_dry = spawn_unified(
        TpuMode::Mainnet {
            rpc_url: "http://127.0.0.1:1".to_string(),
            confirm_mainnet_send: false,
            lookahead_slots: 16,
            prefer_forwards: false,
        },
        true,
        100,
        None,
    )
    .await?;
    let signer = SigningKey::from_bytes(&[88u8; 32]);
    let payer = signer.verifying_key().to_bytes();
    let session = [77u8; 32];
    let chunk = build_post_chunk_data(0, "dry-run-rpc");
    let (valid_tx, valid_sig) = build_signed_v1_tx(
        &signer,
        &[payer, session, IQLABS_PROGRAM_ID_BYTES],
        1,
        &[(2, &[0, 1], &chunk)],
    );
    let (sys_tx, _) =
        build_signed_legacy_tx(&signer, &[payer, [0u8; 32]], 1, &[(1, &[0], &[2, 0, 0, 0])]);

    let dry_resp = h_dry
        .client
        .post(format!("{}/tpu/rpc", h_dry.base_url))
        .json(&json!([
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "sendTransaction",
                "params": [BASE64_STD.encode(&valid_tx), { "encoding": "base64" }]
            },
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "getAccountInfo",
                "params": [IQLABS_PROGRAM_ID_STR]
            },
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "sendTransaction",
                "params": [BASE64_STD.encode(&sys_tx), { "encoding": "base64" }]
            }
        ]))
        .send()
        .await?;
    assert_eq!(dry_resp.status(), StatusCode::OK);
    let dry_val: Value = dry_resp.json().await?;
    let dry_arr = dry_val.as_array().ok_or("expected dry-run batch array")?;
    assert_eq!(dry_arr.len(), 3);
    assert_eq!(
        dry_arr[0].get("result").and_then(Value::as_str),
        Some(valid_sig.as_str())
    );
    assert_eq!(
        dry_arr[1].pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );
    assert_eq!(
        dry_arr[2].pointer("/error/code").and_then(Value::as_i64),
        Some(-32003)
    );

    let dry_health: Value = h_dry
        .client
        .get(format!("{}/tpu/health", h_dry.base_url))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        dry_health.get("total_txs_blasted").and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(
        dry_health.get("total_txs_staged").and_then(Value::as_u64),
        Some(0)
    );

    if let Some(ref tpu) = h_dry.state.tpu {
        tpu.shutdown();
    }
    Ok(())
}
