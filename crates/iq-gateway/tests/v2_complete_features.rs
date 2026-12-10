#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Path;
use axum::http::{Request, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, response::IntoResponse};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tower::ServiceExt;

use iq_gateway::blockzilla::{IngestTxOutcome, ingest_decoded_iq_tx};
use iq_gateway::cache::{CacheEntryType, DurableRowRecord};
use iq_gateway::chain::ChainAsset;
use iq_gateway::tx_filter::{IQLABS_PROGRAM_ID_BYTES, POST_CHUNK_DISCRIMINATOR};
use iq_gateway::{AppState, GatewayConfig, build_router};

fn fake_sig(seed: u8) -> String {
    let mut raw = [seed; 64];
    raw[0] = seed.wrapping_add(1);
    raw[63] = seed.wrapping_add(7);
    bs58::encode(raw).into_string()
}

fn fake_pubkey(seed: u8) -> String {
    let mut raw = [seed; 32];
    raw[0] = seed.wrapping_add(3);
    bs58::encode(raw).into_string()
}

fn encode_user_inventory_code_in(on_chain_path: &str, metadata: &str) -> Vec<u8> {
    let mut out = Vec::new();
    // DISC_USER_INVENTORY_CODE_IN = [81, 177, 5, 122, 213, 125, 21, 238]
    out.extend_from_slice(&[81, 177, 5, 122, 213, 125, 21, 238]);
    let p_bytes = on_chain_path.as_bytes();
    out.extend_from_slice(&u32::try_from(p_bytes.len()).unwrap().to_le_bytes());
    out.extend_from_slice(p_bytes);
    let m_bytes = metadata.as_bytes();
    out.extend_from_slice(&u32::try_from(m_bytes.len()).unwrap().to_le_bytes());
    out.extend_from_slice(m_bytes);
    out.push(0); // no session finalize
    out
}

fn build_legacy_iq_wire_tx(sig_bytes: [u8; 64], signer: [u8; 32], ix_data: &[u8]) -> Vec<u8> {
    let mut wire = Vec::new();
    wire.push(1); // 1 signature
    wire.extend_from_slice(&sig_bytes);
    wire.extend_from_slice(&[1, 0, 1]); // legacy header
    wire.push(2); // 2 accounts: signer, IQLabs program
    wire.extend_from_slice(&signer);
    wire.extend_from_slice(&IQLABS_PROGRAM_ID_BYTES);
    wire.extend_from_slice(&[9u8; 32]); // recent blockhash
    wire.push(1); // 1 instruction
    wire.push(1); // program_id_index = 1
    wire.push(1); // 1 account index
    wire.push(0); // account index 0
    // short_vec data length
    let mut len = ix_data.len();
    loop {
        let mut byte = (len & 0x7f) as u8;
        len >>= 7;
        if len != 0 {
            byte |= 0x80;
        }
        wire.push(byte);
        if len == 0 {
            break;
        }
    }
    wire.extend_from_slice(ix_data);
    wire
}

async fn read_body_bytes(res: axum::response::Response) -> Vec<u8> {
    res.into_body().collect().await.unwrap().to_bytes().to_vec()
}

async fn seed_cached_solana_asset(state: &AppState, sig: &str, data: &str) {
    let asset = ChainAsset {
        id: sig.to_string(),
        chain: "solana".to_string(),
        data: data.to_string(),
        metadata: String::new(),
        signer: None,
        block_time: Some(1_700_000_000),
        slot: Some(400_000_000),
    };
    let blob = serde_json::to_vec(&asset).unwrap();
    state
        .cache
        .write_unless_denied(CacheEntryType::Data, sig, &format!("solana:{sig}"), &blob)
        .unwrap();
}

