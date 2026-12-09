use std::collections::{HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::sync::Mutex;

use axum::http::StatusCode;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cache::{CacheError, CacheStore, MediaDiskMeta, MediaDiskRecord};
use crate::config::is_valid_solana_signature;

pub const MAX_PREWARM_CONCURRENCY: usize = 2;
pub const MAX_PREWARM_PENDING: usize = 8;
const MAX_DATA_URL_HEADER_LEN: usize = 4096;
const STREAM_FLUSH_BYTES: usize = 48 * 1024;

/// Strictly passive media MIME allowlist for `GET /media/:id` (including HLS).
/// Never allows `text/html` or `image/svg+xml`.
const ALLOWED_MEDIA_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
    "audio/mpeg",
    "audio/mp3",
    "audio/wav",
    "audio/x-wav",
    "audio/ogg",
    "audio/mp4",
    "audio/aac",
    "audio/flac",
    "video/mp4",
    "video/webm",
    "video/ogg",
    "application/vnd.apple.mpegurl",
    "video/mp2t",
];

const Z85_ALPHABET: &[u8; 85] =
    b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?&<>()[]{}@%$#";

const fn build_b64_lut() -> [i8; 128] {
    let mut lut = [-1i8; 128];
    let mut i = 0u8;
    while i < 26 {
        lut[(b'A' + i) as usize] = i as i8;
        lut[(b'a' + i) as usize] = (26 + i) as i8;
        i += 1;
    }
    let mut d = 0u8;
    while d < 10 {
        lut[(b'0' + d) as usize] = (52 + d) as i8;
        d += 1;
    }
    lut[b'+' as usize] = 62;
    lut[b'/' as usize] = 63;
    lut[b'=' as usize] = -2;
    lut
}

const fn build_z85_lut() -> [i8; 128] {
    let mut lut = [-1i8; 128];
    let mut i = 0usize;
    while i < 85 {
        lut[Z85_ALPHABET[i] as usize] = i as i8;
        i += 1;
    }
    lut
}

const B64_LUT: [i8; 128] = build_b64_lut();
const Z85_LUT: [i8; 128] = build_z85_lut();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaEncoding {
    Base64,
    Z85,
    Base128,
}

#[derive(Debug, Clone)]
pub struct MediaError {
    pub status: StatusCode,
    pub message: String,
}

impl MediaError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

fn is_valid_name_param(val: &str) -> bool {
    let bytes = val.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return false;
            }
            i += 3;
            continue;
        }
        if !(b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' | b'-'))
        {
            return false;
        }
        i += 1;
    }
    true
}

/// Parses `data:<mime>[;name=<safe>];(base64|z85|base128),<payload>` scanning ONLY the
/// short header prefix (`<= 4096` bytes) without allocating or regex backtracking.
pub fn parse_data_url_header(raw: &str) -> Option<(String, MediaEncoding, &str)> {
    let probe_end = raw.len().min(MAX_DATA_URL_HEADER_LEN);
    let comma_idx = raw.as_bytes()[..probe_end].iter().position(|&b| b == b',')?;
    let header = raw.get(..comma_idx)?;
    let rest = header.strip_prefix("data:")?;
    let mut parts = rest.split(';');
    let mime_raw = parts.next()?.trim();
    if mime_raw.is_empty() || !mime_raw.contains('/') {
        return None;
    }
    let second = parts.next()?;
    let enc_str = if let Some(name_val) = second.strip_prefix("name=") {
        if !is_valid_name_param(name_val) {
            return None;
        }
        let enc = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        enc
    } else {
        if parts.next().is_some() {
            return None;
        }
        second
    };

    let encoding = match enc_str {
        "base64" => MediaEncoding::Base64,
        "z85" => MediaEncoding::Z85,
        "base128" => MediaEncoding::Base128,
        _ => return None,
    };
    let payload = raw.get(comma_idx + 1..)?;
    Some((mime_raw.to_ascii_lowercase(), encoding, payload))
}

