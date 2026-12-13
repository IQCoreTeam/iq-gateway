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
    seed_asset_with_metadata(state, sig, data, "");
}

fn seed_asset_with_metadata(state: &AppState, sig: &str, data: &str, metadata: &str) {
    let asset = ChainAsset {
        id: sig.to_string(),
        chain: "solana".to_string(),
        data: data.to_string(),
        metadata: metadata.to_string(),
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

async fn block_site_object(app: &Router, id: &str) {
    let blocked = app
        .clone()
        .oneshot(
            Request::post("/admin/block-data")
                .header(
                    header::AUTHORIZATION,
                    "Bearer test-admin-secret-token-123456",
                )
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"id":id}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::CREATED);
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
    seed_cached_solana_asset(
        &state,
        &sig_policy,
        &String::from_utf8(policy_json).unwrap(),
    )
    .await;
    seed_cached_solana_asset(&state, &sig_index_html, "<html><body>SPA</body></html>").await;
    seed_cached_solana_asset(
        &state,
        &sig_manifest,
        &String::from_utf8(manifest_json).unwrap(),
    )
    .await;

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
        res.headers()
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap(),
        "38"
    );
    assert_eq!(
        res.headers()
            .get("accept-ranges")
            .unwrap()
            .to_str()
            .unwrap(),
        "bytes"
    );
    assert_eq!(
        res.headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        "https://forevermagnet.sol.site"
    );
    assert_eq!(
        res.headers()
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap(),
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
        res.headers()
            .get(header::CONTENT_RANGE)
            .unwrap()
            .to_str()
            .unwrap(),
        "bytes 12-34/38"
    );
    assert_eq!(
        res.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS],
        "Content-Range"
    );
    assert_eq!(
        res.headers()["content-digest"],
        iq_gateway::site::rfc9530_sha256_digest(&full[12..=34])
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
    assert_eq!(res.headers()[header::CONTENT_RANGE], "bytes */38");
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    assert!(
        !res.headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );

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
    assert_eq!(
        res.headers()["content-digest"],
        iq_gateway::site::rfc9530_sha256_digest(&full)
    );
    assert_eq!(
        res.headers()["repr-digest"],
        res.headers()["content-digest"]
    );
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
    assert_eq!(
        res.headers()
            .get("x-iq-fallback")
            .unwrap()
            .to_str()
            .unwrap(),
        "true"
    );
    assert_eq!(
        res.headers().get("vary").unwrap().to_str().unwrap(),
        "Origin"
    );
    let html = String::from_utf8(read_body_bytes(res).await).unwrap();
    assert!(html.contains("SPA"));

    block_site_object(&app, &sig_c1).await;
    let denied = app
        .oneshot(
            Request::get(format!("/site/{sig_manifest}/downloads/archive.bin"))
                .header(header::RANGE, "bytes=16-18")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    assert_eq!(denied.headers()[header::CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn chunked_site_streams_v6_payload_and_large_ranges_and_rejects_tamper() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::new(GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        admin_token: Some("test-admin-secret-token-123456".to_string()),
        ..Default::default()
    })
    .await
    .unwrap();
    let app = build_router(Arc::clone(&state));
    let block = vec![0x63; 256 * 1024];
    let tail = b"verified tail";
    let size = block.len() * 16 + tail.len();
    let first = fake_sig(41);
    let last = fake_sig(42);
    let bad = fake_sig(43);
    seed_cached_solana_asset(&state, &first, &BASE64_STD.encode(&block)).await;
    seed_cached_solana_asset(&state, &last, &BASE64_STD.encode(tail)).await;
    seed_cached_solana_asset(&state, &bad, &BASE64_STD.encode(b"modified tail")).await;
    let mut refs = vec![json!({"id": first, "sha256": hex::encode(Sha256::digest(&block))}); 16];
    refs.push(json!({"id": last, "sha256": hex::encode(Sha256::digest(tail))}));
    let make_index = |index, refs: &[Value]| {
        let bytes = serde_json::to_vec(refs).unwrap();
        let index_id = fake_sig(index);
        seed_asset_with_metadata(&state, &index_id, &BASE64_STD.encode(&bytes), "");
        json!({ "id": index_id, "sha256": hex::encode(Sha256::digest(bytes)) })
    };
    let make_site = |id, length: u64, index: Value| {
        let root = json!({
            "version": 6, "bytes": length,
            "paths": { "payload.bin": { "chunked": {
                "version": 1, "bytes": length, "chunkBytes": block.len(), "index": index
            }}}
        });
        let sig = fake_sig(id);
        seed_asset_with_metadata(
            &state,
            &sig,
            &BASE64_STD.encode(root.to_string()),
            r#"{"filename":"iqgit-blob:forever-magnet-manifest.json","filetype":"application/octet-stream"}"#,
        );
        format!("/site/{sig}/payload.bin")
    };
    let url = make_site(44, size as u64, make_index(45, &refs));
    let res = app
        .clone()
        .oneshot(Request::head(&url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_LENGTH], size.to_string());
    assert!(read_body_bytes(res).await.is_empty());
    assert_eq!(state.verified_objects.stats().0, 0);

    let res = app
        .clone()
        .oneshot(Request::get(&url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_LENGTH], size.to_string());
    assert!(!res.headers().contains_key("content-digest"));
    assert!(!res.headers().contains_key("repr-digest"));
    assert_eq!(state.verified_objects.stats().0, 2);
    let mut body = res.into_body();
    for _ in 0..16 {
        let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(frame.as_ref(), block);
    }
    assert_eq!(
        body.frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap()
            .as_ref(),
        tail
    );
    assert!(body.frame().await.is_none());
    assert_eq!(state.verified_objects.stats().0, 3);

    let res = app
        .clone()
        .oneshot(
            Request::get(&url)
                .header(header::RANGE, format!("bytes=7-{}", size - 3))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res.headers()[header::CONTENT_LENGTH],
        (size - 9).to_string()
    );
    assert_eq!(
        res.headers()[header::CONTENT_RANGE],
        format!("bytes 7-{}/{size}", size - 3)
    );
    assert_eq!(
        res.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS],
        "Content-Range"
    );
    let payload = read_body_bytes(res).await;
    assert_eq!(payload.len(), size - 9);
    assert!(payload[..16 * block.len() - 7].iter().all(|b| *b == 0x63));
    assert_eq!(&payload[16 * block.len() - 7..], &tail[..tail.len() - 2]);

    let page = make_index(61, &vec![refs[0].clone(); 128]);
    let group = make_index(62, &vec![page; 128]);
    let final_page = make_index(63, &refs[16..]);
    let final_group = make_index(64, &[final_page]);
    let root = make_index(65, &[group, final_group]);
    let boundary = 128 * 128 * block.len() as u64;
    let length = boundary + tail.len() as u64;
    let large_url = make_site(66, length, root);
    let res = app
        .clone()
        .oneshot(
            Request::get(&large_url)
                .header(header::RANGE, format!("bytes={}-", boundary - 5))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res.headers()[header::CONTENT_RANGE],
        format!("bytes {}-{}/{length}", boundary - 5, length - 1)
    );
    assert_eq!(
        read_body_bytes(res).await,
        [block[..5].as_ref(), tail].concat()
    );

    let res = app
        .clone()
        .oneshot(Request::get(&url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let mut body = res.into_body();
    assert!(body.frame().await.unwrap().is_ok());
    block_site_object(&app, &fake_sig(44)).await;
    assert!(body.frame().await.unwrap().is_err());

    refs.last_mut().unwrap()["id"] = json!(bad);
    let url = make_site(46, size as u64, make_index(47, &refs));
    let res = app
        .clone()
        .oneshot(
            Request::get(&url)
                .header(header::RANGE, "bytes=-8")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    let res = app
        .oneshot(
            Request::get(&url)
                .header(header::RANGE, format!("bytes={}-", 14 * block.len()))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    let mut body = res.into_body();
    for _ in 0..2 {
        assert_eq!(
            body.frame()
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap()
                .as_ref(),
            block
        );
    }
    assert!(body.frame().await.unwrap().is_err());
}

#[tokio::test]
async fn legacy_magnet_site_roots_require_recognized_metadata_and_verified_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::new(GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();
    let app = build_router(Arc::clone(&state));
    let sig = fake_sig(50);
    let bytes = b"legacy data";
    seed_asset_with_metadata(
        &state,
        &sig,
        &BASE64_STD.encode(bytes),
        r#"{"filename":"iqgit-blob:payload.bin","filetype":"application/octet-stream"}"#,
    );
    for (id, filename, filetype, status) in [
        (
            51,
            "forever-magnet-manifest.json",
            "text/plain",
            StatusCode::OK,
        ),
        (
            52,
            "forever-magnet-web-seed.json",
            "application/json",
            StatusCode::OK,
        ),
        (
            53,
            "forever-magnet-torrent-site.json",
            "application/json",
            StatusCode::OK,
        ),
        (
            54,
            "other.json",
            "application/json",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            55,
            "forever-magnet-manifest.json",
            "application/json",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let manifest = fake_sig(id);
        let path = if id == 53 {
            format!("{sig}.torrent")
        } else {
            "payload.bin".to_string()
        };
        let root = json!({ &path: {"txId": sig, "hash": hex::encode(Sha256::digest(bytes))} });
        let metadata = json!({"filename":filename,"filetype":filetype,"method":0});
        seed_asset_with_metadata(
            &state,
            &manifest,
            &BASE64_STD.encode(root.to_string()),
            &metadata.to_string(),
        );
        let res = app
            .clone()
            .oneshot(
                Request::get(format!("/site/{manifest}/{path}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), status);
        if status == StatusCode::OK {
            assert_eq!(read_body_bytes(res).await, bytes);
        }
    }
}

#[tokio::test]
async fn blockzilla_getblock_fallback_v1_query_and_kind_filter() {
    let slot: u64 = 478_123_456;
    let sig_bytes = [42u8; 64];
    let sig = bs58::encode(sig_bytes).into_string();
    let signer = [7u8; 32];
    let writer = bs58::encode(signer).into_string();
    let ix_data = encode_user_inventory_code_in(
        "{\"kind\":\"video\",\"title\":\"hello-bz\"}",
        "{\"type\":\"soltube\"}",
    );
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
    state
        .cache
        .record_sig_slot(&sig, slot, Some(1_760_000_000))
        .unwrap();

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
    tokio::spawn(async move {
        let _ = axum::serve(l1, slow_router).await;
    });

    let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fast_addr = l2.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l2, fast_router).await;
    });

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
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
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
        (
            "/setup/SKILL.md",
            ("text/markdown", "name: iq-gateway-setup"),
        ),
        ("/docs", ("text/html", "api reference")),
        (
            "/openapi.json",
            ("application/json", "/admin/backfill/blockzilla"),
        ),
    ]);

    for (path, (ct, needle)) in checks {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "failed route {path}");
        let header_ct = res
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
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

fn encode_borsh_string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&u32::try_from(s.len()).unwrap().to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn encode_db_code_in(on_chain_path: &str, metadata: &str, session_total: Option<u32>) -> Vec<u8> {
    let mut out = Vec::new();
    // DISC_DB_CODE_IN = [38, 100, 165, 242, 99, 137, 206, 108]
    out.extend_from_slice(&[38, 100, 165, 242, 99, 137, 206, 108]);
    // 2 leading byte fields: db_root_id, table_seed
    for field in [b"root32bytes".as_slice(), b"seed32bytes".as_slice()] {
        out.extend_from_slice(&u32::try_from(field.len()).unwrap().to_le_bytes());
        out.extend_from_slice(field);
    }
    encode_borsh_string(&mut out, on_chain_path);
    encode_borsh_string(&mut out, metadata);
    match session_total {
        Some(total) => {
            out.push(1);
            out.extend_from_slice(&13u64.to_le_bytes());
            out.extend_from_slice(&total.to_le_bytes());
        }
        None => out.push(0),
    }
    out
}

fn encode_user_inventory_code_in_session(
    on_chain_path: &str,
    metadata: &str,
    session_total: Option<u32>,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[81, 177, 5, 122, 213, 125, 21, 238]);
    encode_borsh_string(&mut out, on_chain_path);
    encode_borsh_string(&mut out, metadata);
    match session_total {
        Some(total) => {
            out.push(1);
            out.extend_from_slice(&13u64.to_le_bytes());
            out.extend_from_slice(&total.to_le_bytes());
        }
        None => out.push(0),
    }
    out
}

fn encode_post_chunk(index: u32, chunk: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&POST_CHUNK_DISCRIMINATOR);
    out.extend_from_slice(&index.to_le_bytes());
    encode_borsh_string(&mut out, chunk);
    out.push(0);
    out.push(0);
    out
}

fn encode_send_code(code: &str, before_tx: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&iq_gateway::tx_filter::SEND_CODE_DISCRIMINATOR);
    encode_borsh_string(&mut out, code);
    encode_borsh_string(&mut out, before_tx);
    out.push(0);
    out.push(0);
    out
}

fn make_rpc_iq_tx(slot: u64, writer: &str, accounts: Vec<String>, ix_bytes: &[u8]) -> Value {
    let mut account_keys = vec![json!({ "pubkey": writer, "signer": true, "writable": true })];
    for acct in &accounts {
        if acct != writer {
            account_keys.push(json!({ "pubkey": acct, "signer": false, "writable": false }));
        }
    }
    json!({
        "slot": slot,
        "blockTime": 1_796_840_000i64,
        "version": 1,
        "meta": { "err": null },
        "transaction": {
            "message": {
                "accountKeys": account_keys,
                "instructions": [{
                    "programId": iq_gateway::tx_filter::IQLABS_PROGRAM_ID_STR,
                    "accounts": accounts,
                    "data": bs58::encode(ix_bytes).into_string(),
                }]
            }
        }
    })
}

#[tokio::test]
async fn anchor_borsh_inline_send_code_session_pda_meta_and_zero_rpc_chunks() {
    use iq_gateway::tx_filter::{IQLABS_PROGRAM_ID_STR, SESSION_ACCOUNT_DISCRIMINATOR};

    let writer = fake_pubkey(201);
    let attacker = fake_pubkey(202);
    let inventory = fake_pubkey(203);
    let receiver = fake_pubkey(204);
    let table_pda = fake_pubkey(205);
    let session_rpc = fake_pubkey(206);
    let session_r2 = fake_pubkey(207);

    // 1. Inline user_inventory_code_in with metadata.data (PNG bytes)
    let inline_sig = fake_sig(210);
    let png_bytes: Vec<u8> = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
    let png_data_url = format!("data:image/png;base64,{}", BASE64_STD.encode(&png_bytes));
    let inline_meta = json!({
        "filename": "sprite.png",
        "filetype": "image/png",
        "data": png_data_url,
    })
    .to_string();
    let inline_tx = make_rpc_iq_tx(
        479_500_001,
        &writer,
        vec![
            writer.clone(),
            inventory.clone(),
            "11111111111111111111111111111111".to_string(),
            receiver.clone(),
            IQLABS_PROGRAM_ID_STR.to_string(),
            IQLABS_PROGRAM_ID_STR.to_string(),
        ],
        &encode_user_inventory_code_in_session("", &inline_meta, None),
    );

    // 2. db_code_in pointing to a 3-chunk send_code linked list (SolTube row with poster)
    let row_sig = fake_sig(211);
    let sc_genesis = fake_sig(212);
    let sc_mid = fake_sig(213);
    let sc_tail = fake_sig(214);
    let soltube_row = json!({
        "src": fake_sig(215),
        "title": "Pokemon: The First Movie (1998)",
        "poster": png_data_url,
        "dur": 5115,
    })
    .to_string();
    let p1 = &soltube_row[..40];
    let p2 = &soltube_row[40..90];
    let p3 = &soltube_row[90..];
    let db_row_meta = r#"{"filetype":"application/octet-stream","method":0,"filename":"16.bin","total_chunks":3}"#;
    let db_row_tx = make_rpc_iq_tx(
        479_500_002,
        &writer,
        vec![
            writer.clone(),
            inventory.clone(),
            "11111111111111111111111111111111".to_string(),
            receiver.clone(),
            IQLABS_PROGRAM_ID_STR.to_string(),
            IQLABS_PROGRAM_ID_STR.to_string(),
            fake_pubkey(208),
            table_pda.clone(),
        ],
        &encode_db_code_in(&sc_tail, db_row_meta, None),
    );
    let sc_tail_tx = make_rpc_iq_tx(
        479_500_000,
        &writer,
        vec![writer.clone(), fake_pubkey(209)],
        &encode_send_code(p3, &sc_mid),
    );
    let sc_mid_tx = make_rpc_iq_tx(
        479_499_999,
        &writer,
        vec![writer.clone(), fake_pubkey(209)],
        &encode_send_code(p2, &sc_genesis),
    );
    let sc_genesis_tx = make_rpc_iq_tx(
        479_499_998,
        &writer,
        vec![writer.clone(), fake_pubkey(209)],
        &encode_send_code(p1, "Genesis"),
    );

    // 2b. db_code_in pointing to a 2-chunk send_code chain where genesis hop is signed by attacker
    let spoofed_row_sig = fake_sig(216);
    let spoofed_sc_tail = fake_sig(217);
    let spoofed_sc_genesis = fake_sig(218);
    let spoofed_row_tx = make_rpc_iq_tx(
        479_500_003,
        &writer,
        vec![
            writer.clone(),
            inventory.clone(),
            "11111111111111111111111111111111".to_string(),
            receiver.clone(),
            IQLABS_PROGRAM_ID_STR.to_string(),
            IQLABS_PROGRAM_ID_STR.to_string(),
            fake_pubkey(208),
            table_pda.clone(),
        ],
        &encode_db_code_in(&spoofed_sc_tail, db_row_meta, None),
    );
    let spoofed_sc_tail_tx = make_rpc_iq_tx(
        479_499_997,
        &writer,
        vec![writer.clone(), fake_pubkey(209)],
        &encode_send_code("tail-by-writer", &spoofed_sc_genesis),
    );
    let spoofed_sc_genesis_tx = make_rpc_iq_tx(
        479_499_996,
        &attacker,
        vec![attacker.clone(), writer.clone(), fake_pubkey(209)],
        &encode_send_code("spoofed-by-attacker", "Genesis"),
    );

    // 3. Multi-chunk session_pda (3 chunks via RPC, with 1 forged attacker chunk and 1 failed tx)
    let session_src_sig = fake_sig(220);
    let mp4_bytes =
        b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2mp41moov-test-video-payload-1234567890"
            .to_vec();
    let mp4_sha256 = hex::encode(Sha256::digest(&mp4_bytes));
    let mp4_data_url = format!("data:video/mp4;base64,{}", BASE64_STD.encode(&mp4_bytes));
    let split1 = 29;
    let split2 = 61;
    let c0 = &mp4_data_url[..split1];
    let c1 = &mp4_data_url[split1..split2];
    let c2 = &mp4_data_url[split2..];

    let chunk0_sig = fake_sig(221);
    let chunk1_sig = fake_sig(222);
    let chunk2_sig = fake_sig(223);
    let attacker_chunk_sig = fake_sig(224);
    let failed_chunk_sig = fake_sig(225);

    let session_meta =
        r#"{"filetype":"video/mp4","method":0,"filename":"video.mp4","total_chunks":3}"#;
    let session_src_tx = make_rpc_iq_tx(
        479_500_010,
        &writer,
        vec![
            writer.clone(),
            inventory.clone(),
            "11111111111111111111111111111111".to_string(),
            receiver.clone(),
            session_rpc.clone(),
            IQLABS_PROGRAM_ID_STR.to_string(),
        ],
        &encode_user_inventory_code_in_session(&session_rpc, session_meta, Some(3)),
    );
    let chunk0_tx = make_rpc_iq_tx(
        479_500_005,
        &writer,
        vec![writer.clone(), session_rpc.clone()],
        &encode_post_chunk(0, c0),
    );
    let chunk1_tx = make_rpc_iq_tx(
        479_500_006,
        &writer,
        vec![writer.clone(), session_rpc.clone()],
        &encode_post_chunk(1, c1),
    );
    let chunk2_tx = make_rpc_iq_tx(
        479_500_007,
        &writer,
        vec![writer.clone(), session_rpc.clone()],
        &encode_post_chunk(2, c2),
    );
    let attacker_tx = make_rpc_iq_tx(
        479_500_008,
        &attacker,
        vec![attacker.clone(), session_rpc.clone()],
        &encode_post_chunk(1, "POISONED_DATA_SHOULD_BE_IGNORED"),
    );

    // 4. Multi-chunk session_pda pre-populated via Blockzilla R2 ingest (0 chunk RPC calls!)
    let r2_src_sig = fake_sig(230);
    let r2_src_tx = make_rpc_iq_tx(
        479_492_290,
        &writer,
        vec![
            writer.clone(),
            inventory.clone(),
            "11111111111111111111111111111111".to_string(),
            receiver.clone(),
            session_r2.clone(),
            IQLABS_PROGRAM_ID_STR.to_string(),
        ],
        &encode_user_inventory_code_in_session(&session_r2, session_meta, Some(3)),
    );

    let mut txs = HashMap::new();
    txs.insert(inline_sig.clone(), inline_tx);
    txs.insert(row_sig.clone(), db_row_tx);
    txs.insert(sc_tail.clone(), sc_tail_tx);
    txs.insert(sc_mid.clone(), sc_mid_tx);
    txs.insert(sc_genesis.clone(), sc_genesis_tx);
    txs.insert(spoofed_row_sig.clone(), spoofed_row_tx);
    txs.insert(spoofed_sc_tail.clone(), spoofed_sc_tail_tx);
    txs.insert(spoofed_sc_genesis.clone(), spoofed_sc_genesis_tx);
    txs.insert(session_src_sig.clone(), session_src_tx);
    txs.insert(chunk0_sig.clone(), chunk0_tx);
    txs.insert(chunk1_sig.clone(), chunk1_tx);
    txs.insert(chunk2_sig.clone(), chunk2_tx);
    txs.insert(attacker_chunk_sig.clone(), attacker_tx);
    txs.insert(r2_src_sig.clone(), r2_src_tx);

    let mut sigs_by_addr: HashMap<String, Value> = HashMap::new();
    // Out-of-order signatures + attacker tx + failed tx to prove strict ordering & filtering
    sigs_by_addr.insert(
        session_rpc.clone(),
        json!([
            { "signature": session_src_sig, "slot": 479_500_010, "err": null },
            { "signature": attacker_chunk_sig, "slot": 479_500_008, "err": null },
            { "signature": failed_chunk_sig, "slot": 479_500_008, "err": { "InstructionError": [0, "Custom"] } },
            { "signature": chunk2_sig, "slot": 479_500_007, "err": null },
            { "signature": chunk0_sig, "slot": 479_500_005, "err": null },
            { "signature": chunk1_sig, "slot": 479_500_006, "err": null },
        ]),
    );

    let get_tx_calls = Arc::new(AtomicUsize::new(0));
    let get_sigs_calls = Arc::new(AtomicUsize::new(0));
    let txs_arc = Arc::new(txs);
    let sigs_arc = Arc::new(sigs_by_addr);
    let get_tx_srv = Arc::clone(&get_tx_calls);
    let get_sigs_srv = Arc::clone(&get_sigs_calls);
    let mut session_acct_raw = Vec::new();
    session_acct_raw.extend_from_slice(&SESSION_ACCOUNT_DISCRIMINATOR);
    session_acct_raw.push(254);
    session_acct_raw.extend_from_slice(&3u32.to_le_bytes());
    session_acct_raw.push(1);
    let session_acct_b64 = BASE64_STD.encode(&session_acct_raw);

    let rpc_router = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let txs = Arc::clone(&txs_arc);
            let sigs = Arc::clone(&sigs_arc);
            let tx_counter = Arc::clone(&get_tx_srv);
            let sig_counter = Arc::clone(&get_sigs_srv);
            let acct_b64 = session_acct_b64.clone();
            async move {
                let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                let params = req.get("params").and_then(Value::as_array);
                let first = params
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let result = match method {
                    "getTransaction" => {
                        tx_counter.fetch_add(1, Ordering::SeqCst);
                        txs.get(first).cloned().unwrap_or(Value::Null)
                    }
                    "getSignaturesForAddress" => {
                        sig_counter.fetch_add(1, Ordering::SeqCst);
                        sigs.get(first).cloned().unwrap_or_else(|| json!([]))
                    }
                    "getAccountInfo" => json!({
                        "value": {
                            "owner": IQLABS_PROGRAM_ID_STR,
                            "data": [acct_b64, "base64"]
                        }
                    }),
                    _ => Value::Null,
                };
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, rpc_router).await;
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        admin_token: Some("anchor-test-admin".to_string()),
        solana_rpc_endpoints: vec![format!("http://{rpc_addr}")],
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();
    let app = build_router(Arc::clone(&state));

    // A. Inline user_inventory_code_in: /data, /meta, /img, /view, /media all return HTTP 200
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/data/{inline_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let inline_data_json: Value = serde_json::from_slice(&read_body_bytes(res).await).unwrap();
    assert_eq!(inline_data_json["data"], png_data_url);
    assert!(
        inline_data_json["metadata"]
            .as_str()
            .unwrap()
            .contains("sprite.png")
    );

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/meta/{inline_sig}.json"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let inline_meta_json: Value = serde_json::from_slice(&read_body_bytes(res).await).unwrap();
    assert_eq!(inline_meta_json["name"], "sprite");
    assert_eq!(inline_meta_json["metadata"]["filetype"], "image/png");

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/img/{inline_sig}.png"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(read_body_bytes(res).await, png_bytes);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/view/{inline_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{inline_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(read_body_bytes(res).await, png_bytes);

    // B. db_code_in + 3-chunk send_code linked list: /data, /meta, /img (poster unwrap), /notify
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/data/{row_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let row_data_json: Value = serde_json::from_slice(&read_body_bytes(res).await).unwrap();
    assert_eq!(row_data_json["data"], soltube_row);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/img/{row_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(read_body_bytes(res).await, png_bytes);

    let notify_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/table/{table_pda}/notify"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "txSignature": row_sig })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(notify_res.status(), StatusCode::OK);
    let notify_json: Value = serde_json::from_slice(&read_body_bytes(notify_res).await).unwrap();
    assert_eq!(notify_json["cached"], true);

    // B2. send_code chain with mismatched-signer hop must be rejected as 404 (anti-poisoning parity #41)
    let spoofed_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/data/{spoofed_row_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(spoofed_res.status(), StatusCode::NOT_FOUND);

    // C. Multi-chunk session_pda: /meta takes ONLY 1 getTransaction RPC call (0 chunk fetches!)
    get_tx_calls.store(0, Ordering::SeqCst);
    get_sigs_calls.store(0, Ordering::SeqCst);
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/meta/{session_src_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(get_tx_calls.load(Ordering::SeqCst), 1);
    assert_eq!(get_sigs_calls.load(Ordering::SeqCst), 0);
    let meta_json: Value = serde_json::from_slice(&read_body_bytes(res).await).unwrap();
    assert_eq!(meta_json["name"], "video");
    assert_eq!(meta_json["metadata"]["filename"], "video.mp4");
    assert_eq!(meta_json["metadata"]["total_chunks"], 3);

    // D. Multi-chunk session_pda via RPC: /media streams O(1) RAM, rejects attacker & failed chunk, serves 206!
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{session_src_sig}"))
                .header(header::RANGE, "bytes=0-15")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res.headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "video/mp4"
    );
    assert_eq!(read_body_bytes(res).await, mp4_bytes[..16]);

    let full_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{session_src_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(full_res.status(), StatusCode::OK);
    assert_eq!(
        full_res
            .headers()
            .get("x-iq-digest")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("sha256={mp4_sha256}")
    );
    assert_eq!(read_body_bytes(full_res).await, mp4_bytes);

    // E. Blockzilla R2 pre-indexed post_chunk fast path: 0 getSignaturesForAddress & 0 chunk RPC reads!
    for (idx, text) in [(0u32, c0), (1u32, c1), (2u32, c2)] {
        let out = ingest_decoded_iq_tx(
            &state.cache,
            &fake_sig(231 + u8::try_from(idx).unwrap()),
            479_492_000 + u64::from(idx),
            None,
            Some(writer.clone()),
            Some(session_r2.clone()),
            "post_chunk",
            &encode_post_chunk(idx, text),
        )
        .unwrap();
        assert_eq!(out, IngestTxOutcome::PostChunk);
    }

    get_tx_calls.store(0, Ordering::SeqCst);
    get_sigs_calls.store(0, Ordering::SeqCst);
    let r2_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{r2_src_sig}"))
                .header(header::RANGE, "bytes=4-19")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2_res.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(read_body_bytes(r2_res).await, mp4_bytes[4..20]);
    // ONLY 1 getTransaction(r2_src_sig), ZERO getSignaturesForAddress, ZERO chunk getTransaction!
    assert_eq!(get_tx_calls.load(Ordering::SeqCst), 1);
    assert_eq!(get_sigs_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn hedged_backup_null_does_not_cancel_archival_primary() {
    let sig = fake_sig(61);
    let archival_primary = Router::new().route(
        "/",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(120)).await;
            Json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "slot": 380_000_001,
                    "blockTime": 1_750_000_000,
                    "meta": { "err": null },
                    "transaction": {
                        "message": {
                            "accountKeys": [{ "pubkey": "11111111111111111111111111111111", "signer": true }],
                            "instructions": [{
                                "programId": "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr",
                                "parsed": { "info": { "data": "historical-primary-payload" } }
                            }]
                        }
                    }
                }
            }))
        }),
    );
    let pruned_backup = Router::new().route(
        "/",
        post(|| async { Json(json!({ "jsonrpc": "2.0", "id": 1, "result": null })) }),
    );

    let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = l1.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l1, archival_primary).await;
    });

    let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backup_addr = l2.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l2, pruned_backup).await;
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        solana_rpc_endpoints: vec![format!("http://{primary_addr}")],
        solana_backup_rpc_url: Some(format!("http://{backup_addr}")),
        rpc_hedge_delay_ms: 25,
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
    assert!(body.contains("historical-primary-payload"), "body={body}");

    let health_res = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let health: Value = serde_json::from_slice(&read_body_bytes(health_res).await).unwrap();
    assert_eq!(health["rpc"]["hedge"]["enabled"], true);
    assert_eq!(health["rpc"]["hedge"]["backupWins"], 0);
}

