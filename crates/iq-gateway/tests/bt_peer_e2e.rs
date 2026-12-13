use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use http_body_util::BodyExt;
use iq_gateway::bt_peer::{BT_PROTOCOL_HEADER, BtPeerBackend, BtPeerServer, EdgeUpstream};
use iq_gateway::cache::CacheEntryType;
use iq_gateway::chain::ChainAsset;
use iq_gateway::media::stream_media_to_disk;
use iq_gateway::torrent::{
    BtLookupResponse, decode_bencode_prefix, encode_bencoded_info_dict, sha1_digest,
};
use iq_gateway::{AppState, GatewayConfig, TpuConfig, TpuMode, build_router};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn make_sol_sig(seed: u8) -> String {
    let mut bytes = [seed; 64];
    for (idx, b) in bytes.iter_mut().enumerate() {
        *b = seed.wrapping_add(u8::try_from(idx).unwrap_or(0));
    }
    bs58::encode(bytes).into_string()
}

fn percent_encode_raw_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        out.push_str(&format!("%{b:02x}"));
    }
    out
}

async fn make_test_state(
    bt_public_addr: Option<String>,
) -> TestResult<(tempfile::TempDir, Arc<AppState>)> {
    let tmp = tempfile::tempdir()?;
    let mut cfg = GatewayConfig::from_env();
    cfg.cache_dir = tmp.path().join("cache");
    cfg.staged_chunk_dir = Some(tmp.path().join("staged"));
    cfg.tpu = TpuConfig {
        mode: TpuMode::Disabled,
        ..TpuConfig::default()
    };
    cfg.solana_rpc_endpoints = vec!["http://127.0.0.1:9".to_string()];
    cfg.bt_public_addr = bt_public_addr;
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

async fn read_bt_frame(stream: &mut TcpStream) -> TestResult<(u8, Vec<u8>)> {
    loop {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf);
        if len == 0 {
            continue;
        }
        let mut payload = vec![0u8; len as usize];
        stream.read_exact(&mut payload).await?;
        let msg_id = payload[0];
        return Ok((msg_id, payload[1..].to_vec()));
    }
}

