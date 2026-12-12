//! Unified Blockzilla integration:
//! 1. Opt-in circuit-broken `getBlock` cold-miss fallback (`BLOCKZILLA_GETBLOCK_URL`)
//!    decoding Legacy, V0, and `txv1` (`0x81`) wire transactions with zero RPC calls.
//! 2. Zero-RPC cold-start historical epoch backfill directly from Solana Foundation's
//!    public Compact V2 R2 archive (`--features blockzilla-r2`) filtered by the
//!    IQLabs Program ID (`9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs`).

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cache::{
    CacheEntryType, CacheStore, DurableRowRecord, RefIndexRecord, SessionChunkRecord,
};
use crate::chain::ChainAsset;
use crate::config::NetworkMode;
use crate::tx_filter::{
    DecodedCodeInArgs, IQLABS_PROGRAM_ID_BYTES, IQLABS_PROGRAM_ID_STR, POST_CHUNK_DISCRIMINATOR,
    V0_MESSAGE_PREFIX, V1_VERSION_BYTE, decode_code_in_instruction, decode_post_chunk_instruction,
};

const CIRCUIT_FAILURE_THRESHOLD: u32 = 3;
const CIRCUIT_COOLDOWN_SECS: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

pub struct CircuitBreaker {
    failure_threshold: u32,
    cooldown: Duration,
    inner: Mutex<CircuitInner>,
}

struct CircuitInner {
    state: CircuitState,
    consecutive_failures: u32,
    opened_at: Option<Instant>,
}

impl CircuitBreaker {
    pub fn new(failure_threshold: u32, cooldown: Duration) -> Self {
        Self {
            failure_threshold: failure_threshold.max(1),
            cooldown,
            inner: Mutex::new(CircuitInner {
                state: CircuitState::Closed,
                consecutive_failures: 0,
                opened_at: None,
            }),
        }
    }

    pub fn state(&self) -> CircuitState {
        let Ok(mut st) = self.inner.lock() else {
            return CircuitState::Open;
        };
        if st.state == CircuitState::Open
            && st.opened_at.is_some_and(|t| t.elapsed() >= self.cooldown)
        {
            st.state = CircuitState::HalfOpen;
        }
        st.state
    }

    pub fn can_attempt(&self) -> bool {
        matches!(self.state(), CircuitState::Closed | CircuitState::HalfOpen)
    }

    pub fn record_success(&self) {
        if let Ok(mut st) = self.inner.lock() {
            st.consecutive_failures = 0;
            st.state = CircuitState::Closed;
            st.opened_at = None;
        }
    }

    pub fn record_failure(&self) {
        if let Ok(mut st) = self.inner.lock() {
            st.consecutive_failures = st.consecutive_failures.saturating_add(1);
            if st.state == CircuitState::HalfOpen
                || st.consecutive_failures >= self.failure_threshold
            {
                st.state = CircuitState::Open;
                st.opened_at = Some(Instant::now());
            }
        }
    }
}

pub struct BlockzillaGetBlockClient {
    base_url: String,
    http: Client,
    breaker: CircuitBreaker,
    hits: AtomicU64,
    misses: AtomicU64,
    errors: AtomicU64,
}