#[tokio::test]
async fn site_root_trailing_slash_get_and_head_match_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();

    let sig_index = fake_sig(71);
    let sig_manifest = fake_sig(72);
    let html_body = "<!doctype html><html><body><h1>Trailing Slash OK</h1></body></html>";
    let manifest_json = serde_json::to_vec(&json!({
        "version": 2,
        "index": { "path": "index.html" },
        "paths": {
            "index.html": { "id": sig_index }
        }
    }))
    .unwrap();

    seed_cached_solana_asset(&state, &sig_index, html_body).await;
    seed_cached_solana_asset(
        &state,
        &sig_manifest,
        &String::from_utf8(manifest_json).unwrap(),
    )
    .await;

    let app = build_router(Arc::clone(&state));

    for uri in [
        format!("/site/{sig_manifest}"),
        format!("/site/{sig_manifest}/"),
    ] {
        let get_res = app
            .clone()
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(get_res.status(), StatusCode::OK, "GET failed for {uri}");
        let body = String::from_utf8(read_body_bytes(get_res).await).unwrap();
        assert!(
            body.contains("Trailing Slash OK"),
            "GET body mismatch for {uri}"
        );

        let head_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri(&uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head_res.status(), StatusCode::OK, "HEAD failed for {uri}");
    }
}