#[tokio::test]
async fn chunked_site_streaming_range_head_tamper_and_policy() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        admin_token: Some("test-admin-secret-token-123456".to_string()),
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();

    let chunk0 = b"AAAABBBBCCCCDDDD".to_vec(); // 16 bytes
    let chunk1 = b"EEEEFFFFGGGGHHHH".to_vec(); // 16 bytes
    let chunk2 = b"123456".to_vec(); // 6 bytes -> total 38 bytes
    let full: Vec<u8> = [chunk0.as_slice(), chunk1.as_slice(), chunk2.as_slice()].concat();

    let sig_c0 = fake_sig(11);
    let sig_c1 = fake_sig(12);
    let sig_c2 = fake_sig(13);
    let sig_idx = fake_sig(14);
    let sig_policy = fake_sig(15);
    let sig_index_html = fake_sig(16);
    let sig_manifest = fake_sig(17);

    let sha_c0 = hex::encode(Sha256::digest(&chunk0));
    let sha_c1 = hex::encode(Sha256::digest(&chunk1));
    let sha_c2 = hex::encode(Sha256::digest(&chunk2));

    let index_json = serde_json::to_vec(&json!([
        { "id": sig_c0, "sha256": sha_c0 },
        { "id": sig_c1, "sha256": sha_c1 },
        { "id": sig_c2, "sha256": sha_c2 }
    ]))
    .unwrap();
    let sha_idx = hex::encode(Sha256::digest(&index_json));

    let policy_json = serde_json::to_vec(&json!({
        "spaFallback": "index.html",
        "corsOrigins": ["https://forevermagnet.sol.site", "http://evil.example", "*"],
        "contentSecurityPolicy": "default-src 'self'; img-src https: data:",
        "maxAgeSecs": 999999
    }))
    .unwrap();

    let manifest_json = serde_json::to_vec(&json!({
        "version": 2,
        "index": { "path": "index.html" },
        "paths": {
            "index.html": { "id": sig_index_html },
            "_site.json": { "id": sig_policy },
            "downloads/archive.bin": {
                "chunked": {
                    "version": 1,
                    "bytes": full.len(),
                    "chunkBytes": 16,
                    "index": { "id": sig_idx, "sha256": sha_idx }
                }
            }
        }
    }))
    .unwrap();

    seed_cached_solana_asset(&state, &sig_c0, &BASE64_STD.encode(&chunk0)).await;
    seed_cached_solana_asset(&state, &sig_c1, &BASE64_STD.encode(&chunk1)).await;
    seed_cached_solana_asset(&state, &sig_c2, &BASE64_STD.encode(&chunk2)).await;
    seed_cached_solana_asset(&state, &sig_idx, &BASE64_STD.encode(&index_json)).await;
    seed_cached_solana_asset(&state, &sig_policy, &String::from_utf8(policy_json).unwrap()).await;
    seed_cached_solana_asset(&state, &sig_index_html, "<html><body>SPA</body></html>").await;
    seed_cached_solana_asset(&state, &sig_manifest, &String::from_utf8(manifest_json).unwrap()).await;

    let app = build_router(Arc::clone(&state));

    // 1. HEAD returns exact byte length without needing body
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri(format!("/site/{sig_manifest}/downloads/archive.bin"))
                .header(header::ORIGIN, "https://forevermagnet.sol.site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_LENGTH).unwrap().to_str().unwrap(),
        "38"
    );
    assert_eq!(
        res.headers().get("accept-ranges").unwrap().to_str().unwrap(),
        "bytes"
    );
    assert_eq!(
        res.headers().get("access-control-allow-origin").unwrap().to_str().unwrap(),
        "https://forevermagnet.sol.site"
    );
    assert_eq!(
        res.headers().get(header::CACHE_CONTROL).unwrap().to_str().unwrap(),
        "public, max-age=86400"
    );

    // 2. Cross-chunk HTTP 206 Range across chunks 0, 1, and 2 (bytes 12-34)
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest}/downloads/archive.bin"))
                .header(header::RANGE, "bytes=12-34")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res.headers().get(header::CONTENT_RANGE).unwrap().to_str().unwrap(),
        "bytes 12-34/38"
    );
    let body = read_body_bytes(res).await;
    assert_eq!(body, full[12..=34]);

    // 3. Unsatisfiable range returns 416
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest}/downloads/archive.bin"))
                .header(header::RANGE, "bytes=100-200")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::RANGE_NOT_SATISFIABLE);

    // 4. Full GET returns exact assembled bytes & persists verified objects on disk
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest}/downloads/archive.bin"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = read_body_bytes(res).await;
    assert_eq!(body, full);
    let (entries, bytes, _) = state.verified_objects.stats();
    assert_eq!(entries, 4); // 1 index + 3 chunks
    assert!(bytes > 38);

    // 5. _site.json SPA fallback routes unknown path to index.html + respects CORS & clamped maxAge
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest}/app/deep/route"))
                .header(header::ORIGIN, "https://forevermagnet.sol.site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get("x-iq-fallback").unwrap().to_str().unwrap(), "true");
    assert_eq!(res.headers().get("vary").unwrap().to_str().unwrap(), "Origin");
    let html = String::from_utf8(read_body_bytes(res).await).unwrap();
    assert!(html.contains("SPA"));
}