impl BlockzillaGetBlockClient {
    pub fn new(base_url: String, timeout_ms: u64) -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            .timeout(Duration::from_millis(timeout_ms.max(100)))
            .build()?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            http,
            breaker: CircuitBreaker::new(
                CIRCUIT_FAILURE_THRESHOLD,
                Duration::from_secs(CIRCUIT_COOLDOWN_SECS),
            ),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            errors: AtomicU64::new(0),
        })
    }

    pub fn health_snapshot(&self) -> Value {
        json!({
            "enabled": true,
            "circuit": self.breaker.state(),
            "hits": self.hits.load(Ordering::Relaxed),
            "misses": self.misses.load(Ordering::Relaxed),
            "errors": self.errors.load(Ordering::Relaxed),
        })
    }

    /// Attempts a circuit-broken cold-miss read from `GET {base_url}/block-lite/{slot}.json`.
    pub async fn fetch_asset_at_slot(&self, slot: u64, target_sig: &str) -> Option<ChainAsset> {
        if !self.breaker.can_attempt() {
            return None;
        }
        let url = format!("{}/block-lite/{slot}.json", self.base_url);
        let resp = match self.http.get(&url).send().await {
            Ok(r) => r,
            Err(_) => {
                self.errors.fetch_add(1, Ordering::Relaxed);
                self.breaker.record_failure();
                return None;
            }
        };
        if resp.status().as_u16() == 404 {
            self.breaker.record_success();
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if !resp.status().is_success() {
            self.errors.fetch_add(1, Ordering::Relaxed);
            self.breaker.record_failure();
            return None;
        }
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => {
                self.errors.fetch_add(1, Ordering::Relaxed);
                self.breaker.record_failure();
                return None;
            }
        };
        self.breaker.record_success();

        let block_time = body.get("blockTime").and_then(Value::as_i64);
        let txs = body.get("transactions").and_then(Value::as_array)?;
        for entry in txs {
            if let Some(asset) =
                extract_asset_from_block_lite_entry(entry, target_sig, slot, block_time)
            {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(asset);
            }
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }
}

fn extract_asset_from_block_lite_entry(
    entry: &Value,
    target_sig: &str,
    slot: u64,
    block_time: Option<i64>,
) -> Option<ChainAsset> {
    if entry.pointer("/meta/err").is_some_and(|e| !e.is_null())
        || entry.get("err").is_some_and(|e| !e.is_null())
    {
        return None;
    }

    // Form 1: Pre-decoded JSON transaction (`{ signature, signer, instructions: [{ programId, dataBase64|data }] }`).
    if let Some(sig) = entry.get("signature").and_then(Value::as_str)
        && sig == target_sig
        && let Some(ixs) = entry.get("instructions").and_then(Value::as_array)
    {
        for ix in ixs {
            let pid = ix.get("programId").and_then(Value::as_str).unwrap_or("");
            if pid != IQLABS_PROGRAM_ID_STR {
                continue;
            }
            let raw_bytes = ix
                .get("dataBase64")
                .and_then(Value::as_str)
                .and_then(|b64| BASE64_STD.decode(b64).ok())
                .or_else(|| {
                    ix.get("data")
                        .and_then(Value::as_str)
                        .and_then(|s| bs58::decode(s).into_vec().ok())
                });
            if let Some(bytes) = raw_bytes
                && let Some(decoded) = decode_code_in_instruction(&bytes)
                && let (Some(data), metadata) = decoded.extract_inline_payload()
            {
                return Some(ChainAsset {
                    id: target_sig.to_string(),
                    chain: NetworkMode::Solana.as_str().to_string(),
                    data,
                    metadata,
                    signer: entry
                        .get("signer")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    block_time,
                    slot: Some(slot),
                });
            }
        }
    }

    // Form 2: Raw wire bytes (`base64` string or `{ wireBase64: "..." }` / `{ transaction: ["<b64>", "base64"] }`).
    let wire_b64 = entry
        .as_str()
        .or_else(|| entry.get("wireBase64").and_then(Value::as_str))
        .or_else(|| {
            entry
                .get("transaction")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
        })?;
    let wire = BASE64_STD.decode(wire_b64).ok()?;
    let decoded_wire = decode_wire_tx_for_iq(&wire)?;
    if decoded_wire.signature != target_sig {
        return None;
    }
    let (Some(data), metadata) = decoded_wire.decoded.extract_inline_payload() else {
        return None;
    };
    Some(ChainAsset {
        id: decoded_wire.signature,
        chain: NetworkMode::Solana.as_str().to_string(),
        data,
        metadata,
        signer: decoded_wire.signer,
        block_time,
        slot: Some(slot),
    })
}

#[derive(Debug, Clone)]
pub struct DecodedWireIqTx {
    pub signature: String,
    pub signer: Option<String>,
    pub decoded: DecodedCodeInArgs,
}

