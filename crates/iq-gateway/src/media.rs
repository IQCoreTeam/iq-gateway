use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::sync::Mutex;

use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cache::{CacheError, CacheStore, MediaDiskMeta, MediaDiskRecord};
use crate::config::is_valid_solana_signature;
use crate::site::is_sha256_hex;
use crate::tx_filter::MAX_STAGED_CHUNK_INDEX;

pub const MAX_PREWARM_CONCURRENCY: usize = 2;
pub const MAX_PREWARM_PENDING: usize = 8;
pub const MAX_PATCH_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_PATCH_MANIFEST_CHUNKS: usize = 32_768;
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
    "application/wasm",
    "application/octet-stream",
];

pub const WASM_MAGIC: [u8; 4] = [0x00, 0x61, 0x73, 0x6d];

/// Refines `application/octet-stream` to `application/wasm` when the payload starts
/// with the WebAssembly binary magic header (`\0asm`), enabling `WebAssembly.compileStreaming`.
pub fn sniff_media_mime<'a>(declared_mime: &'a str, head: &[u8]) -> &'a str {
    if declared_mime.eq_ignore_ascii_case("application/octet-stream")
        && head.starts_with(&WASM_MAGIC)
    {
        "application/wasm"
    } else {
        declared_mime
    }
}

fn sniff_file_media_mime(declared_mime: &str, path: &std::path::Path) -> String {
    if !declared_mime.eq_ignore_ascii_case("application/octet-stream") {
        return declared_mime.to_string();
    }
    let mut head = [0u8; 4];
    if let Ok(mut file) = File::open(path)
        && std::io::Read::read_exact(&mut file, &mut head).is_ok()
    {
        return sniff_media_mime(declared_mime, &head).to_string();
    }
    declared_mime.to_string()
}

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
            || matches!(
                b,
                b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' | b'-'
            ))
        {
            return false;
        }
        i += 1;
    }
    true
}

/// Parses the prefix `data:<mime>[;name=<safe>];(base64|z85|base128)` (without trailing comma).
pub fn parse_data_url_header_prefix(header: &str) -> Option<(String, MediaEncoding)> {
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
    Some((mime_raw.to_ascii_lowercase(), encoding))
}