#[tokio::test]
async fn media_octet_stream_512_mib_config_and_range_206() {
    assert_eq!(iq_gateway::config::parse_media_mib("512"), Some(512));

    let sig_gguf = fake_sig(79);
    let mut payload = b"GGUF\x03\x00\x00\x00".to_vec();
    payload.extend_from_slice(&[0x5Au8; 4096]);
    let data_url = format!(
        "data:application/octet-stream;name=model.gguf;base64,{}",
        BASE64_STD.encode(&payload)
    );
    let data_url_for_rpc = data_url.clone();
    let rpc_router = Router::new().route(
        "/",
        post(move || {
            let body = data_url_for_rpc.clone();
            async move {
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "slot": 479_668_255,
                        "blockTime": 1_765_000_000,
                        "meta": { "err": null },
                        "transaction": {
                            "message": {
                                "accountKeys": [{ "pubkey": "11111111111111111111111111111111", "signer": true }],
                                "instructions": [{
                                    "programId": "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr",
                                    "parsed": { "info": { "data": body } }
                                }]
                            }
                        }
                    }
                }))
            }
        }),
    );
    let l_rpc = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_addr = l_rpc.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l_rpc, rpc_router).await;
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        max_media_mib: 512,
        solana_rpc_endpoints: vec![format!("http://{rpc_addr}")],
        ..Default::default()
    };
    assert_eq!(cfg.effective_max_media_mib(), 512);
    assert_eq!(cfg.max_media_bytes(), 512 * 1024 * 1024);

    let state = AppState::new(cfg).await.unwrap();
    let app = build_router(Arc::clone(&state));
    let health_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let health: Value = serde_json::from_slice(&read_body_bytes(health_res).await).unwrap();
    assert_eq!(health["media"]["maxMediaMib"], 512);

    let range_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{sig_gguf}"))
                .header(header::RANGE, "bytes=0-1023")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(range_res.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        range_res
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "application/octet-stream"
    );
    assert!(range_res.headers().get("repr-digest").is_some());
    assert_eq!(
        range_res
            .headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        "*"
    );
    assert_eq!(
        range_res
            .headers()
            .get("x-content-type-options")
            .unwrap()
            .to_str()
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        range_res
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap(),
        "default-src 'none'; sandbox"
    );
    assert_eq!(read_body_bytes(range_res).await, payload[..1024]);
}