/// Decodes Legacy, V0, and SIMD-0385 `txv1` (`0x81` tail-signature) Solana wire bytes,
/// returning the first valid IQLabs `code_in` instruction payload if present.
pub fn decode_wire_tx_for_iq(wire: &[u8]) -> Option<DecodedWireIqTx> {
    if wire.len() < 70 {
        return None;
    }
    if *wire.first()? == V1_VERSION_BYTE {
        return decode_v1_wire_iq(wire);
    }

    let mut pos = 0usize;
    let sig_count = read_short_vec_u16(wire, &mut pos)? as usize;
    if sig_count == 0 || pos + sig_count * 64 > wire.len() {
        return None;
    }
    let primary_sig = bs58::encode(&wire[pos..pos + 64]).into_string();
    pos += sig_count * 64;

    let first_msg_byte = *wire.get(pos)?;
    if first_msg_byte == V0_MESSAGE_PREFIX {
        pos += 1;
    } else if first_msg_byte & 0x80 != 0 {
        return None;
    }

    if pos + 3 > wire.len() {
        return None;
    }
    pos += 3; // header: num_req_sigs, num_ro_signed, num_ro_unsigned

    let key_count = read_short_vec_u16(wire, &mut pos)? as usize;
    if pos + key_count * 32 > wire.len() {
        return None;
    }
    let mut keys: Vec<[u8; 32]> = Vec::with_capacity(key_count);
    for _ in 0..key_count {
        let mut k = [0u8; 32];
        k.copy_from_slice(&wire[pos..pos + 32]);
        keys.push(k);
        pos += 32;
    }
    let signer = keys.first().map(|k| bs58::encode(k).into_string());

    if pos + 32 > wire.len() {
        return None;
    }
    pos += 32; // recent_blockhash

    let ix_count = read_short_vec_u16(wire, &mut pos)? as usize;
    for _ in 0..ix_count {
        let pid_idx = usize::from(*wire.get(pos)?);
        pos += 1;
        let acc_len = read_short_vec_u16(wire, &mut pos)? as usize;
        pos = pos.checked_add(acc_len)?;
        let data_len = read_short_vec_u16(wire, &mut pos)? as usize;
        if pos + data_len > wire.len() {
            return None;
        }
        let ix_data = &wire[pos..pos + data_len];
        pos += data_len;

        if keys.get(pid_idx) == Some(&IQLABS_PROGRAM_ID_BYTES)
            && let Some(decoded) = decode_code_in_instruction(ix_data)
        {
            return Some(DecodedWireIqTx {
                signature: primary_sig,
                signer,
                decoded,
            });
        }
    }
    None
}

fn decode_v1_wire_iq(wire: &[u8]) -> Option<DecodedWireIqTx> {
    if wire.len() < 42 + 64 {
        return None;
    }
    let num_req_sigs = usize::from(*wire.get(1)?);
    let num_accounts = usize::from(*wire.get(4)?);
    let num_instructions = usize::from(*wire.get(5)?);
    if num_req_sigs == 0 || num_accounts == 0 {
        return None;
    }
    let config_mask = u32::from_le_bytes([wire[6], wire[7], wire[8], wire[9]]);
    let config_words = usize::try_from(config_mask.count_ones()).ok()?;
    let mut pos = 10 + 32 + config_words * 4;
    if pos + num_accounts * 32 > wire.len() {
        return None;
    }
    let mut keys = Vec::with_capacity(num_accounts);
    for _ in 0..num_accounts {
        let mut k = [0u8; 32];
        k.copy_from_slice(&wire[pos..pos + 32]);
        keys.push(k);
        pos += 32;
    }
    let signer = keys.first().map(|k| bs58::encode(k).into_string());

    let sig_start = wire.len().checked_sub(num_req_sigs * 64)?;
    if pos + num_instructions * 4 > sig_start {
        return None;
    }
    let mut headers = Vec::with_capacity(num_instructions);
    for _ in 0..num_instructions {
        let pid_idx = usize::from(wire[pos]);
        let acc_len = usize::from(wire[pos + 1]);
        let data_len = usize::from(u16::from_le_bytes([wire[pos + 2], wire[pos + 3]]));
        headers.push((pid_idx, acc_len, data_len));
        pos += 4;
    }
    let primary_sig = bs58::encode(&wire[sig_start..sig_start + 64]).into_string();

    for (pid_idx, acc_len, data_len) in headers {
        pos = pos.checked_add(acc_len)?;
        if pos + data_len > sig_start {
            return None;
        }
        let ix_data = &wire[pos..pos + data_len];
        pos += data_len;
        if keys.get(pid_idx) == Some(&IQLABS_PROGRAM_ID_BYTES)
            && let Some(decoded) = decode_code_in_instruction(ix_data)
        {
            return Some(DecodedWireIqTx {
                signature: primary_sig,
                signer,
                decoded,
            });
        }
    }
    None
}