/// Parses `data:<mime>[;name=<safe>];(base64|z85|base128),<payload>` scanning ONLY the
/// short header prefix (`<= 4096` bytes) without allocating or regex backtracking.
pub fn parse_data_url_header(raw: &str) -> Option<(String, MediaEncoding, &str)> {
    let probe_end = raw.len().min(MAX_DATA_URL_HEADER_LEN);
    let comma_idx = raw.as_bytes()[..probe_end]
        .iter()
        .position(|&b| b == b',')?;
    let header = raw.get(..comma_idx)?;
    let (mime, encoding) = parse_data_url_header_prefix(header)?;
    let payload = raw.get(comma_idx + 1..)?;
    Some((mime, encoding, payload))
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

enum CodecState {
    Base64 {
        rem: [u8; 4],
        rem_len: usize,
        saw_pad_quantum: bool,
        pending_noncanon_pad: bool,
    },
    Z85 {
        rem: [u8; 5],
        rem_len: usize,
    },
    Base128 {
        bit_buf: u32,
        bit_count: u8,
    },
}

/// Incremental, constant-memory streaming decoder for `base64`, `z85`, and `base128`.
/// Buffers only the exact `4`-char (`base64`), `5`-char (`z85`), or bit-level (`base128`)
/// remainder across arbitrary chunk boundaries, flushes decoded bytes in fixed `<= 48 KiB`
/// blocks directly into `writer`, enforces `max_bytes` incrementally, and computes SHA-256
/// on the fly (`< 128 KiB` RAM total).
pub struct StreamingCodecDecoder<W: Write> {
    state: CodecState,
    max_bytes: usize,
    max_mib: u64,
    writer: W,
    hasher: Sha256,
    out_buf: Vec<u8>,
    out_pos: usize,
    total_written: usize,
    total_input_bytes: usize,
}

impl<W: Write> StreamingCodecDecoder<W> {
    pub fn new(encoding: MediaEncoding, max_bytes: usize, writer: W) -> Self {
        let max_mib = u64::try_from((max_bytes / (1024 * 1024)).max(1)).unwrap_or(100);
        let state = match encoding {
            MediaEncoding::Base64 => CodecState::Base64 {
                rem: [0u8; 4],
                rem_len: 0,
                saw_pad_quantum: false,
                pending_noncanon_pad: false,
            },
            MediaEncoding::Z85 => CodecState::Z85 {
                rem: [0u8; 5],
                rem_len: 0,
            },
            MediaEncoding::Base128 => CodecState::Base128 {
                bit_buf: 0,
                bit_count: 0,
            },
        };
        Self {
            state,
            max_bytes,
            max_mib,
            writer,
            hasher: Sha256::new(),
            out_buf: vec![0u8; STREAM_FLUSH_BYTES],
            out_pos: 0,
            total_written: 0,
            total_input_bytes: 0,
        }
    }

    fn err_too_large(&self) -> MediaError {
        MediaError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("media exceeds the {} MiB limit", self.max_mib),
        )
    }

    fn flush_output(&mut self) -> Result<(), MediaError> {
        if self.out_pos == 0 {
            return Ok(());
        }
        if self.total_written.saturating_add(self.out_pos) > self.max_bytes {
            return Err(self.err_too_large());
        }
        let slice = &self.out_buf[..self.out_pos];
        self.hasher.update(slice);
        self.writer.write_all(slice).map_err(|e| {
            MediaError::new(StatusCode::BAD_GATEWAY, format!("disk write error: {e}"))
        })?;
        self.total_written += self.out_pos;
        self.out_pos = 0;
        Ok(())
    }

    fn ensure_out_space(&mut self, needed: usize) -> Result<(), MediaError> {
        if self
            .total_written
            .saturating_add(self.out_pos)
            .saturating_add(needed)
            > self.max_bytes
        {
            return Err(self.err_too_large());
        }
        if self.out_pos + needed > self.out_buf.len() {
            self.flush_output()?;
        }
        Ok(())
    }

    fn decode_b64_quantum(&mut self, q: [u8; 4]) -> Result<(bool, bool), MediaError> {
        let v0 = b64_val(q[0]);
        let v1 = b64_val(q[1]);
        let v2 = b64_val(q[2]);
        let v3 = b64_val(q[3]);
        if v0 < 0 || v1 < 0 || v2 == -1 || v3 == -1 || (v2 == -2 && v3 != -2) {
            return Err(MediaError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported media type",
            ));
        }
        if v2 == -2 && v3 == -2 {
            let noncanon = (v1 & 0x0f) != 0;
            self.ensure_out_space(1)?;
            self.out_buf[self.out_pos] = ((v0 as u8) << 2) | ((v1 as u8) >> 4);
            self.out_pos += 1;
            Ok((true, noncanon))
        } else if v3 == -2 {
            let noncanon = (v2 & 0x03) != 0;
            self.ensure_out_space(2)?;
            self.out_buf[self.out_pos] = ((v0 as u8) << 2) | ((v1 as u8) >> 4);
            self.out_buf[self.out_pos + 1] = (((v1 as u8) & 0x0f) << 4) | ((v2 as u8) >> 2);
            self.out_pos += 2;
            Ok((true, noncanon))
        } else {
            self.ensure_out_space(3)?;
            self.out_buf[self.out_pos] = ((v0 as u8) << 2) | ((v1 as u8) >> 4);
            self.out_buf[self.out_pos + 1] = (((v1 as u8) & 0x0f) << 4) | ((v2 as u8) >> 2);
            self.out_buf[self.out_pos + 2] = (((v2 as u8) & 0x03) << 6) | (v3 as u8);
            self.out_pos += 3;
            Ok((false, false))
        }
    }

    fn decode_z85_group(&mut self, group: [u8; 5]) -> Result<(), MediaError> {
        let mut acc: u64 = 0;
        for ch in group {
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
        self.ensure_out_space(4)?;
        let word = (acc as u32).to_be_bytes();
        self.out_buf[self.out_pos..self.out_pos + 4].copy_from_slice(&word);
        self.out_pos += 4;
        Ok(())
    }

    pub fn push_bytes(&mut self, input: &[u8]) -> Result<(), MediaError> {
        if input.is_empty() {
            return Ok(());
        }
        self.total_input_bytes = self.total_input_bytes.saturating_add(input.len());

        match self.state {
            CodecState::Base64 {
                mut rem,
                mut rem_len,
                mut saw_pad_quantum,
                mut pending_noncanon_pad,
            } => {
                let max_encoded = self.max_bytes.div_ceil(3).saturating_mul(4);
                if self.total_input_bytes > max_encoded {
                    return Err(self.err_too_large());
                }
                if saw_pad_quantum {
                    return Err(MediaError::new(
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "unsupported media type",
                    ));
                }

                let mut slice = input;
                if rem_len > 0 {
                    let take = (4 - rem_len).min(slice.len());
                    rem[rem_len..rem_len + take].copy_from_slice(&slice[..take]);
                    rem_len += take;
                    slice = &slice[take..];
                    if rem_len == 4 {
                        let (padded, noncanon) = self.decode_b64_quantum(rem)?;
                        rem_len = 0;
                        saw_pad_quantum = padded;
                        pending_noncanon_pad = noncanon;
                        if saw_pad_quantum && !slice.is_empty() {
                            return Err(MediaError::new(
                                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                                "unsupported media type",
                            ));
                        }
                    }
                }

                let (chunks, tail) = slice.as_chunks::<4>();
                for &q in chunks {
                    if saw_pad_quantum {
                        return Err(MediaError::new(
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            "unsupported media type",
                        ));
                    }
                    let (padded, noncanon) = self.decode_b64_quantum(q)?;
                    saw_pad_quantum = padded;
                    pending_noncanon_pad = noncanon;
                }

                if !tail.is_empty() {
                    if saw_pad_quantum {
                        return Err(MediaError::new(
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            "unsupported media type",
                        ));
                    }
                    rem[..tail.len()].copy_from_slice(tail);
                    rem_len = tail.len();
                }

                self.state = CodecState::Base64 {
                    rem,
                    rem_len,
                    saw_pad_quantum,
                    pending_noncanon_pad,
                };
            }
            CodecState::Z85 {
                mut rem,
                mut rem_len,
            } => {
                let min_decoded = (self.total_input_bytes / 5)
                    .saturating_mul(4)
                    .saturating_add((self.total_input_bytes % 5).saturating_sub(1));
                if min_decoded > self.max_bytes {
                    return Err(self.err_too_large());
                }

                let mut slice = input;
                if rem_len > 0 {
                    let take = (5 - rem_len).min(slice.len());
                    rem[rem_len..rem_len + take].copy_from_slice(&slice[..take]);
                    rem_len += take;
                    slice = &slice[take..];
                    if rem_len == 5 {
                        self.decode_z85_group(rem)?;
                        rem_len = 0;
                    }
                }

                let (chunks, tail) = slice.as_chunks::<5>();
                for &g in chunks {
                    self.decode_z85_group(g)?;
                }

                if !tail.is_empty() {
                    rem[..tail.len()].copy_from_slice(tail);
                    rem_len = tail.len();
                }

                self.state = CodecState::Z85 { rem, rem_len };
            }
            CodecState::Base128 {
                mut bit_buf,
                mut bit_count,
            } => {
                let min_decoded = self.total_input_bytes.saturating_mul(7) / 8;
                if min_decoded > self.max_bytes {
                    return Err(self.err_too_large());
                }

                for &b in input {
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
                        self.ensure_out_space(1)?;
                        self.out_buf[self.out_pos] = ((bit_buf >> bit_count) & 0xff) as u8;
                        self.out_pos += 1;
                    }
                }

                self.state = CodecState::Base128 { bit_buf, bit_count };
            }
        }

        Ok(())
    }

    pub fn finish(mut self) -> Result<(u64, String, W), MediaError> {
        if self.total_input_bytes == 0 {
            return Err(MediaError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid media encoding",
            ));
        }

        match self.state {
            CodecState::Base64 {
                rem,
                rem_len,
                saw_pad_quantum: _,
                pending_noncanon_pad,
            } => {
                if rem_len != 0 {
                    let mut pad_count = 0usize;
                    for &b in &rem[..rem_len] {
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
                if pending_noncanon_pad {
                    return Err(MediaError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid media encoding",
                    ));
                }
            }
            CodecState::Z85 { rem, rem_len } => {
                if rem_len == 1 {
                    return Err(MediaError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid media encoding",
                    ));
                }
                if rem_len > 1 {
                    let rem_bytes = rem_len - 1;
                    let mut acc: u64 = 0;
                    for &ch in &rem[..rem_len] {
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
                    self.ensure_out_space(rem_bytes)?;
                    for j in (0..rem_bytes).rev() {
                        self.out_buf[self.out_pos + j] = (acc & 0xff) as u8;
                        acc >>= 8;
                    }
                    self.out_pos += rem_bytes;
                }
            }
            CodecState::Base128 { bit_buf, bit_count } => {
                if self.total_input_bytes % 8 == 1 {
                    return Err(MediaError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid media encoding",
                    ));
                }
                if bit_count > 0 && (bit_buf & ((1u32 << bit_count) - 1)) != 0 {
                    return Err(MediaError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid media encoding",
                    ));
                }
            }
        }

        self.flush_output()?;
        if self.total_written == 0 {
            return Err(MediaError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid media encoding",
            ));
        }

        let sha256_hex = hex::encode(self.hasher.finalize());
        Ok((
            u64::try_from(self.total_written).unwrap_or(0),
            sha256_hex,
            self.writer,
        ))
    }
}

