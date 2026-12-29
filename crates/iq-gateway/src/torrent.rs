use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read;
use std::net::{SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::{Deserialize, Serialize};

use crate::chain::decode_asset_bytes_with_metadata;
use crate::config::is_valid_solana_signature;
use crate::site::normalize_host_header;
use crate::site_chunked::ChunkedSiteFile;

/// Secondary web seed gateway (`gateway.iqlabs.dev`) enforces a 100 MiB media cap.
/// Omit it from `url-list` for larger files so clients do not receive HTTP 413 responses.
pub const IQLABS_SECONDARY_WEB_SEED_MAX_BYTES: u64 = 100 * 1024 * 1024;
pub const IQLABS_SECONDARY_WEB_SEED_ORIGIN: &str = "https://gateway.iqlabs.dev";
pub const DEFAULT_PUBLIC_HOST: &str = "gateway.solanainternet.com";
pub const DEFAULT_BT_REGISTRY_MAX_ENTRIES: usize = 4_096;
pub const MIN_UNIVERSAL_PIECE_LENGTH: u64 = 256 * 1024;
pub const MAX_UNIVERSAL_PIECE_LENGTH: u64 = 32 * 1024 * 1024;
pub const TARGET_MAX_UNIVERSAL_PIECES: u64 = 64;
pub const BT_PUBLIC_ADDR_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TorrentError {
    InvalidJson(String),
    UnsupportedVersion(u64),
    InvalidName(&'static str),
    InvalidBytes(&'static str),
    InvalidSourceSig,
    InvalidInfoHash,
    InvalidPieceLength,
    InvalidPiecesBase64,
    InvalidPiecesLength { expected: u64, actual: usize },
    InfoHashMismatch { expected: String, actual: String },
}

impl std::fmt::Display for TorrentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidJson(msg) => write!(f, "not a valid Forever Magnet v7 manifest: {msg}"),
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported manifest version {v}: expected version 7")
            }
            Self::InvalidName(reason) => write!(f, "invalid manifest filename: {reason}"),
            Self::InvalidBytes(reason) => write!(f, "invalid manifest byte length: {reason}"),
            Self::InvalidSourceSig => write!(f, "invalid Solana sourceSig in manifest"),
            Self::InvalidInfoHash => {
                write!(f, "invalid torrent.info_hash: expected 40-char hex string")
            }
            Self::InvalidPieceLength => {
                write!(f, "invalid torrent.piece_length: expected positive integer")
            }
            Self::InvalidPiecesBase64 => write!(f, "invalid base64 in torrent.pieces"),
            Self::InvalidPiecesLength { expected, actual } => write!(
                f,
                "invalid torrent.pieces byte length: expected {expected}, got {actual}"
            ),
            Self::InfoHashMismatch { expected, actual } => write!(
                f,
                "torrent info_hash integrity check failed: manifest declares {expected}, computed {actual}"
            ),
        }
    }
}

impl std::error::Error for TorrentError {}

#[derive(Debug, Deserialize)]
struct RawForeverMagnetV7 {
    version: u64,
    name: String,
    bytes: u64,
    #[serde(rename = "sourceSig")]
    source_sig: String,
    torrent: RawTorrentMeta,
}

#[derive(Debug, Deserialize)]
struct RawTorrentMeta {
    info_hash: String,
    piece_length: u64,
    pieces: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedTorrentManifest {
    pub name: String,
    pub bytes: u64,
    pub source_sig: String,
    pub info_hash: String,
    pub piece_length: u64,
    pub pieces: Vec<u8>,
    pub info_bytes: Vec<u8>,
}

/// Decodes raw manifest bytes from an on-chain `ChainAsset` payload.
/// Supports plain UTF-8 JSON, `data:...;base64,...` data URLs, `iqgit-blob:` payloads,
/// and raw base64-encoded JSON (as written by Forever Magnet v7 manifests).
pub fn decode_manifest_json_bytes(
    data: &str,
    metadata: Option<&str>,
) -> Result<Vec<u8>, TorrentError> {
    let primary = decode_asset_bytes_with_metadata(data, metadata)
        .map_err(|e| TorrentError::InvalidJson(e.to_string()))?;

    let primary_trimmed = trim_ascii_whitespace(&primary);
    if primary_trimmed.starts_with(b"{") {
        return Ok(primary_trimmed.to_vec());
    }

    let stripped: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if let Ok(decoded) = BASE64_STD.decode(stripped.as_bytes()) {
        let decoded_trimmed = trim_ascii_whitespace(&decoded);
        if decoded_trimmed.starts_with(b"{") {
            return Ok(decoded_trimmed.to_vec());
        }
    }

    Ok(primary)
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

/// Validates a single-file torrent name (non-empty, no path separators or control chars,
/// and not `.` or `..`).
pub fn is_valid_torrent_filename(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    !name
        .chars()
        .any(|c| c == '/' || c == '\\' || c.is_control())
}

/// Sanitizes a manifest filename into a safe ASCII filename for `Content-Disposition`.
pub fn safe_ascii_torrent_download_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len().saturating_add(8));
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim().trim_matches('.');
    let base = if trimmed.is_empty() {
        "download"
    } else {
        trimmed
    };
    if base.to_ascii_lowercase().ends_with(".torrent") {
        base.to_string()
    } else {
        format!("{base}.torrent")
    }
}

