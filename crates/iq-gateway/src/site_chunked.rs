//! PR #40 Verified Chunked `/site` streaming (`site-verified-objects`) and
//! sanitized per-site `_site.json` policy (`exp/gw-8` parity).

use std::collections::VecDeque;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cache::CacheStore;
use crate::config::is_valid_solana_signature;
use crate::site::{is_safe_site_path, is_sha256_hex};

pub const MAX_CODE_IN_OBJECT_BYTES: usize = 512 * 1024;
const MAX_BASE64_BYTES: usize = MAX_CODE_IN_OBJECT_BYTES.div_ceil(3) * 4;
const CHUNK_INDEX_FANOUT: usize = 128;
const DEFAULT_MIN_VERIFIED_ENTRIES: usize = 2048;
const BYTES_PER_VERIFIED_ENTRY: u64 = 128 * 1024;
pub const MAX_SITE_POLICY_BYTES: usize = 4096;
pub const MAX_SITE_POLICY_MAX_AGE_SECS: u64 = 86_400;
const MAX_CORS_ORIGINS: usize = 32;
const MAX_CSP_LENGTH: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkObjectRef {
    pub id: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChunkedSiteFile {
    pub version: u32,
    pub bytes: u64,
    pub chunk_bytes: usize,
    pub index: ChunkObjectRef,
}

#[derive(Debug, Clone)]
pub struct SiteChunkError {
    pub status: StatusCode,
    pub message: String,
}

impl SiteChunkError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

pub fn parse_chunk_object_ref(input: &Value) -> Option<ChunkObjectRef> {
    let obj = input.as_object()?;
    let id = obj.get("id")?.as_str()?;
    let sha256 = obj.get("sha256")?.as_str()?;
    if !is_valid_solana_signature(id)
        || sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some(ChunkObjectRef {
        id: id.to_string(),
        sha256: sha256.to_string(),
    })
}

pub fn parse_chunked_site_file(input: &Value) -> Option<ChunkedSiteFile> {
    let obj = input.as_object()?;
    let version = obj.get("version")?.as_u64()?;
    if version != 1 {
        return None;
    }
    let bytes = obj.get("bytes")?.as_u64()?;
    let chunk_bytes_u64 = obj.get("chunkBytes")?.as_u64()?;
    let chunk_bytes = usize::try_from(chunk_bytes_u64).ok()?;
    if bytes == 0 || chunk_bytes == 0 || chunk_bytes > MAX_CODE_IN_OBJECT_BYTES {
        return None;
    }
    let index = parse_chunk_object_ref(obj.get("index")?)?;
    Some(ChunkedSiteFile {
        version: 1,
        bytes,
        chunk_bytes,
        index,
    })
}

/// Decodes a canonical Base64 Code-In object (`<= 512 KiB`) matching PR #40.
pub fn decode_code_in_object(encoded: &str) -> Result<Vec<u8>, &'static str> {
    if encoded.is_empty() || encoded.len() > MAX_BASE64_BYTES {
        return Err("invalid Code-In object size");
    }
    let bytes = BASE64_STD
        .decode(encoded)
        .map_err(|_| "invalid Code-In object encoding")?;
    if bytes.is_empty() || bytes.len() > MAX_CODE_IN_OBJECT_BYTES {
        return Err("invalid Code-In object size");
    }
    if BASE64_STD.encode(&bytes) != encoded {
        return Err("non-canonical Code-In base64 encoding");
    }
    Ok(bytes)
}

/// Persistent LRU disk cache for SHA-256 verified PR #40 chunked site nodes/chunks
/// stored under `$CACHE_DIR/site-verified-objects`.
pub struct VerifiedObjectDiskCache {
    dir: PathBuf,
    max_bytes: u64,
    max_entries: usize,
    inner: Mutex<VerifiedDiskState>,
    moderation: Option<Arc<CacheStore>>,
}

#[derive(Default)]
struct VerifiedDiskState {
    initialized: bool,
    bytes: u64,
    order: VecDeque<(String, u64)>,
}

