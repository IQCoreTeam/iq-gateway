use std::io::SeekFrom;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rand::Rng;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::config::NetworkMode;
use crate::routes::AppState;
use crate::routes_media::load_media_read_through;
use crate::torrent::{
    BtLookupResponse, BtRegistry, TorrentMeta, TorrentSource, bencode_bytes, bencode_i64,
    bencode_u64, decode_bencode_prefix,
};

pub const BT_MAX_CONCURRENT_PEERS: usize = 256;
pub const BT_IO_TIMEOUT: Duration = Duration::from_secs(30);
pub const BT_MAX_BLOCK_REQUEST_BYTES: u32 = 128 * 1024;
pub const BT_MAX_INCOMING_MSG_BYTES: u32 = 64 * 1024;
pub const BT_UT_METADATA_PIECE_SIZE: usize = 16_384;
pub const BT_OUR_UT_METADATA_EXT_ID: u8 = 1;
pub const BT_PROTOCOL_HEADER: &[u8; 20] = b"\x13BitTorrent protocol";
const BT_EDGE_READAHEAD_BYTES: u64 = 2 * 1024 * 1024;

/// Per-connection bounded read-ahead window (at most 2 MiB) so edge mode serves 128 consecutive
/// 16 KiB BitTorrent block requests from a single upstream HTTP 206 Range fetch.
struct EdgeReadAhead {
    offset: u64,
    data: Vec<u8>,
}

impl EdgeReadAhead {
    fn slice(&self, offset: u64, length: usize) -> Option<Vec<u8>> {
        if offset < self.offset {
            return None;
        }
        let rel = usize::try_from(offset - self.offset).ok()?;
        let end = rel.checked_add(length)?;
        if end <= self.data.len() {
            Some(self.data[rel..end].to_vec())
        } else {
            None
        }
    }
}

/// Upstream HTTP gateway client for zero-disk edge BitTorrent TCP peer mode.
#[derive(Clone)]
pub struct EdgeUpstream {
    base_url: String,
    client: reqwest::Client,
    registry: Arc<BtRegistry>,
}

impl EdgeUpstream {
    pub fn new(base_url: String) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .timeout(BT_IO_TIMEOUT)
            .pool_max_idle_per_host(64)
            .build()?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client,
            registry: Arc::new(BtRegistry::default()),
        })
    }

    pub async fn lookup_meta(&self, info_hash: &[u8; 20]) -> Option<Arc<TorrentMeta>> {
        if let Some(cached) = self.registry.get_by_info_hash(info_hash) {
            return Some(cached);
        }
        let hex_hash = hex::encode(info_hash);
        let url = format!("{}/bt/lookup/{hex_hash}", self.base_url);
        let resp = self.client.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let lookup: BtLookupResponse = resp.json().await.ok()?;
        let verified = lookup.into_verified_meta(info_hash)?;
        let arc = Arc::new(verified);
        self.registry.insert(Arc::clone(&arc));
        Some(arc)
    }

    async fn read_block(
        &self,
        meta: &TorrentMeta,
        offset: u64,
        length: usize,
        read_ahead: &mut Option<EdgeReadAhead>,
    ) -> Option<Vec<u8>> {
        if length == 0 {
            return Some(Vec::new());
        }
        if let Some(cached) = read_ahead.as_ref().and_then(|ra| ra.slice(offset, length)) {
            return Some(cached);
        }

        let remaining_in_file = meta.length.checked_sub(offset)?;
        let fetch_len = remaining_in_file.min(BT_EDGE_READAHEAD_BYTES.max(length as u64));
        let end_inclusive = offset.checked_add(fetch_len)?.checked_sub(1)?;
        let url = format!("{}{}", self.base_url, meta.source.path(&meta.source_sig));
        let range_header = format!("bytes={offset}-{end_inclusive}");
        let mut resp = self
            .client
            .get(&url)
            .header(reqwest::header::RANGE, range_header)
            .send()
            .await
            .ok()?;

        if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return None;
        }
        if meta.source == TorrentSource::ChunkedSite {
            let expected = format!("bytes {offset}-{end_inclusive}/{}", meta.length);
            if resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)?
                .to_str()
                .ok()?
                != expected
            {
                return None;
            }
        }
        let max_bytes = usize::try_from(fetch_len).ok()?;
        if let Some(cl) = resp.content_length()
            && cl > fetch_len
        {
            return None;
        }
        let mut buf = Vec::with_capacity(
            resp.content_length()
                .and_then(|cl| usize::try_from(cl).ok())
                .unwrap_or(length)
                .min(max_bytes),
        );
        while let Some(chunk) = resp.chunk().await.ok()? {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                return None;
            }
            buf.extend_from_slice(&chunk);
        }
        if buf.len() < length
            || (meta.source == TorrentSource::ChunkedSite && buf.len() != max_bytes)
        {
            return None;
        }
        let out = buf[..length].to_vec();
        *read_ahead = Some(EdgeReadAhead { offset, data: buf });
        Some(out)
    }
}