/// Parses and fail-closed verifies a Forever Magnet v7 JSON manifest, returning the
/// canonical BitTorrent v1 bencoded `info` dictionary bytes after verifying `SHA-1(info) == info_hash`.
pub fn parse_and_verify_v7_manifest(
    json_bytes: &[u8],
) -> Result<VerifiedTorrentManifest, TorrentError> {
    let raw: RawForeverMagnetV7 =
        serde_json::from_slice(json_bytes).map_err(|e| TorrentError::InvalidJson(e.to_string()))?;

    if raw.version != 7 {
        return Err(TorrentError::UnsupportedVersion(raw.version));
    }
    if !is_valid_torrent_filename(&raw.name) {
        return Err(TorrentError::InvalidName(
            "must be a non-empty single-file name without path separators or control characters",
        ));
    }
    if raw.bytes == 0 {
        return Err(TorrentError::InvalidBytes("must be greater than 0"));
    }
    if !is_valid_solana_signature(&raw.source_sig) {
        return Err(TorrentError::InvalidSourceSig);
    }

    let info_hash_trimmed = raw.torrent.info_hash.trim();
    if info_hash_trimmed.len() != 40 || !info_hash_trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(TorrentError::InvalidInfoHash);
    }
    let expected_info_hash = info_hash_trimmed.to_ascii_lowercase();

    if raw.torrent.piece_length == 0 {
        return Err(TorrentError::InvalidPieceLength);
    }

    let piece_count = raw.bytes.div_ceil(raw.torrent.piece_length);
    let expected_pieces_len = piece_count
        .checked_mul(20)
        .ok_or(TorrentError::InvalidBytes("piece count overflow"))?;

    let pieces_b64_clean: String = raw
        .torrent
        .pieces
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let pieces = BASE64_STD
        .decode(pieces_b64_clean.as_bytes())
        .map_err(|_| TorrentError::InvalidPiecesBase64)?;

    if u64::try_from(pieces.len()).unwrap_or(u64::MAX) != expected_pieces_len {
        return Err(TorrentError::InvalidPiecesLength {
            expected: expected_pieces_len,
            actual: pieces.len(),
        });
    }

    let info_bytes =
        encode_bencoded_info_dict(raw.bytes, &raw.name, raw.torrent.piece_length, &pieces);
    let actual_info_hash = hex::encode(sha1_digest(&info_bytes));
    if actual_info_hash != expected_info_hash {
        return Err(TorrentError::InfoHashMismatch {
            expected: expected_info_hash,
            actual: actual_info_hash,
        });
    }

    Ok(VerifiedTorrentManifest {
        name: raw.name,
        bytes: raw.bytes,
        source_sig: raw.source_sig,
        info_hash: actual_info_hash,
        piece_length: raw.torrent.piece_length,
        pieces,
        info_bytes,
    })
}

/// Encodes the canonical BitTorrent v1 single-file `info` dictionary:
/// `d6:lengthi<bytes>e4:name<len>:<name>12:piece lengthi<piece_length>e6:pieces<pieces_len>:<pieces_bytes>e`
pub fn encode_bencoded_info_dict(
    bytes: u64,
    name: &str,
    piece_length: u64,
    pieces: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + name.len() + pieces.len());
    out.push(b'd');

    bencode_bytes(&mut out, b"length");
    bencode_u64(&mut out, bytes);

    bencode_bytes(&mut out, b"name");
    bencode_bytes(&mut out, name.as_bytes());

    bencode_bytes(&mut out, b"piece length");
    bencode_u64(&mut out, piece_length);

    bencode_bytes(&mut out, b"pieces");
    bencode_bytes(&mut out, pieces);

    out.push(b'e');
    out
}

/// Encodes a BEP 19 `.torrent` file containing the verified `info` dictionary and `url-list`:
/// `d4:info<info_bytes>8:url-listl<url1><url2>...ee`
pub fn encode_bep19_torrent(info_bytes: &[u8], web_seeds: &[String]) -> Vec<u8> {
    encode_bep19_torrent_with_announce(info_bytes, web_seeds, None)
}

/// Encodes a BEP 19 `.torrent` file with an optional BEP 3 HTTP tracker `announce` URL.
/// Dictionary keys are emitted in canonical lexicographical byte order (`announce`, `info`, `url-list`).
pub fn encode_bep19_torrent_with_announce(
    info_bytes: &[u8],
    web_seeds: &[String],
    announce: Option<&str>,
) -> Vec<u8> {
    let urls_est: usize = web_seeds.iter().map(|u| u.len() + 12).sum();
    let announce_est = announce.map_or(0, |a| a.len() + 20);
    let mut out = Vec::with_capacity(info_bytes.len() + urls_est + announce_est + 32);
    out.push(b'd');

    if let Some(announce_url) = announce {
        bencode_bytes(&mut out, b"announce");
        bencode_bytes(&mut out, announce_url.as_bytes());
    }

    bencode_bytes(&mut out, b"info");
    out.extend_from_slice(info_bytes);

    bencode_bytes(&mut out, b"url-list");
    out.push(b'l');
    for url in web_seeds {
        bencode_bytes(&mut out, url.as_bytes());
    }
    out.push(b'e');

    out.push(b'e');
    out
}

pub fn bencode_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(data);
}

pub fn bencode_u64(out: &mut Vec<u8>, value: u64) {
    out.push(b'i');
    out.extend_from_slice(value.to_string().as_bytes());
    out.push(b'e');
}

pub fn bencode_i64(out: &mut Vec<u8>, value: i64) {
    out.push(b'i');
    out.extend_from_slice(value.to_string().as_bytes());
    out.push(b'e');
}

/// Resolves the public origin (`scheme://host`) for BEP 19 web seed URLs from request headers.
/// Host precedence: `X-IQ-Host`, then `X-Forwarded-Host`, then `Host`, falling back to `gateway.solanainternet.com`.
/// Scheme precedence: `X-Forwarded-Proto` (`http` or `https`), otherwise `http` for `localhost` / `127.0.0.1` / `[::1]`
/// and `https` for all other hosts.
pub fn resolve_public_origin(
    x_iq_host: Option<&str>,
    x_forwarded_host: Option<&str>,
    host: Option<&str>,
    x_forwarded_proto: Option<&str>,
) -> (String, String) {
    let selected_host = [x_iq_host, x_forwarded_host, host]
        .into_iter()
        .flatten()
        .filter_map(|raw| {
            let first = raw.split(',').next().map(str::trim);
            let trimmed_fqdn = first.map(|h| h.strip_suffix('.').unwrap_or(h));
            normalize_host_header(trimmed_fqdn)
        })
        .next()
        .unwrap_or_else(|| DEFAULT_PUBLIC_HOST.to_string());

    let is_local = is_loopback_host(&selected_host);
    let proto = x_forwarded_proto
        .and_then(|raw| raw.split(',').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|p| p == "http" || p == "https")
        .unwrap_or_else(|| {
            if is_local {
                "http".to_string()
            } else {
                "https".to_string()
            }
        });

    let origin = format!("{proto}://{selected_host}");
    (origin, selected_host)
}

pub fn is_loopback_host(normalized_host: &str) -> bool {
    if normalized_host.starts_with("[::1]") {
        return true;
    }
    let host_only = normalized_host.split(':').next().unwrap_or(normalized_host);
    matches!(host_only, "localhost" | "127.0.0.1")
}