/// Unwraps either a direct `data:...` payload or a JSON envelope `{"body": ...}` / `{"data": ...}`.
pub fn extract_media_data_url(raw: &str) -> Option<String> {
    if raw.starts_with("data:") {
        return Some(raw.to_string());
    }
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let obj = parsed.as_object()?;
    obj.get("body")
        .or_else(|| obj.get("data"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

/// Decodes a `base64`, `z85`, or `base128` payload in fixed `<= 48 KiB` output chunks
/// directly into `writer`, computing SHA-256 incrementally (`< 128 KiB` RAM total).
pub fn decode_into_writer<W: Write>(
    encoding: MediaEncoding,
    payload: &str,
    max_bytes: usize,
    writer: &mut W,
) -> Result<(u64, String), MediaError> {
    let max_mib = u64::try_from((max_bytes / (1024 * 1024)).max(1)).unwrap_or(100);
    let bytes = payload.as_bytes();
    let mut hasher = Sha256::new();
    let mut out_buf = vec![0u8; STREAM_FLUSH_BYTES];
    let mut out_pos = 0usize;
    let mut total_written = 0usize;

    let flush_chunk = |buf: &[u8],
                       hasher: &mut Sha256,
                       writer: &mut W,
                       total: &mut usize|
     -> Result<(), MediaError> {
        if buf.is_empty() {
            return Ok(());
        }
        if total.saturating_add(buf.len()) > max_bytes {
            return Err(MediaError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("media exceeds the {max_mib} MiB limit"),
            ));
        }
        hasher.update(buf);
        writer
            .write_all(buf)
            .map_err(|e| MediaError::new(StatusCode::BAD_GATEWAY, format!("disk write error: {e}")))?;
        *total += buf.len();
        Ok(())
    };

    match encoding {
        MediaEncoding::Base64 => {
            let max_encoded = max_bytes.div_ceil(3).saturating_mul(4);
            if bytes.len() > max_encoded {
                return Err(MediaError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("media exceeds the {max_mib} MiB limit"),
                ));
            }
            if bytes.is_empty() {
                return Err(MediaError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid media encoding",
                ));
            }
            if !bytes.len().is_multiple_of(4) {
                let mut pad_count = 0usize;
                for &b in bytes {
                    let v = b64_val(b);
                    if v == -1 {
                        return Err(MediaError::new(
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            "unsupported media type",
                        ));
                    }
                    if v == -2 {
                        pad_count += 1;
                        if pad_count > 2 {
                            return Err(MediaError::new(
                                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                                "unsupported media type",
                            ));
                        }
                    } else if pad_count > 0 {
                        return Err(MediaError::new(
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            "unsupported media type",
                        ));
                    }
                }
                return Err(MediaError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid media encoding",
                ));
            }

            let pad = usize::from(bytes[bytes.len() - 1] == b'=')
                + usize::from(bytes[bytes.len() - 1] == b'=' && bytes[bytes.len() - 2] == b'=');
            let expected = (bytes.len() / 4) * 3 - pad;
            if expected == 0 {
                return Err(MediaError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid media encoding",
                ));
            }
            if expected > max_bytes {
                return Err(MediaError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("media exceeds the {max_mib} MiB limit"),
                ));
            }

            let body_end = bytes.len() - 4;
            let mut i = 0usize;
            while i < body_end {
                let v0 = b64_val(bytes[i]);
                let v1 = b64_val(bytes[i + 1]);
                let v2 = b64_val(bytes[i + 2]);
                let v3 = b64_val(bytes[i + 3]);
                if (v0 | v1 | v2 | v3) < 0 {
                    return Err(MediaError::new(
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "unsupported media type",
                    ));
                }
                out_buf[out_pos] = ((v0 as u8) << 2) | ((v1 as u8) >> 4);
                out_buf[out_pos + 1] = (((v1 as u8) & 0x0f) << 4) | ((v2 as u8) >> 2);
                out_buf[out_pos + 2] = (((v2 as u8) & 0x03) << 6) | (v3 as u8);
                out_pos += 3;
                if out_pos + 3 > out_buf.len() {
                    flush_chunk(&out_buf[..out_pos], &mut hasher, writer, &mut total_written)?;
                    out_pos = 0;
                }
                i += 4;
            }

            let v0 = b64_val(bytes[body_end]);
            let v1 = b64_val(bytes[body_end + 1]);
            let v2 = b64_val(bytes[body_end + 2]);
            let v3 = b64_val(bytes[body_end + 3]);
            if v0 < 0 || v1 < 0 || v2 == -1 || v3 == -1 || (v2 == -2 && v3 != -2) {
                return Err(MediaError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "unsupported media type",
                ));
            }
            if v2 == -2 && v3 == -2 {
                if (v1 & 0x0f) != 0 {
                    return Err(MediaError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid media encoding",
                    ));
                }
                out_buf[out_pos] = ((v0 as u8) << 2) | ((v1 as u8) >> 4);
                out_pos += 1;
            } else if v3 == -2 {
                if (v2 & 0x03) != 0 {
                    return Err(MediaError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid media encoding",
                    ));
                }
                out_buf[out_pos] = ((v0 as u8) << 2) | ((v1 as u8) >> 4);
                out_buf[out_pos + 1] = (((v1 as u8) & 0x0f) << 4) | ((v2 as u8) >> 2);
                out_pos += 2;
            } else {
                out_buf[out_pos] = ((v0 as u8) << 2) | ((v1 as u8) >> 4);
                out_buf[out_pos + 1] = (((v1 as u8) & 0x0f) << 4) | ((v2 as u8) >> 2);
                out_buf[out_pos + 2] = (((v2 as u8) & 0x03) << 6) | (v3 as u8);
                out_pos += 3;
            }
            flush_chunk(&out_buf[..out_pos], &mut hasher, writer, &mut total_written)?;
        }
        MediaEncoding::Base128 => {
            if bytes.is_empty() || bytes.len() % 8 == 1 {
                return Err(MediaError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid media encoding",
                ));
            }
            let expected = (bytes.len() * 7) / 8;
            if expected == 0 {
                return Err(MediaError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid media encoding",
                ));
            }
            if expected > max_bytes {
                return Err(MediaError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("media exceeds the {max_mib} MiB limit"),
                ));
            }

            let mut bit_buf: u32 = 0;
            let mut bit_count: u8 = 0;
            for &b in bytes {
                if b > 0x7f {
                    return Err(MediaError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid media encoding",
                    ));
                }
                bit_buf = (bit_buf << 7) | u32::from(b);
                bit_count += 7;
                if bit_count >= 8 {
                    bit_count -= 8;
                    out_buf[out_pos] = ((bit_buf >> bit_count) & 0xff) as u8;
                    out_pos += 1;
                    if out_pos == out_buf.len() {
                        flush_chunk(&out_buf[..out_pos], &mut hasher, writer, &mut total_written)?;
                        out_pos = 0;
                    }
                }
            }
            if bit_count > 0 && (bit_buf & ((1u32 << bit_count) - 1)) != 0 {
                return Err(MediaError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid media encoding",
                ));
            }
            flush_chunk(&out_buf[..out_pos], &mut hasher, writer, &mut total_written)?;
        }
        MediaEncoding::Z85 => {
            if bytes.is_empty() || bytes.len() % 5 == 1 {
                return Err(MediaError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid media encoding",
                ));
            }
            let full = bytes.len() / 5;
            let rem_chars = bytes.len() % 5;
            let rem_bytes = rem_chars.saturating_sub(1);
            let expected = full * 4 + rem_bytes;
            if expected == 0 {
                return Err(MediaError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid media encoding",
                ));
            }
            if expected > max_bytes {
                return Err(MediaError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("media exceeds the {max_mib} MiB limit"),
                ));
            }

            for group in bytes[..full * 5].chunks_exact(5) {
                let mut acc: u64 = 0;
                for &ch in group {
                    let digit = z85_val(ch);
                    if digit < 0 {
                        return Err(MediaError::new(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "invalid media encoding",
                        ));
                    }
                    acc = acc * 85 + (digit as u64);
                }
                if acc > u64::from(u32::MAX) {
                    return Err(MediaError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid media encoding",
                    ));
                }
                let word = (acc as u32).to_be_bytes();
                out_buf[out_pos..out_pos + 4].copy_from_slice(&word);
                out_pos += 4;
                if out_pos + 4 > out_buf.len() {
                    flush_chunk(&out_buf[..out_pos], &mut hasher, writer, &mut total_written)?;
                    out_pos = 0;
                }
            }

            if rem_chars > 0 {
                let mut acc: u64 = 0;
                for &ch in &bytes[full * 5..] {
                    let digit = z85_val(ch);
                    if digit < 0 {
                        return Err(MediaError::new(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "invalid media encoding",
                        ));
                    }
                    acc = acc * 85 + (digit as u64);
                }
                let max_tail = (1u64 << (rem_bytes * 8)) - 1;
                if acc > max_tail {
                    return Err(MediaError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid media encoding",
                    ));
                }
                for j in (0..rem_bytes).rev() {
                    out_buf[out_pos + j] = (acc & 0xff) as u8;
                    acc >>= 8;
                }
                out_pos += rem_bytes;
            }
            flush_chunk(&out_buf[..out_pos], &mut hasher, writer, &mut total_written)?;
        }
    }

    let sha256_hex = hex::encode(hasher.finalize());
    Ok((u64::try_from(total_written).unwrap_or(0), sha256_hex))
}