async fn write_bt_frame(stream: &mut TcpStream, msg_id: u8, body: &[u8]) -> TestResult {
    let len = u32::try_from(1 + body.len())?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(&[msg_id]).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

/// Pure BitTorrent TCP client helper:
/// 1. BEP 3 handshake (with BEP 10 bit)
/// 2. Reads server BEP 10 extended handshake, Bitfield, Unchoke
/// 3. Fetches full `info_bytes` via BEP 9 `ut_metadata` and verifies `SHA-1(info_bytes) == info_hash`
/// 4. Also verifies out-of-range `ut_metadata` piece returns `msg_type == 2` (reject)
/// 5. Downloads entire payload via BEP 3 `Request`/`Piece` in 16 KiB blocks and verifies every piece SHA-1
async fn download_over_bt_tcp(
    peer_addr: SocketAddr,
    expected_info_hash: [u8; 20],
) -> TestResult<(Vec<u8>, Vec<u8>)> {
    let mut stream = TcpStream::connect(peer_addr).await?;

    // Send 68-byte handshake with BEP 10 support bit.
    let mut hs = [0u8; 68];
    hs[0..20].copy_from_slice(BT_PROTOCOL_HEADER);
    hs[25] = 0x10;
    hs[28..48].copy_from_slice(&expected_info_hash);
    hs[48..68].copy_from_slice(b"-TEST00-0123456789ab");
    stream.write_all(&hs).await?;
    stream.flush().await?;

    // Read server 68-byte handshake.
    let mut reply_hs = [0u8; 68];
    stream.read_exact(&mut reply_hs).await?;
    assert_eq!(&reply_hs[0..20], BT_PROTOCOL_HEADER);
    assert_ne!(reply_hs[25] & 0x10, 0);
    assert_eq!(&reply_hs[28..48], &expected_info_hash);
    assert!(reply_hs[48..68].starts_with(b"-IQ2000-"));

    // Read BEP 10 extended handshake, Bitfield, and Unchoke.
    let (ext_id, ext_body) = read_bt_frame(&mut stream).await?;
    assert_eq!(ext_id, 20);
    assert_eq!(ext_body[0], 0);
    let (ext_dict, _) =
        decode_bencode_prefix(&ext_body[1..]).ok_or("invalid BEP 10 extended handshake bencode")?;
    let server_ut_meta_id = ext_dict
        .as_dict()
        .and_then(|d| d.get(b"m".as_slice()))
        .and_then(|m| m.dict_get_int(b"ut_metadata"))
        .ok_or("missing m.ut_metadata")?;
    let metadata_size = usize::try_from(
        ext_dict
            .dict_get_int(b"metadata_size")
            .ok_or("missing metadata_size")?,
    )?;

    let (bf_id, bf_body) = read_bt_frame(&mut stream).await?;
    assert_eq!(bf_id, 5);
    assert!(!bf_body.is_empty());

    let (unchoke_id, _) = read_bt_frame(&mut stream).await?;
    assert_eq!(unchoke_id, 1);

    // Send our BEP 10 extended handshake advertising our ut_metadata id = 7.
    let client_ut_meta_id: u8 = 7;
    let mut client_ext = vec![0u8];
    client_ext.extend_from_slice(b"d1:md11:ut_metadatai7eee");
    write_bt_frame(&mut stream, 20, &client_ext).await?;

    // Send Interested (id = 2) to ensure peer handles it cleanly.
    write_bt_frame(&mut stream, 2, &[]).await?;

    // Fetch all ut_metadata pieces via BEP 9.
    let meta_piece_count = metadata_size.div_ceil(16_384);
    let mut info_bytes = Vec::with_capacity(metadata_size);
    for piece_idx in 0..meta_piece_count {
        let mut req_payload = vec![u8::try_from(server_ut_meta_id)?];
        req_payload.extend_from_slice(format!("d8:msg_typei0e5:piecei{piece_idx}ee").as_bytes());
        write_bt_frame(&mut stream, 20, &req_payload).await?;

        let (msg_id, body) = read_bt_frame(&mut stream).await?;
        assert_eq!(msg_id, 20);
        assert_eq!(body[0], client_ut_meta_id);
        let (resp_dict, trailing) =
            decode_bencode_prefix(&body[1..]).ok_or("invalid ut_metadata response")?;
        assert_eq!(resp_dict.dict_get_int(b"msg_type"), Some(1));
        assert_eq!(
            resp_dict.dict_get_int(b"piece"),
            Some(i64::try_from(piece_idx)?)
        );
        assert_eq!(
            resp_dict.dict_get_int(b"total_size"),
            Some(i64::try_from(metadata_size)?)
        );
        info_bytes.extend_from_slice(trailing);
    }
    assert_eq!(info_bytes.len(), metadata_size);
    assert_eq!(sha1_digest(&info_bytes), expected_info_hash);

    // Verify out-of-range ut_metadata piece returns msg_type = 2 (reject).
    let mut oob_req = vec![u8::try_from(server_ut_meta_id)?];
    oob_req
        .extend_from_slice(format!("d8:msg_typei0e5:piecei{}ee", meta_piece_count + 5).as_bytes());
    write_bt_frame(&mut stream, 20, &oob_req).await?;
    let (rej_id, rej_body) = read_bt_frame(&mut stream).await?;
    assert_eq!(rej_id, 20);
    assert_eq!(rej_body[0], client_ut_meta_id);
    let (rej_dict, _) = decode_bencode_prefix(&rej_body[1..]).ok_or("invalid reject bencode")?;
    assert_eq!(rej_dict.dict_get_int(b"msg_type"), Some(2));

    // Parse info_bytes to get length, piece_length, pieces.
    let (info_dict, _) = decode_bencode_prefix(&info_bytes).ok_or("invalid info dict")?;
    let total_length = u64::try_from(
        info_dict
            .dict_get_int(b"length")
            .ok_or("missing info.length")?,
    )?;
    let piece_length = u64::try_from(
        info_dict
            .dict_get_int(b"piece length")
            .ok_or("missing info.piece length")?,
    )?;
    let pieces_hashes = info_dict
        .dict_get_bytes(b"pieces")
        .ok_or("missing info.pieces")?;

    let num_pieces = total_length.div_ceil(piece_length);
    assert_eq!(pieces_hashes.len(), usize::try_from(num_pieces * 20)?);

    // Download every block via BEP 3 Request (id = 6) / Piece (id = 7).
    let mut downloaded = Vec::with_capacity(usize::try_from(total_length)?);
    let block_size: u64 = 16_384;
    for piece_idx in 0..num_pieces {
        let piece_start = piece_idx * piece_length;
        let this_piece_len = (total_length - piece_start).min(piece_length);
        let mut piece_buf = Vec::with_capacity(usize::try_from(this_piece_len)?);
        let mut begin: u64 = 0;
        while begin < this_piece_len {
            let req_len = (this_piece_len - begin).min(block_size);
            let mut req = [0u8; 12];
            req[0..4].copy_from_slice(&u32::try_from(piece_idx)?.to_be_bytes());
            req[4..8].copy_from_slice(&u32::try_from(begin)?.to_be_bytes());
            req[8..12].copy_from_slice(&u32::try_from(req_len)?.to_be_bytes());
            write_bt_frame(&mut stream, 6, &req).await?;

            let (msg_id, body) = read_bt_frame(&mut stream).await?;
            assert_eq!(msg_id, 7);
            let got_index = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
            let got_begin = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
            assert_eq!(u64::from(got_index), piece_idx);
            assert_eq!(u64::from(got_begin), begin);
            let block = &body[8..];
            assert_eq!(block.len(), usize::try_from(req_len)?);
            piece_buf.extend_from_slice(block);
            begin += req_len;
        }
        let expected_piece_sha1 = &pieces_hashes
            [usize::try_from(piece_idx * 20)?..usize::try_from((piece_idx + 1) * 20)?];
        assert_eq!(sha1_digest(&piece_buf).as_slice(), expected_piece_sha1);
        downloaded.extend_from_slice(&piece_buf);
    }

    assert_eq!(downloaded.len(), usize::try_from(total_length)?);
    Ok((info_bytes, downloaded))
}

#[tokio::test]
async fn universal_torrent_announce_and_local_bt_peer_work_for_raw_media_and_v7_manifest()
-> TestResult {
    // 1. Bind a local BitTorrent TCP peer on an ephemeral port first after creating state.
    let (_tmp, state) = make_test_state(Some("127.0.0.1:16891".to_string())).await?;

    // Seed a raw media inscription (NEVER had a Forever Magnet v7 manifest).
    let raw_media_sig = make_sol_sig(101);
    let mut raw_mp4_bytes = vec![0u8; 40_000];
    for (idx, b) in raw_mp4_bytes.iter_mut().enumerate() {
        *b = (idx.wrapping_mul(37) ^ (idx >> 2)) as u8;
    }
    let data_url = format!(
        "data:video/mp4;base64,{}",
        BASE64_STD.encode(&raw_mp4_bytes)
    );
    seed_cached_asset(
        &state,
        &raw_media_sig,
        data_url,
        r#"{"title":"GameCube Startup Screen"}"#,
    )?;

    // Seed a Forever Magnet v7 manifest pointing to a separate sourceSig cached on disk.
    let v7_manifest_sig = make_sol_sig(102);
    let v7_source_sig = make_sol_sig(103);
    let mut v7_payload = vec![0u8; 50_000];
    for (idx, b) in v7_payload.iter_mut().enumerate() {
        *b = (idx.wrapping_mul(19).wrapping_add(7)) as u8;
    }
    let v7_source_data_url = format!(
        "data:application/octet-stream;base64,{}",
        BASE64_STD.encode(&v7_payload)
    );
    stream_media_to_disk(
        &state.cache,
        "solana",
        &v7_source_sig,
        &v7_source_data_url,
        10 * 1024 * 1024,
    )
    .map_err(|e| e.message)?;

    let v7_piece_len: u64 = 16_384;
    let mut v7_pieces = Vec::new();
    for chunk in v7_payload.chunks(16_384) {
        v7_pieces.extend_from_slice(&sha1_digest(chunk));
    }
    let v7_info_bytes = encode_bencoded_info_dict(
        v7_payload.len() as u64,
        "TempleOS.ISO",
        v7_piece_len,
        &v7_pieces,
    );
    let v7_info_hash = sha1_digest(&v7_info_bytes);
    let v7_info_hash_hex = hex::encode(v7_info_hash);
    let v7_manifest = json!({
        "version": 7,
        "name": "TempleOS.ISO",
        "bytes": v7_payload.len(),
        "sourceSig": v7_source_sig,
        "torrent": {
            "info_hash": v7_info_hash_hex,
            "piece_length": v7_piece_len,
            "pieces": BASE64_STD.encode(&v7_pieces),
        }
    });
    seed_cached_asset(
        &state,
        &v7_manifest_sig,
        BASE64_STD.encode(serde_json::to_vec(&v7_manifest)?),
        r#"{"filename":"forever-magnet-manifest.json"}"#,
    )?;

    let app = build_router(Arc::clone(&state));

    // Request universal /torrent/<raw_media_sig>.torrent -> must synthesize BEP 19 + announce!
    let res_raw = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/torrent/{raw_media_sig}.torrent"))
                .header(header::HOST, "127.0.0.1:18792")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_raw.status(), StatusCode::OK);
    let raw_info_hash_hex = res_raw
        .headers()
        .get("x-iq-infohash")
        .and_then(|v| v.to_str().ok())
        .ok_or("missing x-iq-infohash")?
        .to_string();
    assert_eq!(
        res_raw
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok()),
        Some("attachment; filename=\"GameCube Startup Screen.mp4.torrent\"")
    );
    let raw_torrent_body = res_raw.into_body().collect().await?.to_bytes();
    let (raw_torrent_dict, _) =
        decode_bencode_prefix(&raw_torrent_body).ok_or("invalid .torrent bencode")?;
    assert_eq!(
        raw_torrent_dict.dict_get_bytes(b"announce"),
        Some(format!("http://127.0.0.1:18792/announce/{raw_media_sig}").as_bytes())
    );

    let raw_info_hash: [u8; 20] = hex::decode(&raw_info_hash_hex)?
        .try_into()
        .map_err(|_| "len")?;

    // Verify GET /announce/{sig} with raw binary percent-encoded info_hash.
    let encoded_hash = percent_encode_raw_bytes(&raw_info_hash);
    let res_ann = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/announce/{raw_media_sig}?info_hash={encoded_hash}&peer_id=-TEST00-123456789012&port=6881&compact=1"
                ))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_ann.status(), StatusCode::OK);
    let ann_body = res_ann.into_body().collect().await?.to_bytes();
    let (ann_dict, _) = decode_bencode_prefix(&ann_body).ok_or("invalid announce bencode")?;
    assert_eq!(ann_dict.dict_get_int(b"complete"), Some(1));
    assert_eq!(ann_dict.dict_get_int(b"interval"), Some(1800));
    let compact_peers = ann_dict.dict_get_bytes(b"peers").ok_or("missing peers")?;
    assert_eq!(compact_peers.len(), 6);
    assert_eq!(&compact_peers[0..4], &[127, 0, 0, 1]);
    assert_eq!(
        u16::from_be_bytes([compact_peers[4], compact_peers[5]]),
        16891
    );

    // Mismatched info_hash returns bencoded tracker failure reason.
    let wrong_hash = percent_encode_raw_bytes(&[0xaa; 20]);
    let res_mismatch = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/announce/{raw_media_sig}?info_hash={wrong_hash}"))
                .body(Body::empty())?,
        )
        .await?;
    let mismatch_body = res_mismatch.into_body().collect().await?.to_bytes();
    let (mismatch_dict, _) =
        decode_bencode_prefix(&mismatch_body).ok_or("invalid failure bencode")?;
    assert!(mismatch_dict.dict_get_bytes(b"failure reason").is_some());

    // Register v7 manifest via /announce/{v7_manifest_sig} directly (without even calling /torrent first!).
    let v7_encoded_hash = percent_encode_raw_bytes(&v7_info_hash);
    let res_v7_ann = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/announce/{v7_manifest_sig}?info_hash={v7_encoded_hash}"
                ))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_v7_ann.status(), StatusCode::OK);
    let v7_ann_body = res_v7_ann.into_body().collect().await?.to_bytes();
    let (v7_ann_dict, _) = decode_bencode_prefix(&v7_ann_body).ok_or("invalid v7 announce")?;
    assert_eq!(v7_ann_dict.dict_get_int(b"complete"), Some(1));

    // Verify GET /bt/lookup/{info_hash_hex}.
    let res_lookup = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/bt/lookup/{v7_info_hash_hex}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_lookup.status(), StatusCode::OK);
    let lookup_body = res_lookup.into_body().collect().await?.to_bytes();
    let lookup: BtLookupResponse = serde_json::from_slice(&lookup_body)?;
    assert_eq!(lookup.name, "TempleOS.ISO");
    assert_eq!(lookup.source_sig, v7_source_sig);
    assert_eq!(lookup.length, v7_payload.len() as u64);

    // Start local BitTorrent TCP peer server and download BOTH torrents end-to-end!
    let bt_server = BtPeerServer::bind(
        "127.0.0.1:0",
        BtPeerBackend::Local {
            state: Arc::clone(&state),
            upstream: None,
        },
    )
    .await?;
    let bt_addr = bt_server.local_addr()?;
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let shutdown_bg = Arc::clone(&shutdown);
    let server_task = tokio::spawn(async move {
        bt_server.serve(shutdown_bg.notified()).await;
    });

    let (_, downloaded_raw) = download_over_bt_tcp(bt_addr, raw_info_hash).await?;
    assert_eq!(downloaded_raw, raw_mp4_bytes);

    let (got_v7_info, downloaded_v7) = download_over_bt_tcp(bt_addr, v7_info_hash).await?;
    assert_eq!(got_v7_info, v7_info_bytes);
    assert_eq!(downloaded_v7, v7_payload);

    shutdown.notify_waiters();
    let _ = server_task.await;
    Ok(())
}