/// Builds the BEP 19 `url-list` web seed URLs for a manifest.
/// Always includes `<primary_origin>/media/<sourceSig>`.
/// Appends `https://gateway.iqlabs.dev/media/<sourceSig>` as a secondary web seed only when:
/// - `bytes <= 100 MiB` (to avoid HTTP 413 from `gateway.iqlabs.dev`),
/// - the primary origin is not `https://gateway.iqlabs.dev`, and
/// - the primary host is not `localhost` / `127.0.0.1` / `[::1]`.
pub fn build_web_seed_urls(
    primary_origin: &str,
    normalized_host: &str,
    source_sig: &str,
    bytes: u64,
) -> Vec<String> {
    let mut urls = vec![format!("{primary_origin}/media/{source_sig}")];
    let is_local = is_loopback_host(normalized_host);
    let is_iqlabs = primary_origin.eq_ignore_ascii_case(IQLABS_SECONDARY_WEB_SEED_ORIGIN)
        || normalized_host
            .split(':')
            .next()
            .is_some_and(|h| h.eq_ignore_ascii_case("gateway.iqlabs.dev"));

    if bytes <= IQLABS_SECONDARY_WEB_SEED_MAX_BYTES && !is_local && !is_iqlabs {
        urls.push(format!(
            "{IQLABS_SECONDARY_WEB_SEED_ORIGIN}/media/{source_sig}"
        ));
    }
    urls
}

/// Streaming RFC 3174 / FIPS 180-4 SHA-1 hasher in pure safe Rust for O(1) RAM piece hashing.
#[derive(Debug, Clone)]
pub struct Sha1Hasher {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Default for Sha1Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha1Hasher {
    pub fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }

        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let mut block = [0u8; 64];
            block.copy_from_slice(chunk);
            Self::compress(&mut self.state, &block);
        }

        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }

        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        let mut digest = [0u8; 20];
        for (idx, word) in self.state.iter().enumerate() {
            let start = idx * 4;
            digest[start..start + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    fn compress(state: &mut [u32; 5], chunk: &[u8; 64]) {
        let mut w = [0u32; 80];
        for (idx, word) in w.iter_mut().take(16).enumerate() {
            let offset = idx * 4;
            *word = u32::from_be_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];

        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
    }
}

/// Pure safe Rust RFC 3174 / FIPS 180-4 SHA-1 digest for BitTorrent v1 info_hash verification.
pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut hasher = Sha1Hasher::new();
    hasher.update(data);
    hasher.finalize()
}

/// Chooses a deterministic power-of-2 piece length starting at 256 KiB and doubling up to 32 MiB
/// until `ceil(file_len / piece_length) <= 64`, keeping BitTorrent v1 metadata compact.
pub fn choose_piece_length(file_len: u64) -> u64 {
    let mut piece_len = MIN_UNIVERSAL_PIECE_LENGTH;
    while piece_len < MAX_UNIVERSAL_PIECE_LENGTH
        && file_len.div_ceil(piece_len) > TARGET_MAX_UNIVERSAL_PIECES
    {
        piece_len = piece_len.saturating_mul(2);
    }
    piece_len
}

/// Returns true if raw JSON bytes look like an explicit Forever Magnet manifest (e.g. a JSON
/// object with a `"torrent"` key or a numeric `"version"` key that is not an `iq-session-patch-v1`
/// manifest), so malformed or wrong-version Forever Magnet manifests fail closed with 422.
pub fn looks_like_forever_magnet_manifest(json_bytes: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(json_bytes) else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.get("schema").and_then(serde_json::Value::as_str) == Some("iq-session-patch-v1") {
        return false;
    }
    obj.contains_key("torrent")
        || obj
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .is_some()
}

/// Maps a MIME type to a clean default file extension (without leading dot).
pub fn extension_for_mime(mime: &str) -> &'static str {
    let base = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "video/x-matroska" => "mkv",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/avif" => "avif",
        "image/svg+xml" => "svg",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/flac" => "flac",
        "audio/webm" => "weba",
        "application/pdf" => "pdf",
        "application/json" => "json",
        "application/zip" => "zip",
        "application/gzip" => "gz",
        "application/wasm" => "wasm",
        "text/plain" => "txt",
        "text/html" => "html",
        "text/css" => "css",
        "text/javascript" | "application/javascript" => "js",
        _ => "bin",
    }
}

/// Sanitizes a candidate filename into a safe ASCII single-file torrent name (no path separators
/// or control characters). Returns `None` if nothing usable remains.
pub fn sanitize_single_file_ascii_name(raw: &str) -> Option<String> {
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    if leaf.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(leaf.len());
    for ch in leaf.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ') {
            out.push(ch);
        } else if !ch.is_control() {
            out.push('_');
        }
    }
    let trimmed = out.trim().trim_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    let capped = if trimmed.len() > 180 {
        trimmed[..180].trim_end_matches(['.', ' '])
    } else {
        trimmed
    };
    if capped.is_empty() || !is_valid_torrent_filename(capped) {
        return None;
    }
    Some(capped.to_string())
}