fn read_short_vec_u16(buf: &[u8], pos: &mut usize) -> Option<u16> {
    let mut val = 0u32;
    let mut shift = 0u32;
    while *pos < buf.len() && shift <= 14 {
        let b = buf[*pos];
        *pos += 1;
        val |= u32::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return u16::try_from(val).ok();
        }
        shift += 7;
    }
    None
}

// ---- Zero-RPC Historical Backfill Ingestion + Status Tracking ----

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillRequest {
    pub epoch: u64,
    #[serde(default)]
    pub first_block: u32,
    #[serde(default = "default_max_blocks")]
    pub max_blocks: u32,
    pub archive_url: Option<String>,
}

const fn default_max_blocks() -> u32 {
    5_000
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillReport {
    pub epoch: u64,
    pub archive_url: String,
    pub first_slot: Option<u64>,
    pub last_slot: Option<u64>,
    pub blocks_scanned: u64,
    pub iq_txs_matched: u64,
    pub code_in_ingested: u64,
    pub post_chunk_indexed: u64,
    pub skipped_failed: u64,
    pub skipped_blocked_451: u64,
    pub rpc_calls_used: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillStatusSnapshot {
    pub r2_native_compiled: bool,
    pub running: bool,
    pub archive_base_url: String,
    pub total_runs: u64,
    pub last_report: Option<BackfillReport>,
    pub last_error: Option<String>,
}

pub struct BlockzillaBackfillManager {
    archive_base_url: String,
    running: AtomicBool,
    total_runs: AtomicU64,
    last_report: Mutex<Option<BackfillReport>>,
    last_error: Mutex<Option<String>>,
}

impl BlockzillaBackfillManager {
    pub fn new(archive_base_url: String) -> Self {
        Self {
            archive_base_url: archive_base_url.trim_end_matches('/').to_string(),
            running: AtomicBool::new(false),
            total_runs: AtomicU64::new(0),
            last_report: Mutex::new(None),
            last_error: Mutex::new(None),
        }
    }

    pub fn snapshot(&self) -> BackfillStatusSnapshot {
        BackfillStatusSnapshot {
            r2_native_compiled: cfg!(feature = "blockzilla-r2"),
            running: self.running.load(Ordering::Relaxed),
            archive_base_url: self.archive_base_url.clone(),
            total_runs: self.total_runs.load(Ordering::Relaxed),
            last_report: self.last_report.lock().ok().and_then(|g| g.clone()),
            last_error: self.last_error.lock().ok().and_then(|g| g.clone()),
        }
    }

    pub fn run_epoch_backfill(
        &self,
        cache: &Arc<CacheStore>,
        req: &BackfillRequest,
    ) -> Result<BackfillReport, String> {
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("a Blockzilla backfill is already running".to_string());
        }
        let base_url = req
            .archive_url
            .as_deref()
            .map(|u| u.trim().trim_end_matches('/'))
            .filter(|u| !u.is_empty())
            .unwrap_or(&self.archive_base_url);

        let result =
            execute_r2_backfill(cache, base_url, req.epoch, req.first_block, req.max_blocks);
        self.running.store(false, Ordering::SeqCst);
        self.total_runs.fetch_add(1, Ordering::Relaxed);

        match &result {
            Ok(report) => {
                if let Ok(mut g) = self.last_report.lock() {
                    *g = Some(report.clone());
                }
                if let Ok(mut g) = self.last_error.lock() {
                    *g = None;
                }
            }
            Err(err) => {
                if let Ok(mut g) = self.last_error.lock() {
                    *g = Some(err.clone());
                }
            }
        }
        result
    }
}

/// Shared 451-safe ingestion routine used by both Blockzilla R2 archive backfill
/// and unit/integration tests.
#[allow(clippy::too_many_arguments)]
pub fn ingest_decoded_iq_tx(
    cache: &CacheStore,
    sig: &str,
    slot: u64,
    block_time: Option<i64>,
    writer: Option<String>,
    table_pda: Option<String>,
    instruction_name: &str,
    ix_data: &[u8],
) -> Result<IngestTxOutcome, String> {
    if cache.is_blocked(sig).map_err(|e| e.to_string())?.is_some() {
        return Ok(IngestTxOutcome::Blocked451);
    }

    if let Some(decoded) = decode_code_in_instruction(ix_data) {
        let (inline_data, cleaned_meta) = decoded.extract_inline_payload();
        if !cleaned_meta.is_empty() {
            let meta_key = format!("solana:{sig}");
            let _ = cache.write_unless_denied(
                CacheEntryType::Meta,
                sig,
                &meta_key,
                cleaned_meta.as_bytes(),
            );
        }

        let parsed_row = inline_data
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let kind = parsed_row
            .as_ref()
            .and_then(|v| v.get("kind"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        let ref_key = if inline_data.is_none() && !decoded.on_chain_path.is_empty() {
            Some(decoded.on_chain_path.clone())
        } else {
            decoded.session_total_chunks.map(|n| format!("chunks:{n}"))
        };

        let _ = cache.record_ref_index_item(&RefIndexRecord {
            sig: sig.to_string(),
            network: NetworkMode::Solana.as_str().to_string(),
            writer: writer.clone(),
            table_pda: table_pda.clone(),
            ref_key,
            instruction: Some(decoded.instruction_name.to_string()),
            kind: kind.clone(),
            slot: Some(slot),
            block_time,
            metadata_json: (!cleaned_meta.is_empty()).then_some(cleaned_meta.clone()),
        });

        if let Some(data) = inline_data {
            let asset = ChainAsset {
                id: sig.to_string(),
                chain: NetworkMode::Solana.as_str().to_string(),
                data: data.clone(),
                metadata: cleaned_meta.clone(),
                signer: writer.clone(),
                block_time,
                slot: Some(slot),
            };
            if let Ok(blob) = serde_json::to_vec(&asset) {
                let cache_key = format!("solana:{sig}");
                let _ = cache.write_unless_denied(CacheEntryType::Data, sig, &cache_key, &blob);
            }

            if let Some(ref pda) = table_pda
                && parsed_row.is_some()
            {
                let record = DurableRowRecord {
                    network: NetworkMode::Solana.as_str().to_string(),
                    dbroot: String::new(),
                    table_name: pda.clone(),
                    tx_id: sig.to_string(),
                    signer: writer,
                    block_time,
                    row_json: data.clone(),
                };
                let _ = cache.record_durable_row(&record, pda, &data);
            } else {
                let title = if cleaned_meta.is_empty() {
                    sig.to_string()
                } else {
                    cleaned_meta
                };
                let _ = cache.index_catalog_entry(
                    &format!("solana:asset:{sig}"),
                    kind.as_deref().unwrap_or("asset"),
                    NetworkMode::Solana.as_str(),
                    &title,
                    &data,
                    sig,
                );
            }
        }
        return Ok(IngestTxOutcome::CodeIn);
    }

    if ix_data.starts_with(&POST_CHUNK_DISCRIMINATOR) {
        let mut ref_key = None;
        if let Some(post_chunk) = decode_post_chunk_instruction(ix_data) {
            ref_key = Some(format!("chunk:{}", post_chunk.index));
            if let (Some(w), Some(session_pda)) = (writer.as_deref(), table_pda.as_deref()) {
                let _ = cache.record_session_chunk(&SessionChunkRecord {
                    session_pda: session_pda.to_string(),
                    writer: w.to_string(),
                    chunk_index: post_chunk.index,
                    chunk_text: post_chunk.chunk,
                    tx_sig: sig.to_string(),
                    slot: Some(slot),
                });
            }
        }
        let _ = cache.record_ref_index_item(&RefIndexRecord {
            sig: sig.to_string(),
            network: NetworkMode::Solana.as_str().to_string(),
            writer,
            table_pda,
            ref_key,
            instruction: Some("post_chunk".to_string()),
            kind: Some("chunk".to_string()),
            slot: Some(slot),
            block_time,
            metadata_json: None,
        });
        return Ok(IngestTxOutcome::PostChunk);
    }

    let _ = cache.record_ref_index_item(&RefIndexRecord {
        sig: sig.to_string(),
        network: NetworkMode::Solana.as_str().to_string(),
        writer,
        table_pda,
        ref_key: None,
        instruction: Some(instruction_name.to_string()),
        kind: None,
        slot: Some(slot),
        block_time,
        metadata_json: None,
    });
    Ok(IngestTxOutcome::OtherIq)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestTxOutcome {
    CodeIn,
    PostChunk,
    OtherIq,
    Blocked451,
}

#[cfg(feature = "blockzilla-r2")]
fn execute_r2_backfill(
    cache: &Arc<CacheStore>,
    archive_base_url: &str,
    epoch: u64,
    first_block: u32,
    max_blocks: u32,
) -> Result<BackfillReport, String> {
    use blockzilla_compact_v2_reader::archive::{
        ArchiveInstructionSourceExt, CompactV2Archive, ScanRequest,
    };
    use blockzilla_model::ExecutionStatus;
    use std::num::NonZeroU32;

    let started = Instant::now();
    let max_blocks_nz =
        NonZeroU32::new(max_blocks.max(1)).ok_or_else(|| "max_blocks must be >= 1".to_string())?;
    let epoch_url = format!("{archive_base_url}/epoch-{epoch}");
    let bz_cache_dir = cache
        .db_path()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("blockzilla-control");
    std::fs::create_dir_all(&bz_cache_dir)
        .map_err(|e| format!("create blockzilla cache dir: {e}"))?;
    let bz_cache_dir = std::fs::canonicalize(&bz_cache_dir).unwrap_or(bz_cache_dir);

    let mut archive = CompactV2Archive::open_epoch_url(&epoch_url, epoch, &bz_cache_dir)
        .map_err(|e| format!("open Blockzilla archive {epoch_url}: {e:?}"))?;

    let range = archive
        .bounded_range(first_block, max_blocks_nz)
        .map_err(|e| format!("compute epoch {epoch} scan range: {e}"))?;

    let mut request = ScanRequest::bounded(range)
        .with_instruction_data_for([IQLABS_PROGRAM_ID_BYTES])
        .with_selected_primary_signatures();
    request.omit_failed_transaction_details = true;
    request.require_complete_cpi = false;
    request.require_complete_instruction_data = false;
    request.include_instruction_accounts = true;

    const CHUNK_BATCH_SIZE: usize = 512;
    let mut first_slot: Option<u64> = None;
    let mut last_slot: Option<u64> = None;
    let mut iq_txs_matched = 0u64;
    let mut code_in_ingested = 0u64;
    let mut post_chunk_indexed = 0u64;
    let mut skipped_failed = 0u64;
    let mut skipped_blocked_451 = 0u64;
    let mut chunk_batch: Vec<SessionChunkRecord> = Vec::with_capacity(CHUNK_BATCH_SIZE);

    let receipt = archive
        .for_each_block(&request, |block| {
            let slot = block.header.slot;
            first_slot.get_or_insert(slot);
            last_slot = Some(slot);
            for tx in block.transaction_views() {
                let mut matched_iq = false;
                for ix in tx.instructions {
                    if ix.program_id != Some(IQLABS_PROGRAM_ID_BYTES) {
                        continue;
                    }
                    matched_iq = true;
                    if !matches!(tx.header.status, ExecutionStatus::Succeeded) {
                        skipped_failed = skipped_failed.saturating_add(1);
                        break;
                    }
                    let Some(sig_bytes) = tx.primary_signature else {
                        continue;
                    };
                    let sig = bs58::encode(sig_bytes).into_string();

                    // Fast batched path for verified post_chunk instructions: persists both
                    // chunk text (for 0-RPC media/data assembly) and ref_index in one transaction.
                    if ix.data.starts_with(&POST_CHUNK_DISCRIMINATOR)
                        && let Some(post_chunk) = decode_post_chunk_instruction(&ix.data)
                        && let (Some(user_key), Some(session_key)) =
                            (ix.accounts.first(), ix.accounts.get(1))
                        && tx.required_signers.contains(user_key)
                    {
                        chunk_batch.push(SessionChunkRecord {
                            session_pda: bs58::encode(session_key).into_string(),
                            writer: bs58::encode(user_key).into_string(),
                            chunk_index: post_chunk.index,
                            chunk_text: post_chunk.chunk,
                            tx_sig: sig,
                            slot: Some(slot),
                        });
                        if chunk_batch.len() >= CHUNK_BATCH_SIZE {
                            if let Ok((stored, blocked)) =
                                cache.record_session_chunks_batch(&chunk_batch, true)
                            {
                                post_chunk_indexed =
                                    post_chunk_indexed.saturating_add(stored as u64);
                                skipped_blocked_451 =
                                    skipped_blocked_451.saturating_add(blocked as u64);
                            }
                            chunk_batch.clear();
                        }
                        continue;
                    }

                    let writer = tx
                        .required_signers
                        .first()
                        .map(|k| bs58::encode(k).into_string());
                    let table_pda = match decode_code_in_instruction(&ix.data) {
                        Some(ref dec) if dec.is_db_instruction() => {
                            ix.accounts.get(7).map(|k| bs58::encode(k).into_string())
                        }
                        Some(_) => ix
                            .accounts
                            .get(4)
                            .or_else(|| ix.accounts.get(1))
                            .map(|k| bs58::encode(k).into_string()),
                        None => ix.accounts.get(1).map(|k| bs58::encode(k).into_string()),
                    };

                    if let Ok(outcome) = ingest_decoded_iq_tx(
                        cache,
                        &sig,
                        slot,
                        None,
                        writer,
                        table_pda,
                        "iq_instruction",
                        &ix.data,
                    ) {
                        match outcome {
                            IngestTxOutcome::CodeIn => {
                                code_in_ingested = code_in_ingested.saturating_add(1);
                            }
                            IngestTxOutcome::PostChunk => {
                                post_chunk_indexed = post_chunk_indexed.saturating_add(1);
                            }
                            IngestTxOutcome::Blocked451 => {
                                skipped_blocked_451 = skipped_blocked_451.saturating_add(1);
                            }
                            IngestTxOutcome::OtherIq => {}
                        }
                    }
                }
                if matched_iq {
                    iq_txs_matched = iq_txs_matched.saturating_add(1);
                }
            }
            Ok(())
        })
        .map_err(|e| format!("scan Blockzilla epoch {epoch}: {e}"))?;

    if !chunk_batch.is_empty()
        && let Ok((stored, blocked)) = cache.record_session_chunks_batch(&chunk_batch, true)
    {
        post_chunk_indexed = post_chunk_indexed.saturating_add(stored as u64);
        skipped_blocked_451 = skipped_blocked_451.saturating_add(blocked as u64);
    }

    Ok(BackfillReport {
        epoch,
        archive_url: epoch_url,
        first_slot,
        last_slot,
        blocks_scanned: receipt.blocks,
        iq_txs_matched,
        code_in_ingested,
        post_chunk_indexed,
        skipped_failed,
        skipped_blocked_451,
        rpc_calls_used: 0,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

#[cfg(not(feature = "blockzilla-r2"))]
fn execute_r2_backfill(
    _cache: &Arc<CacheStore>,
    _archive_base_url: &str,
    _epoch: u64,
    _first_block: u32,
    _max_blocks: u32,
) -> Result<BackfillReport, String> {
    let _ = Path::new(".");
    Err(
        "native R2 archive backfill requires building iq-gateway with `--features blockzilla-r2` (Rust >= 1.98)"
            .to_string(),
    )
}