#[tokio::test]
async fn edge_mode_bt_peer_serves_metadata_and_blocks_via_upstream_http_206() -> TestResult {
    let (_tmp, state) = make_test_state(None).await?;
    let media_sig = make_sol_sig(205);
    let mut payload = vec![0u8; 48_000];
    for (idx, b) in payload.iter_mut().enumerate() {
        *b = (idx.wrapping_mul(53).wrapping_add(11)) as u8;
    }
    let data_url = format!(
        "data:application/octet-stream;base64,{}",
        BASE64_STD.encode(&payload)
    );
    seed_cached_asset(&state, &media_sig, data_url, r#"{"filename":"model.gguf"}"#)?;

    // Start real local HTTP gateway server acting as the upstream gateway.
    let http_listener = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http_listener.local_addr()?;
    let app = build_router(Arc::clone(&state));
    let http_shutdown = Arc::new(tokio::sync::Notify::new());
    let http_shutdown_bg = Arc::clone(&http_shutdown);
    let http_task = tokio::spawn(async move {
        let _ = axum::serve(http_listener, app)
            .with_graceful_shutdown(async move {
                http_shutdown_bg.notified().await;
            })
            .await;
    });

    // Warm the upstream gateway's BtRegistry by requesting /torrent/{sig}.torrent over HTTP.
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{http_addr}/torrent/{media_sig}.torrent"))
        .send()
        .await?;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let info_hash_hex = resp
        .headers()
        .get("x-iq-infohash")
        .and_then(|v| v.to_str().ok())
        .ok_or("missing x-iq-infohash")?
        .to_string();
    let info_hash: [u8; 20] = hex::decode(&info_hash_hex)?.try_into().map_err(|_| "len")?;

    // Start a ZERO-DISK edge BitTorrent TCP peer pointing ONLY at the upstream HTTP gateway!
    let upstream = EdgeUpstream::new(format!("http://{http_addr}"))?;
    let edge_server = BtPeerServer::bind("127.0.0.1:0", BtPeerBackend::Edge(upstream)).await?;
    let edge_addr = edge_server.local_addr()?;
    let edge_shutdown = Arc::new(tokio::sync::Notify::new());
    let edge_shutdown_bg = Arc::clone(&edge_shutdown);
    let edge_task = tokio::spawn(async move {
        edge_server.serve(edge_shutdown_bg.notified()).await;
    });

    // Download 100% over BitTorrent TCP from the zero-disk edge peer!
    let (_, downloaded) = download_over_bt_tcp(edge_addr, info_hash).await?;
    assert_eq!(downloaded, payload);

    edge_shutdown.notify_waiters();
    http_shutdown.notify_waiters();
    let _ = edge_task.await;
    let _ = http_task.await;
    Ok(())
}

#[tokio::test]
async fn bt_moderation_451_evicts_registry_and_denies_torrent_announce_lookup_and_peer()
-> TestResult {
    let tmp = tempfile::tempdir()?;
    let cfg = iq_gateway::GatewayConfig {
        cache_dir: tmp.path().join("cache"),
        staged_chunk_dir: Some(tmp.path().join("staged")),
        tpu: TpuConfig {
            mode: TpuMode::Disabled,
            ..TpuConfig::default()
        },
        solana_rpc_endpoints: vec!["http://127.0.0.1:9".to_string()],
        bt_public_addr: Some("127.0.0.1:6889".to_string()),
        admin_token: Some("test-admin-secret-token-12345".to_string()),
        ..Default::default()
    };
    let state = AppState::new(cfg).await?;
    let app = build_router(Arc::clone(&state));

    let v7_sig = make_sol_sig(210);
    let v7_source_sig = make_sol_sig(211);
    let payload = vec![0xABu8; 40_000];
    let piece_len = 16_384u64;
    let mut pieces = Vec::new();
    for chunk in payload.chunks(piece_len as usize) {
        pieces.extend_from_slice(&sha1_digest(chunk));
    }
    let info_bytes =
        encode_bencoded_info_dict(payload.len() as u64, "moderated.bin", piece_len, &pieces);
    let info_hash = sha1_digest(&info_bytes);
    let info_hash_hex = hex::encode(info_hash);

    let data_url = format!(
        "data:application/octet-stream;base64,{}",
        BASE64_STD.encode(&payload)
    );
    seed_cached_asset(&state, &v7_source_sig, data_url, "{}")?;
    let manifest_json = serde_json::json!({
        "version": 7,
        "name": "moderated.bin",
        "bytes": payload.len(),
        "sourceSig": v7_source_sig,
        "torrent": {
            "info_hash": info_hash_hex,
            "piece_length": piece_len,
            "pieces": BASE64_STD.encode(&pieces),
        }
    })
    .to_string();
    seed_cached_asset(&state, &v7_sig, manifest_json, "{}")?;

    // Warm BtRegistry via /torrent/{v7_sig}.torrent.
    let res_warm = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{v7_sig}.torrent"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res_warm.status(), StatusCode::OK);
    assert!(state.bt_registry.get_by_info_hash(&info_hash).is_some());

    // Block the underlying source_sig via POST /admin/block-data and verify registry eviction!
    let block_body = serde_json::json!({
        "id": v7_source_sig,
        "reason": "dmca takedown"
    })
    .to_string();
    let res_block = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/block-data")
                .header("authorization", "Bearer test-admin-secret-token-12345")
                .header("content-type", "application/json")
                .body(Body::from(block_body))?,
        )
        .await?;
    assert_eq!(res_block.status(), StatusCode::CREATED);
    assert!(state.bt_registry.get_by_info_hash(&info_hash).is_none());

    // 1. /torrent/{v7_sig} must return HTTP 451 because meta.source_sig is blocked.
    let res_torrent = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{v7_sig}.torrent"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        res_torrent.status(),
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
    );

    // 2. /announce/{v7_sig} must return tracker failure reason (no peers).
    let encoded_hash = percent_encode_raw_bytes(&info_hash);
    let res_ann = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/announce/{v7_sig}?info_hash={encoded_hash}&port=6881"
                ))
                .body(Body::empty())?,
        )
        .await?;
    let ann_body = res_ann.into_body().collect().await?.to_bytes();
    let (ann_dict, _) = decode_bencode_prefix(&ann_body).ok_or("invalid announce bencode")?;
    assert!(ann_dict.dict_get_bytes(b"failure reason").is_some());

    // 3. Even if a stale entry were still in bt_registry, /bt/lookup and BtPeerServer must deny it.
    let meta = Arc::new(iq_gateway::torrent::TorrentMeta {
        sig: v7_sig.clone(),
        source_sig: v7_source_sig.clone(),
        name: "moderated.bin".to_string(),
        length: payload.len() as u64,
        piece_length: piece_len,
        info_hash,
        info_hash_hex: info_hash_hex.clone(),
        info_bytes,
        source: iq_gateway::torrent::TorrentSource::Media,
        media_path: None,
        site_payload: None,
        site_info_index_sig: None,
    });
    state.bt_registry.insert(meta);

    let res_lookup = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/bt/lookup/{info_hash_hex}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        res_lookup.status(),
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
    );
    assert!(state.bt_registry.get_by_info_hash(&info_hash).is_none());

    // 4. Local BtPeerServer must refuse handshake for blocked torrent.
    let bt_server = BtPeerServer::bind(
        "127.0.0.1:0",
        BtPeerBackend::Local {
            state: Arc::clone(&state),
            upstream: None,
        },
    )
    .await?;
    let bt_addr = bt_server.local_addr()?;
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let shutdown_bg = Arc::clone(&shutdown);
    let server_task = tokio::spawn(async move {
        bt_server.serve(shutdown_bg.notified()).await;
    });

    assert!(download_over_bt_tcp(bt_addr, info_hash).await.is_err());

    shutdown.notify_waiters();
    let _ = server_task.await;
    Ok(())
}