/// Decodes a `base64`, `z85`, or `base128` payload in fixed `<= 48 KiB` output chunks
/// directly into `writer`, computing SHA-256 incrementally (`< 128 KiB` RAM total).
pub fn decode_into_writer<W: Write>(
    encoding: MediaEncoding,
    payload: &str,
    max_bytes: usize,
    writer: &mut W,
) -> Result<(u64, String), MediaError> {
    let mut decoder = StreamingCodecDecoder::new(encoding, max_bytes, writer);
    decoder.push_bytes(payload.as_bytes())?;
    let (written, sha256, _writer) = decoder.finish()?;
    Ok((written, sha256))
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
    for &chunk in bytes[..full * 4].as_chunks::<4>().0 {
        let mut v = u32::from_be_bytes(chunk);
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

enum DataUrlPhase<W: Write, F> {
    Header {
        buf: Vec<u8>,
        make_writer: Option<F>,
    },
    Decoding {
        mime: String,
        codec: StreamingCodecDecoder<W>,
    },
}

struct StreamingDataUrlDecoder<W: Write, F> {
    phase: DataUrlPhase<W, F>,
    max_media_bytes: usize,
}

impl<W: Write, F> StreamingDataUrlDecoder<W, F>
where
    F: FnOnce() -> Result<W, MediaError>,
{
    fn new(max_media_bytes: usize, make_writer: F) -> Self {
        Self {
            phase: DataUrlPhase::Header {
                buf: Vec::new(),
                make_writer: Some(make_writer),
            },
            max_media_bytes,
        }
    }

    fn push_bytes(&mut self, input: &[u8]) -> Result<(), MediaError> {
        if input.is_empty() {
            return Ok(());
        }
        match &mut self.phase {
            DataUrlPhase::Decoding { codec, .. } => codec.push_bytes(input),
            DataUrlPhase::Header { buf, make_writer } => {
                let avail = MAX_DATA_URL_HEADER_LEN.saturating_sub(buf.len());
                let scan_len = input.len().min(avail);
                if let Some(rel_comma) = input[..scan_len].iter().position(|&b| b == b',') {
                    buf.extend_from_slice(&input[..rel_comma]);
                    let header_str = std::str::from_utf8(buf).map_err(|_| {
                        MediaError::new(
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            "unsupported media type",
                        )
                    })?;
                    let Some((mime, encoding)) = parse_data_url_header_prefix(header_str) else {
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
                    let factory = make_writer.take().ok_or_else(|| {
                        MediaError::new(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "media writer already initialized",
                        )
                    })?;
                    let writer = factory()?;
                    let mut codec =
                        StreamingCodecDecoder::new(encoding, self.max_media_bytes, writer);
                    let remainder = &input[rel_comma + 1..];
                    if !remainder.is_empty() {
                        codec.push_bytes(remainder)?;
                    }
                    self.phase = DataUrlPhase::Decoding { mime, codec };
                    Ok(())
                } else {
                    if buf.len().saturating_add(input.len()) >= MAX_DATA_URL_HEADER_LEN {
                        return Err(MediaError::new(
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            "unsupported media type",
                        ));
                    }
                    buf.extend_from_slice(input);
                    Ok(())
                }
            }
        }
    }

    fn finish(self) -> Result<(String, u64, String, W), MediaError> {
        match self.phase {
            DataUrlPhase::Header { .. } => Err(MediaError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported media type",
            )),
            DataUrlPhase::Decoding { mime, codec } => {
                let (byte_length, sha256, writer) = codec.finish()?;
                Ok((mime, byte_length, sha256, writer))
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum JsonEscapeState {
    None,
    Slash,
    Unicode { count: u8, val: u16 },
}

enum JsonObjPhase {
    ExpectKeyOrEnd,
    ReadKey {
        buf: Vec<u8>,
        escape: bool,
        overflow: bool,
    },
    ExpectColon {
        is_target: bool,
    },
    ExpectValue {
        is_target: bool,
    },
    StreamTargetString {
        escape: JsonEscapeState,
    },
    SkipString {
        escape: bool,
    },
    SkipComposite {
        depth: usize,
        in_string: bool,
        escape: bool,
    },
    SkipPrimitive,
    ExpectCommaOrEnd,
    Done,
}

struct JsonEnvelopeStream<W: Write, F> {
    phase: JsonObjPhase,
    decoded_target: bool,
    inner: StreamingDataUrlDecoder<W, F>,
}

impl<W: Write, F> JsonEnvelopeStream<W, F>
where
    F: FnOnce() -> Result<W, MediaError>,
{
    fn new(inner: StreamingDataUrlDecoder<W, F>) -> Self {
        Self {
            phase: JsonObjPhase::ExpectKeyOrEnd,
            decoded_target: false,
            inner,
        }
    }

    fn err_unsupported() -> MediaError {
        MediaError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported media payload",
        )
    }

    fn push_bytes(&mut self, input: &[u8]) -> Result<(), MediaError> {
        let mut i = 0usize;
        while i < input.len() {
            // Fast path when streaming unescaped JSON string bytes directly into the codec.
            if let JsonObjPhase::StreamTargetString {
                escape: JsonEscapeState::None,
            } = self.phase
            {
                let start = i;
                while i < input.len() && input[i] != b'"' && input[i] != b'\\' {
                    i += 1;
                }
                if i > start {
                    self.inner.push_bytes(&input[start..i])?;
                }
                if i == input.len() {
                    break;
                }
            }

            let b = input[i];
            i += 1;
            match &mut self.phase {
                JsonObjPhase::ExpectKeyOrEnd => {
                    if b.is_ascii_whitespace() {
                        continue;
                    }
                    if b == b'}' {
                        self.phase = JsonObjPhase::Done;
                    } else if b == b'"' {
                        self.phase = JsonObjPhase::ReadKey {
                            buf: Vec::with_capacity(8),
                            escape: false,
                            overflow: false,
                        };
                    } else {
                        return Err(Self::err_unsupported());
                    }
                }
                JsonObjPhase::ReadKey {
                    buf,
                    escape,
                    overflow,
                } => {
                    if *escape {
                        *escape = false;
                        if buf.len() < 16 {
                            buf.push(b);
                        } else {
                            *overflow = true;
                        }
                    } else if b == b'\\' {
                        *escape = true;
                    } else if b == b'"' {
                        let is_target = !*overflow
                            && !self.decoded_target
                            && (buf.as_slice() == b"body" || buf.as_slice() == b"data");
                        self.phase = JsonObjPhase::ExpectColon { is_target };
                    } else if buf.len() < 16 {
                        buf.push(b);
                    } else {
                        *overflow = true;
                    }
                }
                JsonObjPhase::ExpectColon { is_target } => {
                    if b.is_ascii_whitespace() {
                        continue;
                    }
                    if b == b':' {
                        let target = *is_target;
                        self.phase = JsonObjPhase::ExpectValue { is_target: target };
                    } else {
                        return Err(Self::err_unsupported());
                    }
                }
                JsonObjPhase::ExpectValue { is_target } => {
                    if b.is_ascii_whitespace() {
                        continue;
                    }
                    if b == b'"' {
                        if *is_target {
                            self.phase = JsonObjPhase::StreamTargetString {
                                escape: JsonEscapeState::None,
                            };
                        } else {
                            self.phase = JsonObjPhase::SkipString { escape: false };
                        }
                    } else if b == b'{' || b == b'[' {
                        self.phase = JsonObjPhase::SkipComposite {
                            depth: 1,
                            in_string: false,
                            escape: false,
                        };
                    } else {
                        self.phase = JsonObjPhase::SkipPrimitive;
                    }
                }
                JsonObjPhase::StreamTargetString { escape } => match *escape {
                    JsonEscapeState::None => {
                        if b == b'"' {
                            self.decoded_target = true;
                            self.phase = JsonObjPhase::ExpectCommaOrEnd;
                        } else if b == b'\\' {
                            *escape = JsonEscapeState::Slash;
                        } else {
                            self.inner.push_bytes(&[b])?;
                        }
                    }
                    JsonEscapeState::Slash => match b {
                        b'"' | b'\\' | b'/' => {
                            *escape = JsonEscapeState::None;
                            self.inner.push_bytes(&[b])?;
                        }
                        b'b' => {
                            *escape = JsonEscapeState::None;
                            self.inner.push_bytes(&[0x08])?;
                        }
                        b'f' => {
                            *escape = JsonEscapeState::None;
                            self.inner.push_bytes(&[0x0c])?;
                        }
                        b'n' => {
                            *escape = JsonEscapeState::None;
                            self.inner.push_bytes(b"\n")?;
                        }
                        b'r' => {
                            *escape = JsonEscapeState::None;
                            self.inner.push_bytes(b"\r")?;
                        }
                        b't' => {
                            *escape = JsonEscapeState::None;
                            self.inner.push_bytes(b"\t")?;
                        }
                        b'u' => {
                            *escape = JsonEscapeState::Unicode { count: 0, val: 0 };
                        }
                        _ => return Err(Self::err_unsupported()),
                    },
                    JsonEscapeState::Unicode { count, val } => {
                        let hex_digit = match b {
                            b'0'..=b'9' => u16::from(b - b'0'),
                            b'a'..=b'f' => u16::from(b - b'a' + 10),
                            b'A'..=b'F' => u16::from(b - b'A' + 10),
                            _ => return Err(Self::err_unsupported()),
                        };
                        let next_val = (val << 4) | hex_digit;
                        let next_count = count + 1;
                        if next_count == 4 {
                            *escape = JsonEscapeState::None;
                            let ch = char::from_u32(u32::from(next_val))
                                .ok_or_else(Self::err_unsupported)?;
                            let mut utf8 = [0u8; 4];
                            let encoded = ch.encode_utf8(&mut utf8);
                            self.inner.push_bytes(encoded.as_bytes())?;
                        } else {
                            *escape = JsonEscapeState::Unicode {
                                count: next_count,
                                val: next_val,
                            };
                        }
                    }
                },
                JsonObjPhase::SkipString { escape } => {
                    if *escape {
                        *escape = false;
                    } else if b == b'\\' {
                        *escape = true;
                    } else if b == b'"' {
                        self.phase = JsonObjPhase::ExpectCommaOrEnd;
                    }
                }
                JsonObjPhase::SkipComposite {
                    depth,
                    in_string,
                    escape,
                } => {
                    if *in_string {
                        if *escape {
                            *escape = false;
                        } else if b == b'\\' {
                            *escape = true;
                        } else if b == b'"' {
                            *in_string = false;
                        }
                    } else if b == b'"' {
                        *in_string = true;
                    } else if b == b'{' || b == b'[' {
                        *depth = depth.saturating_add(1);
                    } else if b == b'}' || b == b']' {
                        *depth = depth.saturating_sub(1);
                        if *depth == 0 {
                            self.phase = JsonObjPhase::ExpectCommaOrEnd;
                        }
                    }
                }
                JsonObjPhase::SkipPrimitive => {
                    if b == b',' {
                        self.phase = JsonObjPhase::ExpectKeyOrEnd;
                    } else if b == b'}' {
                        self.phase = JsonObjPhase::Done;
                    } else if b.is_ascii_whitespace() {
                        self.phase = JsonObjPhase::ExpectCommaOrEnd;
                    }
                }
                JsonObjPhase::ExpectCommaOrEnd => {
                    if b.is_ascii_whitespace() {
                        continue;
                    }
                    if b == b',' {
                        self.phase = JsonObjPhase::ExpectKeyOrEnd;
                    } else if b == b'}' {
                        self.phase = JsonObjPhase::Done;
                    } else {
                        return Err(Self::err_unsupported());
                    }
                }
                JsonObjPhase::Done => {
                    if !b.is_ascii_whitespace() {
                        return Err(Self::err_unsupported());
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<(String, u64, String, W), MediaError> {
        if !matches!(self.phase, JsonObjPhase::Done) || !self.decoded_target {
            return Err(Self::err_unsupported());
        }
        self.inner.finish()
    }
}

enum ChunkedPayloadMode<W: Write, F> {
    Detect {
        seen_leading_ws: bool,
        inner: Option<StreamingDataUrlDecoder<W, F>>,
    },
    Direct(StreamingDataUrlDecoder<W, F>),
    Json(JsonEnvelopeStream<W, F>),
}

/// Streams an arbitrary sequence of chunk slices (direct `data:<mime>;(base64|z85|base128),...`
/// or JSON `{"body": "data:..."}` / `{"data": "data:..."}`, even when headers or codec quantums
/// are split across chunk boundaries) directly into `writer` in constant RAM (`< 128 KiB`).
pub fn stream_chunks_into_writer<I, W, F>(
    chunks: I,
    max_media_bytes: usize,
    make_writer: F,
) -> Result<(String, u64, String, W), MediaError>
where
    I: IntoIterator<Item = Result<String, MediaError>>,
    W: Write,
    F: FnOnce() -> Result<W, MediaError>,
{
    let mut mode = ChunkedPayloadMode::Detect {
        seen_leading_ws: false,
        inner: Some(StreamingDataUrlDecoder::new(max_media_bytes, make_writer)),
    };

    for chunk_res in chunks {
        let chunk = chunk_res?;
        let bytes = chunk.as_bytes();
        if bytes.is_empty() {
            continue;
        }
        match &mut mode {
            ChunkedPayloadMode::Direct(dec) => dec.push_bytes(bytes)?,
            ChunkedPayloadMode::Json(json_dec) => json_dec.push_bytes(bytes)?,
            ChunkedPayloadMode::Detect {
                seen_leading_ws,
                inner,
            } => {
                if !*seen_leading_ws && bytes[0] == b'd' {
                    let mut dec = inner.take().ok_or_else(|| {
                        MediaError::new(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "decoder state unavailable",
                        )
                    })?;
                    dec.push_bytes(bytes)?;
                    mode = ChunkedPayloadMode::Direct(dec);
                } else {
                    let mut idx = 0usize;
                    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                        *seen_leading_ws = true;
                        idx += 1;
                    }
                    if idx == bytes.len() {
                        continue;
                    }
                    if bytes[idx] == b'{' {
                        let dec = inner.take().ok_or_else(|| {
                            MediaError::new(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "decoder state unavailable",
                            )
                        })?;
                        let mut json_dec = JsonEnvelopeStream::new(dec);
                        json_dec.push_bytes(&bytes[idx + 1..])?;
                        mode = ChunkedPayloadMode::Json(json_dec);
                    } else {
                        return Err(MediaError::new(
                            StatusCode::UNSUPPORTED_MEDIA_TYPE,
                            "unsupported media payload",
                        ));
                    }
                }
            }
        }
    }

    match mode {
        ChunkedPayloadMode::Direct(dec) => dec.finish(),
        ChunkedPayloadMode::Json(json_dec) => json_dec.finish(),
        ChunkedPayloadMode::Detect { .. } => Err(MediaError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported media payload",
        )),
    }
}

/// Parsed and validated `iq-session-patch-v1` overlay manifest inscribed on Solana.
#[derive(Debug, Clone)]
pub struct IqSessionPatchV1 {
    pub base_sig: String,
    pub filename: Option<String>,
    pub mime: Option<String>,
    pub total_chunks: usize,
    pub sha256: String,
    pub patches: HashMap<usize, String>,
}

fn unwrap_patch_json_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        return Some(trimmed.to_string());
    }
    if let Some((mime, decoded)) = decode_inline_data_url(trimmed, MAX_PATCH_MANIFEST_BYTES)
        && (mime == "application/json" || mime == "application/octet-stream")
    {
        return String::from_utf8(decoded).ok();
    }
    if let Some(rest) = trimmed.strip_prefix("data:")
        && let Some((header, payload)) = rest.split_once(',')
    {
        let header_lower = header.to_ascii_lowercase();
        if (header_lower.starts_with("application/json")
            || header_lower.starts_with("application/octet-stream"))
            && header_lower.contains(";base64")
        {
            let max_encoded = MAX_PATCH_MANIFEST_BYTES.div_ceil(3).saturating_mul(4);
            if payload.len() <= max_encoded
                && let Ok(decoded) = BASE64_STD.decode(payload.trim())
                && decoded.len() <= MAX_PATCH_MANIFEST_BYTES
            {
                return String::from_utf8(decoded).ok();
            }
        }
    }
    None
}

/// Detects and validates an `iq-session-patch-v1` payload (raw JSON or `data:application/json;...`).
/// Returns `None` if the payload is not an `iq-session-patch-v1` document, `Some(Ok(patch))` when
/// valid, or `Some(Err(422))` when `type == "iq-session-patch-v1"` fails validation (fail-closed).
pub fn parse_session_patch_v1(
    raw: &str,
    patch_sig: &str,
) -> Option<Result<IqSessionPatchV1, MediaError>> {
    let json_text = unwrap_patch_json_text(raw)?;
    let parsed: Value = serde_json::from_str(&json_text).ok()?;
    let obj = parsed.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("iq-session-patch-v1") {
        return None;
    }

    let Some(base_sig) = obj.get("baseSig").and_then(Value::as_str) else {
        return Some(Err(MediaError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "iq-session-patch-v1 missing baseSig",
        )));
    };
    if !is_valid_solana_signature(base_sig) || base_sig == patch_sig {
        return Some(Err(MediaError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "iq-session-patch-v1 invalid baseSig",
        )));
    }

    let max_chunks = usize::try_from(MAX_STAGED_CHUNK_INDEX).unwrap_or(1_000_000);
    let Some(total_chunks_u64) = obj.get("totalChunks").and_then(Value::as_u64) else {
        return Some(Err(MediaError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "iq-session-patch-v1 missing totalChunks",
        )));
    };
    let Ok(total_chunks) = usize::try_from(total_chunks_u64) else {
        return Some(Err(MediaError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "iq-session-patch-v1 totalChunks overflow",
        )));
    };
    if total_chunks == 0 || total_chunks > max_chunks {
        return Some(Err(MediaError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "iq-session-patch-v1 totalChunks out of range",
        )));
    }

    let Some(sha256_raw) = obj.get("sha256").and_then(Value::as_str) else {
        return Some(Err(MediaError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "iq-session-patch-v1 missing sha256",
        )));
    };
    if !is_sha256_hex(sha256_raw) {
        return Some(Err(MediaError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "iq-session-patch-v1 invalid sha256",
        )));
    }
    let sha256 = sha256_raw.to_ascii_lowercase();

    let mime = match obj.get("mime") {
        None | Some(Value::Null) => None,
        Some(Value::String(m)) => {
            let norm = m.trim().to_ascii_lowercase();
            if norm.is_empty() {
                None
            } else if ALLOWED_MEDIA_MIMES.contains(&norm.as_str()) {
                Some(norm)
            } else {
                return Some(Err(MediaError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "iq-session-patch-v1 disallowed mime type",
                )));
            }
        }
        _ => {
            return Some(Err(MediaError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "iq-session-patch-v1 invalid mime",
            )));
        }
    };

    let filename = obj
        .get("filename")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 255)
        .map(ToOwned::to_owned);

    let Some(patches_obj) = obj.get("patches").and_then(Value::as_object) else {
        return Some(Err(MediaError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "iq-session-patch-v1 missing patches map",
        )));
    };
    let mut patches = HashMap::with_capacity(patches_obj.len());
    for (key, val) in patches_obj {
        let Ok(idx) = key.parse::<usize>() else {
            return Some(Err(MediaError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("iq-session-patch-v1 invalid patch chunk key: {key}"),
            )));
        };
        if idx >= total_chunks {
            return Some(Err(MediaError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "iq-session-patch-v1 patch chunk index {idx} >= totalChunks {total_chunks}"
                ),
            )));
        }
        let Some(chunk_str) = val.as_str() else {
            return Some(Err(MediaError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("iq-session-patch-v1 patch chunk {idx} must be a UTF-8 string"),
            )));
        };
        patches.insert(idx, chunk_str.to_string());
    }

    Some(Ok(IqSessionPatchV1 {
        base_sig: base_sig.to_string(),
        filename,
        mime,
        total_chunks,
        sha256,
        patches,
    }))
}