#[inline]
fn b64_val(byte: u8) -> i8 {
    if byte < 128 {
        B64_LUT[usize::from(byte)]
    } else {
        -1
    }
}

#[inline]
fn z85_val(byte: u8) -> i8 {
    if byte < 128 {
        Z85_LUT[usize::from(byte)]
    } else {
        -1
    }
}

/// Decodes any `base64`, `z85`, or `base128` data URL into memory via the shared streaming codec.
/// Reused by `/img/:id` SolTube poster unwrapping and `chain::decode_asset_bytes`.
pub fn decode_inline_data_url(raw: &str, max_bytes: usize) -> Option<(String, Vec<u8>)> {
    let (mime, encoding, payload) = parse_data_url_header(raw)?;
    let mut out = Vec::new();
    decode_into_writer(encoding, payload, max_bytes, &mut out).ok()?;
    Some((mime, out))
}

/// Encodes arbitrary bytes into canonical 7-bit ASCII `base128` (+14.29% overhead).
pub fn encode_base128(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let mut out = Vec::with_capacity((bytes.len() * 8).div_ceil(7));
    let mut bit_buf: u32 = 0;
    let mut bit_count: u8 = 0;
    for &b in bytes {
        bit_buf = (bit_buf << 8) | u32::from(b);
        bit_count += 8;
        while bit_count >= 7 {
            bit_count -= 7;
            out.push(((bit_buf >> bit_count) & 0x7f) as u8);
        }
    }
    if bit_count > 0 {
        out.push(((bit_buf << (7 - bit_count)) & 0x7f) as u8);
    }
    String::from_utf8(out).unwrap_or_default()
}