#[tokio::test]
async fn edge_mode_bt_peer_fails_closed_when_upstream_returns_200_instead_of_206() -> TestResult {
    use axum::routing::get;

    let media_sig = make_sol_sig(215);
    let payload = vec![0xCDu8; 32_768];
    let piece_len = 16_384u64;
    let mut pieces = Vec::new();
    for chunk in payload.chunks(piece_len as usize) {
        pieces.extend_from_slice(&sha1_digest(chunk));
    }
    let info_bytes =
        encode_bencoded_info_dict(payload.len() as u64, "bad200.bin", piece_len, &pieces);
    let info_hash = sha1_digest(&info_bytes);
    let lookup_resp = BtLookupResponse {
        source: iq_gateway::torrent::TorrentSource::Media,
        sig: media_sig.clone(),
        source_sig: media_sig.clone(),
        name: "bad200.bin".to_string(),
        length: payload.len() as u64,
        piece_length: piece_len,
        info_hash: hex::encode(info_hash),
        info_bytes_base64: BASE64_STD.encode(&info_bytes),
    };
    let lookup_json = serde_json::to_string(&lookup_resp)?;
    let full_payload = payload.clone();

    // Fake upstream that ignores Range and returns 200 OK on /media/{sig}.
    let fake_upstream = axum::Router::new()
        .route(
            "/bt/lookup/{hash}",
            get(move || {
                let body = lookup_json.clone();
                async move { (StatusCode::OK, [("content-type", "application/json")], body) }
            }),
        )
        .route(
            "/media/{sig}",
            get(move || {
                let body = full_payload.clone();
                async move { (StatusCode::OK, body) }
            }),
        );

    let http_listener = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http_listener.local_addr()?;
    let http_shutdown = Arc::new(tokio::sync::Notify::new());
    let http_shutdown_bg = Arc::clone(&http_shutdown);
    let http_task = tokio::spawn(async move {
        let _ = axum::serve(http_listener, fake_upstream)
            .with_graceful_shutdown(async move {
                http_shutdown_bg.notified().await;
            })
            .await;
    });

    let upstream = EdgeUpstream::new(format!("http://{http_addr}"))?;
    let edge_server = BtPeerServer::bind("127.0.0.1:0", BtPeerBackend::Edge(upstream)).await?;
    let edge_addr = edge_server.local_addr()?;
    let edge_shutdown = Arc::new(tokio::sync::Notify::new());
    let edge_shutdown_bg = Arc::clone(&edge_shutdown);
    let edge_task = tokio::spawn(async move {
        edge_server.serve(edge_shutdown_bg.notified()).await;
    });

    // Edge peer must fail closed (drop connection / refuse block) when upstream returns 200 OK.
    assert!(download_over_bt_tcp(edge_addr, info_hash).await.is_err());

    edge_shutdown.notify_waiters();
    http_shutdown.notify_waiters();
    let _ = edge_task.await;
    let _ = http_task.await;
    Ok(())
}