/// Streams verified chunk strings incrementally through the chunked `base64`/`z85`/`base128`
/// codec directly into an atomic `.bin` + `.meta.json` disk cache entry (honoring HTTP 451
/// `write_unless_denied` and updating SQLite `content_dedup`) with ZERO full-payload string concat.
pub fn stream_media_chunks_to_disk<I>(
    cache: &CacheStore,
    network: &str,
    id: &str,
    chunks: I,
    max_media_bytes: usize,
) -> Result<MediaDiskRecord, MediaError>
where
    I: IntoIterator<Item = Result<String, MediaError>>,
{
    stream_media_chunks_to_disk_verified(
        cache,
        network,
        id,
        chunks,
        max_media_bytes,
        None,
        None,
        None,
    )
}

/// Like `stream_media_chunks_to_disk`, with optional fail-closed SHA-256 verification,
/// MIME override (must be in `ALLOWED_MEDIA_MIMES`), and `filename` metadata.
#[allow(clippy::too_many_arguments)]
pub fn stream_media_chunks_to_disk_verified<I>(
    cache: &CacheStore,
    network: &str,
    id: &str,
    chunks: I,
    max_media_bytes: usize,
    expected_sha256: Option<&str>,
    mime_override: Option<&str>,
    filename: Option<String>,
) -> Result<MediaDiskRecord, MediaError>
where
    I: IntoIterator<Item = Result<String, MediaError>>,
{
    let target = cache.prepare_media_write(network, id).map_err(|e| {
        MediaError::new(StatusCode::BAD_GATEWAY, format!("prepare media write: {e}"))
    })?;

    let tmp_path = target.bin_tmp_path.clone();
    let decode_res = (|| -> Result<(String, u64, String), MediaError> {
        let (mime, byte_length, sha256, mut writer) =
            stream_chunks_into_writer(chunks, max_media_bytes, move || {
                let file = File::create(&tmp_path).map_err(|e| {
                    MediaError::new(StatusCode::BAD_GATEWAY, format!("create tmp file: {e}"))
                })?;
                Ok(BufWriter::with_capacity(64 * 1024, file))
            })?;
        writer.flush().map_err(|e| {
            MediaError::new(StatusCode::BAD_GATEWAY, format!("flush tmp file: {e}"))
        })?;
        Ok((mime, byte_length, sha256))
    })();

    let (decoded_mime, byte_length, sha256) = match decode_res {
        Ok(v) => v,
        Err(err) => {
            let _ = fs::remove_file(&target.bin_tmp_path);
            return Err(err);
        }
    };

    if let Some(expected) = expected_sha256
        && !sha256.eq_ignore_ascii_case(expected)
    {
        let _ = fs::remove_file(&target.bin_tmp_path);
        return Err(MediaError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("iq-session-patch-v1 sha256 mismatch: expected {expected}, got {sha256}"),
        ));
    }

    let declared_mime = mime_override
        .filter(|m| ALLOWED_MEDIA_MIMES.contains(m))
        .map_or(decoded_mime, ToOwned::to_owned);
    let final_mime = sniff_file_media_mime(&declared_mime, &target.bin_tmp_path);

    let meta = MediaDiskMeta {
        mime: final_mime,
        byte_length,
        sha256,
        filename,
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

    let target = cache.prepare_media_write(network, id).map_err(|e| {
        MediaError::new(StatusCode::BAD_GATEWAY, format!("prepare media write: {e}"))
    })?;

    let decode_res = (|| -> Result<(u64, String), MediaError> {
        let file = File::create(&target.bin_tmp_path).map_err(|e| {
            MediaError::new(StatusCode::BAD_GATEWAY, format!("create tmp file: {e}"))
        })?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let pair = decode_into_writer(encoding, payload, max_media_bytes, &mut writer)?;
        writer.flush().map_err(|e| {
            MediaError::new(StatusCode::BAD_GATEWAY, format!("flush tmp file: {e}"))
        })?;
        Ok(pair)
    })();

    let (byte_length, sha256) = match decode_res {
        Ok(v) => v,
        Err(err) => {
            let _ = fs::remove_file(&target.bin_tmp_path);
            return Err(err);
        }
    };

    let final_mime = sniff_file_media_mime(&mime, &target.bin_tmp_path);
    let meta = MediaDiskMeta {
        mime: final_mime,
        byte_length,
        sha256,
        filename: None,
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
        || obj
            .get("dur")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
        || obj
            .get("res")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
        || obj.get("res").and_then(Value::as_str).is_some()
        || obj
            .get("size")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite);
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

#[cfg(test)]
mod tests {
    use super::{WASM_MAGIC, sniff_media_mime};

    #[test]
    fn sniff_media_mime_promotes_octet_stream_wasm_magic() {
        let mut wasm_payload = WASM_MAGIC.to_vec();
        wasm_payload.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        assert_eq!(
            sniff_media_mime("application/octet-stream", &wasm_payload),
            "application/wasm"
        );
        assert_eq!(
            sniff_media_mime("APPLICATION/OCTET-STREAM", &WASM_MAGIC),
            "application/wasm"
        );
        assert_eq!(
            sniff_media_mime("application/octet-stream", &[0x00, 0x61, 0x73]),
            "application/octet-stream"
        );
        assert_eq!(
            sniff_media_mime("application/octet-stream", b"GGUF\x03\x00\x00\x00"),
            "application/octet-stream"
        );
        assert_eq!(sniff_media_mime("video/mp4", &wasm_payload), "video/mp4");
        assert_eq!(
            sniff_media_mime("application/wasm", b"other"),
            "application/wasm"
        );
    }
}