/// Picks a clean single-file torrent filename from media disk metadata, inscription JSON metadata,
/// or falls back to `<sig>.<ext>` derived from the detected MIME type.
pub fn derive_universal_torrent_filename(
    sig: &str,
    media_filename: Option<&str>,
    raw_metadata: Option<&str>,
    mime: &str,
) -> String {
    let ext = extension_for_mime(mime);
    let mut candidate: Option<String> = media_filename.and_then(sanitize_single_file_ascii_name);

    if candidate.is_none()
        && let Some(meta_str) = raw_metadata
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(meta_str)
        && let Some(obj) = val.as_object()
    {
        for key in ["filename", "name", "title"] {
            if let Some(raw_val) = obj.get(key).and_then(serde_json::Value::as_str)
                && let Some(clean) = sanitize_single_file_ascii_name(raw_val)
            {
                candidate = Some(clean);
                break;
            }
        }
    }

    if let Some(name) = candidate {
        let has_ext = name.rsplit_once('.').is_some_and(|(stem, suffix)| {
            !stem.is_empty() && !suffix.is_empty() && suffix.len() <= 10
        });
        if has_ext {
            name
        } else {
            format!("{name}.{ext}")
        }
    } else {
        let safe_sig = sanitize_single_file_ascii_name(sig).unwrap_or_else(|| "asset".to_string());
        format!("{safe_sig}.{ext}")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TorrentSource {
    #[default]
    Media,
    ChunkedSite,
}

impl TorrentSource {
    fn is_media(&self) -> bool {
        *self == Self::Media
    }

    pub fn path(self, sig: &str) -> String {
        match self {
            Self::Media => format!("/media/{sig}"),
            Self::ChunkedSite => format!("/site/{sig}/payload.bin"),
        }
    }
}

/// Resolved metadata retains the exact original bencoded info dictionary.
#[derive(Debug, Clone)]
pub struct TorrentMeta {
    pub sig: String,
    pub source_sig: String,
    pub name: String,
    pub length: u64,
    pub piece_length: u64,
    pub info_hash: [u8; 20],
    pub info_hash_hex: String,
    pub info_bytes: Vec<u8>,
    pub source: TorrentSource,
    pub media_path: Option<PathBuf>,
    pub site_payload: Option<ChunkedSiteFile>,
    pub site_info_index_sig: Option<String>,
}

impl TorrentMeta {
    /// Returns every distinct signature governed by moderation for this torrent
    /// (manifest sig, media source sig, and any chunked-site payload/info index sigs).
    pub fn moderation_sigs(&self) -> impl Iterator<Item = &str> {
        let source_sig = (self.source_sig != self.sig).then_some(self.source_sig.as_str());
        let payload_index_sig = self
            .site_payload
            .as_ref()
            .map(|p| p.index.id.as_str())
            .filter(|s| *s != self.sig && Some(*s) != source_sig);
        let info_index_sig = self
            .site_info_index_sig
            .as_deref()
            .filter(|s| *s != self.sig && Some(*s) != source_sig && Some(*s) != payload_index_sig);
        std::iter::once(self.sig.as_str())
            .chain(source_sig)
            .chain(payload_index_sig)
            .chain(info_index_sig)
    }

    pub fn from_verified_v7(sig: &str, verified: VerifiedTorrentManifest) -> Option<Self> {
        let decoded_hash = hex::decode(&verified.info_hash).ok()?;
        let info_hash: [u8; 20] = decoded_hash.try_into().ok()?;
        Some(Self {
            sig: sig.to_string(),
            source_sig: verified.source_sig,
            name: verified.name,
            length: verified.bytes,
            piece_length: verified.piece_length,
            info_hash,
            info_hash_hex: verified.info_hash,
            info_bytes: verified.info_bytes,
            source: TorrentSource::Media,
            media_path: None,
            site_payload: None,
            site_info_index_sig: None,
        })
    }

    pub(crate) fn from_site_info(
        sig: &str,
        length: u64,
        expected_hash: &str,
        info_bytes: Vec<u8>,
    ) -> Option<Self> {
        let info_hash = sha1_digest(&info_bytes);
        let info_hash_hex = hex::encode(info_hash);
        if info_hash_hex != expected_hash || !is_valid_solana_signature(sig) || length == 0 {
            return None;
        }
        let (value, rest) = decode_bencode_prefix(&info_bytes)?;
        let dict = value.as_dict()?;
        if !rest.is_empty()
            || dict.contains_key(b"files".as_slice())
            || dict.contains_key(b"meta version".as_slice())
            || dict
                .get(b"private".as_slice())
                .is_some_and(|p| p.as_int() != Some(0))
            || u64::try_from(value.dict_get_int(b"length")?).ok()? != length
        {
            return None;
        }
        let name = std::str::from_utf8(value.dict_get_bytes(b"name")?).ok()?;
        let valid_name = |s: &str| is_valid_torrent_filename(s) && !s.contains(':');
        if !valid_name(name) {
            return None;
        }
        if let Some(alias) = dict.get(b"name.utf-8".as_slice())
            && !valid_name(std::str::from_utf8(alias.as_bytes()?).ok()?)
        {
            return None;
        }
        let piece_length = u32::try_from(value.dict_get_int(b"piece length")?).ok()?;
        let piece_length = u64::from(std::num::NonZeroU32::new(piece_length)?.get());
        let pieces = length.div_ceil(piece_length).checked_mul(20)?;
        if usize::try_from(pieces).ok()? != value.dict_get_bytes(b"pieces")?.len() {
            return None;
        }
        Some(Self {
            sig: sig.to_owned(),
            source_sig: sig.to_owned(),
            source: TorrentSource::ChunkedSite,
            name: name.to_owned(),
            length,
            piece_length,
            info_hash,
            info_hash_hex,
            info_bytes,
            media_path: None,
            site_payload: None,
            site_info_index_sig: None,
        })
    }

    pub fn to_lookup_response(&self) -> BtLookupResponse {
        BtLookupResponse {
            source: self.source,
            sig: self.sig.clone(),
            source_sig: self.source_sig.clone(),
            name: self.name.clone(),
            length: self.length,
            piece_length: self.piece_length,
            info_hash: self.info_hash_hex.clone(),
            info_bytes_base64: BASE64_STD.encode(&self.info_bytes),
        }
    }
}

/// JSON payload for `GET /bt/lookup/{info_hash_hex}` (used by zero-disk edge BitTorrent peers).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtLookupResponse {
    #[serde(default, skip_serializing_if = "TorrentSource::is_media")]
    pub source: TorrentSource,
    pub sig: String,
    #[serde(rename = "sourceSig")]
    pub source_sig: String,
    pub name: String,
    pub length: u64,
    #[serde(rename = "pieceLength")]
    pub piece_length: u64,
    #[serde(rename = "infoHash")]
    pub info_hash: String,
    #[serde(rename = "infoBytesBase64")]
    pub info_bytes_base64: String,
}

impl BtLookupResponse {
    /// Verifies `SHA-1(info_bytes) == expected_info_hash`, cross-checks `length`,
    /// `piece_length`, and `pieces` against the bencoded `info` dictionary, and
    /// validates `source_sig` as a valid Solana signature before converting into `TorrentMeta`.
    pub fn into_verified_meta(self, expected_info_hash: &[u8; 20]) -> Option<TorrentMeta> {
        if !is_valid_solana_signature(&self.source_sig) {
            return None;
        }
        if self.source == TorrentSource::ChunkedSite && self.sig != self.source_sig {
            return None;
        }
        let info_bytes = BASE64_STD.decode(self.info_bytes_base64.as_bytes()).ok()?;
        let actual_hash = sha1_digest(&info_bytes);
        if &actual_hash != expected_info_hash {
            return None;
        }
        let actual_hex = hex::encode(actual_hash);
        if !self.info_hash.eq_ignore_ascii_case(&actual_hex) {
            return None;
        }
        if self.source == TorrentSource::ChunkedSite {
            let meta =
                TorrentMeta::from_site_info(&self.sig, self.length, &actual_hex, info_bytes)?;
            return (meta.piece_length == self.piece_length && meta.name == self.name)
                .then_some(meta);
        }
        if self.length == 0 || self.piece_length == 0 {
            return None;
        }
        let (parsed_info, trailing) = decode_bencode_prefix(&info_bytes)?;
        if !trailing.is_empty() {
            return None;
        }
        let info_length = u64::try_from(parsed_info.dict_get_int(b"length")?).ok()?;
        let info_piece_length = u64::try_from(parsed_info.dict_get_int(b"piece length")?).ok()?;
        if info_length != self.length || info_piece_length != self.piece_length {
            return None;
        }
        let expected_pieces_len =
            usize::try_from(self.length.div_ceil(self.piece_length).checked_mul(20)?).ok()?;
        let info_pieces = parsed_info.dict_get_bytes(b"pieces")?;
        if info_pieces.len() != expected_pieces_len {
            return None;
        }
        Some(TorrentMeta {
            sig: self.sig,
            source_sig: self.source_sig,
            name: self.name,
            length: self.length,
            piece_length: self.piece_length,
            info_hash: actual_hash,
            info_hash_hex: actual_hex,
            info_bytes,
            source: self.source,
            media_path: None,
            site_payload: None,
            site_info_index_sig: None,
        })
    }
}

/// Streams SHA-1 piece hashes directly from a cached media file on disk in O(1) RAM
/// and constructs canonical BitTorrent v1 `TorrentMeta`.
pub fn build_torrent_meta_from_file(
    sig: &str,
    name: String,
    path: &Path,
    expected_length: u64,
) -> std::io::Result<TorrentMeta> {
    if expected_length == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "cannot build torrent for empty media file",
        ));
    }
    let piece_length = choose_piece_length(expected_length);
    let piece_count = usize::try_from(expected_length.div_ceil(piece_length)).unwrap_or(1);
    let mut pieces = Vec::with_capacity(piece_count.saturating_mul(20));

    let mut file = std::fs::File::open(path)?;
    let mut read_buf = [0u8; 64 * 1024];
    let mut current_hasher = Sha1Hasher::new();
    let mut piece_bytes_hashed: u64 = 0;
    let mut total_read: u64 = 0;

    loop {
        let n = file.read(&mut read_buf)?;
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(n as u64);
        let mut slice = &read_buf[..n];
        while !slice.is_empty() {
            let remaining_in_piece = piece_length.saturating_sub(piece_bytes_hashed);
            let take = usize::try_from(remaining_in_piece)
                .unwrap_or(slice.len())
                .min(slice.len());
            current_hasher.update(&slice[..take]);
            piece_bytes_hashed = piece_bytes_hashed.saturating_add(take as u64);
            slice = &slice[take..];

            if piece_bytes_hashed == piece_length {
                pieces.extend_from_slice(&current_hasher.finalize());
                current_hasher = Sha1Hasher::new();
                piece_bytes_hashed = 0;
            }
        }
    }

    if piece_bytes_hashed > 0 {
        pieces.extend_from_slice(&current_hasher.finalize());
    }

    if total_read != expected_length {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("media file size mismatch: expected {expected_length}, read {total_read}"),
        ));
    }

    let info_bytes = encode_bencoded_info_dict(expected_length, &name, piece_length, &pieces);
    let info_hash = sha1_digest(&info_bytes);
    let info_hash_hex = hex::encode(info_hash);

    Ok(TorrentMeta {
        sig: sig.to_string(),
        source_sig: sig.to_string(),
        name,
        length: expected_length,
        piece_length,
        info_hash,
        info_hash_hex,
        info_bytes,
        source: TorrentSource::Media,
        media_path: Some(path.to_path_buf()),
        site_payload: None,
        site_info_index_sig: None,
    })
}

