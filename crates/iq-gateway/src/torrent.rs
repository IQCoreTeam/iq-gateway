use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::Deserialize;

use crate::chain::decode_asset_bytes_with_metadata;
use crate::config::is_valid_solana_signature;
use crate::site::normalize_host_header;

/// Secondary web seed gateway (`gateway.iqlabs.dev`) enforces a 100 MiB media cap.
/// Omit it from `url-list` for larger files so clients do not receive HTTP 413 responses.
pub const IQLABS_SECONDARY_WEB_SEED_MAX_BYTES: u64 = 100 * 1024 * 1024;
pub const IQLABS_SECONDARY_WEB_SEED_ORIGIN: &str = "https://gateway.iqlabs.dev";
pub const DEFAULT_PUBLIC_HOST: &str = "gateway.solanainternet.com";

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
pub fn decode_manifest_json_bytes(data: &str, metadata: Option<&str>) -> Result<Vec<u8>, TorrentError> {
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
pub fn parse_and_verify_v7_manifest(json_bytes: &[u8]) -> Result<VerifiedTorrentManifest, TorrentError> {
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
    if info_hash_trimmed.len() != 40
        || !info_hash_trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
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

    let info_bytes = encode_bencoded_info_dict(
        raw.bytes,
        &raw.name,
        raw.torrent.piece_length,
        &pieces,
    );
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
    let urls_est: usize = web_seeds.iter().map(|u| u.len() + 12).sum();
    let mut out = Vec::with_capacity(info_bytes.len() + urls_est + 32);
    out.push(b'd');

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

fn bencode_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(data);
}

fn bencode_u64(out: &mut Vec<u8>, value: u64) {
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
        urls.push(format!("{IQLABS_SECONDARY_WEB_SEED_ORIGIN}/media/{source_sig}"));
    }
    urls
}

/// Pure safe Rust RFC 3174 / FIPS 180-4 SHA-1 implementation for BitTorrent v1 info_hash verification.
pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let rem = data.len() % 64;
    let pad_zero_len = if rem < 56 { 55 - rem } else { 119 - rem };

    let mut padded = Vec::with_capacity(data.len() + 1 + pad_zero_len + 8);
    padded.extend_from_slice(data);
    padded.push(0x80);
    padded.resize(padded.len() + pad_zero_len, 0u8);
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in padded.chunks_exact(64) {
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

        let mut a = h0;
        let mut b = h1;
        let mut c = h2;
        let mut d = h3;
        let mut e = h4;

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

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut digest = [0u8; 20];
    digest[0..4].copy_from_slice(&h0.to_be_bytes());
    digest[4..8].copy_from_slice(&h1.to_be_bytes());
    digest[8..12].copy_from_slice(&h2.to_be_bytes());
    digest[12..16].copy_from_slice(&h3.to_be_bytes());
    digest[16..20].copy_from_slice(&h4.to_be_bytes());
    digest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sol_sig() -> String {
        bs58::encode([7u8; 64]).into_string()
    }

    fn build_valid_manifest_json(name: &str, payload: &[u8], piece_length: u64) -> (Vec<u8>, String) {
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
        (
            serde_json::to_vec(&manifest).unwrap_or_default(),
            info_hash,
        )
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
        assert_eq!(hex::encode(sha1_digest(&verified.info_bytes)), expected_hash);

        let seeds = build_web_seed_urls(
            "https://gateway.solanainternet.com",
            "gateway.solanainternet.com",
            &verified.source_sig,
            verified.bytes,
        );
        assert_eq!(seeds.len(), 2);
        assert_eq!(
            seeds[0],
            format!("https://gateway.solanainternet.com/media/{}", verified.source_sig)
        );
        assert_eq!(
            seeds[1],
            format!("https://gateway.iqlabs.dev/media/{}", verified.source_sig)
        );

        let torrent_bytes = encode_bep19_torrent(&verified.info_bytes, &seeds);
        assert!(torrent_bytes.starts_with(b"d4:infod6:lengthi32e4:name9:hello.bin12:piece lengthi16e6:pieces40:"));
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
}
