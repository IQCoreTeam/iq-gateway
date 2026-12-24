use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Bytes as AxumBytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use bytes::Bytes;
use ed25519_dalek::{Signer, SigningKey};
use iq_sender::sink::{
    HANDOFF_MAX_BATCH, HANDOFF_MAX_BODY_BYTES, HandoffBatchPayload, HandoffResponsePayload,
    HandoffRetryTiming, RemoteHandoffSink, StageSink, StageableChunk,
};
use iq_sender::tx_filter::{IQLABS_PROGRAM_ID_BYTES, POST_CHUNK_DISCRIMINATOR, PostChunkPayload};
use iq_sender::{
    QuicIdentity, SenderConfig, SenderState, TpuConfig, TpuMetrics, TpuMode, TpuRelay,
    build_sender_router,
};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn write_solana_keypair_file(
    dir: &std::path::Path,
    name: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf, std::io::Error> {
    let path = dir.join(name);
    let json = serde_json::to_string(bytes).unwrap_or_default();
    std::fs::write(&path, json)?;
    Ok(path)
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

fn build_signed_legacy_iq_tx(
    signer: &SigningKey,
    session_pda: [u8; 32],
    ix_data: &[u8],
) -> (Vec<u8>, String) {
    let payer = signer.verifying_key().to_bytes();
    let mut msg = vec![
        1, // num_required_signatures
        0, // num_readonly_signed_accounts
        1, // num_readonly_unsigned_accounts (program)
        3, // account keys count
    ];
    msg.extend_from_slice(&payer);
    msg.extend_from_slice(&session_pda);
    msg.extend_from_slice(&IQLABS_PROGRAM_ID_BYTES);
    msg.extend_from_slice(&[7u8; 32]); // recent blockhash
    msg.push(1); // 1 instruction
    msg.push(2); // program_id_index = IQLABS_PROGRAM_ID
    msg.push(2); // 2 accounts
    msg.push(0); // user
    msg.push(1); // session
    if ix_data.len() < 0x80 {
        msg.push(u8::try_from(ix_data.len()).unwrap_or(0));
    } else {
        msg.push(u8::try_from((ix_data.len() & 0x7f) | 0x80).unwrap_or(0));
        msg.push(u8::try_from(ix_data.len() >> 7).unwrap_or(0));
    }
    msg.extend_from_slice(ix_data);

    let sig = signer.sign(&msg).to_bytes();
    let mut raw = Vec::with_capacity(1 + 64 + msg.len());
    raw.push(1);
    raw.extend_from_slice(&sig);
    raw.extend_from_slice(&msg);
    (raw, bs58::encode(sig).into_string())
}

fn dummy_post_chunk(index: u32) -> PostChunkPayload {
    PostChunkPayload {
        user_bs58: bs58::encode([1u8; 32]).into_string(),
        session_pda_bs58: bs58::encode([2u8; 32]).into_string(),
        index,
        chunk: "c".to_string(),
    }
}

#[test]
fn test_quic_identity_solana_keypair_validation_and_random_fallback() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let seed = [17u8; 32];
    let signing_key = SigningKey::from_bytes(&seed);
    let pubkey = signing_key.verifying_key().to_bytes();
    let expected_bs58 = bs58::encode(pubkey).into_string();

    let mut kp64 = [0u8; 64];
    kp64[..32].copy_from_slice(&seed);
    kp64[32..64].copy_from_slice(&pubkey);

    let id_from_bytes = QuicIdentity::from_solana_keypair_bytes(&kp64)?;
    assert_eq!(id_from_bytes.pubkey_bs58(), expected_bs58);
    assert!(id_from_bytes.cert_der().windows(32).any(|w| w == pubkey));
    id_from_bytes.build_client_crypto()?;

    let valid_path = write_solana_keypair_file(tmp.path(), "valid.json", &kp64)?;
    let id_from_file = QuicIdentity::from_solana_keypair_file(&valid_path)?;
    assert_eq!(id_from_file.pubkey_bs58(), expected_bs58);
    assert_eq!(id_from_file.cert_der(), id_from_bytes.cert_der());
    let debug_str = format!("{id_from_file:?}");
    assert!(debug_str.contains(&expected_bs58));
    assert!(!debug_str.contains("pkcs8"));

    let mut mismatched = kp64;
    mismatched[63] ^= 0x01;
    assert!(QuicIdentity::from_solana_keypair_bytes(&mismatched).is_err());
    let mismatch_path = write_solana_keypair_file(tmp.path(), "mismatch.json", &mismatched)?;
    assert!(QuicIdentity::from_solana_keypair_file(&mismatch_path).is_err());

    let bad_json_path = tmp.path().join("malformed.json");
    std::fs::write(&bad_json_path, "{not a byte array")?;
    assert!(QuicIdentity::from_solana_keypair_file(&bad_json_path).is_err());

    for len in [0usize, 32, 63, 65] {
        let arr = vec![1u8; len];
        let p = write_solana_keypair_file(tmp.path(), &format!("len_{len}.json"), &arr)?;
        assert!(
            QuicIdentity::from_solana_keypair_file(&p).is_err(),
            "expected length {len} to be rejected"
        );
    }

    let r1 = QuicIdentity::generate_random();
    let r2 = QuicIdentity::generate_random();
    assert_ne!(r1.pubkey_bs58(), r2.pubkey_bs58());
    r1.build_client_crypto()?;
    r2.build_client_crypto()?;
    Ok(())
}

#[tokio::test]
async fn test_tpu_relay_staked_identity_health_and_disabled_zero_work() -> TestResult {
    let tmp = tempfile::tempdir()?;

    let disabled_cfg = TpuConfig {
        mode: TpuMode::Disabled,
        identity_keypair_path: Some(tmp.path().join("does-not-exist.json")),
        ..TpuConfig::default()
    };
    let disabled = TpuRelay::start(&disabled_cfg, None, Arc::new(TpuMetrics::default())).await?;
    assert!(disabled.is_none());

    let random_cfg = TpuConfig {
        mode: TpuMode::LocalMock { validators: 1 },
        endpoints: 1,
        fanout: 1,
        ..TpuConfig::default()
    };
    let relay_random = TpuRelay::start(&random_cfg, None, Arc::new(TpuMetrics::default()))
        .await?
        .ok_or("expected LocalMock relay")?;
    let h_random = relay_random.health();
    assert_eq!(
        h_random
            .get("swqos_identity_configured")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(h_random.get("quic_identity_pubkey"), Some(&Value::Null));
    relay_random.shutdown();

    let seed = [33u8; 32];
    let sk = SigningKey::from_bytes(&seed);
    let pk = sk.verifying_key().to_bytes();
    let expected_pubkey = bs58::encode(pk).into_string();
    let mut kp64 = [0u8; 64];
    kp64[..32].copy_from_slice(&seed);
    kp64[32..64].copy_from_slice(&pk);
    let kp_path = write_solana_keypair_file(tmp.path(), "swqos.json", &kp64)?;

    let staked_cfg = TpuConfig {
        mode: TpuMode::LocalMock { validators: 1 },
        endpoints: 2,
        fanout: 1,
        identity_keypair_path: Some(kp_path),
        ..TpuConfig::default()
    };
    let relay_staked = TpuRelay::start(&staked_cfg, None, Arc::new(TpuMetrics::default()))
        .await?
        .ok_or("expected staked LocalMock relay")?;
    let h_staked = relay_staked.health();
    assert_eq!(
        h_staked
            .get("swqos_identity_configured")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        h_staked.get("quic_identity_pubkey").and_then(Value::as_str),
        Some(expected_pubkey.as_str())
    );
    assert!(
        h_staked
            .get("leaders_warmed")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 1
    );
    relay_staked.shutdown();

    let bad_path = tmp.path().join("corrupt.json");
    std::fs::write(&bad_path, "[1,2,3]")?;
    let bad_cfg = TpuConfig {
        mode: TpuMode::LocalMock { validators: 1 },
        identity_keypair_path: Some(bad_path),
        ..TpuConfig::default()
    };
    assert!(
        TpuRelay::start(&bad_cfg, None, Arc::new(TpuMetrics::default()))
            .await
            .is_err()
    );
    Ok(())
}

#[test]
fn test_tpu_and_sender_env_and_cli_config_parsing() -> TestResult {
    let empty: BTreeMap<&str, &str> = BTreeMap::new();
    let gw_default =
        TpuConfig::from_env_with(|k| empty.get(k).map(|v| (*v).to_string()), None, false);
    assert_eq!(gw_default.mode, TpuMode::Disabled);
    assert!(gw_default.identity_keypair_path.is_none());

    let gw_enabled = BTreeMap::from([
        ("TPU_BLAST_ENABLED", "true"),
        ("SOLANA_RPC_URL", "https://rpc.example"),
        ("TPU_IDENTITY_KEYPAIR_PATH", "/etc/iq/id.json"),
    ]);
    let cfg =
        TpuConfig::from_env_with(|k| gw_enabled.get(k).map(|v| (*v).to_string()), None, false);
    assert_eq!(
        cfg.mode,
        TpuMode::Mainnet {
            rpc_url: "https://rpc.example".to_string(),
            confirm_mainnet_send: true,
            lookahead_slots: 16,
            prefer_forwards: false,
        }
    );
    assert_eq!(
        cfg.identity_keypair_path.as_deref(),
        Some(std::path::Path::new("/etc/iq/id.json"))
    );

    let sender_env = BTreeMap::from([
        ("BIND_ADDR", "127.0.0.1:3999"),
        ("IQ_TPU_MODE", "local-mock"),
        ("IQ_TPU_MOCK_VALIDATORS", "3"),
        (
            "IQ_GATEWAY_HANDOFF_URL",
            "http://127.0.0.1:3000/tpu/handoff",
        ),
        ("IQ_HANDOFF_TOKEN", "secret-handoff"),
    ]);
    let mut sc = SenderConfig::from_env_with(|k| sender_env.get(k).map(|v| (*v).to_string()));
    assert_eq!(sc.bind_addr, "127.0.0.1:3999");
    assert_eq!(sc.tpu.mode, TpuMode::LocalMock { validators: 3 });
    assert_eq!(
        sc.handoff_url.as_deref(),
        Some("http://127.0.0.1:3000/tpu/handoff")
    );
    assert_eq!(sc.handoff_token.as_deref(), Some("secret-handoff"));

    sc.apply_cli_args([
        "--tpu-identity-keypair".to_string(),
        "/tmp/staked.json".to_string(),
    ])?;
    assert_eq!(
        sc.tpu.identity_keypair_path.as_deref(),
        Some(std::path::Path::new("/tmp/staked.json"))
    );
    assert!(
        sc.apply_cli_args(["--tpu-identity-keypair".to_string()])
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn test_standalone_sender_router_post_chunk_filter_unconfirmed_retry_and_byte_cap()
-> TestResult {
    #[derive(Default)]
    struct MockReceiver {
        auth_headers: Mutex<Vec<Option<String>>>,
        received_sigs: Mutex<Vec<String>>,
        body_sizes: Mutex<Vec<usize>>,
        batch_counts: Mutex<Vec<usize>>,
        attempts_for_sig: Mutex<BTreeMap<String, usize>>,
        reject_first_attempt: AtomicUsize,
    }

    let receiver = Arc::new(MockReceiver::default());
    receiver.reject_first_attempt.store(1, Ordering::SeqCst);

    let recv_router = Router::new()
        .route(
            "/tpu/handoff",
            post(
                |State(r): State<Arc<MockReceiver>>, headers: HeaderMap, body: AxumBytes| async move {
                    let body_len = body.len();
                    r.body_sizes.lock().await.push(body_len);
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    r.auth_headers.lock().await.push(auth);

                    let Ok(parsed) = serde_json::from_slice::<HandoffBatchPayload>(&body) else {
                        return StatusCode::BAD_REQUEST.into_response();
                    };
                    r.batch_counts.lock().await.push(parsed.transactions.len());

                    let mut accepted = 0usize;
                    let mut unconfirmed_signatures = Vec::new();
                    let reject_first = r.reject_first_attempt.load(Ordering::SeqCst) > 0;
                    for tx in parsed.transactions {
                        let mut attempts = r.attempts_for_sig.lock().await;
                        let count = attempts.entry(tx.signature.clone()).or_insert(0);
                        *count += 1;
                        if reject_first && *count == 1 {
                            unconfirmed_signatures.push(tx.signature);
                        } else {
                            accepted += 1;
                            r.received_sigs.lock().await.push(tx.signature);
                        }
                    }

                    let unconfirmed = unconfirmed_signatures.len();
                    (
                        StatusCode::OK,
                        Json(HandoffResponsePayload {
                            accepted,
                            staged: accepted,
                            unconfirmed,
                            rejected: 0,
                            rpc_calls: 1,
                            unconfirmed_signatures,
                        }),
                    )
                        .into_response()
                },
            ),
        )
        .with_state(Arc::clone(&receiver));
    let recv_listener = TcpListener::bind("127.0.0.1:0").await?;
    let recv_addr = recv_listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(recv_listener, recv_router).await;
    });

    let fast_timing = HandoffRetryTiming {
        initial_delay: Duration::from_millis(15),
        retry_backoff: Duration::from_millis(20),
        max_attempts: 4,
    };

    // 1. Standalone iq-sender router serving POST / with unconfirmed->confirmed retry + post_chunk-only filtering
    let cfg = SenderConfig {
        bind_addr: "127.0.0.1:0".to_string(),
        tpu: TpuConfig {
            mode: TpuMode::LocalMock { validators: 1 },
            endpoints: 1,
            fanout: 1,
            ..TpuConfig::default()
        },
        handoff_url: Some(format!("http://{recv_addr}/tpu/handoff")),
        handoff_token: Some("tok-123".to_string()),
        version: "2.0.0-test".to_string(),
    };
    let state = SenderState::new_with_handoff_timing(&cfg, fast_timing).await?;
    let app = build_sender_router(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let sender_addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = Client::builder().timeout(Duration::from_secs(5)).build()?;

    let health: Value = client
        .get(format!("http://{sender_addr}/health"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        health.get("service").and_then(Value::as_str),
        Some("iq-sender")
    );
    assert_eq!(
        health.get("handoff_configured").and_then(Value::as_bool),
        Some(true)
    );

    let signer = SigningKey::from_bytes(&[55u8; 32]);
    let chunk_data = build_post_chunk_data(0, "hello-sender");
    let (post_chunk_tx, chunk_sig) = build_signed_legacy_iq_tx(&signer, [9u8; 32], &chunk_data);
    // Non-post_chunk IQ instruction (different discriminator) must NOT be handed off.
    let (other_iq_tx, other_sig) =
        build_signed_legacy_iq_tx(&signer, [9u8; 32], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);

    let rpc_resp = client
        .post(format!("http://{sender_addr}/"))
        .json(&json!([
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "sendTransaction",
                "params": [BASE64_STD.encode(&post_chunk_tx), { "encoding": "base64" }]
            },
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "sendTransaction",
                "params": [BASE64_STD.encode(&other_iq_tx), { "encoding": "base64" }]
            }
        ]))
        .send()
        .await?;
    assert_eq!(rpc_resp.status(), StatusCode::OK);
    let rpc_json: Value = rpc_resp.json().await?;
    let arr = rpc_json.as_array().ok_or("expected batch response")?;
    assert_eq!(arr[0]["result"].as_str(), Some(chunk_sig.as_str()));
    assert_eq!(arr[1]["result"].as_str(), Some(other_sig.as_str()));

    // Attempt 1 returns unconfirmed -> RemoteHandoffSink retries and succeeds on attempt 2!
    for _ in 0..40 {
        if !receiver.received_sigs.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        *receiver.received_sigs.lock().await,
        vec![chunk_sig.clone()]
    );
    assert_eq!(
        receiver
            .attempts_for_sig
            .lock()
            .await
            .get(&chunk_sig)
            .copied(),
        Some(2)
    );
    assert!(
        !receiver
            .attempts_for_sig
            .lock()
            .await
            .contains_key(&other_sig)
    );
    assert!(
        receiver
            .auth_headers
            .lock()
            .await
            .iter()
            .all(|h| h.as_deref() == Some("Bearer tok-123"))
    );

    if let Some(ref tpu) = state.tpu {
        tpu.shutdown();
    }

    // 2. Byte-cap splitting: 120 x 4 KiB txv1 payloads MUST split below HANDOFF_MAX_BODY_BYTES (512 KiB)
    receiver.reject_first_attempt.store(0, Ordering::SeqCst);
    receiver.received_sigs.lock().await.clear();
    receiver.body_sizes.lock().await.clear();
    receiver.batch_counts.lock().await.clear();

    let big_sink = RemoteHandoffSink::with_timing(
        format!("http://{recv_addr}/tpu/handoff"),
        Some("tok-123".to_string()),
        fast_timing,
    )?;
    let big_raw = Bytes::from(vec![0xab; 4096]);
    let big_items: Vec<StageableChunk> = (0..120u32)
        .map(|i| StageableChunk {
            signature: format!("big-sig-{i:04}"),
            raw_tx: big_raw.clone(),
            post_chunk: dummy_post_chunk(i),
        })
        .collect();
    let _ = big_sink.on_verified_batch(&big_items);

    for _ in 0..80 {
        if receiver.received_sigs.lock().await.len() >= 120 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(receiver.received_sigs.lock().await.len(), 120);
    let sizes = receiver.body_sizes.lock().await.clone();
    let counts = receiver.batch_counts.lock().await.clone();
    assert!(
        sizes.len() >= 2,
        "120 x 4 KiB txs must split into >= 2 HTTP POSTs, got {sizes:?}"
    );
    assert!(
        sizes.iter().all(|&sz| sz <= HANDOFF_MAX_BODY_BYTES),
        "every handoff POST must stay <= {HANDOFF_MAX_BODY_BYTES} bytes, got {sizes:?}"
    );
    assert!(counts.iter().all(|&c| c <= HANDOFF_MAX_BATCH));
    big_sink.shutdown();

    // 3. Bounded channel drops cleanly without blocking when saturated, and shutdown during delay does not hang
    let flood_sink = RemoteHandoffSink::with_timing(
        "http://127.0.0.1:1/never".to_string(),
        None,
        HandoffRetryTiming {
            initial_delay: Duration::from_secs(30),
            retry_backoff: Duration::from_secs(30),
            max_attempts: 2,
        },
    )?;
    let flood: Vec<StageableChunk> = (0..5000u32)
        .map(|i| StageableChunk {
            signature: format!("sig-{i}"),
            raw_tx: Bytes::from_static(b"tx"),
            post_chunk: dummy_post_chunk(i),
        })
        .collect();
    let _ = flood_sink.on_verified_batch(&flood);
    let stats = flood_sink.health();
    assert!(stats.handoff_enabled);
    assert!(stats.handoff_enqueued > 0);
    assert!(stats.handoff_dropped > 0);
    flood_sink.shutdown();
    Ok(())
}

#[tokio::test]
async fn test_tpu_idle_active_backoff_and_no_1600ms_idle_spin() -> TestResult {
    use iq_sender::tpu::{
        TPU_ACTIVE_POLL_INTERVAL, TPU_ACTIVE_WINDOW, TPU_CLUSTER_NODES_REFRESH_INTERVAL,
        TPU_ERROR_BACKOFF_MAX, TPU_IDLE_POLL_INTERVAL, is_tpu_active, tpu_poll_delay,
    };

    assert_eq!(TPU_ACTIVE_POLL_INTERVAL, Duration::from_millis(1600));
    assert_eq!(TPU_IDLE_POLL_INTERVAL, Duration::from_secs(20));
    assert_eq!(TPU_ACTIVE_WINDOW, Duration::from_secs(60));
    assert_eq!(TPU_CLUSTER_NODES_REFRESH_INTERVAL, Duration::from_secs(300));
    assert_eq!(TPU_ERROR_BACKOFF_MAX, Duration::from_secs(60));

    // Never blasted (0) is idle; <= 60s since blast is active; > 60s returns to idle.
    assert!(!is_tpu_active(0, 0));
    assert!(!is_tpu_active(0, 5_000));
    assert!(is_tpu_active(1_000, 1_000));
    assert!(is_tpu_active(1_000, 61_000));
    assert!(!is_tpu_active(1_000, 61_001));

    // Active vs idle cadence and exponential error backoff capped at 60s.
    assert_eq!(tpu_poll_delay(true, 0), Duration::from_millis(1600));
    assert_eq!(tpu_poll_delay(true, 1), Duration::from_millis(3200));
    assert_eq!(tpu_poll_delay(true, 2), Duration::from_millis(6400));
    assert_eq!(tpu_poll_delay(true, 3), Duration::from_millis(12_800));
    assert_eq!(tpu_poll_delay(true, 6), Duration::from_secs(60));
    assert_eq!(tpu_poll_delay(true, 99), Duration::from_secs(60));

    assert_eq!(tpu_poll_delay(false, 0), Duration::from_secs(20));
    assert_eq!(tpu_poll_delay(false, 1), Duration::from_secs(40));
    assert_eq!(tpu_poll_delay(false, 2), Duration::from_secs(60));

    // Verify a live Mainnet TpuRelay stays idle (zero 1.6s spins) when no blasts arrive.
    #[derive(Default)]
    struct RpcCounts {
        cluster_nodes: AtomicUsize,
        slot: AtomicUsize,
        slot_leaders: AtomicUsize,
    }
    let counts = Arc::new(RpcCounts::default());
    let rpc_router = Router::new()
        .route(
            "/",
            post(
                |State(c): State<Arc<RpcCounts>>, Json(body): Json<Value>| async move {
                    let id = body.get("id").cloned().unwrap_or_else(|| json!(1));
                    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                    let result = match method {
                        "getClusterNodes" => {
                            c.cluster_nodes.fetch_add(1, Ordering::SeqCst);
                            json!([{
                                "pubkey": "Leader1111111111111111111111111111111111111",
                                "tpuQuic": "127.0.0.1:9001",
                                "tpuForwardsQuic": "127.0.0.1:9002"
                            }])
                        }
                        "getSlot" => {
                            c.slot.fetch_add(1, Ordering::SeqCst);
                            json!(1000u64)
                        }
                        "getSlotLeaders" => {
                            c.slot_leaders.fetch_add(1, Ordering::SeqCst);
                            json!(["Leader1111111111111111111111111111111111111"])
                        }
                        _ => Value::Null,
                    };
                    (
                        StatusCode::OK,
                        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                    )
                },
            ),
        )
        .with_state(Arc::clone(&counts));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, rpc_router).await;
    });

    let cfg = TpuConfig {
        mode: TpuMode::Mainnet {
            rpc_url: format!("http://{addr}"),
            confirm_mainnet_send: false,
            lookahead_slots: 8,
            prefer_forwards: false,
        },
        endpoints: 1,
        fanout: 1,
        ..TpuConfig::default()
    };
    let relay = TpuRelay::start(&cfg, None, Arc::new(TpuMetrics::default()))
        .await?
        .ok_or("expected mainnet TpuRelay")?;

    assert_eq!(counts.cluster_nodes.load(Ordering::SeqCst), 1);
    assert_eq!(counts.slot.load(Ordering::SeqCst), 1);
    assert_eq!(counts.slot_leaders.load(Ordering::SeqCst), 1);

    // Wait > 1.6s (old unconditional tick): idle relay must stay quiet (20s idle poll interval).
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert_eq!(counts.cluster_nodes.load(Ordering::SeqCst), 1);
    assert_eq!(counts.slot.load(Ordering::SeqCst), 1);
    assert_eq!(counts.slot_leaders.load(Ordering::SeqCst), 1);

    relay.shutdown();
    server_task.abort();
    Ok(())
}