#[derive(Default)]
struct BtRegistryInner {
    by_hash: HashMap<[u8; 20], Arc<TorrentMeta>>,
    by_sig: HashMap<String, Arc<TorrentMeta>>,
    order: VecDeque<([u8; 20], String)>,
}

/// Bounded in-memory registry mapping both `info_hash` (20 bytes) and `sig` to `TorrentMeta`.
pub struct BtRegistry {
    max_entries: usize,
    inner: RwLock<BtRegistryInner>,
}

impl Default for BtRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_BT_REGISTRY_MAX_ENTRIES)
    }
}

impl BtRegistry {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            inner: RwLock::new(BtRegistryInner::default()),
        }
    }

    pub fn insert(&self, meta: Arc<TorrentMeta>) {
        let Ok(mut guard) = self.inner.write() else {
            return;
        };
        let hash = meta.info_hash;
        let sig = meta.sig.clone();

        if guard.by_hash.contains_key(&hash) && guard.by_sig.contains_key(&sig) {
            guard.by_hash.insert(hash, Arc::clone(&meta));
            guard.by_sig.insert(sig, meta);
            return;
        }

        while guard.by_hash.len() >= self.max_entries {
            let Some((old_hash, old_sig)) = guard.order.pop_front() else {
                break;
            };
            guard.by_hash.remove(&old_hash);
            if guard
                .by_sig
                .get(&old_sig)
                .is_some_and(|existing| existing.info_hash == old_hash)
            {
                guard.by_sig.remove(&old_sig);
            }
        }

        guard.by_hash.insert(hash, Arc::clone(&meta));
        guard.by_sig.insert(sig.clone(), meta);
        guard.order.push_back((hash, sig));
    }

    pub fn get_by_info_hash(&self, info_hash: &[u8; 20]) -> Option<Arc<TorrentMeta>> {
        let guard = self.inner.read().ok()?;
        guard.by_hash.get(info_hash).cloned()
    }

    pub fn get_by_sig(&self, sig: &str) -> Option<Arc<TorrentMeta>> {
        let guard = self.inner.read().ok()?;
        guard.by_sig.get(sig).cloned()
    }

    pub fn remove_by_sig(&self, target: &str) -> usize {
        let Ok(mut guard) = self.inner.write() else {
            return 0;
        };
        let matching_hashes: Vec<[u8; 20]> = guard
            .by_hash
            .iter()
            .filter(|(_, meta)| meta.moderation_sigs().any(|s| s == target))
            .map(|(hash, _)| *hash)
            .collect();
        if matching_hashes.is_empty() {
            return 0;
        }
        for hash in &matching_hashes {
            if let Some(meta) = guard.by_hash.remove(hash) {
                guard.by_sig.remove(&meta.sig);
            }
        }
        guard
            .order
            .retain(|(hash, sig)| !matching_hashes.contains(hash) && sig != target);
        matching_hashes.len()
    }

    pub fn len(&self) -> usize {
        self.inner.read().map_or(0, |g| g.by_hash.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Parses raw percent-encoded binary 20-byte `info_hash` from an HTTP tracker query string.
/// BitTorrent clients percent-encode raw non-UTF-8 bytes (e.g. `%60%ff%9b...`), so we operate
/// directly on raw ASCII query bytes instead of UTF-8 string decoding.
pub fn parse_announce_info_hash(raw_query: &str) -> Option<[u8; 20]> {
    for pair in raw_query.split('&') {
        if let Some(raw_val) = pair.strip_prefix("info_hash=") {
            let decoded = percent_decode_raw_bytes(raw_val.as_bytes())?;
            return decoded.try_into().ok();
        }
    }
    None
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_raw_bytes(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' {
            if i + 2 >= input.len() {
                return None;
            }
            let hi = hex_nibble(input[i + 1])?;
            let lo = hex_nibble(input[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    Some(out)
}

/// Encodes a BEP 3 HTTP tracker failure response: `d14:failure reason<len>:<reason>e`.
pub fn encode_tracker_failure(reason: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(reason.len() + 32);
    out.push(b'd');
    bencode_bytes(&mut out, b"failure reason");
    bencode_bytes(&mut out, reason.as_bytes());
    out.push(b'e');
    out
}

/// Encodes a BEP 3 / BEP 23 compact HTTP tracker announce response.
/// Keys are emitted in canonical lexicographical order: `complete`, `incomplete`, `interval`,
/// `peers` (6-byte IPv4+port compact form), and optional `peers6` (18-byte IPv6+port compact form).
pub fn encode_tracker_announce_response(
    peer_v4: Option<SocketAddrV4>,
    peer_v6: Option<SocketAddrV6>,
    interval_secs: u64,
) -> Vec<u8> {
    let complete = u64::from(peer_v4.is_some() || peer_v6.is_some());
    let mut out = Vec::with_capacity(128);
    out.push(b'd');

    bencode_bytes(&mut out, b"complete");
    bencode_u64(&mut out, complete);

    bencode_bytes(&mut out, b"incomplete");
    bencode_u64(&mut out, 0);

    bencode_bytes(&mut out, b"interval");
    bencode_u64(&mut out, interval_secs);

    bencode_bytes(&mut out, b"peers");
    if let Some(v4) = peer_v4 {
        let mut compact = [0u8; 6];
        compact[0..4].copy_from_slice(&v4.ip().octets());
        compact[4..6].copy_from_slice(&v4.port().to_be_bytes());
        bencode_bytes(&mut out, &compact);
    } else {
        bencode_bytes(&mut out, &[]);
    }

    if let Some(v6) = peer_v6 {
        let mut compact6 = [0u8; 18];
        compact6[0..16].copy_from_slice(&v6.ip().octets());
        compact6[16..18].copy_from_slice(&v6.port().to_be_bytes());
        bencode_bytes(&mut out, b"peers6");
        bencode_bytes(&mut out, &compact6);
    }

    out.push(b'e');
    out
}

#[derive(Debug, Clone, Copy)]
struct CachedPublicPeers {
    resolved_at: Instant,
    v4: Option<SocketAddrV4>,
    v6: Option<SocketAddrV6>,
}

/// Resolves `IQ_BT_PUBLIC_ADDR` (`host:port`) via DNS and caches the IPv4/IPv6 endpoints for 60s
/// so magnet links and tracker URLs never need to hardcode raw IP addresses.
pub struct BtPublicAddrResolver {
    raw_addr: String,
    cache: tokio::sync::RwLock<Option<CachedPublicPeers>>,
}

impl BtPublicAddrResolver {
    pub fn new(raw_addr: String) -> Self {
        Self {
            raw_addr,
            cache: tokio::sync::RwLock::new(None),
        }
    }

    pub fn raw_addr(&self) -> &str {
        &self.raw_addr
    }

    pub async fn resolve(&self) -> (Option<SocketAddrV4>, Option<SocketAddrV6>) {
        {
            let guard = self.cache.read().await;
            if let Some(cached) = *guard
                && cached.resolved_at.elapsed() < BT_PUBLIC_ADDR_CACHE_TTL
            {
                return (cached.v4, cached.v6);
            }
        }

        let mut v4 = None;
        let mut v6 = None;
        if let Ok(sock) = self.raw_addr.parse::<SocketAddr>() {
            match sock {
                SocketAddr::V4(addr) => v4 = Some(addr),
                SocketAddr::V6(addr) => v6 = Some(addr),
            }
        } else if let Ok(addrs) = tokio::net::lookup_host(&self.raw_addr).await {
            for sock in addrs {
                match sock {
                    SocketAddr::V4(addr) if v4.is_none() => v4 = Some(addr),
                    SocketAddr::V6(addr) if v6.is_none() => v6 = Some(addr),
                    _ => {}
                }
            }
        }

        if v4.is_some() || v6.is_some() {
            let mut guard = self.cache.write().await;
            *guard = Some(CachedPublicPeers {
                resolved_at: Instant::now(),
                v4,
                v6,
            });
        }
        (v4, v6)
    }
}

/// Minimal safe bencode AST for parsing BEP 10 extended handshakes and BEP 9 `ut_metadata` messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BencodeValue {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<BencodeValue>),
    Dict(BTreeMap<Vec<u8>, BencodeValue>),
}

impl BencodeValue {
    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, BencodeValue>> {
        match self {
            Self::Dict(d) => Some(d),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    pub fn dict_get_int(&self, key: &[u8]) -> Option<i64> {
        self.as_dict()?.get(key)?.as_int()
    }

    pub fn dict_get_bytes(&self, key: &[u8]) -> Option<&[u8]> {
        self.as_dict()?.get(key)?.as_bytes()
    }
}

/// Decodes one bencoded value from the front of `input`, returning `(value, remaining_bytes)`.
pub fn decode_bencode_prefix(input: &[u8]) -> Option<(BencodeValue, &[u8])> {
    decode_bencode_depth(input, 0)
}

fn decode_bencode_depth(input: &[u8], depth: usize) -> Option<(BencodeValue, &[u8])> {
    if depth > 12 || input.is_empty() {
        return None;
    }
    match input[0] {
        b'i' => {
            let end = input.iter().position(|&b| b == b'e')?;
            let num_str = std::str::from_utf8(&input[1..end]).ok()?;
            let val = num_str.parse::<i64>().ok()?;
            Some((BencodeValue::Int(val), &input[end + 1..]))
        }
        b'l' => {
            let mut rest = &input[1..];
            let mut items = Vec::new();
            while !rest.is_empty() && rest[0] != b'e' {
                let (item, next) = decode_bencode_depth(rest, depth + 1)?;
                items.push(item);
                rest = next;
            }
            if rest.first() != Some(&b'e') {
                return None;
            }
            Some((BencodeValue::List(items), &rest[1..]))
        }
        b'd' => {
            let mut rest = &input[1..];
            let mut map = BTreeMap::new();
            while !rest.is_empty() && rest[0] != b'e' {
                let (key_val, after_key) = decode_bencode_depth(rest, depth + 1)?;
                let BencodeValue::Bytes(key) = key_val else {
                    return None;
                };
                let (val, after_val) = decode_bencode_depth(after_key, depth + 1)?;
                if map.insert(key, val).is_some() {
                    return None;
                }
                rest = after_val;
            }
            if rest.first() != Some(&b'e') {
                return None;
            }
            Some((BencodeValue::Dict(map), &rest[1..]))
        }
        b'0'..=b'9' => {
            let colon = input.iter().position(|&b| b == b':')?;
            let len_str = std::str::from_utf8(&input[..colon]).ok()?;
            let len = len_str.parse::<usize>().ok()?;
            let start = colon + 1;
            let end = start.checked_add(len)?;
            if end > input.len() {
                return None;
            }
            Some((
                BencodeValue::Bytes(input[start..end].to_vec()),
                &input[end..],
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sol_sig() -> String {
        bs58::encode([7u8; 64]).into_string()
    }

    fn build_valid_manifest_json(
        name: &str,
        payload: &[u8],
        piece_length: u64,
    ) -> (Vec<u8>, String) {
        let mut pieces = Vec::new();
        for chunk in payload.chunks(usize::try_from(piece_length).unwrap_or(1)) {
            pieces.extend_from_slice(&sha1_digest(chunk));
        }
        let bytes = payload.len() as u64;
        let info_bytes = encode_bencoded_info_dict(bytes, name, piece_length, &pieces);
        let info_hash = hex::encode(sha1_digest(&info_bytes));
        let manifest = serde_json::json!({
            "version": 7,
            "name": name,
            "bytes": bytes,
            "sourceSig": sample_sol_sig(),
            "torrent": {
                "info_hash": info_hash,
                "piece_length": piece_length,
                "pieces": BASE64_STD.encode(&pieces),
            }
        });
        (serde_json::to_vec(&manifest).unwrap_or_default(), info_hash)
    }

    #[test]
    fn sha1_matches_nist_test_vectors() {
        assert_eq!(
            hex::encode(sha1_digest(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hex::encode(sha1_digest(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex::encode(sha1_digest(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn valid_v7_manifest_produces_exact_bencode_and_info_hash() -> Result<(), TorrentError> {
        let payload = b"hello forever magnet v7 payload!";
        let (json_bytes, expected_hash) = build_valid_manifest_json("hello.bin", payload, 16);

        let verified = parse_and_verify_v7_manifest(&json_bytes)?;
        assert_eq!(verified.name, "hello.bin");
        assert_eq!(verified.bytes, payload.len() as u64);
        assert_eq!(verified.info_hash, expected_hash);
        assert_eq!(verified.pieces.len(), 40);
        assert_eq!(
            hex::encode(sha1_digest(&verified.info_bytes)),
            expected_hash
        );

        let seeds = build_web_seed_urls(
            "https://gateway.solanainternet.com",
            "gateway.solanainternet.com",
            &verified.source_sig,
            verified.bytes,
        );
        assert_eq!(seeds.len(), 2);
        assert_eq!(
            seeds[0],
            format!(
                "https://gateway.solanainternet.com/media/{}",
                verified.source_sig
            )
        );
        assert_eq!(
            seeds[1],
            format!("https://gateway.iqlabs.dev/media/{}", verified.source_sig)
        );

        let torrent_bytes = encode_bep19_torrent(&verified.info_bytes, &seeds);
        assert!(
            torrent_bytes.starts_with(
                b"d4:infod6:lengthi32e4:name9:hello.bin12:piece lengthi16e6:pieces40:"
            )
        );
        assert!(torrent_bytes.ends_with(b"ee"));
        Ok(())
    }

    #[test]
    fn large_file_over_100_mib_omits_iqlabs_secondary_seed() {
        let sig = sample_sol_sig();
        let seeds = build_web_seed_urls(
            "https://gateway.solanainternet.com",
            "gateway.solanainternet.com",
            &sig,
            IQLABS_SECONDARY_WEB_SEED_MAX_BYTES + 1,
        );
        assert_eq!(
            seeds,
            vec![format!("https://gateway.solanainternet.com/media/{sig}")]
        );
    }

    #[test]
    fn localhost_uses_http_and_omits_iqlabs_secondary_seed() {
        let (origin, host) = resolve_public_origin(None, None, Some("127.0.0.1:18791"), None);
        assert_eq!(origin, "http://127.0.0.1:18791");
        assert_eq!(host, "127.0.0.1:18791");
        let sig = sample_sol_sig();
        let seeds = build_web_seed_urls(&origin, &host, &sig, 1024);
        assert_eq!(seeds, vec![format!("http://127.0.0.1:18791/media/{sig}")]);
    }

    #[test]
    fn host_header_precedence_prefers_x_iq_host_then_x_forwarded_host() {
        let (origin, host) = resolve_public_origin(
            Some("gateway.solanainternet.com"),
            Some("internal.proxy.local"),
            Some("127.0.0.1:8080"),
            Some("https"),
        );
        assert_eq!(origin, "https://gateway.solanainternet.com");
        assert_eq!(host, "gateway.solanainternet.com");
    }

    #[test]
    fn tampered_info_hash_is_rejected() {
        let payload = b"tamper test";
        let (json_bytes, _) = build_valid_manifest_json("file.bin", payload, 16);
        let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&json_bytes) else {
            return;
        };
        val["torrent"]["info_hash"] = serde_json::json!("0000000000000000000000000000000000000000");
        let tampered = serde_json::to_vec(&val).unwrap_or_default();
        let err = parse_and_verify_v7_manifest(&tampered);
        assert!(matches!(err, Err(TorrentError::InfoHashMismatch { .. })));
    }

    #[test]
    fn rejects_non_v7_and_invalid_names() {
        let payload = b"abc";
        let (json_bytes, _) = build_valid_manifest_json("good.iso", payload, 16);
        let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&json_bytes) else {
            return;
        };
        val["version"] = serde_json::json!(6);
        let v6 = serde_json::to_vec(&val).unwrap_or_default();
        assert!(matches!(
            parse_and_verify_v7_manifest(&v6),
            Err(TorrentError::UnsupportedVersion(6))
        ));

        val["version"] = serde_json::json!(7);
        val["name"] = serde_json::json!("../evil.iso");
        let bad_name = serde_json::to_vec(&val).unwrap_or_default();
        assert!(matches!(
            parse_and_verify_v7_manifest(&bad_name),
            Err(TorrentError::InvalidName(_))
        ));
    }

    #[test]
    fn decodes_raw_base64_manifest_payload() -> Result<(), TorrentError> {
        let payload = b"raw base64 test";
        let (json_bytes, expected_hash) = build_valid_manifest_json("raw.bin", payload, 16);
        let encoded = BASE64_STD.encode(&json_bytes);
        let decoded = decode_manifest_json_bytes(&encoded, None)?;
        let verified = parse_and_verify_v7_manifest(&decoded)?;
        assert_eq!(verified.info_hash, expected_hash);
        Ok(())
    }

    #[test]
    fn streaming_sha1_matches_one_shot_across_arbitrary_chunk_sizes() {
        let mut data = Vec::with_capacity(4096);
        for i in 0..4096u32 {
            data.push((i.wrapping_mul(31) ^ (i >> 3)) as u8);
        }
        let expected = sha1_digest(&data);
        for step in [1usize, 7, 63, 64, 65, 191, 1024] {
            let mut hasher = Sha1Hasher::new();
            for chunk in data.chunks(step) {
                hasher.update(chunk);
            }
            assert_eq!(hasher.finalize(), expected);
        }
    }

    #[test]
    fn choose_piece_length_doubles_power_of_two_up_to_32_mib() {
        assert_eq!(choose_piece_length(1), 256 * 1024);
        assert_eq!(choose_piece_length(16 * 1024 * 1024), 256 * 1024);
        assert_eq!(choose_piece_length(17_350_656), 512 * 1024);
        assert_eq!(choose_piece_length(500 * 1024 * 1024), 8 * 1024 * 1024);
        assert_eq!(
            choose_piece_length(4 * 1024 * 1024 * 1024),
            32 * 1024 * 1024
        );
    }

    #[test]
    fn parse_announce_info_hash_handles_raw_non_utf8_percent_encoded_bytes() {
        let raw_hash: [u8; 20] = [
            0x60, 0xff, 0x9b, 0x00, 0x20, 0xfe, 0x80, 0x7f, 0x41, 0x5a, 0x61, 0x7a, 0x2d, 0x2e,
            0x5f, 0x7e, 0xde, 0xad, 0xbe, 0xef,
        ];
        let query = "peer_id=-qB4600-123456789012&info_hash=%60%ff%9b%00%20%fe%80%7fAZaz-._~%de%ad%be%ef&port=6881&compact=1";
        assert_eq!(parse_announce_info_hash(query), Some(raw_hash));
        assert_eq!(parse_announce_info_hash("info_hash=%60%ff"), None);
        assert_eq!(parse_announce_info_hash("info_hash=%ZZ"), None);
        assert_eq!(parse_announce_info_hash("port=6881"), None);
    }

    #[test]
    fn tracker_bencode_responses_match_bep3_and_bep23() {
        let v4 = SocketAddrV4::new(std::net::Ipv4Addr::new(127, 0, 0, 1), 16889);
        let resp = encode_tracker_announce_response(Some(v4), None, 1800);
        let mut expected = Vec::new();
        expected.extend_from_slice(b"d8:completei1e10:incompletei0e8:intervali1800e5:peers6:");
        expected.extend_from_slice(&[127, 0, 0, 1, 0x41, 0xf9]);
        expected.push(b'e');
        assert_eq!(resp, expected);

        let err = encode_tracker_failure("info_hash mismatch");
        assert_eq!(err, b"d14:failure reason18:info_hash mismatche");
    }

    #[test]
    fn derive_universal_filename_sanitizes_metadata_and_falls_back_to_mime() {
        let sig = sample_sol_sig();
        assert_eq!(
            derive_universal_torrent_filename(
                &sig,
                None,
                Some(r#"{"title":"GameCube Startup Screen"}"#),
                "video/mp4"
            ),
            "GameCube Startup Screen.mp4"
        );
        assert_eq!(
            derive_universal_torrent_filename(&sig, Some("../../evil/clip.mp4"), None, "video/mp4"),
            "clip.mp4"
        );
        assert_eq!(
            derive_universal_torrent_filename(&sig, None, None, "video/mp4"),
            format!("{sig}.mp4")
        );
    }

    #[test]
    fn bt_registry_evicts_oldest_when_bounded() {
        let reg = BtRegistry::new(2);
        for i in 1u8..=3 {
            let mut hash = [0u8; 20];
            hash[0] = i;
            let meta = Arc::new(TorrentMeta {
                sig: format!("sig-{i}"),
                source_sig: format!("sig-{i}"),
                name: format!("file-{i}.bin"),
                length: 1024,
                piece_length: 256 * 1024,
                info_hash: hash,
                info_hash_hex: hex::encode(hash),
                info_bytes: b"d6:lengthi1024ee".to_vec(),
                source: TorrentSource::Media,
                media_path: None,
                site_payload: None,
                site_info_index_sig: None,
            });
            reg.insert(meta);
        }
        assert_eq!(reg.len(), 2);
        assert!(reg.get_by_sig("sig-1").is_none());
        assert!(reg.get_by_sig("sig-2").is_some());
        assert!(reg.get_by_sig("sig-3").is_some());
    }

    #[test]
    fn bencode_prefix_decodes_bep10_and_ut_metadata_with_trailing_bytes() {
        let raw = b"d8:msg_typei1e5:piecei0e10:total_sizei5eeHELLO";
        let Some((val, rest)) = decode_bencode_prefix(raw) else {
            return;
        };
        assert_eq!(val.dict_get_int(b"msg_type"), Some(1));
        assert_eq!(val.dict_get_int(b"piece"), Some(0));
        assert_eq!(val.dict_get_int(b"total_size"), Some(5));
        assert_eq!(rest, b"HELLO");
    }
}