/// Encodes arbitrary bytes into canonical ZeroMQ `z85` (+25.00% overhead, 100% JSON-safe).
pub fn encode_z85(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let full = bytes.len() / 4;
    let rem = bytes.len() % 4;
    let mut out = vec![0u8; full * 5 + if rem > 0 { rem + 1 } else { 0 }];
    let mut oi = 0usize;
    for chunk in bytes[..full * 4].chunks_exact(4) {
        let mut v = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        for j in (0..5).rev() {
            out[oi + j] = Z85_ALPHABET[(v % 85) as usize];
            v /= 85;
        }
        oi += 5;
    }
    if rem > 0 {
        let mut v: u32 = 0;
        for &b in &bytes[full * 4..] {
            v = (v << 8) | u32::from(b);
        }
        for j in (0..=rem).rev() {
            out[oi + j] = Z85_ALPHABET[(v % 85) as usize];
            v /= 85;
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

/// Streams a validated passive media data URL (`base64`, `z85`, or `base128`) directly
/// into an atomic `.bin` + `.meta.json` disk cache entry and updates SQLite `content_dedup`.
pub fn stream_media_to_disk(
    cache: &CacheStore,
    network: &str,
    id: &str,
    raw_asset_data: &str,
    max_media_bytes: usize,
) -> Result<MediaDiskRecord, MediaError> {
    let max_mib = u64::try_from((max_media_bytes / (1024 * 1024)).max(1)).unwrap_or(100);
    let Some(data_url) = extract_media_data_url(raw_asset_data) else {
        return Err(MediaError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported media payload",
        ));
    };

    let Some((mime, encoding, payload)) = parse_data_url_header(&data_url) else {
        let max_encoded = max_media_bytes.div_ceil(3).saturating_mul(4);
        if data_url.len() > max_encoded {
            return Err(MediaError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("media exceeds the {max_mib} MiB limit"),
            ));
        }
        return Err(MediaError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported media type",
        ));
    };

    if !ALLOWED_MEDIA_MIMES.contains(&mime.as_str()) {
        return Err(MediaError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported media type",
        ));
    }

    let target = cache
        .prepare_media_write(network, id)
        .map_err(|e| MediaError::new(StatusCode::BAD_GATEWAY, format!("prepare media write: {e}")))?;

    let decode_res = (|| -> Result<(u64, String), MediaError> {
        let file = File::create(&target.bin_tmp_path)
            .map_err(|e| MediaError::new(StatusCode::BAD_GATEWAY, format!("create tmp file: {e}")))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let pair = decode_into_writer(encoding, payload, max_media_bytes, &mut writer)?;
        writer
            .flush()
            .map_err(|e| MediaError::new(StatusCode::BAD_GATEWAY, format!("flush tmp file: {e}")))?;
        Ok(pair)
    })();

    let (byte_length, sha256) = match decode_res {
        Ok(v) => v,
        Err(err) => {
            let _ = fs::remove_file(&target.bin_tmp_path);
            return Err(err);
        }
    };

    let meta = MediaDiskMeta {
        mime,
        byte_length,
        sha256,
    };
    cache.commit_streamed_media(&target, &meta).map_err(|err| {
        let _ = fs::remove_file(&target.bin_tmp_path);
        let _ = fs::remove_file(&target.meta_tmp_path);
        match err {
            CacheError::Blocked451(reason) => {
                MediaError::new(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS, reason)
            }
            other => MediaError::new(StatusCode::BAD_GATEWAY, format!("commit media: {other}")),
        }
    })
}

