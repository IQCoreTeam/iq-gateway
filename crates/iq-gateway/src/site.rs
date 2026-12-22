use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::site_chunked::{ChunkedSiteFile, parse_chunked_site_file};
use crate::verified::VerifiedContentKind;

pub const RESERVED_GATEWAY_PATHS: &[&str] = &[
    "/.well-known",
    "/site",
    "/data",
    "/media",
    "/img",
    "/meta",
    "/render",
    "/view",
    "/table",
    "/user",
    "/gate",
    "/openapi.json",
    "/docs",
    "/setup",
    "/health",
    "/version",
    "/metrics",
    "/sns",
    "/ens",
    "/cache",
    "/dedup",
    "/tpu",
    "/v1",
    "/search",
    "/admin",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestFileEntry {
    pub id: String,
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunked: Option<ChunkedSiteFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteManifest {
    pub version: u32,
    pub index_path: String,
    pub files: BTreeMap<String, ManifestFileEntry>,
    pub fallback: Option<ManifestFileEntry>,
    pub fallback_path: Option<String>,
}

/// Parses IQ Gateway Manifest v1 (gateway `{index, paths}` and Iqoogle `{file: {txId}}`)
/// and Manifest v2 (`{version: 2, paths/files, fallback: {id, path?, sha256?}}`).
pub fn parse_manifest(raw: &Value) -> Result<SiteManifest, &'static str> {
    let obj = raw.as_object().ok_or("manifest must be a JSON object")?;
    let version = obj
        .get("version")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(1);

    let index_path = raw
        .pointer("/index/path")
        .or_else(|| obj.get("indexPath"))
        .and_then(Value::as_str)
        .map(|s| s.trim_start_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "index.html".to_string());

    let mut files = BTreeMap::new();
    let entries_obj = obj
        .get("paths")
        .or_else(|| obj.get("files"))
        .and_then(Value::as_object);

    if let Some(paths_map) = entries_obj {
        for (path_key, entry_val) in paths_map {
            let norm_key = path_key.trim_start_matches('/').to_string();
            if let Some(entry_obj) = entry_val.as_object() {
                if let Some(chunked_val) = entry_obj.get("chunked")
                    && let Some(chunked) = parse_chunked_site_file(chunked_val)
                {
                    let root_id = chunked.index.id.clone();
                    files.insert(
                        norm_key,
                        ManifestFileEntry {
                            id: root_id,
                            sha256: None,
                            chunked: Some(chunked),
                        },
                    );
                    continue;
                }
                let id = entry_obj
                    .get("id")
                    .or_else(|| entry_obj.get("txId"))
                    .and_then(Value::as_str);
                if let Some(id_str) = id
                    && !id_str.is_empty()
                {
                    let sha256 = entry_obj
                        .get("sha256")
                        .or_else(|| entry_obj.get("hash"))
                        .and_then(Value::as_str)
                        .filter(|h| is_sha256_hex(h))
                        .map(|h| h.to_ascii_lowercase());
                    files.insert(
                        norm_key,
                        ManifestFileEntry {
                            id: id_str.to_string(),
                            sha256,
                            chunked: None,
                        },
                    );
                }
            } else if let Some(id_str) = entry_val.as_str()
                && !id_str.is_empty()
            {
                files.insert(
                    norm_key,
                    ManifestFileEntry {
                        id: id_str.to_string(),
                        sha256: None,
                        chunked: None,
                    },
                );
            }
        }
    } else {
        for (path_key, entry_val) in obj {
            let Some(entry_obj) = entry_val.as_object() else {
                continue;
            };
            let id = entry_obj
                .get("txId")
                .or_else(|| entry_obj.get("id"))
                .and_then(Value::as_str);
            if let Some(id_str) = id
                && !id_str.is_empty()
            {
                let sha256 = entry_obj
                    .get("sha256")
                    .or_else(|| entry_obj.get("hash"))
                    .and_then(Value::as_str)
                    .filter(|h| is_sha256_hex(h))
                    .map(|h| h.to_ascii_lowercase());
                files.insert(
                    path_key.trim_start_matches('/').to_string(),
                    ManifestFileEntry {
                        id: id_str.to_string(),
                        sha256,
                        chunked: None,
                    },
                );
            }
        }
    }

    let (fallback, fallback_path) = if let Some(fb) = obj.get("fallback").and_then(Value::as_object)
    {
        let fb_id = fb
            .get("id")
            .or_else(|| fb.get("txId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let fb_sha = fb
            .get("sha256")
            .or_else(|| fb.get("hash"))
            .and_then(Value::as_str)
            .filter(|h| is_sha256_hex(h))
            .map(|h| h.to_ascii_lowercase());
        let fb_path = fb
            .get("path")
            .and_then(Value::as_str)
            .map(|s| s.trim_start_matches('/').to_string())
            .filter(|s| !s.is_empty());
        match fb_id {
            Some(id) => (
                Some(ManifestFileEntry {
                    id: id.to_string(),
                    sha256: fb_sha,
                    chunked: None,
                }),
                fb_path,
            ),
            None => (None, None),
        }
    } else {
        (None, None)
    };

    if files.is_empty() && fallback.is_none() {
        return Err("invalid manifest: no files found");
    }

    Ok(SiteManifest {
        version: if version >= 2 || fallback.is_some() {
            2
        } else {
            1
        },
        index_path,
        files,
        fallback,
        fallback_path,
    })
}

pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    let actual = hex::encode(Sha256::digest(bytes));
    actual.eq_ignore_ascii_case(expected_hex)
}

/// RFC 9530 structured field `sha-256=:<base64>:` digest string from raw 32-byte digest.
pub fn rfc9530_sha256_from_digest_bytes(digest: &[u8]) -> String {
    format!("sha-256=:{}:", BASE64_STD.encode(digest))
}

/// RFC 9530 structured field `sha-256=:<base64>:` digest string from a 64-char hex digest.
pub fn rfc9530_sha256_digest_from_hex(sha256_hex: &str) -> Option<String> {
    if !is_sha256_hex(sha256_hex) {
        return None;
    }
    let raw = hex::decode(sha256_hex).ok()?;
    Some(rfc9530_sha256_from_digest_bytes(&raw))
}

/// RFC 9530 structured field `sha-256=:<base64>:` digest string.
pub fn rfc9530_sha256_digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    rfc9530_sha256_from_digest_bytes(&digest)
}

/// Strong SHA-256 ETag in `"sha256-<hex>"` format.
pub fn sha256_etag(bytes: &[u8]) -> String {
    let hex_digest = hex::encode(Sha256::digest(bytes));
    format!("\"sha256-{hex_digest}\"")
}

fn decode_percent_once(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let val = u8::try_from((hi << 4) | lo).ok()?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Unconditionally detects RFC 8615 `/.well-known` paths across case, leading
/// slash, backslash, and single/double percent-encoded variants so tenant sites
/// can never hijack ACME/TLS validation or gateway `security.txt` routes.
pub fn well_known_subpath(path: &str) -> Option<String> {
    let mut candidates = Vec::with_capacity(3);
    candidates.push(path.to_string());
    let mut cur = path.to_string();
    for _ in 0..2 {
        let Some(next) = decode_percent_once(&cur) else {
            break;
        };
        if next == cur {
            break;
        }
        candidates.push(next.clone());
        cur = next;
    }
    for candidate in candidates {
        let normalized = candidate.replace('\\', "/");
        let trimmed = normalized.trim_start_matches('/');
        let lower = trimmed.to_ascii_lowercase();
        if lower == ".well-known" {
            return Some(String::new());
        }
        if lower.starts_with(".well-known/") {
            return Some(
                trimmed
                    .get(".well-known/".len()..)
                    .unwrap_or("")
                    .to_string(),
            );
        }
    }
    None
}

pub fn is_well_known_path(path: &str) -> bool {
    well_known_subpath(path).is_some()
}

pub fn is_reserved_gateway_path(path: &str) -> bool {
    if is_well_known_path(path) {
        return true;
    }
    RESERVED_GATEWAY_PATHS
        .iter()
        .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")))
}

pub fn is_safe_site_path(path: &str) -> bool {
    if path.is_empty() || path == "/" {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    if path.contains("..")
        || path.contains('\\')
        || path.contains('\0')
        || path.starts_with("//")
        || lower.contains("%2e%2e")
        || lower.contains("%252e")
        || lower.contains("%5c")
        || lower.contains("%00")
    {
        return false;
    }
    if let Some((scheme, _)) = path.split_once(':')
        && !scheme.contains('/')
        && !scheme.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return false;
    }
    true
}

pub fn has_file_extension(rel_path: &str) -> bool {
    let Some(last_segment) = rel_path.split('/').rfind(|seg| !seg.is_empty()) else {
        return false;
    };
    last_segment.contains('.') && !last_segment.starts_with('.') && !last_segment.ends_with('.')
}

pub fn mime_type_for_path(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "txt" | "md" | "markdown" => "text/plain; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "webmanifest" => "application/manifest+json",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "m3u8" => "application/vnd.apple.mpegurl",
        "ts" => "video/mp2t",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && (&bytes[8..12] == b"avif" || &bytes[8..12] == b"avis")
    {
        return Some("image/avif");
    }
    if is_svg_payload(bytes) {
        return Some("image/svg+xml");
    }
    None
}

pub fn is_svg_payload(bytes: &[u8]) -> bool {
    let prefix_len = bytes.len().min(512);
    let Ok(head) = std::str::from_utf8(&bytes[..prefix_len]) else {
        return false;
    };
    let lower = head.trim_start().to_ascii_lowercase();
    lower.starts_with("<svg")
        || (lower.starts_with("<?xml") && lower.contains("<svg"))
        || (lower.starts_with("<!doctype svg") && lower.contains("<svg"))
}

pub fn classify_content_kind(mime: &str, bytes: &[u8]) -> VerifiedContentKind {
    if mime.starts_with("image/svg+xml") || is_svg_payload(bytes) {
        VerifiedContentKind::ContentSvg
    } else if mime.starts_with("text/html") {
        VerifiedContentKind::ContentHtml
    } else if mime.starts_with("image/") {
        VerifiedContentKind::ContentRasterImage
    } else {
        VerifiedContentKind::ContentStaticAsset
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedRange {
    None,
    Valid { start: usize, end: usize },
    Unsatisfiable,
}

/// Parses an RFC 7233 single byte-range header (`bytes=start-end`, `bytes=start-`,
/// or `bytes=-suffix`) against `total_len`.
pub fn parse_http_range(header: Option<&str>, total_len: usize) -> ParsedRange {
    let Some(raw) = header else {
        return ParsedRange::None;
    };
    let trimmed = raw.trim();
    let Some(spec) = trimmed.strip_prefix("bytes=") else {
        return ParsedRange::Unsatisfiable;
    };
    if spec.contains(',') {
        return ParsedRange::Unsatisfiable;
    }
    let Some((raw_start, raw_end)) = spec.split_once('-') else {
        return ParsedRange::Unsatisfiable;
    };
    if total_len == 0 || (raw_start.is_empty() && raw_end.is_empty()) {
        return ParsedRange::Unsatisfiable;
    }

    if raw_start.is_empty() {
        let Ok(suffix) = raw_end.parse::<usize>() else {
            return ParsedRange::Unsatisfiable;
        };
        if suffix == 0 {
            return ParsedRange::Unsatisfiable;
        }
        let start = total_len.saturating_sub(suffix);
        let end = total_len.saturating_sub(1);
        return ParsedRange::Valid { start, end };
    }

    let Ok(start) = raw_start.parse::<usize>() else {
        return ParsedRange::Unsatisfiable;
    };
    if start >= total_len {
        return ParsedRange::Unsatisfiable;
    }

    let end = if raw_end.is_empty() {
        total_len.saturating_sub(1)
    } else {
        let Ok(parsed_end) = raw_end.parse::<usize>() else {
            return ParsedRange::Unsatisfiable;
        };
        if parsed_end < start {
            return ParsedRange::Unsatisfiable;
        }
        parsed_end.min(total_len.saturating_sub(1))
    };

    ParsedRange::Valid { start, end }
}

/// Computes a deterministic DNS-safe lowercase RFC 4648 base32 label (no padding, <= 52 chars)
/// for origin-isolated `<label>.<SITE_SANDBOX_DOMAIN>` tenant subdomains.
pub fn sandbox_subdomain_label(sig: &str) -> String {
    let digest = Sha256::digest(sig.as_bytes());
    // 20 bytes = 160 bits -> 32 base32 chars (always valid RFC 1123 DNS label).
    base32_rfc4648_lower_nopad(&digest[..20])
}

pub fn base32_rfc4648_lower_nopad(input: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::with_capacity((input.len() * 8).div_ceil(5));
    let mut buffer: u16 = 0;
    let mut bits_left: u8 = 0;

    for &byte in input {
        buffer = (buffer << 8) | u16::from(byte);
        bits_left += 8;
        while bits_left >= 5 {
            bits_left -= 5;
            let idx = usize::from((buffer >> bits_left) & 0x1F);
            if let Some(&ch) = ALPHABET.get(idx) {
                out.push(char::from(ch));
            }
        }
    }
    if bits_left > 0 {
        let idx = usize::from((buffer << (5 - bits_left)) & 0x1F);
        if let Some(&ch) = ALPHABET.get(idx) {
            out.push(char::from(ch));
        }
    }
    out
}

pub fn normalize_host_header(raw: Option<&str>) -> Option<String> {
    let raw_str = raw?.trim();
    if raw_str.is_empty() || raw_str.len() > 255 {
        return None;
    }
    // Reject any characters that could break URL, header, or HTML attribute parsing.
    if !raw_str
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        return None;
    }
    let lower = raw_str.to_ascii_lowercase();
    if let Some(after_open) = lower.strip_prefix('[') {
        let (addr_str, rest) = after_open.split_once(']')?;
        addr_str.parse::<std::net::Ipv6Addr>().ok()?;
        if !rest.is_empty() {
            let port_str = rest.strip_prefix(':')?;
            let port: u16 = port_str.parse().ok()?;
            if port == 0 || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        return Some(lower);
    }
    if lower.contains('[') || lower.contains(']') {
        return None;
    }
    let (host_only, port_opt) = match lower.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (lower.as_str(), None),
    };
    if let Some(port_str) = port_opt {
        let port: u16 = port_str.parse().ok()?;
        if port == 0 || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    if host_only.is_empty()
        || host_only.len() > 253
        || host_only.starts_with('.')
        || host_only.ends_with('.')
        || host_only.contains("..")
    {
        return None;
    }
    for label in host_only.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return None;
        }
    }
    Some(lower)
}

pub fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{has_file_extension, mime_type_for_path};

    #[test]
    fn has_file_extension_distinguishes_files_from_spa_routes() {
        for file_path in [
            "robots.txt",
            "/robots.txt",
            "robots.txt/",
            "favicon.ico",
            "sitemap.xml",
            "assets/missing.js",
            "missing.png",
            "archive.tar.gz",
            "_site.json",
        ] {
            assert!(
                has_file_extension(file_path),
                "expected true for {file_path}"
            );
        }

        for route_path in [
            "",
            "/",
            "chat/123",
            "/chat/demo",
            "settings",
            "about/",
            "v1.0/chat",
            ".hidden",
            "dir/.env",
            "trailing.",
        ] {
            assert!(
                !has_file_extension(route_path),
                "expected false for {route_path}"
            );
        }
    }

    #[test]
    fn markdown_serves_inline_as_text_plain_utf8() {
        assert_eq!(mime_type_for_path("skill.md"), "text/plain; charset=utf-8");
        assert_eq!(
            mime_type_for_path("docs/README.MD"),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            mime_type_for_path("notes.markdown"),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            mime_type_for_path("robots.txt"),
            "text/plain; charset=utf-8"
        );
        assert_eq!(mime_type_for_path("fonts/unifont.otf"), "font/otf");
        assert_eq!(mime_type_for_path("assets/hero.avif"), "image/avif");
        assert_eq!(
            mime_type_for_path("site.webmanifest"),
            "application/manifest+json"
        );
        assert_eq!(
            mime_type_for_path("archive.bin"),
            "application/octet-stream"
        );
    }
}