#[tokio::test]
async fn converted_site_preserves_nonstandard_info_and_serves_local_and_edge_peers() -> TestResult {
    use sha2::{Digest, Sha256};
    let (_tmp, state) = make_test_state(Some("127.0.0.1:16891".to_owned())).await?;
    let root_sig = make_sol_sig(27);
    let info_sig = make_sol_sig(28);
    let chunk = 256 * 1024;
    let mut payload = vec![0x54; 2 * chunk + 1];
    payload[chunk] = 0x31;
    payload[2 * chunk] = 0xe2;
    let pieces: Vec<u8> = payload.chunks(65536).flat_map(sha1_digest).collect();
    let mut info = encode_bencoded_info_dict(payload.len() as u64, "song.bin", 65536, &pieces);
    info.pop();
    info.extend_from_slice(b"6:source5:radioe");
    let hash = sha1_digest(&info);
    let sha = |data: &[u8]| hex::encode(Sha256::digest(data));
    let store = |sig: &str, b: &[u8]| -> TestResult<serde_json::Value> {
        seed_cached_asset(
            &state,
            sig,
            BASE64_STD.encode(b),
            r#"{"filetype":"text/plain"}"#,
        )?;
        Ok(json!({"id":sig,"sha256":sha(b)}))
    };
    let mut refs = Vec::new();
    for (i, data) in payload.chunks(chunk).enumerate() {
        refs.push(store(&make_sol_sig(30 + u8::try_from(i)?), data)?);
    }
    let leaves = store(&make_sol_sig(33), &serde_json::to_vec(&refs)?)?;
    let metadata = store(&info_sig, &info)?;
    let info_index = store(&make_sol_sig(34), &serde_json::to_vec(&[metadata])?)?;
    let mut manifest = json!({
        "version":6,"name":"song.bin","bytes":payload.len(),"mime":"application/octet-stream","sha256":sha(&payload),
        "torrent":{"info_bytes":info.len(),"info_hash":hex::encode(hash),"index":info_index},
        "paths":{"payload.bin":{"chunked":{"version":1,"bytes":payload.len(),"chunkBytes":chunk,"index":leaves}}}
    });
    let marker = r#"{"filename":"iqgit-blob:forever-magnet-manifest.json","filetype":"application/octet-stream"}"#;
    seed_cached_asset(
        &state,
        &root_sig,
        BASE64_STD.encode(serde_json::to_vec(&manifest)?),
        marker,
    )?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let router = build_router(Arc::clone(&state));
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let client = reqwest::Client::new();
    let announce = format!("{origin}/announce/{root_sig}");
    let tracker = client
        .get(format!(
            "{announce}?info_hash={}",
            percent_encode_raw_bytes(&hash)
        ))
        .send()
        .await?
        .bytes()
        .await?;
    assert_eq!(
        decode_bencode_prefix(&tracker)
            .ok_or("bad tracker")?
            .0
            .dict_get_int(b"complete"),
        Some(1)
    );
    let torrent = client
        .get(format!("{origin}/torrent/{root_sig}.torrent"))
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(torrent.headers()["x-iq-infohash"], hex::encode(hash));
    let bytes = torrent.bytes().await?;
    let web_seed = format!("{origin}/site/{root_sig}/payload.bin");
    assert_eq!(
        bytes.as_ref(),
        iq_gateway::torrent::encode_bep19_torrent_with_announce(
            &info,
            std::slice::from_ref(&web_seed),
            Some(&announce)
        )
    );
    for backend in [
        BtPeerBackend::Local {
            state: Arc::clone(&state),
            upstream: None,
        },
        BtPeerBackend::Edge(EdgeUpstream::new(origin.clone())?),
    ] {
        let peer = BtPeerServer::bind("127.0.0.1:0", backend).await?;
        let addr = peer.local_addr()?;
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            peer.serve(async {
                let _ = stopped.await;
            })
            .await;
        });
        let (actual_info, actual) = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            download_over_bt_tcp(addr, hash),
        )
        .await??;
        assert_eq!(actual_info, info);
        assert_eq!(actual, payload);
        let _ = stop.send(());
        join.await?;
    }
    let bad_sig = make_sol_sig(38);
    manifest["torrent"]["info_hash"] = json!("0".repeat(40));
    seed_cached_asset(
        &state,
        &bad_sig,
        BASE64_STD.encode(serde_json::to_vec(&manifest)?),
        marker,
    )?;
    let bad = client
        .get(format!("{origin}/torrent/{bad_sig}.torrent"))
        .send()
        .await?;
    assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(state.bt_registry.get_by_sig(&bad_sig).is_none());
    server.abort();
    Ok(())
}