#[test]
fn test_chunk_stage_store_scan_existing_uses_mtime_and_clamps_future() -> TestResult {
    use iq_sender::tx_filter::ChunkStageStore;
    use std::time::SystemTime;

    let tmp = tempfile::tempdir()?;
    let session_pda = bs58::encode([9u8; 32]).into_string();
    let session_dir = tmp.path().join(&session_pda);
    std::fs::create_dir_all(&session_dir)?;

    // 0.tx: stale on disk (mtime 20 min ago, past 15 min STAGE_STALE_TTL)
    let stale_path = session_dir.join("0.tx");
    {
        let file = std::fs::File::create(&stale_path)?;
        std::fs::write(&stale_path, b"stale-chunk-bytes")?;
        if let Some(old_time) = SystemTime::now().checked_sub(Duration::from_secs(20 * 60)) {
            file.set_modified(old_time)?;
        }
    }

    // 1.tx: fresh on disk (current mtime)
    let fresh_path = session_dir.join("1.tx");
    std::fs::write(&fresh_path, b"fresh-chunk-bytes")?;

    // 2.tx: future mtime (clock skew) must clamp safely to Instant::now() without panic or eviction
    let future_path = session_dir.join("2.tx");
    {
        let file = std::fs::File::create(&future_path)?;
        std::fs::write(&future_path, b"future-chunk-bytes")?;
        if let Some(future_time) = SystemTime::now().checked_add(Duration::from_secs(600)) {
            file.set_modified(future_time)?;
        }
    }

    // Open store at exact capacity (max_files = 3).
    let store = ChunkStageStore::open(tmp.path().to_path_buf(), 3, 1024 * 1024)?;
    assert_eq!(store.tracked_counts().0, 3);

    // Staging chunk 3 triggers reclaim: stale 0.tx expires and is deleted; fresh 1.tx & future 2.tx stay.
    let new_chunk = PostChunkPayload {
        user_bs58: bs58::encode([1u8; 32]).into_string(),
        session_pda_bs58: session_pda.clone(),
        index: 3,
        chunk: "new".to_string(),
    };
    let staged = store.stage_tx(&new_chunk, b"new-chunk-bytes")?;
    assert!(staged, "stale mtime file should be reclaimed to free quota");
    assert!(
        !stale_path.exists(),
        "stale 0.tx must be removed from disk on reclaim"
    );
    assert!(fresh_path.exists(), "fresh 1.tx must remain on disk");
    assert!(
        future_path.exists(),
        "future-clamped 2.tx must remain on disk"
    );
    assert!(session_dir.join("3.tx").exists());
    assert_eq!(store.tracked_counts().0, 3);
    Ok(())
}