/// Extracts the media tx signature from a chain-verified SolTube/media row (`row.src`
/// valid Solana signature + `poster`, `dur`, `res`, or `size` field).
pub fn media_prewarm_src(row: &Value, tx_sig: &str) -> Option<String> {
    let obj = row.as_object()?;
    let src = obj.get("src").and_then(Value::as_str)?;
    if src == tx_sig || !is_valid_solana_signature(src) {
        return None;
    }
    let is_media_row = obj.get("poster").and_then(Value::as_str).is_some()
        || obj.get("dur").and_then(Value::as_f64).is_some_and(f64::is_finite)
        || obj.get("res").and_then(Value::as_f64).is_some_and(f64::is_finite)
        || obj.get("res").and_then(Value::as_str).is_some()
        || obj.get("size").and_then(Value::as_f64).is_some_and(f64::is_finite);
    is_media_row.then(|| src.to_string())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrewarmStats {
    pub active: usize,
    pub pending: usize,
    pub max_concurrency: usize,
    pub max_pending: usize,
    pub scheduled: u64,
    pub completed: u64,
    pub skipped: u64,
    pub dropped: u64,
    pub failed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrewarmEnqueue {
    StartNow,
    Queued,
    Skipped,
    Dropped,
}

struct PrewarmInner {
    active_keys: HashSet<String>,
    queued_keys: HashSet<String>,
    queue: VecDeque<String>,
    scheduled: u64,
    completed: u64,
    skipped: u64,
    dropped: u64,
    failed: u64,
}

/// Bounded non-blocking background media prewarm queue (`2` active / `8` pending).
pub struct MediaPrewarmQueue {
    inner: Mutex<PrewarmInner>,
}

impl Default for MediaPrewarmQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaPrewarmQueue {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(PrewarmInner {
                active_keys: HashSet::new(),
                queued_keys: HashSet::new(),
                queue: VecDeque::new(),
                scheduled: 0,
                completed: 0,
                skipped: 0,
                dropped: 0,
                failed: 0,
            }),
        }
    }

    pub fn try_enqueue(&self, id: &str) -> PrewarmEnqueue {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.active_keys.contains(id) || g.queued_keys.contains(id) {
            g.skipped += 1;
            return PrewarmEnqueue::Skipped;
        }
        if g.active_keys.len() < MAX_PREWARM_CONCURRENCY {
            g.active_keys.insert(id.to_string());
            g.scheduled += 1;
            return PrewarmEnqueue::StartNow;
        }
        if g.queue.len() >= MAX_PREWARM_PENDING {
            g.dropped += 1;
            return PrewarmEnqueue::Dropped;
        }
        g.queued_keys.insert(id.to_string());
        g.queue.push_back(id.to_string());
        g.scheduled += 1;
        PrewarmEnqueue::Queued
    }

    pub fn finish_and_next(&self, id: &str, succeeded: bool, skipped: bool) -> Option<String> {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.active_keys.remove(id);
        if skipped {
            g.skipped += 1;
        } else if succeeded {
            g.completed += 1;
        } else {
            g.failed += 1;
        }
        while let Some(next_id) = g.queue.pop_front() {
            g.queued_keys.remove(&next_id);
            if !g.active_keys.contains(&next_id) {
                g.active_keys.insert(next_id.clone());
                return Some(next_id);
            }
            g.skipped += 1;
        }
        None
    }

    pub fn stats(&self) -> PrewarmStats {
        let g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        PrewarmStats {
            active: g.active_keys.len(),
            pending: g.queue.len(),
            max_concurrency: MAX_PREWARM_CONCURRENCY,
            max_pending: MAX_PREWARM_PENDING,
            scheduled: g.scheduled,
            completed: g.completed,
            skipped: g.skipped,
            dropped: g.dropped,
            failed: g.failed,
        }
    }
}