struct SeededChunkedSiteTorrent {
    root_sig: String,
    payload_index_sig: String,
    torrent_index_sig: String,
    chunk_sigs: Vec<String>,
    payload: Vec<u8>,
    info_hash: [u8; 20],
    info_hash_hex: String,
}

fn seed_chunked_site_torrent(
    state: &AppState,
    seed_base: u8,
    payload: Vec<u8>,
    piece_len: u64,
) -> TestResult<SeededChunkedSiteTorrent> {
    use sha2::{Digest, Sha256};

    let chunk_size = 256 * 1024usize;
    let root_sig = make_sol_sig(seed_base);
    let payload_index_sig = make_sol_sig(seed_base.wrapping_add(1));
    let info_chunk_sig = make_sol_sig(seed_base.wrapping_add(2));
    let torrent_index_sig = make_sol_sig(seed_base.wrapping_add(3));

    let pieces: Vec<u8> = payload
        .chunks(usize::try_from(piece_len)?)
        .flat_map(sha1_digest)
        .collect();
    let info = encode_bencoded_info_dict(payload.len() as u64, "archive.bin", piece_len, &pieces);
    let info_hash = sha1_digest(&info);
    let info_hash_hex = hex::encode(info_hash);
    let sha = |data: &[u8]| hex::encode(Sha256::digest(data));
    let store = |sig: &str, bytes: &[u8]| -> TestResult<serde_json::Value> {
        seed_cached_asset(
            state,
            sig,
            BASE64_STD.encode(bytes),
            r#"{"filetype":"text/plain"}"#,
        )?;
        Ok(json!({ "id": sig, "sha256": sha(bytes) }))
    };

    let mut refs = Vec::new();
    let mut chunk_sigs = Vec::new();
    for (idx, chunk) in payload.chunks(chunk_size).enumerate() {
        let csig = make_sol_sig(seed_base.wrapping_add(10 + u8::try_from(idx)?));
        refs.push(store(&csig, chunk)?);
        chunk_sigs.push(csig);
    }
    let leaves = store(&payload_index_sig, &serde_json::to_vec(&refs)?)?;
    let info_chunk = store(&info_chunk_sig, &info)?;
    let info_index = store(&torrent_index_sig, &serde_json::to_vec(&[info_chunk])?)?;

    let manifest = json!({
        "version": 6,
        "name": "archive.bin",
        "bytes": payload.len(),
        "mime": "application/octet-stream",
        "sha256": sha(&payload),
        "torrent": {
            "info_bytes": info.len(),
            "info_hash": info_hash_hex,
            "index": info_index,
        },
        "paths": {
            "payload.bin": {
                "chunked": {
                    "version": 1,
                    "bytes": payload.len(),
                    "chunkBytes": chunk_size,
                    "index": leaves,
                }
            }
        }
    });
    let marker = r#"{"filename":"iqgit-blob:forever-magnet-manifest.json","filetype":"application/octet-stream"}"#;
    seed_cached_asset(
        state,
        &root_sig,
        BASE64_STD.encode(serde_json::to_vec(&manifest)?),
        marker,
    )?;

    Ok(SeededChunkedSiteTorrent {
        root_sig,
        payload_index_sig,
        torrent_index_sig,
        chunk_sigs,
        payload,
        info_hash,
        info_hash_hex,
    })
}

async fn open_bt_peer_session(peer_addr: SocketAddr, info_hash: [u8; 20]) -> TestResult<TcpStream> {
    let mut stream = TcpStream::connect(peer_addr).await?;
    let mut hs = [0u8; 68];
    hs[0..20].copy_from_slice(BT_PROTOCOL_HEADER);
    hs[25] = 0x10;
    hs[28..48].copy_from_slice(&info_hash);
    hs[48..68].copy_from_slice(b"-TEST00-0123456789ab");
    stream.write_all(&hs).await?;
    stream.flush().await?;

    let mut reply_hs = [0u8; 68];
    stream.read_exact(&mut reply_hs).await?;
    assert_eq!(&reply_hs[28..48], &info_hash);

    // Drain BEP 10 extended handshake, Bitfield, and Unchoke.
    let (ext_id, _) = read_bt_frame(&mut stream).await?;
    assert_eq!(ext_id, 20);
    let (bf_id, _) = read_bt_frame(&mut stream).await?;
    assert_eq!(bf_id, 5);
    let (unchoke_id, _) = read_bt_frame(&mut stream).await?;
    assert_eq!(unchoke_id, 1);
    Ok(stream)
}