fn is_meta_blocked(state: &AppState, meta: &TorrentMeta) -> bool {
    state.cache.is_blocked(&meta.sig).ok().flatten().is_some()
        || state
            .cache
            .is_blocked(&meta.source_sig)
            .ok()
            .flatten()
            .is_some()
}

#[derive(Clone)]
pub enum BtPeerBackend {
    Local {
        state: Arc<AppState>,
        upstream: Option<EdgeUpstream>,
    },
    Edge(EdgeUpstream),
}

impl BtPeerBackend {
    async fn lookup_meta(&self, info_hash: &[u8; 20]) -> Option<Arc<TorrentMeta>> {
        match self {
            Self::Local { state, upstream } => {
                let meta = if let Some(m) = state.bt_registry.get_by_info_hash(info_hash) {
                    Some(m)
                } else if let Some(up) = upstream {
                    up.lookup_meta(info_hash).await
                } else {
                    None
                }?;
                if is_meta_blocked(state, &meta) {
                    state.bt_registry.remove_by_sig(&meta.sig);
                    state.bt_registry.remove_by_sig(&meta.source_sig);
                    return None;
                }
                Some(meta)
            }
            Self::Edge(up) => up.lookup_meta(info_hash).await,
        }
    }

    async fn read_block(
        &self,
        meta: &TorrentMeta,
        offset: u64,
        length: usize,
        open_file: &mut Option<File>,
        read_ahead: &mut Option<EdgeReadAhead>,
    ) -> Option<Vec<u8>> {
        match self {
            Self::Local { state, upstream } => {
                if let Some(bytes) =
                    read_local_block(state, meta, offset, length, open_file, upstream.is_none())
                        .await
                {
                    return Some(bytes);
                }
                if let Some(up) = upstream {
                    return up.read_block(meta, offset, length, read_ahead).await;
                }
                None
            }
            Self::Edge(up) => up.read_block(meta, offset, length, read_ahead).await,
        }
    }
}

async fn read_local_block(
    state: &Arc<AppState>,
    meta: &TorrentMeta,
    offset: u64,
    length: usize,
    open_file: &mut Option<File>,
    allow_rpc_read_through: bool,
) -> Option<Vec<u8>> {
    if is_meta_blocked(state, meta) {
        *open_file = None;
        return None;
    }
    if meta.source == TorrentSource::ChunkedSite {
        let net = NetworkMode::Solana;
        let site = crate::routes::load_site_manifest(state, net, &meta.source_sig)
            .await
            .ok()?;
        let payload = site.files.get("payload.bin")?.chunked.as_ref()?;
        let end = offset
            .checked_add(u64::try_from(length).ok()?)?
            .checked_sub(1)?;
        if payload.bytes != meta.length
            || end >= meta.length
            || state.cache.is_blocked(&payload.index.id).ok()?.is_some()
        {
            return None;
        }
        return crate::routes::read_site_bytes(state, net, payload, offset, end)
            .await
            .ok();
    }
    if open_file.is_none() {
        let net = if meta.source_sig.starts_with("0x") || meta.source_sig.starts_with("0X") {
            state.config.default_evm_network
        } else {
            NetworkMode::Solana
        };
        let path = if let Some(ref p) = meta.media_path
            && tokio::fs::metadata(p).await.is_ok()
        {
            p.clone()
        } else if let Ok(Some(rec)) = state
            .cache
            .get_media_disk_entry(net.as_str(), &meta.source_sig)
        {
            rec.bin_path
        } else if allow_rpc_read_through {
            let rec = load_media_read_through(state, net, &meta.source_sig)
                .await
                .ok()?;
            rec.bin_path
        } else {
            return None;
        };
        let file = File::open(path).await.ok()?;
        *open_file = Some(file);
    }

    let file = open_file.as_mut()?;
    file.seek(SeekFrom::Start(offset)).await.ok()?;
    let mut buf = vec![0u8; length];
    file.read_exact(&mut buf).await.ok()?;
    Some(buf)
}