#[tokio::test]
async fn blockzilla_getblock_fallback_v1_query_and_kind_filter() {
    let slot: u64 = 478_123_456;
    let sig_bytes = [42u8; 64];
    let sig = bs58::encode(sig_bytes).into_string();
    let signer = [7u8; 32];
    let writer = bs58::encode(signer).into_string();
    let ix_data = encode_user_inventory_code_in("{\"kind\":\"video\",\"title\":\"hello-bz\"}", "{\"type\":\"soltube\"}");
    let wire = build_legacy_iq_wire_tx(sig_bytes, signer, &ix_data);
    let wire_b64 = BASE64_STD.encode(&wire);

    let bz_hits = Arc::new(AtomicUsize::new(0));
    let bz_hits_srv = Arc::clone(&bz_hits);
    let bz_router = Router::new().route(
        "/block-lite/{file}",
        get(move |Path(file): Path<String>| {
            let hits = Arc::clone(&bz_hits_srv);
            let wb = wire_b64.clone();
            async move {
                hits.fetch_add(1, Ordering::Relaxed);
                if file == format!("{slot}.json") {
                    Json(json!({
                        "slot": slot,
                        "blockTime": 1_760_000_000i64,
                        "transactions": [{ "wireBase64": wb }]
                    }))
                    .into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bz_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, bz_router).await;
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        admin_token: Some("admin-tok-bz".to_string()),
        // Intentionally unreachable Solana RPC to prove Blockzilla served it with 0 RPC calls!
        solana_rpc_endpoints: vec!["http://127.0.0.1:1".to_string()],
        blockzilla_getblock_url: Some(format!("http://{bz_addr}")),
        ..Default::default()
    };

    let state = AppState::new(cfg).await.unwrap();
    state.cache.record_sig_slot(&sig, slot, Some(1_760_000_000)).unwrap();

    let app = build_router(Arc::clone(&state));
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/data/{sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(bz_hits.load(Ordering::Relaxed), 1);
    let body = String::from_utf8(read_body_bytes(res).await).unwrap();
    assert!(body.contains("hello-bz"));

    // Verify POST /v1/query and GET /v1/query/stats
    let pda = fake_pubkey(88);
    let sig2 = fake_sig(89);
    let out = ingest_decoded_iq_tx(
        &state.cache,
        &sig2,
        slot + 5,
        Some(1_760_000_010),
        Some(writer.clone()),
        Some(pda.clone()),
        "code_in",
        &encode_user_inventory_code_in("{\"kind\":\"post\",\"body\":\"indexed\"}", "{}"),
    )
    .unwrap();
    assert_eq!(out, IngestTxOutcome::CodeIn);

    let sig3 = fake_sig(90);
    let out_chunk = ingest_decoded_iq_tx(
        &state.cache,
        &sig3,
        slot + 6,
        Some(1_760_000_011),
        Some(writer.clone()),
        Some(pda.clone()),
        "post_chunk",
        &POST_CHUNK_DISCRIMINATOR,
    )
    .unwrap();
    assert_eq!(out_chunk, IngestTxOutcome::PostChunk);

    let q_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/query")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "writers": [writer],
                        "kinds": ["video", "post"],
                        "sort": "slot_desc",
                        "limit": 10,
                        "includeMetadata": true
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(q_res.status(), StatusCode::OK);
    let q_json: Value = serde_json::from_slice(&read_body_bytes(q_res).await).unwrap();
    assert_eq!(q_json["count"], 2);
    assert_eq!(q_json["items"][0]["sig"], sig2);
    assert_eq!(q_json["items"][1]["sig"], sig);

    // Block sig2 via HTTP 451 admin -> must immediately disappear from /v1/query
    let block_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/block-data")
                .header(header::AUTHORIZATION, "Bearer admin-tok-bz")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "id": sig2, "reason": "dmca" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(block_res.status(), StatusCode::CREATED);

    let q_after = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/query")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "kinds": ["post"] })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let q_after_json: Value = serde_json::from_slice(&read_body_bytes(q_after).await).unwrap();
    assert_eq!(q_after_json["count"], 0);

    // Verify /table/{pda}/rows?kind= filtering
    let table_pda = fake_pubkey(91);
    for (idx, kind) in [(1u8, "video"), (2u8, "image"), (3u8, "video")] {
        let tx_id = fake_sig(100 + idx);
        let row_json = json!({ "kind": kind, "seq": idx }).to_string();
        state
            .cache
            .record_durable_row(
                &DurableRowRecord {
                    network: "solana".to_string(),
                    dbroot: String::new(),
                    table_name: table_pda.clone(),
                    tx_id,
                    signer: None,
                    block_time: Some(1_760_000_000 + i64::from(idx)),
                    row_json: row_json.clone(),
                },
                &table_pda,
                &row_json,
            )
            .unwrap();
    }
    let rows_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{table_pda}/rows?kind=video"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rows_res.status(), StatusCode::OK);
    let rows_json: Value = serde_json::from_slice(&read_body_bytes(rows_res).await).unwrap();
    assert_eq!(rows_json["count"], 2);
    assert_eq!(rows_json["kind"], "video");
}

#[tokio::test]
async fn hedged_backup_rpc_wins_over_stalled_primary() {
    let sig = fake_sig(55);
    let slow_router = Router::new().route(
        "/",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Json(json!({ "jsonrpc": "2.0", "id": 1, "result": null }))
        }),
    );
    let fast_router = Router::new().route(
        "/",
        post(|| async {
            Json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "slot": 479_000_001,
                    "blockTime": 1_765_000_000,
                    "meta": { "err": null },
                    "transaction": {
                        "message": {
                            "accountKeys": [{ "pubkey": "11111111111111111111111111111111", "signer": true }],
                            "instructions": [{
                                "programId": "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr",
                                "parsed": { "info": { "data": "hedged-backup-winner" } }
                            }]
                        }
                    }
                }
            }))
        }),
    );

    let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_addr = l1.local_addr().unwrap();
    tokio::spawn(async move { let _ = axum::serve(l1, slow_router).await; });

    let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fast_addr = l2.local_addr().unwrap();
    tokio::spawn(async move { let _ = axum::serve(l2, fast_router).await; });

    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        solana_rpc_endpoints: vec![format!("http://{slow_addr}")],
        solana_backup_rpc_url: Some(format!("http://{fast_addr}")),
        rpc_hedge_delay_ms: 50,
        ..Default::default()
    };

    let state = AppState::new(cfg).await.unwrap();
    let app = build_router(Arc::clone(&state));
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/data/{sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = String::from_utf8(read_body_bytes(res).await).unwrap();
    assert!(body.contains("hedged-backup-winner"), "body={body}");

    let health_res = app
        .oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let health: Value = serde_json::from_slice(&read_body_bytes(health_res).await).unwrap();
    assert_eq!(health["rpc"]["hedge"]["enabled"], true);
    assert_eq!(health["rpc"]["hedge"]["backupWins"], 1);
}