impl VerifiedObjectDiskCache {
    pub fn new(dir: PathBuf, max_bytes: u64) -> Self {
        let scaled = usize::try_from(max_bytes / BYTES_PER_VERIFIED_ENTRY).unwrap_or(usize::MAX);
        let max_entries = scaled.max(DEFAULT_MIN_VERIFIED_ENTRIES);
        Self {
            dir,
            max_bytes,
            max_entries,
            inner: Mutex::new(VerifiedDiskState::default()),
            moderation: None,
        }
    }

    pub(crate) fn with_moderation(mut self, cache: Arc<CacheStore>) -> Self {
        self.moderation = Some(cache);
        self
    }

    pub fn enabled(&self) -> bool {
        self.max_bytes > 0
    }

    pub fn stats(&self) -> (usize, u64, u64) {
        let Ok(mut st) = self.inner.lock() else {
            return (0, 0, self.max_bytes);
        };
        if self.max_bytes > 0 && !st.initialized {
            self.init_locked(&mut st);
        }
        (st.order.len(), st.bytes, self.max_bytes)
    }

    pub fn get(&self, id: &str, expected_sha256: &str) -> Option<Vec<u8>> {
        if self.max_bytes == 0 || !is_sha256_hex(expected_sha256) {
            return None;
        }
        if let Some(cache) = &self.moderation
            && !matches!(cache.is_blocked(id), Ok(None))
        {
            return None;
        }
        let name = object_file_name(id, expected_sha256);
        let mut st = self.inner.lock().ok()?;
        if !st.initialized {
            self.init_locked(&mut st);
        }
        let pos = st.order.iter().position(|(n, _)| n == &name)?;
        let expected_size = st.order.get(pos)?.1;
        let path = self.dir.join(&name);

        let verified = fs::metadata(&path).ok().and_then(|meta| {
            if !meta.is_file() || meta.len() != expected_size || meta.len() == 0 {
                return None;
            }
            if usize::try_from(meta.len()).unwrap_or(usize::MAX) > MAX_CODE_IN_OBJECT_BYTES {
                return None;
            }
            let bytes = fs::read(&path).ok()?;
            let digest = hex::encode(Sha256::digest(&bytes));
            if digest.eq_ignore_ascii_case(expected_sha256) {
                Some(bytes)
            } else {
                None
            }
        });

        let Some(bytes) = verified else {
            self.remove_locked(&mut st, &name);
            return None;
        };

        if let Some(entry) = st.order.remove(pos) {
            st.order.push_back(entry);
        }
        Some(bytes)
    }

    pub fn put(&self, id: &str, expected_sha256: &str, bytes: &[u8]) {
        if self.max_bytes == 0 || bytes.is_empty() || bytes.len() > MAX_CODE_IN_OBJECT_BYTES {
            return;
        }
        let len_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if len_u64 > self.max_bytes {
            return;
        }
        let digest = hex::encode(Sha256::digest(bytes));
        if !digest.eq_ignore_ascii_case(expected_sha256) {
            return;
        }
        let name = object_file_name(id, expected_sha256);
        let Ok(mut st) = self.inner.lock() else {
            return;
        };
        if !st.initialized {
            self.init_locked(&mut st);
        }
        if st.order.iter().any(|(n, _)| n == &name) {
            return;
        }
        self.trim_locked(&mut st, len_u64, 1);
        let path = self.dir.join(&name);
        let tmp = self.dir.join(format!("{name}.tmp"));
        if fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, &path).is_ok() {
            st.order.push_back((name, len_u64));
            st.bytes = st.bytes.saturating_add(len_u64);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }

    pub fn purge_id(&self, _id: &str) {
        // Object filenames hash `id:sha256`; callers also check `cache.is_blocked(id)` before
        // returning cached bytes, ensuring HTTP 451 always takes precedence.
    }