#[tokio::test]
async fn iqgit_blob_site_handler_decodes_base64_payloads() {
    use iq_gateway::cache::CacheEntryType;
    use iq_gateway::chain::{ChainAsset, decode_asset_bytes_with_metadata};

    let html = b"<!doctype html><html><body><h1>IQ Git Pages</h1></body></html>";
    let encoded_html = BASE64_STD.encode(html);
    assert!(encoded_html.starts_with("PCFkb2N0eXBl"));
    let blob_meta =
        r#"{"filename":"iqgit-blob:index.html","filetype":"application/octet-stream","method":0}"#;

    assert_eq!(
        decode_asset_bytes_with_metadata(&encoded_html, Some(blob_meta)).unwrap(),
        html
    );
    assert_eq!(
        decode_asset_bytes_with_metadata("plain text", None).unwrap(),
        b"plain text"
    );
    assert!(decode_asset_bytes_with_metadata("not base64!", Some(blob_meta)).is_err());

    let dir = tempfile::tempdir().unwrap();
    let state = AppState::new(GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();

    let sig_manifest = fake_sig(81);
    let sig_index = fake_sig(82);

    let index_asset = ChainAsset {
        id: sig_index.clone(),
        chain: "solana".to_string(),
        data: encoded_html,
        metadata: blob_meta.to_string(),
        signer: None,
        block_time: Some(1_765_000_000),
        slot: Some(479_668_300),
    };
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Data,
            &sig_index,
            &format!("solana:{sig_index}"),
            &serde_json::to_vec(&index_asset).unwrap(),
        )
        .unwrap();

    let manifest_asset = ChainAsset {
        id: sig_manifest.clone(),
        chain: "solana".to_string(),
        data: json!({
            "version": 1,
            "files": {
                "index.html": { "id": sig_index }
            }
        })
        .to_string(),
        metadata: "{}".to_string(),
        signer: None,
        block_time: Some(1_765_000_000),
        slot: Some(479_668_301),
    };
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Data,
            &sig_manifest,
            &format!("solana:{sig_manifest}"),
            &serde_json::to_vec(&manifest_asset).unwrap(),
        )
        .unwrap();

    let app = build_router(Arc::clone(&state));
    let res = app
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest}/index.html"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "text/html; charset=utf-8"
    );
    assert_eq!(read_body_bytes(res).await, html);
}

#[test]
fn max_media_mib_zero_unlimited_up_to_max_cache_size() {
    assert_eq!(iq_gateway::config::parse_media_mib("0"), Some(0));
    assert_eq!(iq_gateway::config::parse_media_mib("4096"), Some(4096));

    let default_cfg = GatewayConfig::default();
    assert_eq!(default_cfg.effective_max_media_mib(), 100);

    let unlimited_50gib = GatewayConfig {
        max_media_mib: 0,
        max_cache_bytes: 50 * 1024 * 1024 * 1024,
        ..Default::default()
    };
    assert_eq!(unlimited_50gib.effective_max_media_mib(), 50 * 1024);
    assert_eq!(unlimited_50gib.max_media_bytes(), 50 * 1024 * 1024 * 1024);

    let explicit_4gib = GatewayConfig {
        max_media_mib: 4096,
        ..Default::default()
    };
    assert_eq!(explicit_4gib.effective_max_media_mib(), 4096);
    assert_eq!(explicit_4gib.max_media_bytes(), 4096 * 1024 * 1024);
}

#[test]
fn stage_store_high_chunk_index_limits_and_throttled_reclaim() {
    use iq_gateway::config::{DEFAULT_STAGE_MAX_BYTES, DEFAULT_STAGE_MAX_FILES};
    use iq_gateway::tx_filter::{ChunkStageStore, MAX_STAGED_CHUNK_INDEX, PostChunkPayload};

    assert_eq!(MAX_STAGED_CHUNK_INDEX, 1_000_000);
    assert_eq!(DEFAULT_STAGE_MAX_FILES, 500_000);
    assert_eq!(DEFAULT_STAGE_MAX_BYTES, 4 * 1024 * 1024 * 1024);

    let tmp = tempfile::tempdir().unwrap();
    let store = ChunkStageStore::open(tmp.path().to_path_buf(), 2, 1024 * 1024).unwrap();
    let session = "11111111111111111111111111111111".to_string();
    let raw = vec![0xABu8; 64];

    let mk = |index: u32| PostChunkPayload {
        session_pda_bs58: session.clone(),
        index,
        user_bs58: session.clone(),
        chunk: "abc".to_string(),
    };

    // Accepts chunk indices well above the old 100_000 cap (e.g. 250_000 for 0.8B+ LLMs)
    assert!(store.stage_tx(&mk(250_000), &raw).unwrap());
    assert!(store.stage_tx(&mk(250_001), &raw).unwrap());
    assert_eq!(store.tracked_counts().0, 2);

    // Store is full: first attempt triggers reclaim (still full -> false)
    assert!(!store.stage_tx(&mk(250_002), &raw).unwrap());

    // Remove one file on disk; immediate next attempt should fast-return false due to 30s reclaim throttle
    std::fs::remove_file(tmp.path().join(&session).join("250000.tx")).unwrap();
    assert!(!store.stage_tx(&mk(250_002), &raw).unwrap());

    // Rejects index >= MAX_STAGED_CHUNK_INDEX
    assert!(!store.stage_tx(&mk(MAX_STAGED_CHUNK_INDEX), &raw).unwrap());
}