/// Async BitTorrent TCP peer seeder supporting BEP 3, BEP 9 (`ut_metadata`), and BEP 10.
pub struct BtPeerServer {
    listener: TcpListener,
    backend: BtPeerBackend,
    permits: Arc<Semaphore>,
}

impl BtPeerServer {
    pub async fn bind(bind_addr: &str, backend: BtPeerBackend) -> std::io::Result<Self> {
        let listener = TcpListener::bind(bind_addr).await?;
        Ok(Self {
            listener,
            backend,
            permits: Arc::new(Semaphore::new(BT_MAX_CONCURRENT_PEERS)),
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub async fn serve(self, shutdown: impl std::future::Future<Output = ()>) {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => {
                    tracing::info!("BitTorrent TCP peer seeder shutting down");
                    break;
                }
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((stream, _peer_addr)) => {
                            let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
                                drop(stream);
                                continue;
                            };
                            let backend = self.backend.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let _ = handle_peer_connection(stream, backend).await;
                            });
                        }
                        Err(err) => {
                            tracing::warn!("BitTorrent TCP accept error: {err}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }
    }
}

fn generate_peer_id() -> [u8; 20] {
    let mut id = [0u8; 20];
    id[0..8].copy_from_slice(b"-IQ2000-");
    let mut rng = rand::thread_rng();
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    for slot in &mut id[8..20] {
        let idx = rng.gen_range(0..ALPHABET.len());
        *slot = ALPHABET[idx];
    }
    id
}

/// Builds a BEP 3 Bitfield payload with all `num_pieces` bits set to 1 (MSB-first, trailing pad bits 0).
pub fn build_full_bitfield(num_pieces: u64) -> Vec<u8> {
    let byte_len = usize::try_from(num_pieces.div_ceil(8)).unwrap_or(0);
    let mut bits = vec![0xFFu8; byte_len];
    let rem = (num_pieces % 8) as u32;
    if rem > 0
        && let Some(last) = bits.last_mut()
    {
        *last = 0xFFu8 << (8 - rem);
    }
    bits
}

fn build_bep10_extended_handshake(metadata_size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.push(b'd');

    bencode_bytes(&mut out, b"m");
    out.push(b'd');
    bencode_bytes(&mut out, b"ut_metadata");
    bencode_u64(&mut out, u64::from(BT_OUR_UT_METADATA_EXT_ID));
    out.push(b'e');

    bencode_bytes(&mut out, b"metadata_size");
    bencode_u64(&mut out, metadata_size as u64);

    bencode_bytes(&mut out, b"v");
    bencode_bytes(&mut out, b"IQGateway/2.0");

    out.push(b'e');
    out
}

fn build_ut_metadata_data_payload(piece: i64, total_size: usize, slice: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + slice.len());
    out.push(b'd');
    bencode_bytes(&mut out, b"msg_type");
    bencode_u64(&mut out, 1);
    bencode_bytes(&mut out, b"piece");
    bencode_i64(&mut out, piece);
    bencode_bytes(&mut out, b"total_size");
    bencode_u64(&mut out, total_size as u64);
    out.push(b'e');
    out.extend_from_slice(slice);
    out
}

fn build_ut_metadata_reject_payload(piece: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    out.push(b'd');
    bencode_bytes(&mut out, b"msg_type");
    bencode_u64(&mut out, 2);
    bencode_bytes(&mut out, b"piece");
    bencode_i64(&mut out, piece);
    out.push(b'e');
    out
}

async fn write_frame(stream: &mut TcpStream, msg_id: u8, payload: &[u8]) -> std::io::Result<()> {
    let total_len = u32::try_from(1usize.saturating_add(payload.len()))
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    let mut header = [0u8; 5];
    header[0..4].copy_from_slice(&total_len.to_be_bytes());
    header[4] = msg_id;
    timeout(BT_IO_TIMEOUT, async {
        stream.write_all(&header).await?;
        if !payload.is_empty() {
            stream.write_all(payload).await?;
        }
        stream.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timeout"))?
}

async fn write_extended_frame(
    stream: &mut TcpStream,
    ext_id: u8,
    ext_payload: &[u8],
) -> std::io::Result<()> {
    let total_len = u32::try_from(2usize.saturating_add(ext_payload.len()))
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    let mut header = [0u8; 6];
    header[0..4].copy_from_slice(&total_len.to_be_bytes());
    header[4] = 20;
    header[5] = ext_id;
    timeout(BT_IO_TIMEOUT, async {
        stream.write_all(&header).await?;
        if !ext_payload.is_empty() {
            stream.write_all(ext_payload).await?;
        }
        stream.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timeout"))?
}

async fn write_piece_frame(
    stream: &mut TcpStream,
    index: u32,
    begin: u32,
    block: &[u8],
) -> std::io::Result<()> {
    let total_len = u32::try_from(9usize.saturating_add(block.len()))
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    let mut header = [0u8; 13];
    header[0..4].copy_from_slice(&total_len.to_be_bytes());
    header[4] = 7;
    header[5..9].copy_from_slice(&index.to_be_bytes());
    header[9..13].copy_from_slice(&begin.to_be_bytes());
    timeout(BT_IO_TIMEOUT, async {
        stream.write_all(&header).await?;
        stream.write_all(block).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timeout"))?
}

async fn handle_peer_connection(
    mut stream: TcpStream,
    backend: BtPeerBackend,
) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);

    // 1. Read 68-byte BEP 3 handshake.
    let mut hs = [0u8; 68];
    timeout(BT_IO_TIMEOUT, stream.read_exact(&mut hs))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "handshake timeout"))??;

    if &hs[0..20] != BT_PROTOCOL_HEADER {
        return Ok(());
    }

    let client_supports_bep10 = (hs[25] & 0x10) != 0;
    let mut info_hash = [0u8; 20];
    info_hash.copy_from_slice(&hs[28..48]);

    // 2. Lookup torrent metadata (local registry or edge upstream).
    let Some(meta) = backend.lookup_meta(&info_hash).await else {
        return Ok(());
    };

    // 3. Reply with 68-byte handshake (BEP 10 bit set).
    let mut reply_hs = [0u8; 68];
    reply_hs[0..20].copy_from_slice(BT_PROTOCOL_HEADER);
    reply_hs[25] = 0x10;
    reply_hs[28..48].copy_from_slice(&info_hash);
    reply_hs[48..68].copy_from_slice(&generate_peer_id());
    timeout(BT_IO_TIMEOUT, async {
        stream.write_all(&reply_hs).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "handshake write timeout"))??;

    // 4. Send BEP 10 extended handshake when supported by peer.
    if client_supports_bep10 {
        let ext_hs = build_bep10_extended_handshake(meta.info_bytes.len());
        write_extended_frame(&mut stream, 0, &ext_hs).await?;
    }

    // 5. Send Bitfield with all pieces marked present.
    let num_pieces = meta.length.div_ceil(meta.piece_length);
    let bitfield = build_full_bitfield(num_pieces);
    write_frame(&mut stream, 5, &bitfield).await?;

    // 6. Send Unchoke.
    write_frame(&mut stream, 1, &[]).await?;

    // 7. Message loop.
    let mut client_ut_metadata_id: Option<u8> = None;
    let mut open_file: Option<File> = None;
    let mut read_ahead: Option<EdgeReadAhead> = None;
    let mut len_buf = [0u8; 4];

    loop {
        let read_len_res = timeout(BT_IO_TIMEOUT, stream.read_exact(&mut len_buf)).await;
        match read_len_res {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
        let msg_len = u32::from_be_bytes(len_buf);
        if msg_len == 0 {
            continue;
        }
        if msg_len > BT_MAX_INCOMING_MSG_BYTES {
            break;
        }

        let mut msg = vec![0u8; msg_len as usize];
        let read_body_res = timeout(BT_IO_TIMEOUT, stream.read_exact(&mut msg)).await;
        match read_body_res {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }

        let msg_id = msg[0];
        let body = &msg[1..];

        match msg_id {
            // Interested, NotInterested, Have, Bitfield, Cancel, Port
            2 | 3 | 4 | 5 | 8 | 9 => {}
            // BEP 10 Extended message
            20 => {
                if body.is_empty() {
                    continue;
                }
                let ext_id = body[0];
                let ext_payload = &body[1..];
                if ext_id == 0 {
                    if let Some((val, _)) = decode_bencode_prefix(ext_payload)
                        && let Some(m_dict) = val.as_dict().and_then(|d| d.get(b"m".as_slice()))
                        && let Some(ut_id) = m_dict.dict_get_int(b"ut_metadata")
                        && (1..=255).contains(&ut_id)
                        && let Ok(id_u8) = u8::try_from(ut_id)
                    {
                        client_ut_metadata_id = Some(id_u8);
                    }
                } else if ext_id == BT_OUR_UT_METADATA_EXT_ID {
                    let Some((val, _)) = decode_bencode_prefix(ext_payload) else {
                        continue;
                    };
                    let Some(msg_type) = val.dict_get_int(b"msg_type") else {
                        continue;
                    };
                    let Some(piece) = val.dict_get_int(b"piece") else {
                        continue;
                    };
                    if msg_type == 0
                        && let Some(reply_ext_id) = client_ut_metadata_id
                    {
                        let total_size = meta.info_bytes.len();
                        let piece_start = usize::try_from(piece)
                            .ok()
                            .and_then(|p| p.checked_mul(BT_UT_METADATA_PIECE_SIZE));
                        if let Some(start) = piece_start
                            && start < total_size
                        {
                            let end = start
                                .saturating_add(BT_UT_METADATA_PIECE_SIZE)
                                .min(total_size);
                            let reply = build_ut_metadata_data_payload(
                                piece,
                                total_size,
                                &meta.info_bytes[start..end],
                            );
                            write_extended_frame(&mut stream, reply_ext_id, &reply).await?;
                        } else {
                            let reject = build_ut_metadata_reject_payload(piece);
                            write_extended_frame(&mut stream, reply_ext_id, &reject).await?;
                        }
                    }
                }
            }
            // BEP 3 Request: index (u32be), begin (u32be), length (u32be)
            6 => {
                if body.len() != 12 {
                    continue;
                }
                let index = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                let begin = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                let req_len = u32::from_be_bytes([body[8], body[9], body[10], body[11]]);

                if req_len == 0 || req_len > BT_MAX_BLOCK_REQUEST_BYTES {
                    continue;
                }
                let Some(end_in_piece) = u64::from(begin).checked_add(u64::from(req_len)) else {
                    continue;
                };
                if end_in_piece > meta.piece_length {
                    continue;
                }
                let Some(offset) = u64::from(index)
                    .checked_mul(meta.piece_length)
                    .and_then(|base| base.checked_add(u64::from(begin)))
                else {
                    continue;
                };
                let Some(end_offset) = offset.checked_add(u64::from(req_len)) else {
                    continue;
                };
                if end_offset > meta.length {
                    continue;
                }

                let Some(block) = backend
                    .read_block(
                        &meta,
                        offset,
                        req_len as usize,
                        &mut open_file,
                        &mut read_ahead,
                    )
                    .await
                else {
                    break;
                };
                write_piece_frame(&mut stream, index, begin, &block).await?;
            }
            _ => {}
        }
    }

    Ok(())
}