    fn init_locked(&self, st: &mut VerifiedDiskState) {
        st.initialized = true;
        if fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut found: Vec<(String, u64, std::time::SystemTime)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                continue;
            };
            if name.ends_with(".bin.tmp") {
                let _ = fs::remove_file(&path);
                continue;
            }
            if !is_valid_object_filename(&name) {
                continue;
            }
            if let Ok(meta) = fs::metadata(&path) {
                let sz = meta.len();
                if sz == 0 || usize::try_from(sz).unwrap_or(usize::MAX) > MAX_CODE_IN_OBJECT_BYTES {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                found.push((name, sz, mtime));
            }
        }
        found.sort_by_key(|(_, _, t)| *t);
        st.order.clear();
        st.bytes = 0;
        for (name, sz, _) in found {
            st.order.push_back((name, sz));
            st.bytes = st.bytes.saturating_add(sz);
        }
        self.trim_locked(st, 0, 0);
    }

    fn remove_locked(&self, st: &mut VerifiedDiskState, name: &str) {
        let _ = fs::remove_file(self.dir.join(name));
        if let Some(pos) = st.order.iter().position(|(n, _)| n == name)
            && let Some((_, sz)) = st.order.remove(pos)
        {
            st.bytes = st.bytes.saturating_sub(sz);
        }
    }

    fn trim_locked(
        &self,
        st: &mut VerifiedDiskState,
        incoming_bytes: u64,
        incoming_entries: usize,
    ) {
        while st.bytes.saturating_add(incoming_bytes) > self.max_bytes
            || st.order.len().saturating_add(incoming_entries) > self.max_entries
        {
            let Some((oldest, sz)) = st.order.pop_front() else {
                break;
            };
            let _ = fs::remove_file(self.dir.join(&oldest));
            st.bytes = st.bytes.saturating_sub(sz);
        }
    }
}

fn object_file_name(id: &str, sha256: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(id.as_bytes());
    hasher.update(b":");
    hasher.update(sha256.to_ascii_lowercase().as_bytes());
    format!("{}.bin", hex::encode(hasher.finalize()))
}

fn is_valid_object_filename(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".bin") else {
        return false;
    };
    stem.len() == 64 && stem.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A single SHA-256 verified leaf chunk together with every Merkle index/leaf object ID
/// traversed to authenticate it (so callers caching chunk bytes can still enforce moderation).
#[derive(Debug, Clone)]
pub struct VerifiedSiteChunk {
    pub bytes: Vec<u8>,
    pub object_ids: Vec<String>,
}

fn chunk_tree_geometry(file: &ChunkedSiteFile) -> Result<(u64, usize, usize), SiteChunkError> {
    if !(1..=MAX_CODE_IN_OBJECT_BYTES).contains(&file.chunk_bytes) {
        return Err(SiteChunkError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid chunk size",
        ));
    }
    let chunk_size = u64::try_from(file.chunk_bytes).unwrap_or(1);
    let total_chunks = usize::try_from(file.bytes.div_ceil(chunk_size)).map_err(|_| {
        SiteChunkError::new(StatusCode::UNPROCESSABLE_ENTITY, "chunk count overflow")
    })?;
    let mut root_span = 1usize;
    while total_chunks.div_ceil(root_span) > CHUNK_INDEX_FANOUT {
        root_span = root_span.checked_mul(CHUNK_INDEX_FANOUT).ok_or_else(|| {
            SiteChunkError::new(StatusCode::UNPROCESSABLE_ENTITY, "tree depth overflow")
        })?;
    }
    Ok((chunk_size, total_chunks, root_span))
}