#[tokio::test]
async fn iqgit_blob_site_sha256_verifies_raw_utf8_and_fails_closed_on_tamper() {
    use iq_gateway::cache::CacheEntryType;
    use iq_gateway::chain::ChainAsset;
    use sha2::{Digest, Sha256};

    let html = b"<!doctype html><html><body><h1>IQ Git Pages Verified</h1></body></html>";
    let encoded_html = BASE64_STD.encode(html);
    let raw_blob_sha256 = hex::encode(Sha256::digest(encoded_html.as_bytes()));
    let blob_meta =
        r#"{"filename":"iqgit-blob:index.html","filetype":"application/octet-stream","method":0}"#;

    let dir = tempfile::tempdir().unwrap();
    let state = AppState::new(GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        ..Default::default()
    })
    .await
    .unwrap();

    let sig_manifest_ok = fake_sig(91);
    let sig_manifest_tampered = fake_sig(92);
    let sig_index = fake_sig(93);

    let index_asset = ChainAsset {
        id: sig_index.clone(),
        chain: "solana".to_string(),
        data: encoded_html,
        metadata: blob_meta.to_string(),
        signer: None,
        block_time: Some(1_765_000_000),
        slot: Some(479_668_300),
    };
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Data,
            &sig_index,
            &format!("solana:{sig_index}"),
            &serde_json::to_vec(&index_asset).unwrap(),
        )
        .unwrap();

    // 1. IQ Git Pages tree format: `{"index.html": {"txId": ..., "hash": sha256(raw_stored_blob_utf8)}}`
    let manifest_ok = ChainAsset {
        id: sig_manifest_ok.clone(),
        chain: "solana".to_string(),
        data: json!({
            "index.html": { "txId": sig_index, "hash": raw_blob_sha256 }
        })
        .to_string(),
        metadata: "{}".to_string(),
        signer: None,
        block_time: Some(1_765_000_000),
        slot: Some(479_668_301),
    };
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Data,
            &sig_manifest_ok,
            &format!("solana:{sig_manifest_ok}"),
            &serde_json::to_vec(&manifest_ok).unwrap(),
        )
        .unwrap();

    // 2. Tampered hash in tree -> MUST still fail closed with HTTP 422!
    let manifest_bad = ChainAsset {
        id: sig_manifest_tampered.clone(),
        chain: "solana".to_string(),
        data: json!({
            "index.html": { "txId": sig_index, "hash": "0".repeat(64) }
        })
        .to_string(),
        metadata: "{}".to_string(),
        signer: None,
        block_time: Some(1_765_000_000),
        slot: Some(479_668_302),
    };
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Data,
            &sig_manifest_tampered,
            &format!("solana:{sig_manifest_tampered}"),
            &serde_json::to_vec(&manifest_bad).unwrap(),
        )
        .unwrap();

    let app = build_router(Arc::clone(&state));
    let res_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_ok}/"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_ok.status(), StatusCode::OK);
    assert_eq!(read_body_bytes(res_ok).await, html);

    let res_bad = app
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_tampered}/"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[test]
fn sns_v2_pda_and_host_label_extraction_match_mainnet() {
    use iq_gateway::chain::{
        derive_sns_domain_pda, derive_sns_txt_v2_pda, extract_sns_tree_sig,
        parse_sns_txt_v2_account_data,
    };
    use iq_gateway::routes::extract_sns_host_label;

    let weights_dom = bs58::encode(derive_sns_domain_pda("weights").unwrap()).into_string();
    assert_eq!(weights_dom, "7sDACJ9z2oiXcm6maJeD1R2Fgf1yZXo4kVRaorW8b4Az");
    assert_eq!(
        derive_sns_txt_v2_pda("weights").unwrap(),
        "5Joacsh1xzsGhk9ZqNV4fJK6Mf2Pa62UcSaAYYXSYerp"
    );
    let fm_dom = bs58::encode(derive_sns_domain_pda("forevermagnet").unwrap()).into_string();
    assert_eq!(fm_dom, "9Lg24ZTmnLvUyHjKGfS5UueeHjrRWBsyfVezQBFUedsv");

    let tree_sig =
        "XwF9AGvuWUKksKjQiyJqUinD8s12mTGRMsMMKv1SEEraQk3N4JkvMAoghRkkYkjSfatqVkPYvWgc7kRSJL7AP3R";
    let raw_txt = format!("{tree_sig}-");
    let mut raw = vec![0u8; 104];
    raw[100..104].copy_from_slice(&(raw_txt.len() as u32).to_le_bytes());
    raw.extend_from_slice(raw_txt.as_bytes());
    let parsed = parse_sns_txt_v2_account_data(&raw).unwrap();
    assert_eq!(parsed, raw_txt);
    assert_eq!(extract_sns_tree_sig(&parsed).as_deref(), Some(tree_sig));

    assert_eq!(
        extract_sns_host_label(Some("weights.solanainternet.com")),
        Some("weights".to_string())
    );
    assert_eq!(
        extract_sns_host_label(Some("forevermagnet.sol.site:443")),
        Some("forevermagnet".to_string())
    );
    assert_eq!(
        extract_sns_host_label(Some("gateway.solanainternet.com")),
        None
    );
    assert_eq!(extract_sns_host_label(Some("www.solanainternet.com")), None);
    assert_eq!(extract_sns_host_label(Some("sns.solanainternet.com")), None);
    assert_eq!(
        extract_sns_host_label(Some("staging.solanainternet.com")),
        None
    );
    assert_eq!(extract_sns_host_label(Some("localhost:3000")), None);
}

#[tokio::test]
async fn sns_tls_check_allows_valid_pointers_and_allowlist_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();

    let fm_sig = fake_sig(41);
    let weights_sig = fake_sig(42);
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Sns,
            "forevermagnet",
            "solana:sns:txt:forevermagnet",
            fm_sig.as_bytes(),
        )
        .unwrap();
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Sns,
            "weights",
            "solana:sns:txt:weights",
            weights_sig.as_bytes(),
        )
        .unwrap();
    state
        .cache
        .record_permanent_miss(CacheEntryType::Sns, "solana:sns:txt:missingname");

    let app = build_router(Arc::clone(&state));

    // Valid .sol.site with cached/on-chain pointer -> 200 OK
    for domain in [
        "forevermagnet.sol.site",
        "weights.sol.site",
        "FOREVERMAGNET.SOL.SITE.",
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/sns/tls-check?domain={domain}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "expected 200 for {domain}");
    }

    // Static allowlist -> 200 OK
    for domain in [
        "sns.solanainternet.com",
        "gateway.solanainternet.com",
        "weights.solanainternet.com",
        "forevermagnet.solanainternet.com",
        "staging.solanainternet.com",
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/sns/tls-check?domain={domain}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "expected 200 for {domain}");
    }

    // Missing pointer, foreign domains, deep subdomains -> 403 Forbidden
    for domain in [
        "missingname.sol.site",
        "evil.com",
        "a.b.sol.site",
        "sol.site",
        "other.solanainternet.com",
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/sns/tls-check?domain={domain}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::FORBIDDEN,
            "expected 403 for {domain}"
        );
    }

    // Ports, slashes, invalid DNS chars, missing query -> 400 Bad Request
    for uri in [
        "/sns/tls-check",
        "/sns/tls-check?domain=",
        "/sns/tls-check?domain=forevermagnet.sol.site:443",
        "/sns/tls-check?domain=evil.com/path",
        "/sns/tls-check?domain=-bad.sol.site",
        "/sns/tls-check?domain=bad..sol.site",
    ] {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for {uri}"
        );
    }
}