async fn request_bt_block(
    stream: &mut TcpStream,
    piece_index: u32,
    begin: u32,
    length: u32,
) -> TestResult<Vec<u8>> {
    let mut req = [0u8; 12];
    req[0..4].copy_from_slice(&piece_index.to_be_bytes());
    req[4..8].copy_from_slice(&begin.to_be_bytes());
    req[8..12].copy_from_slice(&length.to_be_bytes());
    write_bt_frame(stream, 6, &req).await?;

    let (msg_id, body) = read_bt_frame(stream).await?;
    assert_eq!(msg_id, 7);
    assert_eq!(
        u32::from_be_bytes([body[0], body[1], body[2], body[3]]),
        piece_index
    );
    assert_eq!(
        u32::from_be_bytes([body[4], body[5], body[6], body[7]]),
        begin
    );
    Ok(body[8..].to_vec())
}

#[tokio::test]
async fn local_chunked_site_bt_peer_caches_verified_chunks_across_blocks_boundaries_and_enforces_moderation()
-> TestResult {
    let tmp = tempfile::tempdir()?;
    let admin_token = "test-admin-secret-token-cache-test";
    let cfg = GatewayConfig {
        cache_dir: tmp.path().join("cache"),
        staged_chunk_dir: Some(tmp.path().join("staged")),
        tpu: TpuConfig {
            mode: TpuMode::Disabled,
            ..TpuConfig::default()
        },
        solana_rpc_endpoints: vec!["http://127.0.0.1:9".to_string()],
        bt_public_addr: Some("127.0.0.1:16891".to_string()),
        admin_token: Some(admin_token.to_string()),
        ..Default::default()
    };
    let state = AppState::new(cfg).await?;
    let app = build_router(Arc::clone(&state));

    // Two full 256 KiB chunks + 17 trailing bytes, with 512 KiB piece_length so piece 0
    // spans across the exact chunk 0 -> chunk 1 boundary.
    let chunk_size = 256 * 1024usize;
    let mut payload = vec![0u8; 2 * chunk_size + 17];
    for (idx, slot) in payload.iter_mut().enumerate() {
        *slot = (idx.wrapping_mul(29) ^ (idx >> 5)) as u8;
    }
    let seeded = seed_chunked_site_torrent(&state, 60, payload, 512 * 1024)?;

    // Warm bt_registry via /torrent/{root_sig}.torrent.
    let warm = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{}.torrent", seeded.root_sig))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(warm.status(), StatusCode::OK);

    let peer = BtPeerServer::bind(
        "127.0.0.1:0",
        BtPeerBackend::Local {
            state: Arc::clone(&state),
            upstream: None,
        },
    )
    .await?;
    let peer_addr = peer.local_addr()?;
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let shutdown_bg = Arc::clone(&shutdown);
    let peer_task = tokio::spawn(async move {
        peer.serve(shutdown_bg.notified()).await;
    });

    let mut stream = open_bt_peer_session(peer_addr, seeded.info_hash).await?;

    // 1. Read first 16 KiB block of chunk 0 to populate the bounded in-memory chunk cache.
    let block0 = request_bt_block(&mut stream, 0, 0, 16_384).await?;
    assert_eq!(block0, seeded.payload[0..16_384]);

    // 2. Purge verified-objects disk cache and SQLite Data/Site entries for chunk 0 and the
    //    manifest. Since RPC points at unreachable 127.0.0.1:9, subsequent 16 KiB reads in
    //    chunk 0 can ONLY succeed if served directly from the in-memory chunk cache without
    //    re-parsing the manifest or re-reading/re-hashing from disk/upstream.
    let verified_dir = tmp.path().join("cache").join("site-verified-objects");
    if verified_dir.exists() {
        for entry in std::fs::read_dir(&verified_dir)? {
            let entry = entry?;
            let _ = std::fs::remove_file(entry.path());
        }
    }
    state.cache.invalidate_prefix(
        CacheEntryType::Data,
        &format!("solana:{}", seeded.chunk_sigs[0]),
    );
    state
        .cache
        .invalidate_prefix(CacheEntryType::Data, &format!("solana:{}", seeded.root_sig));
    state
        .cache
        .invalidate_prefix(CacheEntryType::Site, &format!("solana:{}", seeded.root_sig));

    // All remaining 15 * 16 KiB blocks inside chunk 0 must hit memory with exact byte parity.
    for block_idx in 1u32..16 {
        let begin = block_idx * 16_384;
        let got = request_bt_block(&mut stream, 0, begin, 16_384).await?;
        let start = usize::try_from(begin)?;
        assert_eq!(got, seeded.payload[start..start + 16_384]);
    }

    // 3. Request a 16 KiB block spanning the chunk 0 -> chunk 1 boundary (last 8 KiB of
    //    memory-cached chunk 0 + first 8 KiB of freshly verified chunk 1).
    let cross_begin = u32::try_from(chunk_size - 8_192)?;
    let cross_got = request_bt_block(&mut stream, 0, cross_begin, 16_384).await?;
    assert_eq!(
        cross_got,
        seeded.payload[chunk_size - 8_192..chunk_size + 8_192]
    );

    // Purge disk/SQLite for chunk 1 too, proving chunk 1 is now hot in memory.
    if verified_dir.exists() {
        for entry in std::fs::read_dir(&verified_dir)? {
            let entry = entry?;
            let _ = std::fs::remove_file(entry.path());
        }
    }
    state.cache.invalidate_prefix(
        CacheEntryType::Data,
        &format!("solana:{}", seeded.chunk_sigs[1]),
    );
    let c1_begin = u32::try_from(chunk_size + 16_384)?;
    let c1_got = request_bt_block(&mut stream, 0, c1_begin, 16_384).await?;
    assert_eq!(
        c1_got,
        seeded.payload[chunk_size + 16_384..chunk_size + 32_768]
    );

    // 4. Block chunk 1's leaf sig while chunk 1 is HOT in memory: next block request in
    //    chunk 1 must fail closed (server drops connection instead of serving cached bytes).
    let block_chunk1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/admin/block-data")
                .header(header::AUTHORIZATION, format!("Bearer {admin_token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "id": seeded.chunk_sigs[1], "reason": "blocked chunk" }).to_string(),
                ))?,
        )
        .await?;
    assert_eq!(block_chunk1.status(), StatusCode::CREATED);

    let blocked_begin = u32::try_from(chunk_size + 32_768)?;
    assert!(
        request_bt_block(&mut stream, 0, blocked_begin, 16_384)
            .await
            .is_err()
    );

    // 5. Reconnect and confirm chunk 0 still serves from cache until payload.index.id is blocked.
    let mut stream2 = open_bt_peer_session(peer_addr, seeded.info_hash).await?;
    let c0_again = request_bt_block(&mut stream2, 0, 0, 16_384).await?;
    assert_eq!(c0_again, seeded.payload[0..16_384]);

    let block_index = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/admin/block-data")
                .header(header::AUTHORIZATION, format!("Bearer {admin_token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "id": seeded.payload_index_sig, "reason": "blocked index" })
                        .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(block_index.status(), StatusCode::CREATED);

    assert!(
        request_bt_block(&mut stream2, 0, 16_384, 16_384)
            .await
            .is_err()
    );

    shutdown.notify_waiters();
    let _ = peer_task.await;
    Ok(())
}

#[tokio::test]
async fn chunked_site_torrent_endpoint_fails_closed_451_when_payload_index_blocked_after_caching()
-> TestResult {
    let tmp = tempfile::tempdir()?;
    let admin_token = "test-admin-secret-token-site-451";
    let cfg = GatewayConfig {
        cache_dir: tmp.path().join("cache"),
        staged_chunk_dir: Some(tmp.path().join("staged")),
        tpu: TpuConfig {
            mode: TpuMode::Disabled,
            ..TpuConfig::default()
        },
        solana_rpc_endpoints: vec!["http://127.0.0.1:9".to_string()],
        bt_public_addr: Some("127.0.0.1:16891".to_string()),
        admin_token: Some(admin_token.to_string()),
        ..Default::default()
    };
    let state = AppState::new(cfg).await?;
    let app = build_router(Arc::clone(&state));

    let payload = vec![0x42u8; 32_768];
    let seeded = seed_chunked_site_torrent(&state, 90, payload, 16_384)?;

    // 1. Warm /torrent/<root_sig>.torrent so TorrentMeta is cached in bt_registry.
    let warm = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{}.torrent", seeded.root_sig))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(warm.status(), StatusCode::OK);
    let cached_meta = state
        .bt_registry
        .get_by_sig(&seeded.root_sig)
        .ok_or("expected cached ChunkedSite TorrentMeta in bt_registry")?;

    // 2. Block payload.index.id directly in SQLite (simulating a stale bt_registry entry
    //    already cached in memory) and verify /torrent/<root_sig>.torrent fails closed with 451!
    let mut admin_headers = axum::http::HeaderMap::new();
    admin_headers.insert(
        header::AUTHORIZATION,
        axum::http::HeaderValue::from_str(&format!("Bearer {admin_token}"))?,
    );
    let admin = iq_gateway::auth::authenticate_admin_header(Some(admin_token), &admin_headers)
        .ok_or("failed to authenticate admin")?;
    state
        .cache
        .block_content(&admin, &seeded.payload_index_sig, "dmca payload index")?;
    assert!(
        state.bt_registry.get_by_sig(&seeded.root_sig).is_some(),
        "entry must still be in bt_registry before request to prove cached path fails closed"
    );

    let denied = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{}.torrent", seeded.root_sig))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(denied.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    assert_eq!(
        denied
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(state.bt_registry.get_by_sig(&seeded.root_sig).is_none());

    // /announce and /bt/lookup must also fail closed even if a stale entry is present.
    state.bt_registry.insert(Arc::clone(&cached_meta));
    let lookup_denied = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/bt/lookup/{}", seeded.info_hash_hex))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        lookup_denied.status(),
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
    );
    assert!(
        state
            .bt_registry
            .get_by_info_hash(&seeded.info_hash)
            .is_none()
    );

    let encoded_hash = percent_encode_raw_bytes(&seeded.info_hash);
    let ann_denied = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/announce/{}?info_hash={encoded_hash}&port=6881",
                    seeded.root_sig
                ))
                .body(Body::empty())?,
        )
        .await?;
    let ann_bytes = ann_denied.into_body().collect().await?.to_bytes();
    let (ann_dict, _) = decode_bencode_prefix(&ann_bytes).ok_or("invalid announce bencode")?;
    assert!(ann_dict.dict_get_bytes(b"failure reason").is_some());

    // 3. Unblock payload.index.id, re-warm bt_registry, then block via POST /admin/block-data:
    //    bt_registry must evict immediately and /torrent must return 451.
    state
        .cache
        .unblock_content(&admin, &seeded.payload_index_sig)?;
    let rewarm = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{}.torrent", seeded.root_sig))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(rewarm.status(), StatusCode::OK);
    assert!(state.bt_registry.get_by_sig(&seeded.root_sig).is_some());

    let admin_block = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/admin/block-data")
                .header(header::AUTHORIZATION, format!("Bearer {admin_token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "id": seeded.payload_index_sig, "reason": "admin block" }).to_string(),
                ))?,
        )
        .await?;
    assert_eq!(admin_block.status(), StatusCode::CREATED);
    assert!(state.bt_registry.get_by_sig(&seeded.root_sig).is_none());

    let denied_again = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{}.torrent", seeded.root_sig))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        denied_again.status(),
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
    );

    // 4. Blocking torrent.index.id while cached in bt_registry must also return 451.
    state
        .cache
        .unblock_content(&admin, &seeded.payload_index_sig)?;
    let rewarm2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{}.torrent", seeded.root_sig))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(rewarm2.status(), StatusCode::OK);
    state
        .cache
        .block_content(&admin, &seeded.torrent_index_sig, "blocked info index")?;
    let info_denied = app
        .oneshot(
            Request::builder()
                .uri(format!("/torrent/{}.torrent", seeded.root_sig))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(
        info_denied.status(),
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
    );
    assert!(state.bt_registry.get_by_sig(&seeded.root_sig).is_none());

    Ok(())
}