async fn read_chunk_at_index<F, Fut>(
    file: &ChunkedSiteFile,
    chunk_idx: usize,
    total_chunks: usize,
    root_span: usize,
    disk: Option<&VerifiedObjectDiskCache>,
    fetch_raw_asset: &F,
) -> Result<VerifiedSiteChunk, SiteChunkError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Option<String>, SiteChunkError>>,
{
    let chunk_size = u64::try_from(file.chunk_bytes).unwrap_or(1);
    let expected_chunk_len = usize::try_from(
        chunk_size.min(
            file.bytes
                .saturating_sub(u64::try_from(chunk_idx).unwrap_or(0) * chunk_size),
        ),
    )
    .unwrap_or(0);

    let mut object_ids = Vec::with_capacity(2);
    let mut reference = file.index.clone();
    let mut remaining = chunk_idx;
    let mut entries = total_chunks;
    let mut span = root_span;
    loop {
        let expected_nodes = entries.div_ceil(span);
        object_ids.push(reference.id.clone());
        let node_bytes = read_verified_object(&reference, disk, fetch_raw_asset).await?;
        let text = std::str::from_utf8(&node_bytes).map_err(|_| {
            SiteChunkError::new(StatusCode::UNPROCESSABLE_ENTITY, "chunk index is not UTF-8")
        })?;
        let parsed: Value = serde_json::from_str(text).map_err(|_| {
            SiteChunkError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "chunk index is not valid JSON",
            )
        })?;
        let arr = parsed.as_array().ok_or_else(|| {
            SiteChunkError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "chunk index must be an array",
            )
        })?;
        if arr.len() != expected_nodes {
            return Err(SiteChunkError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "chunk index length mismatch",
            ));
        }
        let child_idx = remaining / span;
        let child_val = arr.get(child_idx).ok_or_else(|| {
            SiteChunkError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "chunk index child missing",
            )
        })?;
        reference = parse_chunk_object_ref(child_val).ok_or_else(|| {
            SiteChunkError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid chunk index entry",
            )
        })?;
        if span == 1 {
            break;
        }
        remaining %= span;
        entries = span.min(entries.saturating_sub(child_idx * span));
        span /= CHUNK_INDEX_FANOUT;
    }

    object_ids.push(reference.id.clone());
    let bytes = read_verified_object(&reference, disk, fetch_raw_asset).await?;
    if bytes.len() != expected_chunk_len {
        return Err(SiteChunkError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "chunk byte length mismatch",
        ));
    }

    Ok(VerifiedSiteChunk { bytes, object_ids })
}

/// Resolves and SHA-256 verifies a single leaf chunk at `chunk_idx` from a PR #40 chunked site file.
pub async fn read_verified_site_chunk<F, Fut>(
    file: &ChunkedSiteFile,
    chunk_idx: usize,
    disk: Option<&VerifiedObjectDiskCache>,
    fetch_raw_asset: F,
) -> Result<VerifiedSiteChunk, SiteChunkError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Option<String>, SiteChunkError>>,
{
    let (_, total_chunks, root_span) = chunk_tree_geometry(file)?;
    if file.bytes == 0 || chunk_idx >= total_chunks {
        return Err(SiteChunkError::new(
            StatusCode::RANGE_NOT_SATISFIABLE,
            "chunk index out of bounds",
        ));
    }
    read_chunk_at_index(
        file,
        chunk_idx,
        total_chunks,
        root_span,
        disk,
        &fetch_raw_asset,
    )
    .await
}

/// Resolves and verifies a byte range `[start..=end]` from a PR #40 chunked site file.
/// Fetches only the Merkle index nodes and leaf chunks intersecting `[start, end]`, verifying
/// canonical Base64 and SHA-256 at every level.
pub async fn read_chunked_site_range<F, Fut>(
    file: &ChunkedSiteFile,
    start: u64,
    end_inclusive: u64,
    disk: Option<&VerifiedObjectDiskCache>,
    fetch_raw_asset: F,
) -> Result<Vec<u8>, SiteChunkError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Option<String>, SiteChunkError>>,
{
    if !(1..=MAX_CODE_IN_OBJECT_BYTES).contains(&file.chunk_bytes) {
        return Err(SiteChunkError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid chunk size",
        ));
    }
    if start > end_inclusive || end_inclusive >= file.bytes {
        return Err(SiteChunkError::new(
            StatusCode::RANGE_NOT_SATISFIABLE,
            "byte range out of bounds",
        ));
    }
    let (chunk_size, total_chunks, root_span) = chunk_tree_geometry(file)?;

    let first_chunk = usize::try_from(start / chunk_size).unwrap_or(0);
    let last_chunk = usize::try_from(end_inclusive / chunk_size).unwrap_or(0);
    let out_len = usize::try_from(end_inclusive - start + 1)
        .map_err(|_| SiteChunkError::new(StatusCode::RANGE_NOT_SATISFIABLE, "range too large"))?;
    let mut out = Vec::with_capacity(out_len.min(MAX_CODE_IN_OBJECT_BYTES));

    for chunk_idx in first_chunk..=last_chunk {
        let chunk = read_chunk_at_index(
            file,
            chunk_idx,
            total_chunks,
            root_span,
            disk,
            &fetch_raw_asset,
        )
        .await?;
        let chunk_file_start = u64::try_from(chunk_idx).unwrap_or(0) * chunk_size;
        let slice_start = usize::try_from(start.saturating_sub(chunk_file_start)).unwrap_or(0);
        let slice_end = usize::try_from(
            (end_inclusive + 1)
                .min(chunk_file_start + u64::try_from(chunk.bytes.len()).unwrap_or(0))
                .saturating_sub(chunk_file_start),
        )
        .unwrap_or(chunk.bytes.len());

        if let Some(slice) = chunk.bytes.get(slice_start..slice_end) {
            out.extend_from_slice(slice);
        }
    }

    Ok(out)
}