#[tokio::test]
async fn sns_host_and_x_forwarded_host_site_routing_and_gateway_bypass() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();

    let fm_tree = fake_sig(51);
    let fm_index = fake_sig(52);
    let fm_html = "<!doctype html><html><body>ForeverMagnet SPA</body></html>";
    let fm_manifest = serde_json::to_string(&json!({
        "index": { "path": "index.html" },
        "paths": {
            "index.html": { "id": fm_index, "sha256": hex::encode(Sha256::digest(fm_html.as_bytes())) }
        }
    }))
    .unwrap();

    let weights_tree = fake_sig(53);
    let weights_index = fake_sig(54);
    let weights_js_sig = fake_sig(55);
    let weights_html = "<!doctype html><html><body>Weights Site</body></html>";
    let weights_js = "console.log('weights');";
    let weights_manifest = serde_json::to_string(&json!({
        "index": { "path": "index.html" },
        "paths": {
            "index.html": { "id": weights_index, "sha256": hex::encode(Sha256::digest(weights_html.as_bytes())) },
            "app.js": { "id": weights_js_sig, "sha256": hex::encode(Sha256::digest(weights_js.as_bytes())) }
        }
    }))
    .unwrap();

    state
        .cache
        .write_unless_denied(
            CacheEntryType::Sns,
            "forevermagnet",
            "solana:sns:txt:forevermagnet",
            fm_tree.as_bytes(),
        )
        .unwrap();
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Sns,
            "weights",
            "solana:sns:txt:weights",
            weights_tree.as_bytes(),
        )
        .unwrap();

    seed_cached_solana_asset(&state, &fm_tree, &fm_manifest).await;
    seed_cached_solana_asset(&state, &fm_index, fm_html).await;
    seed_cached_solana_asset(&state, &weights_tree, &weights_manifest).await;
    seed_cached_solana_asset(&state, &weights_index, weights_html).await;
    seed_cached_solana_asset(&state, &weights_js_sig, weights_js).await;

    let app = build_router(Arc::clone(&state));

    // 1. Direct Host: forevermagnet.sol.site root
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::HOST, "forevermagnet.sol.site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get("x-iq-verified").unwrap(), "true");
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/html; charset=utf-8"
    );
    assert!(res.headers().contains_key(header::CACHE_CONTROL));
    assert_eq!(read_body_bytes(res).await, fm_html.as_bytes());

    // 2. SPA fallback on forevermagnet.sol.site
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dashboard/settings")
                .header(header::HOST, "forevermagnet.sol.site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get("x-iq-verified").unwrap(), "true");
    assert_eq!(res.headers().get("x-iq-fallback").unwrap(), "true");
    assert_eq!(read_body_bytes(res).await, fm_html.as_bytes());

    // 3. Asset serving on weights.sol.site
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/app.js")
                .header(header::HOST, "weights.sol.site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get("x-iq-verified").unwrap(), "true");
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/javascript; charset=utf-8"
    );
    assert_eq!(read_body_bytes(res).await, weights_js.as_bytes());

    // 4. Proxied via Caddy / reverse proxy with X-Forwarded-Host and X-IQ-Host
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::HOST, "iq-gateway:8080")
                .header("x-forwarded-host", "forevermagnet.sol.site, proxy.internal")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get("x-iq-verified").unwrap(), "true");
    assert_eq!(read_body_bytes(res).await, fm_html.as_bytes());

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::HOST, "sns.solanainternet.com")
                .header("x-forwarded-host", "sns.solanainternet.com")
                .header("x-iq-host", "weights.sol.site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get("x-iq-verified").unwrap(), "true");
    assert_eq!(read_body_bytes(res).await, weights_html.as_bytes());

    // 5. Gateway API endpoints stay intact on sns.solanainternet.com & gateway.solanainternet.com
    for host in [
        "sns.solanainternet.com",
        "gateway.solanainternet.com",
        "staging.solanainternet.com",
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header(header::HOST, host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "expected 200 /health on {host}"
        );
        let body: Value = serde_json::from_slice(&read_body_bytes(res).await).unwrap();
        assert_eq!(body["status"], "ok");
    }

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sns/tls-check?domain=weights.solanainternet.com")
                .header(header::HOST, "sns.solanainternet.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn table_index_returns_signatures_total_cached_and_rows() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();
    let app = build_router(Arc::clone(&state));

    let table_pda = fake_pubkey(201);
    let sig1 = fake_sig(211);
    let sig2 = fake_sig(212);
    let sig3 = fake_sig(213);

    for (tx_id, block_time, kind, seq) in [
        (sig1.clone(), 1_796_000_100i64, "video", 1u8),
        (sig2.clone(), 1_796_000_200i64, "image", 2u8),
        (sig3.clone(), 1_796_000_300i64, "video", 3u8),
    ] {
        let row_json = json!({
            "__txSignature": tx_id,
            "__blockTime": block_time,
            "kind": kind,
            "seq": seq,
        })
        .to_string();
        state
            .cache
            .record_durable_row(
                &DurableRowRecord {
                    network: "solana".to_string(),
                    dbroot: String::new(),
                    table_name: table_pda.clone(),
                    tx_id,
                    signer: None,
                    block_time: Some(block_time),
                    row_json: row_json.clone(),
                },
                &table_pda,
                &row_json,
            )
            .unwrap();
    }

    // 1. Default GET /table/{pda}/index returns signatures (newest-first), total, cached, and rows
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{table_pda}/index"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&read_body_bytes(res).await).unwrap();
    assert_eq!(body["tablePda"], table_pda);
    assert_eq!(body["cached"], true);
    assert_eq!(body["total"], 3);
    assert_eq!(body["count"], 3);
    assert_eq!(body["limit"], 100);
    let sigs: Vec<String> = body["signatures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(sigs, vec![sig3.clone(), sig2.clone(), sig1.clone()]);
    assert!(
        sigs.iter()
            .all(|s| iq_gateway::config::is_valid_solana_signature(s))
    );
    let rows = body["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["seq"], 3);
    assert_eq!(rows[2]["seq"], 1);

    // 2. Limit query parameter truncates newest-first
    let res_lim = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{table_pda}/index?limit=2"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_lim.status(), StatusCode::OK);
    let lim_body: Value = serde_json::from_slice(&read_body_bytes(res_lim).await).unwrap();
    assert_eq!(lim_body["total"], 2);
    assert_eq!(lim_body["limit"], 2);
    assert_eq!(lim_body["signatures"], json!([sig3.clone(), sig2.clone()]));

    // 3. Kind filter applies consistently to signatures and rows
    let res_kind = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{table_pda}/index?kind=video"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_kind.status(), StatusCode::OK);
    let kind_body: Value = serde_json::from_slice(&read_body_bytes(res_kind).await).unwrap();
    assert_eq!(kind_body["total"], 2);
    assert_eq!(kind_body["count"], 2);
    assert_eq!(kind_body["signatures"], json!([sig3.clone(), sig1.clone()]));

    // 4. ?fresh=1 bypasses cached page blob and reflects newly recorded durable rows
    let sig4 = fake_sig(214);
    let row4 = json!({
        "__txSignature": sig4,
        "__blockTime": 1_796_000_400i64,
        "kind": "video",
        "seq": 4u8,
    })
    .to_string();
    state
        .cache
        .record_durable_row(
            &DurableRowRecord {
                network: "solana".to_string(),
                dbroot: String::new(),
                table_name: table_pda.clone(),
                tx_id: sig4.clone(),
                signer: None,
                block_time: Some(1_796_000_400),
                row_json: row4.clone(),
            },
            &table_pda,
            &row4,
        )
        .unwrap();
    let res_fresh = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{table_pda}/index?fresh=1"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_fresh.status(), StatusCode::OK);
    let fresh_body: Value = serde_json::from_slice(&read_body_bytes(res_fresh).await).unwrap();
    assert_eq!(fresh_body["total"], 4);
    assert_eq!(fresh_body["cached"], true);
    assert_eq!(fresh_body["signatures"][0], sig4);

    // 5. Invalid table PDA returns 400
    let res_bad = app
        .oneshot(
            Request::builder()
                .uri("/table/not-a-valid-pda/index")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_bad.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn og_parity_data_table_rows_and_sns_record() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();
    let app = build_router(Arc::clone(&state));

    // 1. GET /data/{id} returns both OG (signature, blockTime) and Rust (id, block_time, chain) fields
    let sig = fake_sig(221);
    let signer = fake_pubkey(222);
    let asset = ChainAsset {
        id: sig.clone(),
        chain: "solana".to_string(),
        data: "{\"hello\":\"world\"}".to_string(),
        metadata: "{\"mime\":\"application/json\"}".to_string(),
        signer: Some(signer.clone()),
        block_time: Some(1_796_123_456),
        slot: Some(401_234_567),
    };
    let blob = serde_json::to_vec(&asset).unwrap();
    state
        .cache
        .write_unless_denied(CacheEntryType::Data, &sig, &format!("solana:{sig}"), &blob)
        .unwrap();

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
    let data_body: Value = serde_json::from_slice(&read_body_bytes(res).await).unwrap();
    assert_eq!(data_body["signature"], sig);
    assert_eq!(data_body["id"], sig);
    assert_eq!(data_body["blockTime"], 1_796_123_456);
    assert_eq!(data_body["block_time"], 1_796_123_456);
    assert_eq!(data_body["chain"], "solana");
    assert_eq!(data_body["data"], "{\"hello\":\"world\"}");
    assert_eq!(data_body["metadata"], "{\"mime\":\"application/json\"}");
    assert_eq!(data_body["signer"], signer);
    assert_eq!(data_body["slot"], 401_234_567);

    // 2. GET /table/{pda}/rows includes cached, before, nextCursor alongside existing fields
    let table_pda = fake_pubkey(223);
    let rsig1 = fake_sig(224);
    let rsig2 = fake_sig(225);
    let rsig3 = fake_sig(226);
    for (tx_id, block_time, seq) in [
        (rsig1.clone(), 1_796_001_000i64, 1u8),
        (rsig2.clone(), 1_796_002_000i64, 2u8),
        (rsig3.clone(), 1_796_003_000i64, 3u8),
    ] {
        let row_json = json!({
            "__txSignature": tx_id,
            "__blockTime": block_time,
            "kind": "media",
            "seq": seq,
        })
        .to_string();
        state
            .cache
            .record_durable_row(
                &DurableRowRecord {
                    network: "solana".to_string(),
                    dbroot: String::new(),
                    table_name: table_pda.clone(),
                    tx_id,
                    signer: None,
                    block_time: Some(block_time),
                    row_json: row_json.clone(),
                },
                &table_pda,
                &row_json,
            )
            .unwrap();
    }

    // Seed a legacy cached page blob without cached/before/nextCursor to confirm upgrade on read
    let legacy_page = serde_json::to_vec(&json!({
        "tablePda": table_pda,
        "kind": Value::Null,
        "count": 2,
        "limit": 2,
        "rows": []
    }))
    .unwrap();
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Rows,
            &table_pda,
            &format!("solana:{table_pda}:limit=2"),
            &legacy_page,
        )
        .unwrap();

    // Full page (limit=2 of 3 rows): nextCursor = last row's __txSignature (rsig2)
    let res_full = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{table_pda}/rows?limit=2"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_full.status(), StatusCode::OK);
    let full_body: Value = serde_json::from_slice(&read_body_bytes(res_full).await).unwrap();
    assert_eq!(full_body["tablePda"], table_pda);
    assert_eq!(full_body["cached"], true);
    assert!(full_body["before"].is_null());
    assert_eq!(full_body["nextCursor"], rsig2);
    assert_eq!(full_body["count"], 2);
    assert_eq!(full_body["limit"], 2);
    assert_eq!(full_body["rows"].as_array().unwrap().len(), 2);

    // Partial page with before={rsig3}: returns strictly older rows (rsig2, rsig1), nextCursor is null
    let res_partial = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/table/{table_pda}/rows?limit=5&before={rsig3}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_partial.status(), StatusCode::OK);
    let partial_body: Value = serde_json::from_slice(&read_body_bytes(res_partial).await).unwrap();
    assert_eq!(partial_body["tablePda"], table_pda);
    assert_eq!(partial_body["cached"], true);
    assert_eq!(partial_body["before"], rsig3);
    assert!(partial_body["nextCursor"].is_null());
    assert_eq!(partial_body["count"], 2);
    assert_eq!(partial_body["limit"], 5);
    let partial_rows = partial_body["rows"].as_array().unwrap();
    assert_eq!(partial_rows.len(), 2);
    assert_eq!(partial_rows[0]["__txSignature"], rsig2);
    assert_eq!(partial_rows[1]["__txSignature"], rsig1);

    // Real cursor pagination: page 1 (limit=2) -> nextCursor (rsig2) -> page 2 returns strictly older rsig1
    let page2_cursor = full_body["nextCursor"].as_str().unwrap();
    let res_page2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/table/{table_pda}/rows?limit=2&before={page2_cursor}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_page2.status(), StatusCode::OK);
    let page2_body: Value = serde_json::from_slice(&read_body_bytes(res_page2).await).unwrap();
    assert_eq!(page2_body["before"], page2_cursor);
    assert!(page2_body["nextCursor"].is_null());
    assert_eq!(page2_body["count"], 1);
    let page2_rows = page2_body["rows"].as_array().unwrap();
    assert_eq!(page2_rows.len(), 1);
    assert_eq!(page2_rows[0]["__txSignature"], rsig1);

    // 3. GET /sns/{domain}/record works for both bare label and .sol suffix
    let tree_sig = fake_sig(227);
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Sns,
            "forevermagnet",
            "solana:sns:txt:forevermagnet",
            tree_sig.as_bytes(),
        )
        .unwrap();

    for path in ["/sns/forevermagnet/record", "/sns/forevermagnet.sol/record"] {
        let res_sns = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res_sns.status(), StatusCode::OK);
        let sns_body: Value = serde_json::from_slice(&read_body_bytes(res_sns).await).unwrap();
        assert_eq!(sns_body["domain"], "forevermagnet.sol");
        assert_eq!(sns_body["pointer"], tree_sig);
        assert_eq!(sns_body["treeSig"], tree_sig);
        assert_eq!(sns_body["txt"], tree_sig);
        assert_eq!(sns_body["cached"], true);
        assert_eq!(sns_body["source"], "cache");
    }

    // Invalid SNS domain label returns 400
    let res_sns_bad = app
        .oneshot(
            Request::builder()
                .uri("/sns/bad..domain/record")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_sns_bad.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn media_corp_headers_and_wasm_magic_sniffing() {
    let wasm_sig = fake_sig(231);
    let legacy_wasm_sig = fake_sig(232);
    let explicit_wasm_sig = fake_sig(233);
    let bin_sig = fake_sig(234);

    // Minimal valid WebAssembly module header (\0asm + version 1) + dummy bytes.
    let wasm_bytes = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00];
    let bin_bytes = b"NOT_WASM_BINARY_PAYLOAD".to_vec();

    let mut rpc_payloads = HashMap::new();
    rpc_payloads.insert(
        wasm_sig.clone(),
        format!(
            "data:application/octet-stream;base64,{}",
            BASE64_STD.encode(&wasm_bytes)
        ),
    );
    rpc_payloads.insert(
        explicit_wasm_sig.clone(),
        format!(
            "data:application/wasm;base64,{}",
            BASE64_STD.encode(&wasm_bytes)
        ),
    );
    rpc_payloads.insert(
        bin_sig.clone(),
        format!(
            "data:application/octet-stream;base64,{}",
            BASE64_STD.encode(&bin_bytes)
        ),
    );
    let rpc_payloads = Arc::new(rpc_payloads);

    let rpc_router = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let payloads = Arc::clone(&rpc_payloads);
            async move {
                let id = req.get("id").cloned().unwrap_or_else(|| json!(1));
                let sig = req
                    .pointer("/params/0")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let result = payloads.get(sig).map_or(Value::Null, |body| {
                    json!({
                        "slot": 479_700_001,
                        "blockTime": 1_765_000_000,
                        "meta": { "err": null },
                        "transaction": {
                            "message": {
                                "accountKeys": [{ "pubkey": "11111111111111111111111111111111", "signer": true }],
                                "instructions": [{
                                    "programId": "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr",
                                    "parsed": { "info": { "data": body } }
                                }]
                            }
                        }
                    })
                });
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, rpc_router).await;
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        solana_rpc_endpoints: vec![format!("http://{rpc_addr}")],
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();

    // Seed a pre-existing disk media record with legacy application/octet-stream metadata + \0asm bytes.
    let target = state
        .cache
        .prepare_media_write("solana", &legacy_wasm_sig)
        .unwrap();
    std::fs::write(&target.bin_tmp_path, &wasm_bytes).unwrap();
    let legacy_meta = iq_gateway::cache::MediaDiskMeta {
        mime: "application/octet-stream".to_string(),
        byte_length: u64::try_from(wasm_bytes.len()).unwrap(),
        sha256: hex::encode(Sha256::digest(&wasm_bytes)),
        filename: None,
    };
    state
        .cache
        .commit_streamed_media(&target, &legacy_meta)
        .unwrap();

    let app = build_router(Arc::clone(&state));

    // 1. Octet-stream payload starting with \0asm sniffs to application/wasm + CORP: cross-origin (200)
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{wasm_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/wasm"
    );
    assert_eq!(
        res.headers().get("cross-origin-resource-policy").unwrap(),
        "cross-origin"
    );
    let etag = res
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(read_body_bytes(res).await, wasm_bytes);

    // 2. Range 206 emits application/wasm + CORP: cross-origin
    let res_206 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{wasm_sig}"))
                .header(header::RANGE, "bytes=0-3")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_206.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res_206.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/wasm"
    );
    assert_eq!(
        res_206
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );
    assert_eq!(read_body_bytes(res_206).await, &wasm_bytes[..4]);

    // 3. 304 Not Modified emits CORP: cross-origin
    let res_304 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{wasm_sig}"))
                .header(header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        res_304
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );

    // 4. 416 Range Not Satisfiable emits application/wasm + CORP: cross-origin
    let res_416 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{wasm_sig}"))
                .header(header::RANGE, "bytes=999-1000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_416.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        res_416.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/wasm"
    );
    assert_eq!(
        res_416
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );

    // 5. Legacy cached disk entry with octet-stream metadata still serves application/wasm + CORP
    let res_legacy = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{legacy_wasm_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_legacy.status(), StatusCode::OK);
    assert_eq!(
        res_legacy.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/wasm"
    );
    assert_eq!(
        res_legacy
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );

    // 6. Explicit data:application/wasm payload is allowed and served with CORP
    let res_explicit = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/media/{explicit_wasm_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_explicit.status(), StatusCode::OK);
    assert_eq!(
        res_explicit.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/wasm"
    );
    assert_eq!(
        res_explicit
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );

    // 7. Non-WASM octet-stream stays application/octet-stream with CORP: cross-origin
    let res_bin = app
        .oneshot(
            Request::builder()
                .uri(format!("/media/{bin_sig}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_bin.status(), StatusCode::OK);
    assert_eq!(
        res_bin.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
    assert_eq!(
        res_bin
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );
}

#[tokio::test]
async fn site_corp_and_opt_in_cross_origin_isolation_headers() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();

    let html = "<!doctype html><html><body>SharedArrayBuffer App</body></html>";
    let sig_html = fake_sig(240);
    seed_cached_solana_asset(&state, &sig_html, html).await;

    // Chunked file inside isolated site to verify chunked HEAD/200/206 headers too.
    let chunk_bytes = b"0123456789ABCDEF".to_vec();
    let sig_chunk = fake_sig(241);
    let sig_chunk_idx = fake_sig(242);
    let sha_chunk = hex::encode(Sha256::digest(&chunk_bytes));
    let idx_json = serde_json::to_vec(&json!([{ "id": sig_chunk, "sha256": sha_chunk }])).unwrap();
    let sha_idx = hex::encode(Sha256::digest(&idx_json));
    seed_cached_solana_asset(&state, &sig_chunk, &BASE64_STD.encode(&chunk_bytes)).await;
    seed_cached_solana_asset(&state, &sig_chunk_idx, &BASE64_STD.encode(&idx_json)).await;

    // Site 1: _site.json with crossOriginIsolation = "require-corp"
    let sig_pol_req = fake_sig(243);
    let sig_manifest_req = fake_sig(244);
    seed_cached_solana_asset(
        &state,
        &sig_pol_req,
        r#"{"crossOriginIsolation":"require-corp"}"#,
    )
    .await;
    seed_cached_solana_asset(
        &state,
        &sig_manifest_req,
        &json!({
            "version": 2,
            "index": { "path": "index.html" },
            "paths": {
                "index.html": { "id": sig_html },
                "_site.json": { "id": sig_pol_req },
                "assets/blob.bin": {
                    "chunked": {
                        "version": 1,
                        "bytes": chunk_bytes.len(),
                        "chunkBytes": 16,
                        "index": { "id": sig_chunk_idx, "sha256": sha_idx }
                    }
                }
            }
        })
        .to_string(),
    )
    .await;

    // Site 2: _site.json with crossOriginIsolation = "credentialless"
    let sig_pol_cred = fake_sig(245);
    let sig_manifest_cred = fake_sig(246);
    seed_cached_solana_asset(
        &state,
        &sig_pol_cred,
        r#"{"crossOriginIsolation":"credentialless"}"#,
    )
    .await;
    seed_cached_solana_asset(
        &state,
        &sig_manifest_cred,
        &json!({
            "version": 2,
            "index": { "path": "index.html" },
            "paths": {
                "index.html": { "id": sig_html },
                "_site.json": { "id": sig_pol_cred }
            }
        })
        .to_string(),
    )
    .await;

    // Site 3: NO _site.json (default existing site behavior)
    let sig_manifest_plain = fake_sig(247);
    seed_cached_solana_asset(
        &state,
        &sig_manifest_plain,
        &json!({
            "version": 2,
            "index": { "path": "index.html" },
            "paths": {
                "index.html": { "id": sig_html }
            }
        })
        .to_string(),
    )
    .await;

    // Site 4: _site.json with crossOriginIsolation = "none"
    let sig_pol_none = fake_sig(248);
    let sig_manifest_none = fake_sig(249);
    seed_cached_solana_asset(&state, &sig_pol_none, r#"{"crossOriginIsolation":"none"}"#).await;
    seed_cached_solana_asset(
        &state,
        &sig_manifest_none,
        &json!({
            "version": 2,
            "index": { "path": "index.html" },
            "paths": {
                "index.html": { "id": sig_html },
                "_site.json": { "id": sig_pol_none }
            }
        })
        .to_string(),
    )
    .await;

    // Seed SNS pointers for host-routed *.sol.site and *.solanainternet.com verification
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Sns,
            "isolatedapp",
            "solana:sns:txt:isolatedapp",
            sig_manifest_req.as_bytes(),
        )
        .unwrap();
    state
        .cache
        .write_unless_denied(
            CacheEntryType::Sns,
            "plainapp",
            "solana:sns:txt:plainapp",
            sig_manifest_plain.as_bytes(),
        )
        .unwrap();

    let app = build_router(Arc::clone(&state));

    // A. Isolated site ("require-corp"): 200, HEAD, 206, 304 all emit COOP + COEP + CORP
    let res_200 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_req}/index.html"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_200.status(), StatusCode::OK);
    assert_eq!(
        res_200.headers().get("cross-origin-opener-policy").unwrap(),
        "same-origin"
    );
    assert_eq!(
        res_200
            .headers()
            .get("cross-origin-embedder-policy")
            .unwrap(),
        "require-corp"
    );
    assert_eq!(
        res_200
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );
    let etag = res_200
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let res_head = app
        .clone()
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri(format!("/site/{sig_manifest_req}/index.html"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_head.status(), StatusCode::OK);
    assert_eq!(
        res_head
            .headers()
            .get("cross-origin-opener-policy")
            .unwrap(),
        "same-origin"
    );
    assert_eq!(
        res_head
            .headers()
            .get("cross-origin-embedder-policy")
            .unwrap(),
        "require-corp"
    );
    assert_eq!(
        res_head
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );

    let res_206 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_req}/index.html"))
                .header(header::RANGE, "bytes=0-14")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_206.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res_206.headers().get("cross-origin-opener-policy").unwrap(),
        "same-origin"
    );
    assert_eq!(
        res_206
            .headers()
            .get("cross-origin-embedder-policy")
            .unwrap(),
        "require-corp"
    );
    assert_eq!(
        res_206
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );

    let res_304 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_req}/index.html"))
                .header(header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        res_304.headers().get("cross-origin-opener-policy").unwrap(),
        "same-origin"
    );
    assert_eq!(
        res_304
            .headers()
            .get("cross-origin-embedder-policy")
            .unwrap(),
        "require-corp"
    );
    assert_eq!(
        res_304
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );

    // Chunked asset in isolated site: HEAD, 200, 206 all emit COOP + COEP + CORP
    let res_chunk_head = app
        .clone()
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri(format!("/site/{sig_manifest_req}/assets/blob.bin"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_chunk_head.status(), StatusCode::OK);
    assert_eq!(
        res_chunk_head
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );
    assert_eq!(
        res_chunk_head
            .headers()
            .get("cross-origin-embedder-policy")
            .unwrap(),
        "require-corp"
    );

    let res_chunk_206 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_req}/assets/blob.bin"))
                .header(header::RANGE, "bytes=0-3")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_chunk_206.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res_chunk_206
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );
    assert_eq!(
        res_chunk_206
            .headers()
            .get("cross-origin-opener-policy")
            .unwrap(),
        "same-origin"
    );
    assert_eq!(
        res_chunk_206
            .headers()
            .get("cross-origin-embedder-policy")
            .unwrap(),
        "require-corp"
    );

    // B. Host-routed *.sol.site and *.solanainternet.com isolated site
    for host in ["isolatedapp.sol.site", "isolatedapp.solanainternet.com"] {
        let res_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::HOST, host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_host.status(), StatusCode::OK);
        assert_eq!(
            res_host
                .headers()
                .get("cross-origin-opener-policy")
                .unwrap(),
            "same-origin"
        );
        assert_eq!(
            res_host
                .headers()
                .get("cross-origin-embedder-policy")
                .unwrap(),
            "require-corp"
        );
        assert_eq!(
            res_host
                .headers()
                .get("cross-origin-resource-policy")
                .unwrap(),
            "cross-origin"
        );
    }

    // C. Isolated site ("credentialless"): 200 and 304 emit COOP: same-origin + COEP: credentialless + CORP
    let res_cred = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_cred}/index.html"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_cred.status(), StatusCode::OK);
    assert_eq!(
        res_cred
            .headers()
            .get("cross-origin-opener-policy")
            .unwrap(),
        "same-origin"
    );
    assert_eq!(
        res_cred
            .headers()
            .get("cross-origin-embedder-policy")
            .unwrap(),
        "credentialless"
    );
    assert_eq!(
        res_cred
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );

    // D. Plain site (no _site.json): 200, 206, 304, host-routed emit CORP: cross-origin and NO COOP/COEP
    let res_plain = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_plain}/index.html"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_plain.status(), StatusCode::OK);
    assert_eq!(
        res_plain
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );
    assert!(
        res_plain
            .headers()
            .get("cross-origin-opener-policy")
            .is_none()
    );
    assert!(
        res_plain
            .headers()
            .get("cross-origin-embedder-policy")
            .is_none()
    );

    let res_plain_206 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_plain}/index.html"))
                .header(header::RANGE, "bytes=0-10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_plain_206.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        res_plain_206
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );
    assert!(
        res_plain_206
            .headers()
            .get("cross-origin-opener-policy")
            .is_none()
    );
    assert!(
        res_plain_206
            .headers()
            .get("cross-origin-embedder-policy")
            .is_none()
    );

    let res_plain_304 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_plain}/index.html"))
                .header(header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_plain_304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        res_plain_304
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );
    assert!(
        res_plain_304
            .headers()
            .get("cross-origin-opener-policy")
            .is_none()
    );
    assert!(
        res_plain_304
            .headers()
            .get("cross-origin-embedder-policy")
            .is_none()
    );

    let res_plain_host = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::HOST, "plainapp.sol.site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_plain_host.status(), StatusCode::OK);
    assert_eq!(
        res_plain_host
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );
    assert!(
        res_plain_host
            .headers()
            .get("cross-origin-opener-policy")
            .is_none()
    );
    assert!(
        res_plain_host
            .headers()
            .get("cross-origin-embedder-policy")
            .is_none()
    );

    // E. Explicit crossOriginIsolation = "none": emits CORP: cross-origin and NO COOP/COEP
    let res_none = app
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_none}/index.html"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_none.status(), StatusCode::OK);
    assert_eq!(
        res_none
            .headers()
            .get("cross-origin-resource-policy")
            .unwrap(),
        "cross-origin"
    );
    assert!(
        res_none
            .headers()
            .get("cross-origin-opener-policy")
            .is_none()
    );
    assert!(
        res_none
            .headers()
            .get("cross-origin-embedder-policy")
            .is_none()
    );
}