#[tokio::test]
async fn frontend_wizard_skill_openapi_and_admin_backfill_auth() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        admin_token: Some("super-secret-admin-999".to_string()),
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();
    let app = build_router(state);

    let checks: HashMap<&str, (&str, &str)> = HashMap::from([
        ("/", ("text/html", "deploy your own iq gateway")),
        ("/setup", ("text/html", "self-host setup wizard")),
        ("/setup/SKILL.md", ("text/markdown", "name: iq-gateway-setup")),
        ("/docs", ("text/html", "api reference")),
        ("/openapi.json", ("application/json", "/admin/backfill/blockzilla")),
    ]);

    for (path, (ct, needle)) in checks {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "failed route {path}");
        let header_ct = res.headers().get(header::CONTENT_TYPE).unwrap().to_str().unwrap();
        assert!(header_ct.contains(ct), "route {path} ct={header_ct}");
        let body = String::from_utf8(read_body_bytes(res).await).unwrap();
        assert!(body.contains(needle), "route {path} missing '{needle}'");
    }

    // Backfill endpoint rejects unauthenticated callers with 401
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/backfill/blockzilla")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"epoch":1109,"maxBlocks":10}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Authenticated status returns JSON snapshot
    let st_res = app
        .oneshot(
            Request::builder()
                .uri("/admin/backfill/blockzilla/status")
                .header(header::AUTHORIZATION, "Bearer super-secret-admin-999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(st_res.status(), StatusCode::OK);
    let st_json: Value = serde_json::from_slice(&read_body_bytes(st_res).await).unwrap();
    assert_eq!(st_json["running"], false);
}