async fn read_verified_object<F, Fut>(
    reference: &ChunkObjectRef,
    disk: Option<&VerifiedObjectDiskCache>,
    fetch_raw_asset: &F,
) -> Result<Vec<u8>, SiteChunkError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Option<String>, SiteChunkError>>,
{
    if let Some(cache) = disk
        && let Some(hit) = cache.get(&reference.id, &reference.sha256)
    {
        return Ok(hit);
    }
    let raw = fetch_raw_asset(reference.id.clone())
        .await?
        .ok_or_else(|| {
            SiteChunkError::new(StatusCode::NOT_FOUND, "chunked site object not found")
        })?;
    let bytes = decode_code_in_object(&raw)
        .map_err(|msg| SiteChunkError::new(StatusCode::UNPROCESSABLE_ENTITY, msg))?;
    let actual = hex::encode(Sha256::digest(&bytes));
    if !actual.eq_ignore_ascii_case(&reference.sha256) {
        return Err(SiteChunkError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "chunked site object sha256 mismatch",
        ));
    }
    if let Some(cache) = disk {
        cache.put(&reference.id, &reference.sha256, &bytes);
    }
    Ok(bytes)
}

// ---- Sanitized per-site `_site.json` policy (`exp/gw-8` parity) ----

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SitePolicy {
    pub spa_fallback: Option<SpaFallbackRule>,
    pub cors_origins: Option<Vec<String>>,
    pub content_security_policy: Option<String>,
    pub max_age_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_origin_isolation: Option<CrossOriginIsolationMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CrossOriginIsolationMode {
    RequireCorp,
    Credentialless,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SpaFallbackRule {
    Enabled(bool),
    TargetPath(String),
}

pub fn parse_site_policy(raw_bytes: &[u8]) -> Option<SitePolicy> {
    if raw_bytes.is_empty() || raw_bytes.len() > MAX_SITE_POLICY_BYTES {
        return None;
    }
    let val: Value = serde_json::from_slice(raw_bytes).ok()?;
    let obj = val.as_object()?;
    let mut policy = SitePolicy::default();

    if let Some(spa) = obj.get("spaFallback") {
        if let Some(b) = spa.as_bool() {
            policy.spa_fallback = Some(SpaFallbackRule::Enabled(b));
        } else if let Some(s) = spa.as_str()
            && let Some(clean) = sanitize_spa_fallback_path(s)
        {
            policy.spa_fallback = Some(SpaFallbackRule::TargetPath(clean));
        }
    }

    if let Some(origins) = obj.get("corsOrigins").and_then(Value::as_array) {
        let mut clean = Vec::new();
        for item in origins {
            let Some(raw) = item.as_str() else { continue };
            if let Some(origin) = normalize_https_origin(raw)
                && !clean.contains(&origin)
            {
                clean.push(origin);
                if clean.len() >= MAX_CORS_ORIGINS {
                    break;
                }
            }
        }
        if !clean.is_empty() {
            policy.cors_origins = Some(clean);
        }
    }

    if let Some(csp) = obj.get("contentSecurityPolicy").and_then(Value::as_str)
        && let Some(clean_csp) = sanitize_csp(csp)
    {
        policy.content_security_policy = Some(clean_csp);
    }

    if let Some(max_age) = obj.get("maxAgeSecs").and_then(Value::as_u64) {
        policy.max_age_secs = Some(max_age.min(MAX_SITE_POLICY_MAX_AGE_SECS));
    }

    if let Some(coi) = obj.get("crossOriginIsolation") {
        if let Some(enabled) = coi.as_bool() {
            if enabled {
                policy.cross_origin_isolation = Some(CrossOriginIsolationMode::RequireCorp);
            }
        } else if let Some(mode) = coi.as_str() {
            match mode.trim().to_ascii_lowercase().as_str() {
                "require-corp" => {
                    policy.cross_origin_isolation = Some(CrossOriginIsolationMode::RequireCorp);
                }
                "credentialless" => {
                    policy.cross_origin_isolation = Some(CrossOriginIsolationMode::Credentialless);
                }
                _ => {}
            }
        }
    }

    Some(policy)
}

pub fn apply_site_policy_headers(
    headers: &mut HeaderMap,
    policy: &SitePolicy,
    request_origin: Option<&str>,
    is_svg: bool,
) {
    if let Some(ref allowed_origins) = policy.cors_origins {
        if let Ok(v) = HeaderValue::from_str("Origin") {
            headers.insert(HeaderName::from_static("vary"), v);
        }
        if let Some(req_origin) = request_origin
            && let Some(norm) = normalize_https_origin(req_origin)
            && allowed_origins.contains(&norm)
            && let Ok(v) = HeaderValue::from_str(&norm)
        {
            headers.insert(HeaderName::from_static("access-control-allow-origin"), v);
        }
    }
    if !is_svg
        && let Some(ref csp) = policy.content_security_policy
        && let Ok(v) = HeaderValue::from_str(csp)
    {
        headers.insert(HeaderName::from_static("content-security-policy"), v);
    }
    if let Some(max_age) = policy.max_age_secs
        && let Ok(v) = HeaderValue::from_str(&format!("public, max-age={max_age}"))
    {
        headers.insert(HeaderName::from_static("cache-control"), v);
    }
    if let Some(coi) = policy.cross_origin_isolation {
        headers.insert(
            HeaderName::from_static("cross-origin-opener-policy"),
            HeaderValue::from_static("same-origin"),
        );
        let coep = match coi {
            CrossOriginIsolationMode::RequireCorp => "require-corp",
            CrossOriginIsolationMode::Credentialless => "credentialless",
        };
        headers.insert(
            HeaderName::from_static("cross-origin-embedder-policy"),
            HeaderValue::from_static(coep),
        );
    }
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
}

fn sanitize_spa_fallback_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
        || trimmed.contains('?')
        || trimmed.contains('#')
        || !is_safe_site_path(trimmed)
    {
        return None;
    }
    let normalized = trimmed.trim_start_matches('/');
    let lower = normalized.replace('\\', "/").to_ascii_lowercase();
    if normalized.is_empty()
        || lower == ".well-known"
        || lower.starts_with(".well-known/")
        || normalized
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return None;
    }
    Some(normalized.to_string())
}