#[tokio::test]
async fn site_missing_file_extension_returns_404_while_preserving_spa_and_assets() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = GatewayConfig {
        cache_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    let state = AppState::new(cfg).await.unwrap();

    let html = "<!doctype html><html><body>Weights SPA</body></html>";
    let custom_html = "<!doctype html><html><body>Custom Fallback</body></html>";
    // Minimal valid 8-byte PNG header + payload.
    let png_bytes: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];

    let sig_html = fake_sig(210);
    let sig_custom = fake_sig(211);
    let sig_png = fake_sig(212);
    let sig_pol_coi = fake_sig(213);
    let sig_pol_bool = fake_sig(214);
    let sig_pol_target = fake_sig(215);
    let sig_manifest_v1 = fake_sig(216);
    let sig_manifest_bool = fake_sig(217);
    let sig_manifest_target = fake_sig(218);
    let sig_manifest_v2_fb = fake_sig(219);

    seed_cached_solana_asset(&state, &sig_html, html).await;
    seed_cached_solana_asset(&state, &sig_custom, custom_html).await;
    seed_cached_solana_asset(
        &state,
        &sig_png,
        &format!("data:image/png;base64,{}", BASE64_STD.encode(&png_bytes)),
    )
    .await;
    seed_cached_solana_asset(
        &state,
        &sig_pol_coi,
        r#"{"crossOriginIsolation":"require-corp"}"#,
    )
    .await;
    seed_cached_solana_asset(&state, &sig_pol_bool, r#"{"spaFallback":true}"#).await;
    seed_cached_solana_asset(&state, &sig_pol_target, r#"{"spaFallback":"custom.html"}"#).await;

    // 1. Manifest v1 (host-routed weights.sol.site style with _site.json COI + og-card.png)
    seed_cached_solana_asset(
        &state,
        &sig_manifest_v1,
        &json!({
            "index": { "path": "index.html" },
            "paths": {
                "index.html": { "id": sig_html, "sha256": hex::encode(Sha256::digest(html.as_bytes())) },
                "_site.json": { "id": sig_pol_coi },
                "og-card.png": { "id": sig_png, "sha256": hex::encode(Sha256::digest(&png_bytes)) }
            }
        })
        .to_string(),
    )
    .await;

    // 2. Manifest v2 with _site.json spaFallback: true
    seed_cached_solana_asset(
        &state,
        &sig_manifest_bool,
        &json!({
            "version": 2,
            "index": { "path": "index.html" },
            "paths": {
                "index.html": { "id": sig_html },
                "_site.json": { "id": sig_pol_bool }
            }
        })
        .to_string(),
    )
    .await;

    // 3. Manifest v2 with explicit _site.json SpaFallbackRule::TargetPath("custom.html")
    seed_cached_solana_asset(
        &state,
        &sig_manifest_target,
        &json!({
            "version": 2,
            "index": { "path": "index.html" },
            "paths": {
                "index.html": { "id": sig_html },
                "custom.html": { "id": sig_custom },
                "_site.json": { "id": sig_pol_target }
            }
        })
        .to_string(),
    )
    .await;

    // 4. Manifest v2 with manifest.fallback
    seed_cached_solana_asset(
        &state,
        &sig_manifest_v2_fb,
        &json!({
            "version": 2,
            "index": { "path": "index.html" },
            "paths": {
                "index.html": { "id": sig_html }
            },
            "fallback": { "id": sig_html, "path": "index.html" }
        })
        .to_string(),
    )
    .await;

    state
        .cache
        .write_unless_denied(
            CacheEntryType::Sns,
            "weights",
            "solana:sns:txt:weights",
            sig_manifest_v1.as_bytes(),
        )
        .unwrap();

    let app = build_router(Arc::clone(&state));

    // Missing file-extension paths return 404 Not Found with cache-control: no-store
    for missing_file in [
        "/robots.txt",
        "/favicon.ico",
        "/sitemap.xml",
        "/assets/missing.js",
        "/missing.png",
    ] {
        for method in ["GET", "HEAD"] {
            let res_host = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(missing_file)
                        .header(header::HOST, "weights.sol.site")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res_host.status(),
                StatusCode::NOT_FOUND,
                "host {method} {missing_file} should be 404"
            );
            assert_eq!(
                res_host.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store"
            );
        }

        let res_site = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/site/{sig_manifest_v1}{missing_file}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_site.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            res_site.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
    }

    // Missing extensionless SPA routes still fall back to index.html (200 text/html)
    for spa_route in ["/chat/123", "/settings", "/about", "/v1.0/chat"] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(spa_route)
                    .header(header::HOST, "weights.sol.site")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "SPA route {spa_route} should return 200"
        );
        assert_eq!(
            res.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(res.headers().get("x-iq-fallback").unwrap(), "true");
        assert_eq!(read_body_bytes(res).await, html.as_bytes());
    }

    // Existing file asset /og-card.png serves 200 image/png on both GET and HEAD
    let res_og_get = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/og-card.png")
                .header(header::HOST, "weights.sol.site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_og_get.status(), StatusCode::OK);
    assert_eq!(
        res_og_get.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert!(res_og_get.headers().get("x-iq-fallback").is_none());
    assert_eq!(read_body_bytes(res_og_get).await, png_bytes);

    let res_og_head = app
        .clone()
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/og-card.png")
                .header(header::HOST, "weights.sol.site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_og_head.status(), StatusCode::OK);
    assert_eq!(
        res_og_head.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        res_og_head.headers().get(header::CONTENT_LENGTH).unwrap(),
        &png_bytes.len().to_string()
    );

    // _site.json spaFallback: true returns 404 for /robots.txt and 200 for /chat/123
    let res_bool_404 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_bool}/robots.txt"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_bool_404.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        res_bool_404.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );

    let res_bool_spa = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_bool}/chat/123"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_bool_spa.status(), StatusCode::OK);
    assert_eq!(res_bool_spa.headers().get("x-iq-fallback").unwrap(), "true");

    // Explicit _site.json SpaFallbackRule::TargetPath is preserved
    let res_target = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_target}/missing.txt"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_target.status(), StatusCode::OK);
    assert_eq!(res_target.headers().get("x-iq-fallback").unwrap(), "true");
    assert_eq!(read_body_bytes(res_target).await, custom_html.as_bytes());

    // Manifest v2 fallback returns 404 for missing file-extension paths and 200 for SPA routes
    let res_v2_404 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_v2_fb}/robots.txt"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_v2_404.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        res_v2_404.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );

    let res_v2_spa = app
        .oneshot(
            Request::builder()
                .uri(format!("/site/{sig_manifest_v2_fb}/chat/123"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_v2_spa.status(), StatusCode::OK);
    assert_eq!(res_v2_spa.headers().get("x-iq-fallback").unwrap(), "true");
    assert_eq!(read_body_bytes(res_v2_spa).await, html.as_bytes());
}