fn normalize_https_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "*"
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return None;
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("HTTPS://"))?;
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
    {
        return None;
    }
    let host_port = rest.to_ascii_lowercase();
    let (host, port_opt) = match host_port.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (host_port.as_str(), None),
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
    {
        return None;
    }
    if let Some(port) = port_opt {
        let p = port.parse::<u16>().ok()?;
        if p == 0 {
            return None;
        }
        if p == 443 {
            return Some(format!("https://{host}"));
        }
        return Some(format!("https://{host}:{p}"));
    }
    Some(format!("https://{host}"))
}

fn sanitize_csp(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_CSP_LENGTH {
        return None;
    }
    if !trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return None;
    }
    let mut clean = Vec::new();
    for part in trimmed.split(';') {
        let directive = part.trim();
        if directive.is_empty() {
            continue;
        }
        let mut tokens = directive.split_whitespace();
        let name = tokens.next()?.to_ascii_lowercase();
        if !name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return None;
        }
        let no_data = matches!(
            name.as_str(),
            "script-src" | "script-src-elem" | "script-src-attr" | "object-src" | "base-uri"
        );
        for tok in tokens {
            if tok.starts_with('\'') && tok.ends_with('\'') && tok.len() >= 2 {
                if tok[1..tok.len() - 1].contains('\'') {
                    return None;
                }
                continue;
            }
            if let Some((scheme_or_host, _rest)) = tok.split_once(':') {
                let lower = scheme_or_host.to_ascii_lowercase();
                if lower.contains('.') {
                    continue;
                }
                if !matches!(
                    lower.as_str(),
                    "https" | "wss" | "data" | "blob" | "mediastream"
                ) {
                    return None;
                }
                if lower == "data" && no_data {
                    return None;
                }
            }
        }
        clean.push(directive.to_string());
    }
    if clean.is_empty() {
        None
    } else {
        Some(clean.join("; "))
    }
}

pub fn verified_objects_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("site-verified-objects")
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderMap;

    use super::{CrossOriginIsolationMode, apply_site_policy_headers, parse_site_policy};

    #[test]
    fn parse_and_apply_cross_origin_isolation_policy_modes() {
        let p_req = parse_site_policy(br#"{"crossOriginIsolation":"require-corp"}"#);
        assert!(p_req.is_some());
        if let Some(ref policy) = p_req {
            assert_eq!(
                policy.cross_origin_isolation,
                Some(CrossOriginIsolationMode::RequireCorp)
            );
            let mut headers = HeaderMap::new();
            apply_site_policy_headers(&mut headers, policy, None, false);
            assert_eq!(
                headers
                    .get("cross-origin-opener-policy")
                    .and_then(|v| v.to_str().ok()),
                Some("same-origin")
            );
            assert_eq!(
                headers
                    .get("cross-origin-embedder-policy")
                    .and_then(|v| v.to_str().ok()),
                Some("require-corp")
            );
        }

        let p_bool = parse_site_policy(br#"{"crossOriginIsolation":true}"#);
        assert_eq!(
            p_bool.as_ref().and_then(|p| p.cross_origin_isolation),
            Some(CrossOriginIsolationMode::RequireCorp)
        );

        let p_upper = parse_site_policy(br#"{"crossOriginIsolation":" REQUIRE-CORP "}"#);
        assert_eq!(
            p_upper.as_ref().and_then(|p| p.cross_origin_isolation),
            Some(CrossOriginIsolationMode::RequireCorp)
        );

        let p_cred = parse_site_policy(br#"{"crossOriginIsolation":"credentialless"}"#);
        assert!(p_cred.is_some());
        assert_eq!(
            p_cred.as_ref().and_then(|p| p.cross_origin_isolation),
            Some(CrossOriginIsolationMode::Credentialless)
        );
        if let Some(ref policy) = p_cred {
            let mut h_cred = HeaderMap::new();
            apply_site_policy_headers(&mut h_cred, policy, None, false);
            assert_eq!(
                h_cred
                    .get("cross-origin-opener-policy")
                    .and_then(|v| v.to_str().ok()),
                Some("same-origin")
            );
            assert_eq!(
                h_cred
                    .get("cross-origin-embedder-policy")
                    .and_then(|v| v.to_str().ok()),
                Some("credentialless")
            );
        }

        for disabled in [
            br#"{}"#.as_slice(),
            br#"{"crossOriginIsolation":false}"#.as_slice(),
            br#"{"crossOriginIsolation":"none"}"#.as_slice(),
            br#"{"crossOriginIsolation":"unsafe-none"}"#.as_slice(),
            br#"{"crossOriginIsolation":"require-corp\r\nX-Injected: 1"}"#.as_slice(),
            br#"{"crossOriginIsolation":123}"#.as_slice(),
        ] {
            let parsed = parse_site_policy(disabled);
            assert!(parsed.is_some());
            if let Some(ref policy) = parsed {
                assert_eq!(policy.cross_origin_isolation, None);
                let mut h = HeaderMap::new();
                apply_site_policy_headers(&mut h, policy, None, false);
                assert!(h.get("cross-origin-opener-policy").is_none());
                assert!(h.get("cross-origin-embedder-policy").is_none());
            }
        }
    }
}
