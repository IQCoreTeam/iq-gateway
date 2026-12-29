use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use futures_util::stream::{self, StreamExt};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::blockzilla::BlockzillaGetBlockClient;
use crate::cache::{
    CacheError, CacheStore, DurableRowRecord, EvmTableSyncState, ReadOutcome, SessionChunkRecord,
};
use crate::config::{
    DEFAULT_EVM_LOGS_MAX_CHUNKS, GatewayConfig, NetworkMode, is_valid_evm_tx_hash,
    is_valid_solana_pubkey, is_valid_solana_signature,
};
use crate::evm_abi::{
    DecodedEvmCall, SEL_USER_METADATA, SEL_USER_TX_CHAIN_TAIL, TOPIC0_DB_CODE_IN_EVENT,
    decode_abi_bytes_return, decode_abi_string_return, decode_evm_calldata_hex,
    encode_address_call, evm_seed_bytes, evm_seed_hex, is_evm_chain_end, parse_address_from_topic,
};
use crate::media::{MediaError, decode_inline_data_url};
use crate::metrics::GatewayMetrics;
use crate::tx_filter::{
    DecodedCodeInArgs, DecodedPostChunkArgs, DecodedSendCodeArgs, FilterRejectReason,
    IQLABS_PROGRAM_ID_STR, MAX_TX_V1_SIZE, TxAllowlistFilter, decode_code_in_instruction,
    decode_post_chunk_instruction, decode_send_code_instruction,
    decode_session_account_total_chunks,
};
use crate::verified::{
    VerifiedCacheWriteDisposition, VerifiedControllers, VerifiedEvmCallKind,
    VerifiedGateCheckResult, VerifiedTxExecOutcome,
};

const RPC_TIMEOUT_SECS: u64 = 30;
const LAMPORTS_PER_SOL: f64 = 1_000_000_000.0;
const MIN_SOL_FOR_POST_LAMPORTS: u64 = 5_000_000;
const SIGS_FOR_ADDRESS_PAGE_SIZE: usize = 1000;
const SIGS_FOR_ADDRESS_EXTRA_PAGES: usize = 20;
const STATUS_BATCH_SIZE: usize = 200;
const MAX_STAGED_SELECTIVE_FALLBACK_CHUNKS: usize = 5_000;
const MAX_SEND_CODE_HOPS: usize = 4096;
const MAX_EVM_ASSEMBLED_BYTES: usize = 128 * 1024 * 1024;
const CHUNK_RPC_MAX_RETRIES: usize = 3;
const SESSION_FETCH_CONCURRENCY_PUBLIC: usize = 6;
const SESSION_FETCH_CONCURRENCY_HELIUS: usize = 16;
const SESSION_RPC_BATCH_FLUSH: usize = 64;
const RPC_429_COOLDOWN: Duration = Duration::from_secs(60);
const GTFA_MIN_CHUNKS: usize = 10;
const GTFA_PAGE_LIMIT: usize = 1000;
const PDA_OWNER_CACHE_MAX_ENTRIES: usize = 4096;
const PDA_OWNER_POSITIVE_TTL: Duration = Duration::from_secs(3600);
const PDA_OWNER_NEGATIVE_TTL: Duration = Duration::from_secs(crate::cache::TTL_PERMANENT_MISS_SECS);

#[derive(Debug, Default)]
pub struct StagedIngestCounters {
    pub attempts: AtomicU64,
    pub verified: AtomicU64,
    pub fallbacks: AtomicU64,
    pub missing_chunk_fallbacks: AtomicU64,
    pub rejected_tampered: AtomicU64,
    pub rejected_mismatch: AtomicU64,
    pub rejected_unlanded: AtomicU64,
    pub total_chunks_verified: AtomicU64,
    pub total_sig_address_pages: AtomicU64,
    pub total_status_batches: AtomicU64,
    pub get_transaction_chunk_reads: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StagedIngestSnapshot {
    pub enabled: bool,
    pub attempts: u64,
    pub verified: u64,
    pub fallbacks: u64,
    pub missing_chunk_fallbacks: u64,
    pub rejected_tampered: u64,
    pub rejected_mismatch: u64,
    pub rejected_unlanded: u64,
    pub total_chunks_verified: u64,
    pub total_sig_address_pages: u64,
    pub total_status_batches: u64,
    pub get_transaction_chunk_reads: u64,
}

#[derive(Debug, Clone)]
pub struct FinalizedSessionPointer {
    pub session_pda: String,
    pub total_chunks: usize,
    pub writer_pubkey: String,
}

#[derive(Debug, Clone)]
pub struct VerifiedStagedSession {
    pub session_dir: PathBuf,
    pub total_chunks: usize,
    pub chunk_sha256s: Vec<Option<[u8; 32]>>,
    pub rpc_fallback_chunks: HashMap<usize, String>,
}

impl VerifiedStagedSession {
    /// Reads a single staged chunk file from disk, verifies its raw bytes match the SHA-256
    /// digest captured during Ed25519 allowlist verification (preventing TOCTOU), and returns
    /// ONLY that single chunk string (`<= 4 KiB`) for incremental streaming decode.
    /// Falls back to selectively fetched on-chain chunks for the small subset of indices
    /// whose staged file was missing or held an unlanded resigned signature.
    pub fn read_verified_chunk(&self, index: usize) -> Result<String, MediaError> {
        if let Some(chunk) = self.rpc_fallback_chunks.get(&index) {
            return Ok(chunk.clone());
        }
        let expected_hash = self
            .chunk_sha256s
            .get(index)
            .and_then(|opt| opt.as_ref())
            .ok_or_else(|| {
                MediaError::new(StatusCode::BAD_GATEWAY, "staged chunk index out of range")
            })?;
        let path = self.session_dir.join(format!("{index}.tx"));
        let meta = fs::symlink_metadata(&path).map_err(|_| {
            MediaError::new(
                StatusCode::BAD_GATEWAY,
                "staged chunk missing during stream",
            )
        })?;
        let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
        if meta.file_type().is_symlink()
            || !meta.file_type().is_file()
            || len == 0
            || len > MAX_TX_V1_SIZE
        {
            return Err(MediaError::new(
                StatusCode::BAD_GATEWAY,
                "staged chunk metadata invalid during stream",
            ));
        }
        let raw = fs::read(&path)
            .map_err(|_| MediaError::new(StatusCode::BAD_GATEWAY, "failed reading staged chunk"))?;
        let actual_hash: [u8; 32] = Sha256::digest(&raw).into();
        if actual_hash != *expected_hash {
            return Err(MediaError::new(
                StatusCode::BAD_GATEWAY,
                "staged chunk modified after cryptographic verification",
            ));
        }
        let filter = TxAllowlistFilter::default_iqlabs();
        let post_chunk = filter
            .extract_post_chunk_from_verified_tx(&raw)
            .map_err(|_| {
                MediaError::new(
                    StatusCode::BAD_GATEWAY,
                    "failed parsing verified staged chunk",
                )
            })?;
        Ok(post_chunk.chunk)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainAsset {
    pub id: String,
    pub chain: String,
    pub data: String,
    pub metadata: String,
    pub signer: Option<String>,
    pub block_time: Option<i64>,
    pub slot: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyVerification {
    Verified {
        row: Value,
        signer: Option<String>,
        block_time: Option<i64>,
    },
    Unindexed,
    FailedOnChain(String),
    ForeignTable(String),
    TransientRpcError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvmRpcError {
    pub code: Option<i64>,
    pub http_status: Option<u16>,
    pub message: String,
}

impl fmt::Display for EvmRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.code, self.http_status) {
            (Some(code), _) => write!(f, "evm rpc error ({code}): {}", self.message),
            (None, Some(status)) => write!(f, "evm rpc http {status}: {}", self.message),
            (None, None) => f.write_str(&self.message),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvmBackfillResult {
    pub recorded: usize,
    pub scanned_from: u64,
    pub scanned_to: u64,
    pub complete: bool,
    pub rpc_log_calls: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvmBackfillError {
    NonRangeAbort {
        reason: &'static str,
        rpc_message: String,
        from_block: u64,
        to_block: u64,
        rpc_log_calls: usize,
    },
    Rpc {
        message: String,
        rpc_log_calls: usize,
    },
    Config(String),
    Cache(String),
}

impl fmt::Display for EvmBackfillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonRangeAbort {
                reason,
                rpc_message,
                from_block,
                to_block,
                ..
            } => write!(
                f,
                "eth_getLogs aborted ({reason}, skipping span halving) at blocks {from_block}-{to_block}: {rpc_message}"
            ),
            Self::Rpc { message, .. } => write!(f, "eth_getLogs failed: {message}"),
            Self::Config(msg) => write!(f, "evm backfill config error: {msg}"),
            Self::Cache(msg) => write!(f, "evm backfill cache error: {msg}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvmUserState {
    pub metadata: Option<String>,
    pub tx_chain_tail: String,
}

fn contains_ascii_word_ci(haystack_lower: &str, word: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let wlen = word.len();
    if wlen == 0 || bytes.len() < wlen {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel) = haystack_lower[start..].find(word) {
        let idx = start + rel;
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_idx = idx + wlen;
        let right_ok = right_idx == bytes.len() || !bytes[right_idx].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn has_get_logs_range_hint(msg_lower: &str) -> bool {
    const WORDS: &[&str] = &[
        "block", "blocks", "range", "span", "window", "result", "results", "log", "logs",
    ];
    const PHRASES: &[&str] = &["response size", "too large", "too wide"];
    WORDS.iter().any(|w| contains_ascii_word_ci(msg_lower, w))
        || PHRASES.iter().any(|p| msg_lower.contains(p))
}

fn has_pruned_history_hint(msg_lower: &str) -> bool {
    contains_ascii_word_ci(msg_lower, "pruned")
        || msg_lower.contains("missing trie node")
        || (contains_ascii_word_ci(msg_lower, "historical") && msg_lower.contains("not available"))
}

fn has_rate_or_auth_hint(msg_lower: &str) -> bool {
    const WORDS: &[&str] = &["429", "unauthorized", "forbidden", "401", "403"];
    const PHRASES: &[&str] = &[
        "rate limit",
        "rate-limit",
        "too many requests",
        "method not found",
        "method not supported",
        "method not allowed",
    ];
    WORDS.iter().any(|w| contains_ascii_word_ci(msg_lower, w))
        || PHRASES.iter().any(|p| msg_lower.contains(p))
}

/// Classifies `eth_getLogs` errors that halving the block span cannot resolve
/// (e.g. public BSC RPC `-32005` bare `"limit exceeded"`, EIP-4444 code `4444`
/// pruned history, `-32601` unsupported method, or HTTP 401/403/429 rate/auth
/// limits). Returns a short reason string to bail immediately, or `None` when
/// adaptive span halving should be attempted.
pub fn classify_evm_get_logs_non_range_error(err: &EvmRpcError) -> Option<&'static str> {
    let msg_lower = err.message.to_ascii_lowercase();
    if err.code == Some(4444) || has_pruned_history_hint(&msg_lower) {
        return Some("pruned history (4444)");
    }
    if err.code == Some(-32005) {
        return if has_get_logs_range_hint(&msg_lower) {
            None
        } else {
            Some("RPC limit exceeded (-32005)")
        };
    }
    if err.code == Some(-32601) {
        return Some("eth_getLogs unsupported (-32601)");
    }
    if (matches!(err.http_status, Some(401 | 403 | 429)) || has_rate_or_auth_hint(&msg_lower))
        && !has_get_logs_range_hint(&msg_lower)
    {
        return Some("RPC rate/auth/method limit");
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateCheckOutput {
    pub meets_gate: bool,
    pub native_balance: String,
    pub token_address: Option<String>,
    pub token_balance: String,
    pub required_amount: String,
    pub gate_result: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EvmTableGateMeta {
    #[serde(alias = "tokenAddress")]
    pub token_address: Option<String>,
    pub mint: Option<String>,
    pub amount: Option<Value>,
    #[serde(alias = "gateType")]
    pub gate_type: Option<u64>,
}

impl EvmTableGateMeta {
    /// Fixes the live `main` gate bypass where EVM table metadata carried `tokenAddress`
    /// while `normalizeGate` only checked `mint`.
    pub fn resolved_token_address(&self) -> Option<String> {
        let candidate = self
            .token_address
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.mint.as_deref().filter(|s| !s.is_empty()))?;
        let trimmed = candidate.trim();
        let hex_part = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))?;
        if hex_part.len() != 40 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        if hex_part.bytes().all(|b| b == b'0') {
            return None;
        }
        Some(trimmed.to_string())
    }

    pub fn resolved_amount_u128(&self) -> u128 {
        match &self.amount {
            Some(Value::String(s)) => parse_u128_decimal_or_hex(s).unwrap_or(0),
            Some(Value::Number(n)) => n.as_u64().map(u128::from).unwrap_or(0),
            _ => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VerifiedSessionMedia {
    pub session_pda: String,
    pub writer_pubkey: String,
    pub total_chunks: usize,
}

/// Lightweight summary of a Solana inscription header transaction (1 RPC call, zero session chunk reads).
#[derive(Debug, Clone)]
pub struct SolanaHeaderPeek {
    pub is_large_session: bool,
    pub metadata: Option<String>,
}

pub enum SolanaMediaSource {
    Session(VerifiedSessionMedia),
    InlineOrAssembled(ChainAsset),
}

struct DecodedSolanaCodeInTx {
    decoded: DecodedCodeInArgs,
    writer_pubkey: String,
    ix_accounts: Vec<String>,
}

struct SolanaTxHeader {
    tx: Value,
    code_in: Option<DecodedSolanaCodeInTx>,
    signer: Option<String>,
    block_time: Option<i64>,
    slot: Option<u64>,
}

pub struct ChainClient {
    http: Client,
    config: GatewayConfig,
    cache: Arc<CacheStore>,
    solana_rr: AtomicUsize,
    metrics: Arc<GatewayMetrics>,
    verified: Arc<VerifiedControllers>,
    effective_stage_dir: OnceLock<PathBuf>,
    staged_stats: StagedIngestCounters,
    blockzilla: Option<BlockzillaGetBlockClient>,
    hedge_wins_backup: AtomicU64,
    rpc_429_cooldown_until: std::sync::Mutex<HashMap<String, Instant>>,
    iq_pda_owner_cache: std::sync::Mutex<HashMap<String, (bool, Instant)>>,
    solana_table_meta_unsupported: AtomicBool,
}

impl ChainClient {
    pub fn new(
        config: GatewayConfig,
        cache: Arc<CacheStore>,
        metrics: Arc<GatewayMetrics>,
        verified: Arc<VerifiedControllers>,
    ) -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            .timeout(Duration::from_secs(RPC_TIMEOUT_SECS))
            .build()?;
        let blockzilla = match config.blockzilla_getblock_url {
            Some(ref url) => Some(BlockzillaGetBlockClient::new(
                url.clone(),
                config.blockzilla_timeout_ms,
            )?),
            None => None,
        };
        let effective_stage_dir = OnceLock::new();
        if let Some(ref dir) = config.staged_chunk_dir {
            let _ = effective_stage_dir.set(dir.clone());
        }
        Ok(Self {
            http,
            config,
            cache,
            solana_rr: AtomicUsize::new(0),
            metrics,
            verified,
            effective_stage_dir,
            staged_stats: StagedIngestCounters::default(),
            blockzilla,
            hedge_wins_backup: AtomicU64::new(0),
            rpc_429_cooldown_until: std::sync::Mutex::new(HashMap::new()),
            iq_pda_owner_cache: std::sync::Mutex::new(HashMap::new()),
            solana_table_meta_unsupported: AtomicBool::new(false),
        })
    }

    pub fn enable_stage_dir(&self, dir: PathBuf) {
        let _ = self.effective_stage_dir.set(dir);
    }

    /// Issues ONE batched `getSignatureStatuses` RPC call (`searchTransactionHistory: true`)
    /// and returns which signatures are confirmed or finalized with `err == null`.
    pub async fn check_confirmed_signatures(
        &self,
        signatures: &[String],
    ) -> Result<Vec<bool>, String> {
        if signatures.is_empty() {
            return Ok(Vec::new());
        }
        let res = self
            .solana_rpc(
                "getSignatureStatuses",
                json!([signatures, { "searchTransactionHistory": true }]),
            )
            .await?;
        let statuses = res
            .get("value")
            .and_then(Value::as_array)
            .or_else(|| res.as_array())
            .ok_or_else(|| "getSignatureStatuses returned unexpected payload".to_string())?;
        Ok(signatures
            .iter()
            .enumerate()
            .map(|(idx, _)| statuses.get(idx).is_some_and(is_confirmed_rpc_status))
            .collect())
    }

    pub fn blockzilla_getblock_health(&self) -> Value {
        self.blockzilla.as_ref().map_or_else(
            || json!({ "enabled": false }),
            BlockzillaGetBlockClient::health_snapshot,
        )
    }

    pub fn hedge_health(&self) -> Value {
        let enabled =
            self.config.solana_backup_rpc_url.is_some() && self.config.rpc_hedge_delay_ms > 0;
        json!({
            "enabled": enabled,
            "delayMs": if enabled { self.config.rpc_hedge_delay_ms } else { 0 },
            "backupWins": self.hedge_wins_backup.load(Ordering::Relaxed),
        })
    }

    pub fn rpc_pool_health(&self) -> Value {
        json!({
            "solanaEndpoints": self.config.solana_rpc_endpoints.len(),
            "heliusEnabled": self.config.helius_enabled,
            "hedge": self.hedge_health(),
        })
    }

    pub fn staged_ingest_snapshot(&self) -> StagedIngestSnapshot {
        StagedIngestSnapshot {
            enabled: self.effective_stage_dir.get().is_some(),
            attempts: self.staged_stats.attempts.load(Ordering::Relaxed),
            verified: self.staged_stats.verified.load(Ordering::Relaxed),
            fallbacks: self.staged_stats.fallbacks.load(Ordering::Relaxed),
            missing_chunk_fallbacks: self
                .staged_stats
                .missing_chunk_fallbacks
                .load(Ordering::Relaxed),
            rejected_tampered: self.staged_stats.rejected_tampered.load(Ordering::Relaxed),
            rejected_mismatch: self.staged_stats.rejected_mismatch.load(Ordering::Relaxed),
            rejected_unlanded: self.staged_stats.rejected_unlanded.load(Ordering::Relaxed),
            total_chunks_verified: self
                .staged_stats
                .total_chunks_verified
                .load(Ordering::Relaxed),
            total_sig_address_pages: self
                .staged_stats
                .total_sig_address_pages
                .load(Ordering::Relaxed),
            total_status_batches: self
                .staged_stats
                .total_status_batches
                .load(Ordering::Relaxed),
            get_transaction_chunk_reads: self
                .staged_stats
                .get_transaction_chunk_reads
                .load(Ordering::Relaxed),
        }
    }

    fn is_endpoint_rate_limited(&self, url: &str) -> bool {
        let now = Instant::now();
        let mut map = self
            .rpc_429_cooldown_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match map.get(url) {
            Some(&until) if now < until => true,
            Some(_) => {
                map.remove(url);
                false
            }
            None => false,
        }
    }

    fn trip_endpoint_429_cooldown(&self, url: &str) {
        let mut map = self
            .rpc_429_cooldown_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert(url.to_string(), Instant::now() + RPC_429_COOLDOWN);
    }

    fn clear_endpoint_429_cooldown(&self, url: &str) {
        let mut map = self
            .rpc_429_cooldown_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(url);
    }

    fn has_uncooled_solana_endpoint(&self) -> bool {
        let primary_ready = self
            .config
            .solana_rpc_endpoints
            .iter()
            .any(|u| !self.is_endpoint_rate_limited(u));
        let backup_ready = self
            .config
            .solana_backup_rpc_url
            .as_deref()
            .is_some_and(|u| !self.is_endpoint_rate_limited(u));
        primary_ready || backup_ready
    }

    async fn solana_rpc_single(
        &self,
        url: &str,
        method: &str,
        params: &Value,
    ) -> Result<Value, String> {
        self.metrics.rpc_calls_total.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let resp = self
            .http
            .post(url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                self.metrics
                    .rpc_errors_total
                    .fetch_add(1, Ordering::Relaxed);
                format!("solana rpc transport error: {e}")
            })?;
        let status = resp.status();
        if status.as_u16() == 429 || status.is_server_error() {
            if status.as_u16() == 429 {
                self.trip_endpoint_429_cooldown(url);
            }
            self.metrics
                .rpc_errors_total
                .fetch_add(1, Ordering::Relaxed);
            return Err(format!("solana rpc http {}", status.as_u16()));
        }
        let body = resp.json::<Value>().await.map_err(|e| {
            self.metrics
                .rpc_errors_total
                .fetch_add(1, Ordering::Relaxed);
            format!("solana rpc json decode error: {e}")
        })?;
        if let Some(err) = body.get("error") {
            let err_code = err.get("code").and_then(Value::as_i64);
            let err_msg_lower = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let is_rate_limited = matches!(err_code, Some(429 | -32429))
                || err_msg_lower.contains("max usage reached")
                || err_msg_lower.contains("too many requests");
            if is_rate_limited {
                self.trip_endpoint_429_cooldown(url);
            }
            self.metrics
                .rpc_errors_total
                .fetch_add(1, Ordering::Relaxed);
            if is_rate_limited {
                return Err(format!("solana rpc http 429: {err}"));
            }
            return Err(format!("solana rpc error: {err}"));
        }
        self.clear_endpoint_429_cooldown(url);
        Ok(body.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn solana_rpc_pool(&self, method: &str, params: &Value) -> Result<Value, String> {
        let endpoints = &self.config.solana_rpc_endpoints;
        if endpoints.is_empty() {
            return Err("no Solana RPC endpoints configured".to_string());
        }
        let start = self.solana_rr.fetch_add(1, Ordering::Relaxed) % endpoints.len();
        let mut last_err = String::from("solana rpc request failed");
        let mut tried_any = false;

        for offset in 0..endpoints.len() {
            let idx = (start + offset) % endpoints.len();
            let Some(url) = endpoints.get(idx) else {
                continue;
            };
            if self.is_endpoint_rate_limited(url) {
                continue;
            }
            tried_any = true;
            match self.solana_rpc_single(url, method, params).await {
                Ok(v) => return Ok(v),
                Err(err) => last_err = err,
            }
        }
        if !tried_any {
            // If a single primary endpoint has no backup configured, allow a single probe
            // so transient 429 bursts can recover on subsequent client retries.
            if self.config.solana_backup_rpc_url.is_none()
                && endpoints.len() == 1
                && let Some(url) = endpoints.first()
            {
                return self.solana_rpc_single(url, method, params).await;
            }
            return Err("solana rpc http 429 (all primary endpoints in cooldown)".to_string());
        }
        Err(last_err)
    }

    async fn solana_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let backup_url = self.config.solana_backup_rpc_url.as_deref();
        let all_primaries_cooled = !self.config.solana_rpc_endpoints.is_empty()
            && self
                .config
                .solana_rpc_endpoints
                .iter()
                .all(|u| self.is_endpoint_rate_limited(u));

        if all_primaries_cooled
            && let Some(backup) = backup_url
            && !self.is_endpoint_rate_limited(backup)
        {
            return match self.solana_rpc_single(backup, method, &params).await {
                Ok(v) => {
                    self.hedge_wins_backup.fetch_add(1, Ordering::Relaxed);
                    Ok(v)
                }
                Err(err) => Err(err),
            };
        }

        let Some(backup_url) = backup_url else {
            return self.solana_rpc_pool(method, &params).await;
        };
        if self.config.rpc_hedge_delay_ms == 0 || self.is_endpoint_rate_limited(backup_url) {
            let res = self.solana_rpc_pool(method, &params).await;
            if res.is_ok() || self.is_endpoint_rate_limited(backup_url) {
                return res;
            }
            return match self.solana_rpc_single(backup_url, method, &params).await {
                Ok(v) => {
                    self.hedge_wins_backup.fetch_add(1, Ordering::Relaxed);
                    Ok(v)
                }
                Err(_) => res,
            };
        }
        let delay = Duration::from_millis(self.config.rpc_hedge_delay_ms);
        let primary_fut = self.solana_rpc_pool(method, &params);
        tokio::pin!(primary_fut);

        tokio::select! {
            res = &mut primary_fut => {
                if res.is_ok() {
                    return res;
                }
                if self.is_endpoint_rate_limited(backup_url) {
                    return res;
                }
                match self.solana_rpc_single(backup_url, method, &params).await {
                    Ok(v) => {
                        self.hedge_wins_backup.fetch_add(1, Ordering::Relaxed);
                        Ok(v)
                    }
                    Err(_) => res,
                }
            }
            () = tokio::time::sleep(delay) => {
                let backup_fut = self.solana_rpc_single(backup_url, method, &params);
                tokio::pin!(backup_fut);
                tokio::select! {
                    res = &mut primary_fut => {
                        if res.is_ok() {
                            return res;
                        }
                        match backup_fut.await {
                            Ok(v) => {
                                self.hedge_wins_backup.fetch_add(1, Ordering::Relaxed);
                                Ok(v)
                            }
                            Err(_) => res,
                        }
                    }
                    res = &mut backup_fut => {
                        if let Ok(v) = res
                            && !v.is_null()
                        {
                            self.hedge_wins_backup.fetch_add(1, Ordering::Relaxed);
                            return Ok(v);
                        }
                        primary_fut.await
                    }
                }
            }
        }
    }

    fn should_failover_evm_rpc_error(err: &EvmRpcError) -> bool {
        let msg_lower = err.message.to_ascii_lowercase();
        if msg_lower.contains("execution reverted") {
            return false;
        }
        // Transport errors, non-2xx HTTP statuses, and provider/archive/rate JSON-RPC errors
        // should fail over to the next configured EVM RPC endpoint when one exists.
        err.http_status.is_some()
            || err.code.is_none()
            || matches!(
                err.code,
                Some(-32602 | -32603 | -32005 | -32000 | -32001 | -32011 | 4444 | 429)
            )
            || msg_lower.contains("archive")
            || msg_lower.contains("pruned")
            || msg_lower.contains("limit")
            || msg_lower.contains("timeout")
            || msg_lower.contains("unavailable")
    }

    async fn evm_rpc_raw(
        &self,
        net: NetworkMode,
        method: &str,
        params: Value,
    ) -> Result<Value, EvmRpcError> {
        let urls = self.config.evm_rpc_urls(net);
        if urls.is_empty() {
            return Err(EvmRpcError {
                code: None,
                http_status: None,
                message: format!("no EVM RPC configured for {}", net.as_str()),
            });
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let mut last_err: Option<EvmRpcError> = None;

        for (idx, url) in urls.iter().enumerate() {
            self.metrics.rpc_calls_total.fetch_add(1, Ordering::Relaxed);
            let attempt = async {
                let resp = self
                    .http
                    .post(url)
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| EvmRpcError {
                        code: None,
                        http_status: None,
                        message: format!("evm rpc transport error: {e}"),
                    })?;
                let status = resp.status();
                if !status.is_success() {
                    let code_num = status.as_u16();
                    return Err(EvmRpcError {
                        code: None,
                        http_status: Some(code_num),
                        message: format!("evm rpc http {code_num}"),
                    });
                }
                let body = resp.json::<Value>().await.map_err(|e| EvmRpcError {
                    code: None,
                    http_status: None,
                    message: format!("evm rpc json decode error: {e}"),
                })?;
                if let Some(err) = body.get("error")
                    && !err.is_null()
                {
                    let code = err.get("code").and_then(Value::as_i64);
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| err.to_string());
                    return Err(EvmRpcError {
                        code,
                        http_status: None,
                        message,
                    });
                }
                Ok(body.get("result").cloned().unwrap_or(Value::Null))
            }
            .await;

            match attempt {
                Ok(val) => return Ok(val),
                Err(err) => {
                    self.metrics
                        .rpc_errors_total
                        .fetch_add(1, Ordering::Relaxed);
                    let has_more = idx + 1 < urls.len();
                    if has_more && Self::should_failover_evm_rpc_error(&err) {
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| EvmRpcError {
            code: None,
            http_status: None,
            message: format!("all EVM RPC endpoints failed for {}", net.as_str()),
        }))
    }

    async fn evm_rpc(
        &self,
        net: NetworkMode,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.evm_rpc_raw(net, method, params)
            .await
            .map_err(|e| e.to_string())
    }

    async fn solana_rpc_chunk_retry(&self, method: &str, params: Value) -> Result<Value, String> {
        let mut last_err = String::new();
        for attempt in 0..=CHUNK_RPC_MAX_RETRIES {
            match self.solana_rpc(method, params.clone()).await {
                Ok(v) => return Ok(v),
                Err(err) => {
                    let retryable = (err.contains("http 429")
                        && self.has_uncooled_solana_endpoint())
                        || err.contains("http 5")
                        || err.contains("transport error");
                    last_err = err;
                    if !retryable || attempt == CHUNK_RPC_MAX_RETRIES {
                        break;
                    }
                    let delay_ms = 250u64.saturating_mul(1u64 << attempt);
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
        Err(last_err)
    }

    /// Reads an asset payload on Solana or EVM, driving `txv1_read_machine` to enforce
    /// fail-closed `meta.err` / `receipt.status == 1`, ALT lookup safety, and zero
    /// transient-error negative-cache poisoning.
    pub async fn read_asset(
        &self,
        net: NetworkMode,
        id: &str,
        slot_hint: Option<u64>,
    ) -> ReadOutcome<ChainAsset> {
        if net.is_evm() {
            self.read_evm_asset(net, id).await
        } else {
            self.read_solana_asset(id, slot_hint).await
        }
    }

    /// Peeks a single Solana header transaction to determine if it is a large multi-chunk
    /// session_pda inscription (> `max_small_chunks`) and returns any cleaned JSON metadata.
    pub async fn peek_solana_tx_header_summary(
        &self,
        sig: &str,
        max_small_chunks: usize,
    ) -> ReadOutcome<SolanaHeaderPeek> {
        let header = match self.fetch_solana_tx_header(sig).await {
            ReadOutcome::Found(h) => h,
            ReadOutcome::PermanentMiss => return ReadOutcome::PermanentMiss,
            ReadOutcome::TransientError(e) => return ReadOutcome::TransientError(e),
        };
        if let Some(ci) = header.code_in {
            let is_session = is_valid_solana_pubkey(&ci.decoded.on_chain_path);
            let is_large_session = is_session
                && ci
                    .decoded
                    .parse_total_chunks()
                    .is_none_or(|n| n > max_small_chunks);
            let (_inline, cleaned_meta) = ci.decoded.extract_inline_payload();
            let metadata = if cleaned_meta.is_empty() {
                None
            } else {
                Some(cleaned_meta)
            };
            return ReadOutcome::Found(SolanaHeaderPeek {
                is_large_session,
                metadata,
            });
        }
        let (_data, legacy_meta) = extract_legacy_solana_tx_payload(&header.tx);
        let metadata = if legacy_meta.is_empty() {
            None
        } else {
            Some(legacy_meta)
        };
        ReadOutcome::Found(SolanaHeaderPeek {
            is_large_session: false,
            metadata,
        })
    }

    /// Reads only the single `code_in` header transaction to return cleaned JSON metadata
    /// with 1 RPC call (never downloading multi-chunk session payloads).
    pub async fn read_solana_metadata(&self, sig: &str) -> ReadOutcome<String> {
        let header = match self.fetch_solana_tx_header(sig).await {
            ReadOutcome::Found(h) => h,
            ReadOutcome::PermanentMiss => return ReadOutcome::PermanentMiss,
            ReadOutcome::TransientError(e) => return ReadOutcome::TransientError(e),
        };
        if let Some(ci) = header.code_in {
            let (_inline, cleaned_meta) = ci.decoded.extract_inline_payload();
            if !cleaned_meta.is_empty() {
                return ReadOutcome::Found(cleaned_meta);
            }
            return ReadOutcome::PermanentMiss;
        }
        let (_data, legacy_meta) = extract_legacy_solana_tx_payload(&header.tx);
        if !legacy_meta.is_empty() {
            ReadOutcome::Found(legacy_meta)
        } else {
            ReadOutcome::PermanentMiss
        }
    }

    /// Resolves a Solana media source for `/media/:id`:
    /// - Multi-chunk `session_pda` sessions are ensured in SQLite `session_chunks` (0 RPC calls
    ///   when already backfilled via Blockzilla R2, or bounded concurrent RPC otherwise) and
    ///   returned as `SolanaMediaSource::Session` so `/media/:id` streams chunks in O(1) RAM.
    /// - Inline `code_in`, `send_code` linked lists, and legacy payloads return `InlineOrAssembled`.
    pub async fn prepare_solana_media_source(&self, sig: &str) -> ReadOutcome<SolanaMediaSource> {
        let header = match self.fetch_solana_tx_header(sig).await {
            ReadOutcome::Found(h) => h,
            ReadOutcome::PermanentMiss => return ReadOutcome::PermanentMiss,
            ReadOutcome::TransientError(e) => return ReadOutcome::TransientError(e),
        };

        if let Some(ref ci) = header.code_in
            && is_valid_solana_pubkey(&ci.decoded.on_chain_path)
        {
            if !validate_code_in_session_accounts(ci) {
                return ReadOutcome::PermanentMiss;
            }
            let expected_total = ci.decoded.parse_total_chunks();
            if ci.decoded.session_total_chunks.is_some() && expected_total.is_none() {
                return ReadOutcome::PermanentMiss;
            }
            let total_chunks = match self
                .ensure_session_chunks_in_cache(
                    &ci.decoded.on_chain_path,
                    &ci.writer_pubkey,
                    expected_total,
                )
                .await
            {
                ReadOutcome::Found(n) => n,
                ReadOutcome::PermanentMiss => return ReadOutcome::PermanentMiss,
                ReadOutcome::TransientError(e) => return ReadOutcome::TransientError(e),
            };
            return ReadOutcome::Found(SolanaMediaSource::Session(VerifiedSessionMedia {
                session_pda: ci.decoded.on_chain_path.clone(),
                writer_pubkey: ci.writer_pubkey.clone(),
                total_chunks,
            }));
        }

        match self.resolve_solana_header_to_asset(sig, header).await {
            ReadOutcome::Found(asset) => {
                ReadOutcome::Found(SolanaMediaSource::InlineOrAssembled(asset))
            }
            ReadOutcome::PermanentMiss => ReadOutcome::PermanentMiss,
            ReadOutcome::TransientError(e) => ReadOutcome::TransientError(e),
        }
    }

    /// Resolves a patched Solana `session_pda` source for `iq-session-patch-v1`:
    /// overlays `patches` onto the missing chunk indices of `base_sig`'s session, fetches any
    /// remaining uncached non-patched indices via cache/RPC, and requires EVERY index
    /// `0..expected_total_chunks` to be present (fail closed if even 1 chunk is missing).
    pub async fn prepare_solana_patched_media_source(
        &self,
        base_sig: &str,
        patches: &HashMap<usize, String>,
        expected_total_chunks: usize,
    ) -> ReadOutcome<VerifiedSessionMedia> {
        let header = match self.fetch_solana_tx_header(base_sig).await {
            ReadOutcome::Found(h) => h,
            ReadOutcome::PermanentMiss => return ReadOutcome::PermanentMiss,
            ReadOutcome::TransientError(e) => return ReadOutcome::TransientError(e),
        };

        let Some(ref ci) = header.code_in else {
            return ReadOutcome::PermanentMiss;
        };
        if !is_valid_solana_pubkey(&ci.decoded.on_chain_path)
            || !validate_code_in_session_accounts(ci)
        {
            return ReadOutcome::PermanentMiss;
        }
        let header_total = ci.decoded.parse_total_chunks();
        if ci.decoded.session_total_chunks.is_some() && header_total.is_none() {
            return ReadOutcome::PermanentMiss;
        }
        if let Some(ht) = header_total
            && ht != expected_total_chunks
        {
            return ReadOutcome::PermanentMiss;
        }

        let patch_indices: HashSet<u32> = patches
            .keys()
            .filter_map(|&idx| u32::try_from(idx).ok())
            .collect();
        let total_chunks = match self
            .ensure_session_chunks_in_cache_with_patches(
                &ci.decoded.on_chain_path,
                &ci.writer_pubkey,
                Some(expected_total_chunks),
                Some(&patch_indices),
            )
            .await
        {
            ReadOutcome::Found(n) if n == expected_total_chunks => n,
            ReadOutcome::Found(_) | ReadOutcome::PermanentMiss => {
                return ReadOutcome::PermanentMiss;
            }
            ReadOutcome::TransientError(e) => return ReadOutcome::TransientError(e),
        };

        ReadOutcome::Found(VerifiedSessionMedia {
            session_pda: ci.decoded.on_chain_path.clone(),
            writer_pubkey: ci.writer_pubkey.clone(),
            total_chunks,
        })
    }

    async fn fetch_solana_tx_header(&self, sig: &str) -> ReadOutcome<SolanaTxHeader> {
        let tx = match self
            .solana_rpc(
                "getTransaction",
                json!([sig, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 1 }]),
            )
            .await
        {
            Ok(val) => val,
            Err(err) => {
                let _ = self.verified.verify_solana_read_walk(
                    1,
                    false,
                    false,
                    &[VerifiedTxExecOutcome::TxRpcError],
                );
                return ReadOutcome::TransientError(err);
            }
        };

        if tx.is_null() {
            let _ = self.verified.verify_solana_read_walk(
                1,
                false,
                false,
                &[VerifiedTxExecOutcome::TxMissing],
            );
            return ReadOutcome::PermanentMiss;
        }

        let is_v0 = tx.get("version").and_then(Value::as_i64) == Some(0)
            && tx
                .pointer("/transaction/message/addressTableLookups")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
        let has_loaded_alt = tx
            .pointer("/meta/loadedAddresses")
            .is_some_and(|v| !v.is_null());

        if is_v0 && !has_loaded_alt {
            let _ = self.verified.verify_solana_read_walk(1, true, false, &[]);
            return ReadOutcome::TransientError(
                "versioned Solana transaction missing meta.loadedAddresses".to_string(),
            );
        }

        let has_err = tx.pointer("/meta/err").is_some_and(|e| !e.is_null());
        if has_err {
            let _ = self.verified.verify_solana_read_walk(
                1,
                is_v0,
                has_loaded_alt,
                &[VerifiedTxExecOutcome::TxFailedOnChain],
            );
            return ReadOutcome::PermanentMiss;
        }

        let walk = self.verified.verify_solana_read_walk(
            1,
            is_v0,
            has_loaded_alt,
            &[VerifiedTxExecOutcome::TxConfirmedOk],
        );
        match walk {
            Ok(state)
                if state.cache_disposition == VerifiedCacheWriteDisposition::CacheStoreVerified => {
            }
            _ => {
                return ReadOutcome::TransientError(
                    "txv1 verification did not reach reassembled".to_string(),
                );
            }
        }

        let code_in = extract_solana_code_in_tx(&tx);
        let signer = extract_solana_signer(&tx);
        let block_time = tx.get("blockTime").and_then(Value::as_i64);
        let slot = tx.get("slot").and_then(Value::as_u64);

        ReadOutcome::Found(SolanaTxHeader {
            tx,
            code_in,
            signer,
            block_time,
            slot,
        })
    }

    async fn read_solana_asset(
        &self,
        sig: &str,
        slot_hint: Option<u64>,
    ) -> ReadOutcome<ChainAsset> {
        if let (Some(bz), Some(slot)) = (&self.blockzilla, slot_hint)
            && let Some(asset) = bz.fetch_asset_at_slot(slot, sig).await
        {
            return ReadOutcome::Found(asset);
        }

        let header = match self.fetch_solana_tx_header(sig).await {
            ReadOutcome::Found(h) => h,
            ReadOutcome::PermanentMiss => return ReadOutcome::PermanentMiss,
            ReadOutcome::TransientError(e) => return ReadOutcome::TransientError(e),
        };
        self.resolve_solana_header_to_asset(sig, header).await
    }

    async fn resolve_solana_header_to_asset(
        &self,
        sig: &str,
        header: SolanaTxHeader,
    ) -> ReadOutcome<ChainAsset> {
        let max_assembly_bytes = self.config.max_media_bytes().saturating_mul(2);

        if let Some(ci) = header.code_in {
            let (inline_data, cleaned_meta) = ci.decoded.extract_inline_payload();
            if let Some(data) = inline_data {
                return ReadOutcome::Found(ChainAsset {
                    id: sig.to_string(),
                    chain: NetworkMode::Solana.as_str().to_string(),
                    data,
                    metadata: cleaned_meta,
                    signer: header.signer,
                    block_time: header.block_time,
                    slot: header.slot,
                });
            }

            if is_valid_solana_pubkey(&ci.decoded.on_chain_path) {
                if !validate_code_in_session_accounts(&ci) {
                    return ReadOutcome::PermanentMiss;
                }
                let expected_total = ci.decoded.parse_total_chunks();
                if ci.decoded.session_total_chunks.is_some() && expected_total.is_none() {
                    return ReadOutcome::PermanentMiss;
                }
                let total_chunks = match self
                    .ensure_session_chunks_in_cache(
                        &ci.decoded.on_chain_path,
                        &ci.writer_pubkey,
                        expected_total,
                    )
                    .await
                {
                    ReadOutcome::Found(n) => n,
                    ReadOutcome::PermanentMiss => return ReadOutcome::PermanentMiss,
                    ReadOutcome::TransientError(e) => return ReadOutcome::TransientError(e),
                };

                let mut assembled = String::new();
                for idx in 0..total_chunks {
                    let Ok(idx_u32) = u32::try_from(idx) else {
                        return ReadOutcome::PermanentMiss;
                    };
                    let Ok(Some(chunk)) = self.cache.read_session_chunk(
                        &ci.decoded.on_chain_path,
                        &ci.writer_pubkey,
                        idx_u32,
                    ) else {
                        return ReadOutcome::TransientError(format!(
                            "missing cached session chunk {idx} for {}",
                            ci.decoded.on_chain_path
                        ));
                    };
                    if assembled.len().saturating_add(chunk.len()) > max_assembly_bytes {
                        return ReadOutcome::TransientError(
                            "assembled session payload exceeds configured max size".to_string(),
                        );
                    }
                    assembled.push_str(&chunk);
                }

                return ReadOutcome::Found(ChainAsset {
                    id: sig.to_string(),
                    chain: NetworkMode::Solana.as_str().to_string(),
                    data: assembled,
                    metadata: ci.decoded.metadata,
                    signer: header.signer,
                    block_time: header.block_time,
                    slot: header.slot,
                });
            }

            if is_valid_solana_signature(&ci.decoded.on_chain_path) {
                let assembled = match self
                    .read_solana_send_code_chain(
                        &ci.decoded.on_chain_path,
                        &ci.writer_pubkey,
                        max_assembly_bytes,
                    )
                    .await
                {
                    ReadOutcome::Found(s) => s,
                    ReadOutcome::PermanentMiss => return ReadOutcome::PermanentMiss,
                    ReadOutcome::TransientError(e) => return ReadOutcome::TransientError(e),
                };
                return ReadOutcome::Found(ChainAsset {
                    id: sig.to_string(),
                    chain: NetworkMode::Solana.as_str().to_string(),
                    data: assembled,
                    metadata: ci.decoded.metadata,
                    signer: header.signer,
                    block_time: header.block_time,
                    slot: header.slot,
                });
            }

            if !cleaned_meta.is_empty() {
                return ReadOutcome::Found(ChainAsset {
                    id: sig.to_string(),
                    chain: NetworkMode::Solana.as_str().to_string(),
                    data: String::new(),
                    metadata: cleaned_meta,
                    signer: header.signer,
                    block_time: header.block_time,
                    slot: header.slot,
                });
            }
            return ReadOutcome::PermanentMiss;
        }

        let (data, metadata) = extract_legacy_solana_tx_payload(&header.tx);
        let Some(data) = data else {
            return ReadOutcome::PermanentMiss;
        };
        ReadOutcome::Found(ChainAsset {
            id: sig.to_string(),
            chain: NetworkMode::Solana.as_str().to_string(),
            data,
            metadata,
            signer: header.signer,
            block_time: header.block_time,
            slot: header.slot,
        })
    }

    async fn fetch_session_account_total_chunks(
        &self,
        session_pda: &str,
    ) -> Result<Option<usize>, String> {
        let res = self
            .solana_rpc_chunk_retry(
                "getAccountInfo",
                json!([session_pda, { "encoding": "base64" }]),
            )
            .await?;
        let Some(value) = res.get("value").filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        if value.get("owner").and_then(Value::as_str) != Some(IQLABS_PROGRAM_ID_STR) {
            return Ok(None);
        }
        let Some(b64) = value
            .get("data")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
        else {
            return Ok(None);
        };
        let Ok(raw) = BASE64_STD.decode(b64) else {
            return Ok(None);
        };
        Ok(decode_session_account_total_chunks(&raw))
    }

    async fn ensure_session_chunks_in_cache(
        &self,
        session_pda: &str,
        writer_pubkey: &str,
        expected_total: Option<usize>,
    ) -> ReadOutcome<usize> {
        self.ensure_session_chunks_in_cache_with_patches(
            session_pda,
            writer_pubkey,
            expected_total,
            None,
        )
        .await
    }

    async fn ensure_session_chunks_in_cache_with_patches(
        &self,
        session_pda: &str,
        writer_pubkey: &str,
        expected_total: Option<usize>,
        patch_indices: Option<&HashSet<u32>>,
    ) -> ReadOutcome<usize> {
        let resolved_total = match expected_total {
            Some(n) => Some(n),
            None => match self.fetch_session_account_total_chunks(session_pda).await {
                Ok(v) => v,
                Err(e) => return ReadOutcome::TransientError(e),
            },
        };

        let mut present = self
            .cache
            .present_session_chunk_indices(session_pda, writer_pubkey, resolved_total)
            .unwrap_or_default();
        if let Some(pidx) = patch_indices {
            for &idx in pidx {
                if resolved_total.is_none_or(|t| usize::try_from(idx).unwrap_or(usize::MAX) < t) {
                    present.insert(idx);
                }
            }
        }

        if let Some(total) = resolved_total
            && present.len() == total
        {
            return ReadOutcome::Found(total);
        }

        // Helius fast path: bulk `getTransactionsForAddress` fetches up to 1000 full txs per RPC
        // call (10-credit floor, so skip small 1..9 chunk sessions).
        if self.config.helius_enabled && resolved_total.is_none_or(|t| t >= GTFA_MIN_CHUNKS) {
            let gtfa_rate_limited = self
                .try_fetch_session_via_helius_gtfa(
                    session_pda,
                    writer_pubkey,
                    resolved_total,
                    &mut present,
                )
                .await;
            if let Some(total) = resolved_total
                && present.len() == total
            {
                return ReadOutcome::Found(total);
            }
            if gtfa_rate_limited && !self.has_uncooled_solana_endpoint() {
                return ReadOutcome::TransientError(format!(
                    "helius getTransactionsForAddress rate limited (429) for session {session_pda}"
                ));
            }
        }

        // Standard Solana RPC fallback: paginate confirmed signatures for `session_pda`,
        // then fetch missing `post_chunk` txs with bounded concurrency and retry.
        let max_pages = resolved_total.map_or(120, |t| {
            t.div_ceil(SIGS_FOR_ADDRESS_PAGE_SIZE) + SIGS_FOR_ADDRESS_EXTRA_PAGES + 2
        });
        let mut sigs: Vec<String> = Vec::new();
        let mut before: Option<String> = None;
        for _ in 0..max_pages {
            let opts = match &before {
                Some(b) => json!({ "limit": SIGS_FOR_ADDRESS_PAGE_SIZE, "before": b }),
                None => json!({ "limit": SIGS_FOR_ADDRESS_PAGE_SIZE }),
            };
            let res = match self
                .solana_rpc_chunk_retry("getSignaturesForAddress", json!([session_pda, opts]))
                .await
            {
                Ok(v) => v,
                Err(e) => return ReadOutcome::TransientError(e),
            };
            let Some(entries) = res.as_array() else {
                break;
            };
            if entries.is_empty() {
                break;
            }
            for entry in entries {
                if entry.get("err").is_some_and(|e| !e.is_null()) {
                    continue;
                }
                if let Some(sig) = entry.get("signature").and_then(Value::as_str) {
                    sigs.push(sig.to_string());
                }
            }
            if entries.len() < SIGS_FOR_ADDRESS_PAGE_SIZE {
                break;
            }
            let last_sig = entries
                .last()
                .and_then(|e| e.get("signature"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            if last_sig.is_none() || last_sig == before {
                break;
            }
            before = last_sig;
        }

        let cached_sigs = self
            .cache
            .present_session_chunk_sigs(session_pda, writer_pubkey)
            .unwrap_or_default();
        if !cached_sigs.is_empty() {
            sigs.retain(|sig| !cached_sigs.contains(sig));
        }

        let concurrency = if self.config.helius_enabled {
            SESSION_FETCH_CONCURRENCY_HELIUS
        } else {
            SESSION_FETCH_CONCURRENCY_PUBLIC
        };
        let found_indices = Arc::new(std::sync::Mutex::new(present));
        let done_flag = Arc::new(AtomicBool::new(false));
        let had_rpc_error = Arc::new(AtomicBool::new(false));
        let pending_batch = Arc::new(std::sync::Mutex::new(
            Vec::<SessionChunkRecord>::with_capacity(SESSION_RPC_BATCH_FLUSH),
        ));

        stream::iter(sigs)
            .map(|sig| {
                let found_ref = Arc::clone(&found_indices);
                let done_ref = Arc::clone(&done_flag);
                let err_ref = Arc::clone(&had_rpc_error);
                let batch_ref = Arc::clone(&pending_batch);
                let pda = session_pda.to_string();
                let writer = writer_pubkey.to_string();
                async move {
                    if done_ref.load(Ordering::Relaxed) {
                        return;
                    }
                    let tx = match self
                        .solana_rpc_chunk_retry(
                            "getTransaction",
                            json!([sig, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 1 }]),
                        )
                        .await
                    {
                        Ok(v) => v,
                        Err(_) => {
                            err_ref.store(true, Ordering::Relaxed);
                            return;
                        }
                    };
                    if tx.is_null() {
                        return;
                    }
                    let slot = tx.get("slot").and_then(Value::as_u64);
                    let chunks = extract_post_chunks_from_rpc_tx(&tx, &writer, &pda);
                    if chunks.is_empty() {
                        return;
                    }

                    let mut newly_added = Vec::new();
                    {
                        let mut guard = found_ref
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        for chunk in chunks {
                            if let Some(total) = resolved_total
                                && usize::try_from(chunk.index).unwrap_or(usize::MAX) >= total
                            {
                                continue;
                            }
                            if guard.insert(chunk.index) {
                                newly_added.push(SessionChunkRecord {
                                    session_pda: pda.clone(),
                                    writer: writer.clone(),
                                    chunk_index: chunk.index,
                                    chunk_text: chunk.chunk,
                                    tx_sig: sig.clone(),
                                    slot,
                                });
                            }
                        }
                        if let Some(total) = resolved_total
                            && guard.len() >= total
                        {
                            done_ref.store(true, Ordering::Relaxed);
                        }
                    }

                    if !newly_added.is_empty() {
                        let to_flush = {
                            let mut bg = batch_ref
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            bg.extend(newly_added);
                            if bg.len() >= SESSION_RPC_BATCH_FLUSH {
                                Some(std::mem::take(&mut *bg))
                            } else {
                                None
                            }
                        };
                        if let Some(records) = to_flush {
                            let _ = self.cache.record_session_chunks_batch(&records, false);
                        }
                    }
                }
            })
            .buffer_unordered(concurrency)
            .for_each(|()| async {})
            .await;

        let remaining = {
            let mut bg = pending_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *bg)
        };
        if !remaining.is_empty() {
            let _ = self.cache.record_session_chunks_batch(&remaining, false);
        }

        let mut final_present = self
            .cache
            .present_session_chunk_indices(session_pda, writer_pubkey, resolved_total)
            .unwrap_or_default();
        if let Some(pidx) = patch_indices {
            for &idx in pidx {
                if resolved_total.is_none_or(|t| usize::try_from(idx).unwrap_or(usize::MAX) < t) {
                    final_present.insert(idx);
                }
            }
        }

        if let Some(total) = resolved_total {
            if final_present.len() == total {
                return ReadOutcome::Found(total);
            }
            if had_rpc_error.load(Ordering::Relaxed) {
                return ReadOutcome::TransientError(format!(
                    "incomplete session {session_pda}: fetched {}/{total} chunks",
                    final_present.len()
                ));
            }
            return ReadOutcome::PermanentMiss;
        }

        let count = final_present.len();
        if count > 0
            && (0..count).all(|i| u32::try_from(i).is_ok_and(|idx| final_present.contains(&idx)))
        {
            return ReadOutcome::Found(count);
        }
        if had_rpc_error.load(Ordering::Relaxed) {
            return ReadOutcome::TransientError(format!(
                "incomplete unfinalized session {session_pda}: fetched {count} chunks"
            ));
        }
        ReadOutcome::PermanentMiss
    }

    async fn try_fetch_session_via_helius_gtfa(
        &self,
        session_pda: &str,
        writer_pubkey: &str,
        resolved_total: Option<usize>,
        present: &mut HashSet<u32>,
    ) -> bool {
        let helius_urls: Vec<&str> = self
            .config
            .solana_rpc_endpoints
            .iter()
            .map(String::as_str)
            .filter(|u| u.contains("helius-rpc.com") || u.contains("helius.dev"))
            .collect();
        if helius_urls.is_empty() {
            return false;
        }

        const GTFA_PAGE_MAX_ATTEMPTS: usize = 4;
        let mut pagination_token: Option<String> = None;
        let max_pages = resolved_total.map_or(200, |t| {
            t.div_ceil(GTFA_PAGE_LIMIT)
                .saturating_mul(2)
                .saturating_add(20)
        });
        let mut endpoint_cursor = 0usize;
        for _ in 0..max_pages {
            let mut opts = json!({
                "limit": GTFA_PAGE_LIMIT,
                "transactionDetails": "full",
                "maxSupportedTransactionVersion": 1,
                "filters": { "status": "succeeded" },
            });
            if let Some(ref tok) = pagination_token {
                opts["paginationToken"] = Value::String(tok.clone());
            }
            let params = json!([session_pda, opts]);
            let mut page_res: Option<Value> = None;
            let mut saw_rate_limit = false;
            for attempt in 0..GTFA_PAGE_MAX_ATTEMPTS {
                let Some(next_idx) = (0..helius_urls.len())
                    .map(|off| (endpoint_cursor + off) % helius_urls.len())
                    .find(|&i| !self.is_endpoint_rate_limited(helius_urls[i]))
                else {
                    saw_rate_limit = true;
                    break;
                };
                let url = helius_urls[next_idx];
                match self
                    .solana_rpc_single(url, "getTransactionsForAddress", &params)
                    .await
                {
                    Ok(v) => {
                        endpoint_cursor = next_idx;
                        page_res = Some(v);
                        break;
                    }
                    Err(e) => {
                        if e.contains("http 429") {
                            saw_rate_limit = true;
                            endpoint_cursor = (next_idx + 1) % helius_urls.len();
                            continue;
                        }
                        let non_retryable = e.contains("-32601")
                            || e.contains("Method not found")
                            || e.contains("solana rpc http 401")
                            || e.contains("solana rpc http 403");
                        if non_retryable || attempt + 1 >= GTFA_PAGE_MAX_ATTEMPTS {
                            break;
                        }
                        let backoff_ms = 250u64.saturating_mul(1u64 << attempt.min(4));
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                    }
                }
            }
            let Some(res) = page_res else {
                return saw_rate_limit;
            };
            let Some(data) = res.get("data").and_then(Value::as_array) else {
                return false;
            };
            let mut batch = Vec::new();
            for tx in data {
                let slot = tx.get("slot").and_then(Value::as_u64);
                let tx_sig = tx
                    .pointer("/transaction/signatures/0")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                for chunk in extract_post_chunks_from_rpc_tx(tx, writer_pubkey, session_pda) {
                    if let Some(total) = resolved_total
                        && usize::try_from(chunk.index).unwrap_or(usize::MAX) >= total
                    {
                        continue;
                    }
                    if present.insert(chunk.index) {
                        batch.push(SessionChunkRecord {
                            session_pda: session_pda.to_string(),
                            writer: writer_pubkey.to_string(),
                            chunk_index: chunk.index,
                            chunk_text: chunk.chunk,
                            tx_sig: tx_sig.clone(),
                            slot,
                        });
                    }
                }
            }
            if !batch.is_empty() {
                let _ = self.cache.record_session_chunks_batch(&batch, false);
            }
            if let Some(total) = resolved_total
                && present.len() >= total
            {
                break;
            }
            let next_token = res
                .get("paginationToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            if next_token.is_none() || next_token == pagination_token {
                break;
            }
            pagination_token = next_token;
        }
        false
    }

    async fn read_solana_send_code_chain(
        &self,
        tail_tx: &str,
        expected_writer: &str,
        max_bytes: usize,
    ) -> ReadOutcome<String> {
        let mut chunks: Vec<String> = Vec::new();
        let mut visited: HashSet<String> = HashSet::new();
        let mut cursor = tail_tx.to_string();
        let mut total_bytes = 0usize;

        while !cursor.is_empty() && cursor != "Genesis" {
            if chunks.len() >= MAX_SEND_CODE_HOPS
                || !visited.insert(cursor.clone())
                || !is_valid_solana_signature(&cursor)
            {
                return ReadOutcome::PermanentMiss;
            }

            let tx = match self
                .solana_rpc_chunk_retry(
                    "getTransaction",
                    json!([cursor, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 1 }]),
                )
                .await
            {
                Ok(v) => v,
                Err(e) => return ReadOutcome::TransientError(e),
            };
            if tx.is_null() || tx.pointer("/meta/err").is_some_and(|e| !e.is_null()) {
                return ReadOutcome::PermanentMiss;
            }
            let Some(sc) = extract_send_code_from_rpc_tx(&tx, expected_writer) else {
                return ReadOutcome::PermanentMiss;
            };
            total_bytes = total_bytes.saturating_add(sc.code.len());
            if total_bytes > max_bytes {
                return ReadOutcome::TransientError(
                    "send_code linked-list payload exceeds configured max size".to_string(),
                );
            }
            chunks.push(sc.code);
            cursor = sc.before_tx;
        }

        if chunks.is_empty() {
            return ReadOutcome::PermanentMiss;
        }
        chunks.reverse();
        let mut assembled = String::with_capacity(total_bytes);
        for chunk in chunks {
            assembled.push_str(&chunk);
        }
        ReadOutcome::Found(assembled)
    }

    async fn fetch_evm_block_timestamp(&self, net: NetworkMode, block_num: u64) -> Option<i64> {
        let block = self
            .evm_rpc(
                net,
                "eth_getBlockByNumber",
                json!([format!("0x{block_num:x}"), false]),
            )
            .await
            .ok()?;
        block
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_u128_decimal_or_hex)
            .and_then(|v| i64::try_from(v).ok())
    }

    /// Walks an EVM `sendCode(string[],string,uint8,uint8)` linked list backwards via
    /// `beforeTx` until `""` / `"Genesis"`, verifying `receipt.status == 1` at every hop.
    async fn read_evm_send_code_chain(
        &self,
        net: NetworkMode,
        tail_tx_hash: &str,
    ) -> ReadOutcome<(String, usize)> {
        self.read_evm_send_code_chain_inner(net, tail_tx_hash, Vec::new(), HashSet::new())
            .await
    }

    async fn read_evm_send_code_chain_inner(
        &self,
        net: NetworkMode,
        start_cursor: &str,
        mut batches: Vec<Vec<String>>,
        mut visited: HashSet<String>,
    ) -> ReadOutcome<(String, usize)> {
        let mut cursor = start_cursor.trim().to_string();
        let mut hops = 0usize;
        let mut total_bytes: usize = batches.iter().flat_map(|b| b.iter()).map(String::len).sum();

        while !is_evm_chain_end(&cursor) {
            if hops >= MAX_SEND_CODE_HOPS || !is_valid_evm_tx_hash(&cursor) {
                return ReadOutcome::PermanentMiss;
            }
            let lower = cursor.to_ascii_lowercase();
            if !visited.insert(lower) {
                return ReadOutcome::PermanentMiss;
            }

            let chunk_tx = match self
                .evm_rpc(net, "eth_getTransactionByHash", json!([cursor]))
                .await
            {
                Ok(v) => v,
                Err(err) => return ReadOutcome::TransientError(err),
            };
            if chunk_tx.is_null() {
                return ReadOutcome::PermanentMiss;
            }
            let chunk_receipt = match self
                .evm_rpc(net, "eth_getTransactionReceipt", json!([cursor]))
                .await
            {
                Ok(v) => v,
                Err(err) => return ReadOutcome::TransientError(err),
            };
            if chunk_receipt.is_null() {
                return ReadOutcome::PermanentMiss;
            }
            let status_ok = chunk_receipt
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| parse_u128_decimal_or_hex(s) == Some(1));
            if !status_ok {
                return ReadOutcome::PermanentMiss;
            }

            let Some(input_hex) = evm_tx_input_hex(&chunk_tx) else {
                return ReadOutcome::PermanentMiss;
            };
            let Some(DecodedEvmCall::SendCode {
                codes, before_tx, ..
            }) = decode_evm_calldata_hex(input_hex)
            else {
                return ReadOutcome::PermanentMiss;
            };

            for piece in &codes {
                total_bytes = total_bytes.saturating_add(piece.len());
                if total_bytes > MAX_EVM_ASSEMBLED_BYTES {
                    return ReadOutcome::PermanentMiss;
                }
            }
            batches.push(codes);
            cursor = before_tx;
            hops += 1;
        }

        batches.reverse();
        let mut assembled = String::with_capacity(total_bytes);
        for batch in batches {
            for piece in batch {
                assembled.push_str(&piece);
            }
        }
        ReadOutcome::Found((assembled, hops))
    }

    async fn read_evm_asset(&self, net: NetworkMode, tx_hash: &str) -> ReadOutcome<ChainAsset> {
        let tx = match self
            .evm_rpc(net, "eth_getTransactionByHash", json!([tx_hash]))
            .await
        {
            Ok(v) => v,
            Err(err) => {
                let _ = self.verified.verify_evm_read_walk(
                    1,
                    VerifiedEvmCallKind::EvmDbCodeIn,
                    &[VerifiedTxExecOutcome::TxRpcError],
                );
                return ReadOutcome::TransientError(err);
            }
        };
        if tx.is_null() {
            let _ = self.verified.verify_evm_read_walk(
                1,
                VerifiedEvmCallKind::EvmDbCodeIn,
                &[VerifiedTxExecOutcome::TxMissing],
            );
            return ReadOutcome::PermanentMiss;
        }

        let receipt = match self
            .evm_rpc(net, "eth_getTransactionReceipt", json!([tx_hash]))
            .await
        {
            Ok(v) => v,
            Err(err) => {
                let _ = self.verified.verify_evm_read_walk(
                    1,
                    VerifiedEvmCallKind::EvmDbCodeIn,
                    &[VerifiedTxExecOutcome::TxRpcError],
                );
                return ReadOutcome::TransientError(err);
            }
        };
        if receipt.is_null() {
            return ReadOutcome::PermanentMiss;
        }
        let status_ok = receipt
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| parse_u128_decimal_or_hex(s) == Some(1));
        if !status_ok {
            let _ = self.verified.verify_evm_read_walk(
                1,
                VerifiedEvmCallKind::EvmDbCodeIn,
                &[VerifiedTxExecOutcome::TxFailedOnChain],
            );
            return ReadOutcome::PermanentMiss;
        }

        let signer = tx
            .get("from")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let slot = receipt
            .get("blockNumber")
            .or_else(|| tx.get("blockNumber"))
            .and_then(Value::as_str)
            .and_then(parse_u128_decimal_or_hex)
            .and_then(|v| u64::try_from(v).ok());
        let block_time = match slot {
            Some(bn) => self.fetch_evm_block_timestamp(net, bn).await,
            None => None,
        };

        let decoded_abi = evm_tx_input_hex(&tx).and_then(decode_evm_calldata_hex);
        let (data, metadata, fn_kind, total_chunks) = if let Some(call) = decoded_abi {
            match call {
                DecodedEvmCall::UserInventoryCodeIn {
                    handle,
                    tail_tx,
                    type_field,
                    offset,
                    before_user_tx,
                } => {
                    let meta_json = json!({
                        "handle": handle,
                        "typeField": type_field,
                        "offset": offset,
                        "beforeUserTx": before_user_tx,
                    })
                    .to_string();
                    if is_evm_chain_end(&tail_tx) {
                        (handle, meta_json, VerifiedEvmCallKind::EvmDbCodeIn, 1usize)
                    } else {
                        match self.read_evm_send_code_chain(net, &tail_tx).await {
                            ReadOutcome::Found((full, hops)) => (
                                full,
                                meta_json,
                                VerifiedEvmCallKind::EvmDbCodeIn,
                                hops.saturating_add(1),
                            ),
                            ReadOutcome::PermanentMiss => {
                                let _ = self.verified.verify_evm_read_walk(
                                    2,
                                    VerifiedEvmCallKind::EvmDbCodeIn,
                                    &[
                                        VerifiedTxExecOutcome::TxConfirmedOk,
                                        VerifiedTxExecOutcome::TxMissing,
                                    ],
                                );
                                return ReadOutcome::PermanentMiss;
                            }
                            ReadOutcome::TransientError(err) => {
                                let _ = self.verified.verify_evm_read_walk(
                                    2,
                                    VerifiedEvmCallKind::EvmDbCodeIn,
                                    &[
                                        VerifiedTxExecOutcome::TxConfirmedOk,
                                        VerifiedTxExecOutcome::TxRpcError,
                                    ],
                                );
                                return ReadOutcome::TransientError(err);
                            }
                        }
                    }
                }
                DecodedEvmCall::SendCode {
                    codes, before_tx, ..
                } => {
                    let mut initial_visited = HashSet::new();
                    initial_visited.insert(tx_hash.to_ascii_lowercase());
                    match self
                        .read_evm_send_code_chain_inner(
                            net,
                            &before_tx,
                            vec![codes],
                            initial_visited,
                        )
                        .await
                    {
                        ReadOutcome::Found((full, extra_hops)) => (
                            full,
                            String::new(),
                            VerifiedEvmCallKind::EvmDbCodeIn,
                            extra_hops.saturating_add(1),
                        ),
                        ReadOutcome::PermanentMiss => {
                            let _ = self.verified.verify_evm_read_walk(
                                2,
                                VerifiedEvmCallKind::EvmDbCodeIn,
                                &[
                                    VerifiedTxExecOutcome::TxConfirmedOk,
                                    VerifiedTxExecOutcome::TxMissing,
                                ],
                            );
                            return ReadOutcome::PermanentMiss;
                        }
                        ReadOutcome::TransientError(err) => {
                            let _ = self.verified.verify_evm_read_walk(
                                2,
                                VerifiedEvmCallKind::EvmDbCodeIn,
                                &[
                                    VerifiedTxExecOutcome::TxConfirmedOk,
                                    VerifiedTxExecOutcome::TxRpcError,
                                ],
                            );
                            return ReadOutcome::TransientError(err);
                        }
                    }
                }
                DecodedEvmCall::DbCodeIn {
                    on_chain_path,
                    metadata,
                    ..
                } => {
                    if is_evm_chain_end(&on_chain_path) {
                        (
                            metadata,
                            String::new(),
                            VerifiedEvmCallKind::EvmDbCodeIn,
                            1usize,
                        )
                    } else {
                        match self.read_evm_send_code_chain(net, &on_chain_path).await {
                            ReadOutcome::Found((full, hops)) => (
                                full,
                                metadata,
                                VerifiedEvmCallKind::EvmDbCodeIn,
                                hops.saturating_add(1),
                            ),
                            ReadOutcome::PermanentMiss => {
                                let _ = self.verified.verify_evm_read_walk(
                                    2,
                                    VerifiedEvmCallKind::EvmDbCodeIn,
                                    &[
                                        VerifiedTxExecOutcome::TxConfirmedOk,
                                        VerifiedTxExecOutcome::TxMissing,
                                    ],
                                );
                                return ReadOutcome::PermanentMiss;
                            }
                            ReadOutcome::TransientError(err) => {
                                let _ = self.verified.verify_evm_read_walk(
                                    2,
                                    VerifiedEvmCallKind::EvmDbCodeIn,
                                    &[
                                        VerifiedTxExecOutcome::TxConfirmedOk,
                                        VerifiedTxExecOutcome::TxRpcError,
                                    ],
                                );
                                return ReadOutcome::TransientError(err);
                            }
                        }
                    }
                }
                DecodedEvmCall::DbInstructionCodeIn {
                    on_chain_path,
                    metadata,
                    ..
                } => {
                    if is_evm_chain_end(&on_chain_path) {
                        (
                            metadata,
                            String::new(),
                            VerifiedEvmCallKind::EvmDbInstructionCodeIn,
                            1usize,
                        )
                    } else {
                        match self.read_evm_send_code_chain(net, &on_chain_path).await {
                            ReadOutcome::Found((full, hops)) => (
                                full,
                                metadata,
                                VerifiedEvmCallKind::EvmDbInstructionCodeIn,
                                hops.saturating_add(1),
                            ),
                            ReadOutcome::PermanentMiss => {
                                let _ = self.verified.verify_evm_read_walk(
                                    2,
                                    VerifiedEvmCallKind::EvmDbInstructionCodeIn,
                                    &[
                                        VerifiedTxExecOutcome::TxConfirmedOk,
                                        VerifiedTxExecOutcome::TxMissing,
                                    ],
                                );
                                return ReadOutcome::PermanentMiss;
                            }
                            ReadOutcome::TransientError(err) => {
                                let _ = self.verified.verify_evm_read_walk(
                                    2,
                                    VerifiedEvmCallKind::EvmDbInstructionCodeIn,
                                    &[
                                        VerifiedTxExecOutcome::TxConfirmedOk,
                                        VerifiedTxExecOutcome::TxRpcError,
                                    ],
                                );
                                return ReadOutcome::TransientError(err);
                            }
                        }
                    }
                }
                DecodedEvmCall::WalletConnectionCodeIn {
                    on_chain_path,
                    metadata,
                    ..
                } => {
                    if is_evm_chain_end(&on_chain_path) {
                        (
                            metadata,
                            String::new(),
                            VerifiedEvmCallKind::EvmWalletConnectionCodeIn,
                            1usize,
                        )
                    } else {
                        match self.read_evm_send_code_chain(net, &on_chain_path).await {
                            ReadOutcome::Found((full, hops)) => (
                                full,
                                metadata,
                                VerifiedEvmCallKind::EvmWalletConnectionCodeIn,
                                hops.saturating_add(1),
                            ),
                            ReadOutcome::PermanentMiss => {
                                let _ = self.verified.verify_evm_read_walk(
                                    2,
                                    VerifiedEvmCallKind::EvmWalletConnectionCodeIn,
                                    &[
                                        VerifiedTxExecOutcome::TxConfirmedOk,
                                        VerifiedTxExecOutcome::TxMissing,
                                    ],
                                );
                                return ReadOutcome::PermanentMiss;
                            }
                            ReadOutcome::TransientError(err) => {
                                let _ = self.verified.verify_evm_read_walk(
                                    2,
                                    VerifiedEvmCallKind::EvmWalletConnectionCodeIn,
                                    &[
                                        VerifiedTxExecOutcome::TxConfirmedOk,
                                        VerifiedTxExecOutcome::TxRpcError,
                                    ],
                                );
                                return ReadOutcome::TransientError(err);
                            }
                        }
                    }
                }
            }
        } else {
            let fn_kind = classify_evm_call(&tx);
            let data_idx =
                usize::try_from(iq_gateway_rust_gen::txv1_read::evm_data_arg_index(fn_kind).max(3))
                    .unwrap_or(3);
            let Some(data) = extract_evm_tx_payload(&tx, data_idx) else {
                return ReadOutcome::PermanentMiss;
            };
            let mock_meta = tx
                .pointer("/iq/metadata")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (data, mock_meta, fn_kind, 1usize)
        };

        let verified_hops = total_chunks.clamp(1, 64);
        let outcomes = vec![VerifiedTxExecOutcome::TxConfirmedOk; verified_hops];
        let walk = self.verified.verify_evm_read_walk(
            i64::try_from(verified_hops).unwrap_or(1),
            fn_kind,
            &outcomes,
        );
        let Ok((state, _path_idx, _data_idx)) = walk else {
            return ReadOutcome::PermanentMiss;
        };
        if state.cache_disposition != VerifiedCacheWriteDisposition::CacheStoreVerified {
            return ReadOutcome::TransientError("evm txv1 read did not verify".to_string());
        }

        if let Some(ref s) = signer {
            let _ = self
                .cache
                .record_evm_signer_tx(net.as_str(), s, tx_hash, slot, block_time);
        }

        ReadOutcome::Found(ChainAsset {
            id: tx_hash.to_string(),
            chain: net.as_str().to_string(),
            data,
            metadata,
            signer,
            block_time,
            slot,
        })
    }

    /// Fail-closed Solana `/table/:pda/notify` chain verification:
    /// - Rejects `meta.err != null` (`FailedOnChain` -> HTTP 400).
    /// - Rejects transactions that do not reference `table_pda` (`ForeignTable` -> HTTP 403).
    /// - Decodes the row strictly from chain data (never trusting any HTTP body row).
    pub async fn verify_solana_notify_tx(
        &self,
        table_pda: &str,
        tx_sig: &str,
    ) -> NotifyVerification {
        let tx = match self
            .solana_rpc(
                "getTransaction",
                json!([tx_sig, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 1 }]),
            )
            .await
        {
            Ok(v) => v,
            Err(err) => return NotifyVerification::TransientRpcError(err),
        };
        if tx.is_null() {
            return NotifyVerification::Unindexed;
        }
        if tx.pointer("/meta/err").is_some_and(|e| !e.is_null()) {
            return NotifyVerification::FailedOnChain(
                "solana transaction failed (meta.err != null)".to_string(),
            );
        }

        let keys = collect_solana_account_keys(&tx);
        if !keys.iter().any(|k| k == table_pda) {
            return NotifyVerification::ForeignTable(format!(
                "transaction does not reference table PDA {table_pda}"
            ));
        }

        let header = SolanaTxHeader {
            code_in: extract_solana_code_in_tx(&tx),
            signer: extract_solana_signer(&tx),
            block_time: tx.get("blockTime").and_then(Value::as_i64),
            slot: tx.get("slot").and_then(Value::as_u64),
            tx,
        };
        let (payload_str, signer, block_time) = match self
            .resolve_solana_header_to_asset(tx_sig, header)
            .await
        {
            ReadOutcome::Found(asset) if !asset.data.is_empty() => {
                (asset.data, asset.signer, asset.block_time)
            }
            ReadOutcome::TransientError(err) => return NotifyVerification::TransientRpcError(err),
            _ => {
                return NotifyVerification::FailedOnChain(
                    "transaction contains no decodable IQ row".to_string(),
                );
            }
        };

        let mut row = match serde_json::from_str::<Value>(&payload_str) {
            Ok(Value::Object(map)) => Value::Object(map),
            _ => json!({ "body": payload_str }),
        };
        if let Value::Object(ref mut map) = row {
            map.insert(
                "__txSignature".to_string(),
                Value::String(tx_sig.to_string()),
            );
            if let Some(ref s) = signer {
                map.insert("__signer".to_string(), Value::String(s.clone()));
            }
            if let Some(bt) = block_time {
                map.insert("__blockTime".to_string(), Value::Number(bt.into()));
            }
        }

        NotifyVerification::Verified {
            row,
            signer,
            block_time,
        }
    }

    /// Fail-closed EVM `/table/:root/:name/notify` chain verification:
    /// - Confirms `tx.to` matches the network's canonical IQ contract address (else `ForeignTable` -> 403).
    /// - Confirms `receipt.status == 1` (else `FailedOnChain` -> 400).
    /// - Confirms decoded `(dbRootId, tableName)` match the route (else `ForeignTable` -> 403).
    /// - Decodes real Solidity ABI calldata (including multi-chunk `sendCode` chains) strictly from chain data.
    pub async fn verify_evm_notify_tx(
        &self,
        net: NetworkMode,
        db_root: &str,
        table_name: &str,
        tx_hash: &str,
    ) -> NotifyVerification {
        let mut block_ts_cache = HashMap::new();
        self.verify_evm_table_tx_inner(
            net,
            db_root,
            table_name,
            tx_hash,
            None,
            None,
            &mut block_ts_cache,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn verify_evm_table_tx_inner(
        &self,
        net: NetworkMode,
        db_root: &str,
        table_name: &str,
        tx_hash: &str,
        fallback_signer: Option<&str>,
        hint_block_number: Option<u64>,
        block_ts_cache: &mut HashMap<u64, Option<i64>>,
    ) -> NotifyVerification {
        let tx = match self
            .evm_rpc(net, "eth_getTransactionByHash", json!([tx_hash]))
            .await
        {
            Ok(v) => v,
            Err(err) => return NotifyVerification::TransientRpcError(err),
        };
        if tx.is_null() {
            return NotifyVerification::Unindexed;
        }
        let receipt = match self
            .evm_rpc(net, "eth_getTransactionReceipt", json!([tx_hash]))
            .await
        {
            Ok(v) => v,
            Err(err) => return NotifyVerification::TransientRpcError(err),
        };
        if receipt.is_null() {
            return NotifyVerification::Unindexed;
        }

        let status_ok = receipt
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| parse_u128_decimal_or_hex(s) == Some(1));
        if !status_ok {
            return NotifyVerification::FailedOnChain(
                "evm transaction reverted (receipt.status != 1)".to_string(),
            );
        }

        if let Some(expected_contract) = self.config.evm_contract_address(net) {
            let actual_to = tx.get("to").and_then(Value::as_str).unwrap_or("");
            if !actual_to.eq_ignore_ascii_case(expected_contract) {
                return NotifyVerification::ForeignTable(format!(
                    "transaction target {actual_to} does not match contract {expected_contract}"
                ));
            }
        }

        let payload_str = if let Some(decoded) =
            evm_tx_input_hex(&tx).and_then(decode_evm_calldata_hex)
        {
            let expected_root = evm_seed_bytes(db_root);
            let expected_table = evm_seed_bytes(table_name);
            let (on_chain_path, metadata) = match decoded {
                DecodedEvmCall::DbCodeIn {
                    db_root_id,
                    table_seed,
                    on_chain_path,
                    metadata,
                    ..
                }
                | DecodedEvmCall::DbInstructionCodeIn {
                    db_root_id,
                    table_seed,
                    on_chain_path,
                    metadata,
                    ..
                } => {
                    if db_root_id != expected_root || table_seed != expected_table {
                        return NotifyVerification::ForeignTable(format!(
                            "ABI transaction seeds do not match ({db_root}/{table_name})"
                        ));
                    }
                    (on_chain_path, metadata)
                }
                DecodedEvmCall::WalletConnectionCodeIn {
                    db_root_id,
                    connection_seed,
                    on_chain_path,
                    metadata,
                    ..
                } => {
                    if db_root_id != expected_root || connection_seed != expected_table {
                        return NotifyVerification::ForeignTable(format!(
                            "connection transaction does not match ({db_root}/{table_name})"
                        ));
                    }
                    (on_chain_path, metadata)
                }
                DecodedEvmCall::UserInventoryCodeIn { .. } | DecodedEvmCall::SendCode { .. } => {
                    return NotifyVerification::ForeignTable(
                        "transaction is not a table DbCodeIn write".to_string(),
                    );
                }
            };

            if is_evm_chain_end(&on_chain_path) {
                metadata
            } else {
                match self.read_evm_send_code_chain(net, &on_chain_path).await {
                    ReadOutcome::Found((full, _hops)) => full,
                    ReadOutcome::PermanentMiss => {
                        return NotifyVerification::FailedOnChain(
                            "evm linked-list chunk chain incomplete or reverted".to_string(),
                        );
                    }
                    ReadOutcome::TransientError(err) => {
                        return NotifyVerification::TransientRpcError(err);
                    }
                }
            }
        } else {
            if let Some(iq_obj) = tx.get("iq") {
                let tx_root = iq_obj.get("dbRootId").and_then(Value::as_str).unwrap_or("");
                let tx_table = iq_obj
                    .get("tableName")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if tx_root != db_root || tx_table != table_name {
                    return NotifyVerification::ForeignTable(format!(
                        "transaction belongs to ({tx_root}/{tx_table}), not ({db_root}/{table_name})"
                    ));
                }
            } else if let Some(args) = tx.get("decodedArgs").and_then(Value::as_array) {
                let tx_root = args.first().and_then(Value::as_str).unwrap_or("");
                let tx_table = args.get(1).and_then(Value::as_str).unwrap_or("");
                if tx_root != db_root || tx_table != table_name {
                    return NotifyVerification::ForeignTable(format!(
                        "decoded transaction belongs to ({tx_root}/{tx_table}), not ({db_root}/{table_name})"
                    ));
                }
            }

            let fn_kind = classify_evm_call(&tx);
            let data_idx =
                usize::try_from(iq_gateway_rust_gen::txv1_read::evm_data_arg_index(fn_kind).max(3))
                    .unwrap_or(3);
            let Some(data) = extract_evm_tx_payload(&tx, data_idx) else {
                return NotifyVerification::FailedOnChain(
                    "evm transaction contains no decodable IQ row".to_string(),
                );
            };
            data
        };

        let signer = tx
            .get("from")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| fallback_signer.map(ToOwned::to_owned));
        let block_number = receipt
            .get("blockNumber")
            .or_else(|| tx.get("blockNumber"))
            .and_then(Value::as_str)
            .and_then(parse_u128_decimal_or_hex)
            .and_then(|v| u64::try_from(v).ok())
            .or(hint_block_number);
        let block_time = match block_number {
            Some(bn) => {
                if let Some(&cached) = block_ts_cache.get(&bn) {
                    cached
                } else {
                    let ts = self.fetch_evm_block_timestamp(net, bn).await;
                    block_ts_cache.insert(bn, ts);
                    ts
                }
            }
            None => None,
        };

        let mut row = match serde_json::from_str::<Value>(&payload_str) {
            Ok(Value::Object(map)) => Value::Object(map),
            _ => json!({ "body": payload_str }),
        };
        if let Value::Object(ref mut map) = row {
            map.insert("__txHash".to_string(), Value::String(tx_hash.to_string()));
            if let Some(ref s) = signer {
                map.insert("__signer".to_string(), Value::String(s.clone()));
            }
            if let Some(bt) = block_time {
                map.insert("__blockTime".to_string(), Value::Number(bt.into()));
            }
            if let Some(bn) = block_number {
                map.insert("__blockNumber".to_string(), Value::Number(bn.into()));
            }
        }

        if let Some(ref s) = signer {
            let _ =
                self.cache
                    .record_evm_signer_tx(net.as_str(), s, tx_hash, block_number, block_time);
        }

        NotifyVerification::Verified {
            row,
            signer,
            block_time,
        }
    }

    /// Scans `DbCodeInEvent(dbRootId indexed, tableSeed indexed, user indexed, ...)` logs
    /// in adaptive block-range chunks starting from `evm_deploy_blocks[net]` (resuming from
    /// SQLite `evm_table_sync_state`), hydrating verified rows into `durable_row_index` and
    /// `evm_signer_index`. Immediately bails out on non-range RPC errors (`-32005` bare limit
    /// exceeded, `4444` pruned history, `-32601`, rate/auth errors) so public BSC RPCs are
    /// never thrashed by span halving.
    pub async fn backfill_evm_table_logs(
        &self,
        net: NetworkMode,
        db_root: &str,
        table_name: &str,
    ) -> Result<EvmBackfillResult, EvmBackfillError> {
        let Some(contract_address) = self.config.evm_contract_address(net) else {
            return Err(EvmBackfillError::Config(format!(
                "no EVM contract configured for {}",
                net.as_str()
            )));
        };

        let latest_val = self
            .evm_rpc_raw(net, "eth_blockNumber", json!([]))
            .await
            .map_err(|e| EvmBackfillError::Rpc {
                message: e.to_string(),
                rpc_log_calls: 0,
            })?;
        let Some(latest_block) = latest_val
            .as_str()
            .and_then(parse_u128_decimal_or_hex)
            .and_then(|v| u64::try_from(v).ok())
        else {
            return Err(EvmBackfillError::Rpc {
                message: "eth_blockNumber returned non-numeric value".to_string(),
                rpc_log_calls: 0,
            });
        };

        let prev_state = self
            .cache
            .get_evm_table_sync_state(net.as_str(), db_root, table_name)
            .map_err(|e| EvmBackfillError::Cache(e.to_string()))?;
        let floor = self.config.evm_deploy_block(net).unwrap_or(0);
        let from = match prev_state {
            Some(ref st) => st.synced_to_block.saturating_add(1).max(floor),
            None => floor,
        };
        if from > latest_block {
            return Ok(EvmBackfillResult {
                recorded: 0,
                scanned_from: from,
                scanned_to: latest_block,
                complete: prev_state.is_some_and(|s| s.complete),
                rpc_log_calls: 0,
            });
        }

        let topic1 = evm_seed_hex(db_root);
        let topic2 = evm_seed_hex(table_name);
        let mut span = self.config.evm_logs_span.max(1);
        let floor_span = self.config.evm_logs_min_span.max(1).min(span);
        let mut cursor = from;
        let mut chunks = 0usize;
        let mut recorded = 0usize;
        let mut rpc_log_calls = 0usize;
        let synced_from_block = prev_state.as_ref().map_or(floor, |s| s.synced_from_block);
        let mut block_ts_cache: HashMap<u64, Option<i64>> = HashMap::new();

        while cursor <= latest_block && chunks < DEFAULT_EVM_LOGS_MAX_CHUNKS {
            let to = cursor
                .saturating_add(span.saturating_sub(1))
                .min(latest_block);
            let filter = json!([{
                "address": contract_address,
                "fromBlock": format!("0x{cursor:x}"),
                "toBlock": format!("0x{to:x}"),
                "topics": [TOPIC0_DB_CODE_IN_EVENT, topic1, topic2],
            }]);

            rpc_log_calls += 1;
            let logs_val = match self.evm_rpc_raw(net, "eth_getLogs", filter).await {
                Ok(v) => v,
                Err(rpc_err) => {
                    if let Some(reason) = classify_evm_get_logs_non_range_error(&rpc_err) {
                        return Err(EvmBackfillError::NonRangeAbort {
                            reason,
                            rpc_message: rpc_err.message,
                            from_block: cursor,
                            to_block: to,
                            rpc_log_calls,
                        });
                    }
                    let requested_span = to.saturating_sub(cursor).saturating_add(1);
                    if requested_span > floor_span {
                        span = (requested_span / 2).max(floor_span);
                        continue;
                    }
                    return Err(EvmBackfillError::Rpc {
                        message: rpc_err.to_string(),
                        rpc_log_calls,
                    });
                }
            };

            chunks += 1;
            let mut seen_in_chunk = HashSet::new();
            if let Some(logs) = logs_val.as_array() {
                for log in logs {
                    if log.get("removed").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    let Some(tx_hash) = log
                        .get("transactionHash")
                        .and_then(Value::as_str)
                        .filter(|s| is_valid_evm_tx_hash(s))
                    else {
                        continue;
                    };
                    if !seen_in_chunk.insert(tx_hash.to_ascii_lowercase()) {
                        continue;
                    }

                    let topic_signer = log
                        .pointer("/topics/3")
                        .and_then(Value::as_str)
                        .and_then(parse_address_from_topic);
                    let log_block_num = log
                        .get("blockNumber")
                        .and_then(Value::as_str)
                        .and_then(parse_u128_decimal_or_hex)
                        .and_then(|v| u64::try_from(v).ok());

                    if self
                        .cache
                        .has_durable_row(net.as_str(), db_root, table_name, tx_hash)
                        .unwrap_or(false)
                    {
                        if let Some(ref s) = topic_signer {
                            let _ = self.cache.record_evm_signer_tx(
                                net.as_str(),
                                s,
                                tx_hash,
                                log_block_num,
                                None,
                            );
                        }
                        continue;
                    }

                    match self
                        .verify_evm_table_tx_inner(
                            net,
                            db_root,
                            table_name,
                            tx_hash,
                            topic_signer.as_deref(),
                            log_block_num,
                            &mut block_ts_cache,
                        )
                        .await
                    {
                        NotifyVerification::Verified {
                            row,
                            signer,
                            block_time,
                        } => {
                            let row_json =
                                serde_json::to_string(&row).unwrap_or_else(|_| "{}".to_string());
                            let record = DurableRowRecord {
                                network: net.as_str().to_string(),
                                dbroot: db_root.to_string(),
                                table_name: table_name.to_string(),
                                tx_id: tx_hash.to_string(),
                                signer,
                                block_time,
                                row_json: row_json.clone(),
                            };
                            match self.cache.record_durable_row(
                                &record,
                                &format!("{db_root}/{table_name}"),
                                &row_json,
                            ) {
                                Ok(()) => {
                                    recorded += 1;
                                }
                                Err(CacheError::Blocked451(_)) => {}
                                Err(err) => {
                                    return Err(EvmBackfillError::Cache(err.to_string()));
                                }
                            }
                        }
                        NotifyVerification::TransientRpcError(err) => {
                            return Err(EvmBackfillError::Rpc {
                                message: err,
                                rpc_log_calls,
                            });
                        }
                        NotifyVerification::Unindexed
                        | NotifyVerification::FailedOnChain(_)
                        | NotifyVerification::ForeignTable(_) => {}
                    }
                }
            }

            cursor = to.saturating_add(1);
            let next_state = EvmTableSyncState {
                network: net.as_str().to_string(),
                dbroot: db_root.to_string(),
                table_name: table_name.to_string(),
                synced_from_block,
                synced_to_block: to,
                complete: to >= latest_block,
            };
            self.cache
                .set_evm_table_sync_state(&next_state)
                .map_err(|e| EvmBackfillError::Cache(e.to_string()))?;
        }

        let complete = cursor > latest_block;
        Ok(EvmBackfillResult {
            recorded,
            scanned_from: from,
            scanned_to: cursor.saturating_sub(1),
            complete,
            rpc_log_calls,
        })
    }

    /// Reads an EVM user's on-chain `userMetadata(address)` and `userTxChainTail(address)`
    /// directly via `eth_call` against the network's CodeIn contract.
    pub async fn read_evm_user_state(
        &self,
        net: NetworkMode,
        address: &str,
    ) -> Result<EvmUserState, String> {
        let contract = self
            .config
            .evm_contract_address(net)
            .ok_or_else(|| format!("no EVM contract configured for {}", net.as_str()))?;
        let meta_call = encode_address_call(SEL_USER_METADATA, address)
            .ok_or_else(|| "invalid EVM address".to_string())?;
        let tail_call = encode_address_call(SEL_USER_TX_CHAIN_TAIL, address)
            .ok_or_else(|| "invalid EVM address".to_string())?;

        let raw_meta_hex = self
            .evm_rpc(
                net,
                "eth_call",
                json!([{ "to": contract, "data": meta_call }, "latest"]),
            )
            .await?;
        let raw_tail_hex = self
            .evm_rpc(
                net,
                "eth_call",
                json!([{ "to": contract, "data": tail_call }, "latest"]),
            )
            .await?;

        let metadata = raw_meta_hex
            .as_str()
            .and_then(decode_abi_bytes_return)
            .filter(|b| !b.is_empty())
            .and_then(|b| String::from_utf8(b).ok());
        let tx_chain_tail = raw_tail_hex
            .as_str()
            .and_then(decode_abi_string_return)
            .unwrap_or_default();

        Ok(EvmUserState {
            metadata,
            tx_chain_tail,
        })
    }

    /// EVM gate check: properly reads `gate.tokenAddress` (and `gate.mint` fallback)
    /// and compares ERC-20/721 `balanceOf(wallet)` against `u128` threshold via the
    /// verified BigInt-safe gate machine.
    pub async fn check_evm_gate(
        &self,
        net: NetworkMode,
        db_root: &str,
        table_name: &str,
        wallet: &str,
    ) -> Result<Option<GateCheckOutput>, String> {
        let meta_res = self
            .evm_rpc(net, "iq_getTableMeta", json!([db_root, table_name]))
            .await?;
        if meta_res.is_null() {
            return Ok(None);
        }
        let gate_meta: Option<EvmTableGateMeta> = meta_res
            .get("gate")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value(v.clone()).ok());

        let balance_hex = self
            .evm_rpc(net, "eth_getBalance", json!([wallet, "latest"]))
            .await?;
        let native_wei = balance_hex
            .as_str()
            .and_then(parse_u128_decimal_or_hex)
            .unwrap_or(0);

        let Some(gate) = gate_meta else {
            return Ok(Some(GateCheckOutput {
                meets_gate: true,
                native_balance: native_wei.to_string(),
                token_address: None,
                token_balance: "0".to_string(),
                required_amount: "0".to_string(),
                gate_result: "GateAllowed".to_string(),
            }));
        };

        let Some(token_addr) = gate.resolved_token_address() else {
            return Ok(Some(GateCheckOutput {
                meets_gate: true,
                native_balance: native_wei.to_string(),
                token_address: None,
                token_balance: "0".to_string(),
                required_amount: "0".to_string(),
                gate_result: "GateAllowed".to_string(),
            }));
        };

        let required = gate.resolved_amount_u128();
        let padded_wallet = wallet
            .strip_prefix("0x")
            .or_else(|| wallet.strip_prefix("0X"))
            .unwrap_or(wallet)
            .to_ascii_lowercase();
        let calldata = format!("0x70a08231{:0>64}", padded_wallet);
        let token_bal_hex = self
            .evm_rpc(
                net,
                "eth_call",
                json!([{ "to": token_addr, "data": calldata }, "latest"]),
            )
            .await?;
        let token_balance = token_bal_hex
            .as_str()
            .and_then(parse_u128_decimal_or_hex)
            .unwrap_or(0);

        let verified_gate = self
            .verified
            .verify_bigint_token_gate(required, token_balance)
            .map_err(ToOwned::to_owned)?;
        let meets_token = matches!(
            verified_gate,
            VerifiedGateCheckResult::GateAllowed | VerifiedGateCheckResult::GateBigIntSafeAllowed
        );
        let label = format!("{verified_gate:?}");

        Ok(Some(GateCheckOutput {
            meets_gate: meets_token,
            native_balance: native_wei.to_string(),
            token_address: Some(token_addr),
            token_balance: token_balance.to_string(),
            required_amount: required.to_string(),
            gate_result: label,
        }))
    }

    pub async fn check_solana_gate(
        &self,
        table_pda: &str,
        wallet: &str,
    ) -> Result<Option<GateCheckOutput>, String> {
        if self.solana_table_meta_unsupported.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let meta = match self
            .solana_rpc_pool("iq_getTableMeta", &json!([table_pda]))
            .await
        {
            Ok(v) => v,
            Err(err)
                if err.contains("-32601")
                    || err.to_ascii_lowercase().contains("method not found") =>
            {
                self.solana_table_meta_unsupported
                    .store(true, Ordering::Relaxed);
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        if meta.is_null() {
            return Ok(None);
        }

        let lamports_res = self.solana_rpc("getBalance", json!([wallet])).await?;
        let lamports = lamports_res
            .get("value")
            .and_then(Value::as_u64)
            .or_else(|| lamports_res.as_u64())
            .unwrap_or(0);
        let meets_sol = lamports >= MIN_SOL_FOR_POST_LAMPORTS;

        let gate_obj = meta.get("gate").filter(|v| !v.is_null());
        let Some(gate) = gate_obj else {
            return Ok(Some(GateCheckOutput {
                meets_gate: meets_sol,
                native_balance: format!("{:.6}", (lamports as f64) / LAMPORTS_PER_SOL),
                token_address: None,
                token_balance: "0".to_string(),
                required_amount: "0".to_string(),
                gate_result: if meets_sol {
                    "GateAllowed"
                } else {
                    "GateDenied"
                }
                .to_string(),
            }));
        };

        let mint = gate
            .get("mint")
            .or_else(|| gate.get("tokenAddress"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let required = gate
            .get("amount")
            .and_then(|v| match v {
                Value::String(s) => parse_u128_decimal_or_hex(s),
                Value::Number(n) => n.as_u64().map(u128::from),
                _ => None,
            })
            .unwrap_or(0);

        let token_res = self
            .solana_rpc(
                "getTokenAccountsByOwner",
                json!([wallet, { "mint": mint }, { "encoding": "jsonParsed" }]),
            )
            .await?;
        let token_balance = extract_spl_token_balance_u128(&token_res);

        let verified_gate = self
            .verified
            .verify_bigint_token_gate(required, token_balance)
            .map_err(ToOwned::to_owned)?;
        let meets_token = matches!(
            verified_gate,
            VerifiedGateCheckResult::GateAllowed | VerifiedGateCheckResult::GateBigIntSafeAllowed
        );

        Ok(Some(GateCheckOutput {
            meets_gate: meets_sol && meets_token,
            native_balance: format!("{:.6}", (lamports as f64) / LAMPORTS_PER_SOL),
            token_address: mint,
            token_balance: token_balance.to_string(),
            required_amount: required.to_string(),
            gate_result: format!("{verified_gate:?}"),
        }))
    }

    async fn verify_iq_program_owner(&self, pda: &str) -> Result<bool, String> {
        let now = Instant::now();
        {
            let mut cache = self
                .iq_pda_owner_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(&(is_iq, expires_at)) = cache.get(pda) {
                if now < expires_at {
                    return Ok(is_iq);
                }
                cache.remove(pda);
            }
        }

        let res = self
            .solana_rpc(
                "getAccountInfo",
                json!([pda, { "encoding": "base64", "dataSlice": { "offset": 0, "length": 0 } }]),
            )
            .await?;
        let is_iq = res
            .pointer("/value/owner")
            .and_then(Value::as_str)
            .is_some_and(|owner| owner == IQLABS_PROGRAM_ID_STR);
        let ttl = if is_iq {
            PDA_OWNER_POSITIVE_TTL
        } else {
            PDA_OWNER_NEGATIVE_TTL
        };
        let expires_at = Instant::now() + ttl;
        let mut cache = self
            .iq_pda_owner_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= PDA_OWNER_CACHE_MAX_ENTRIES && !cache.contains_key(pda) {
            let now_evict = Instant::now();
            cache.retain(|_, (_, exp)| now_evict < *exp);
            if cache.len() >= PDA_OWNER_CACHE_MAX_ENTRIES
                && let Some(oldest_key) = cache
                    .iter()
                    .min_by_key(|(_, (_, exp))| *exp)
                    .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest_key);
            }
        }
        cache.insert(pda.to_string(), (is_iq, expires_at));
        Ok(is_iq)
    }

    /// Scans recent confirmed Solana signatures for `table_pda` via `getSignaturesForAddress`
    /// (optionally older than `before`) and verifies any unseen rows via `verify_solana_notify_tx`.
    /// Verifies IQ program ownership on uncached PDAs, caches non-row/failed signatures in SQLite,
    /// and passes `until` with a high-water signature cursor so head refreshes never re-scan old sigs.
    pub async fn fetch_recent_solana_table_rows(
        &self,
        table_pda: &str,
        limit: usize,
        before: Option<&str>,
        known_tx_ids: &HashSet<String>,
    ) -> Result<Vec<(String, Value, Option<String>, Option<i64>)>, String> {
        let sync_state = self
            .cache
            .get_solana_table_sync_state(table_pda)
            .ok()
            .flatten();
        if known_tx_ids.is_empty()
            && sync_state.is_none()
            && !self.verify_iq_program_owner(table_pda).await?
        {
            return Ok(Vec::new());
        }

        let effective_limit = limit.clamp(1, 100);
        let before_trimmed = before.map(str::trim).filter(|s| !s.is_empty());
        let mut cfg = serde_json::Map::new();
        cfg.insert("limit".to_string(), json!(effective_limit));
        if let Some(before_sig) = before_trimmed {
            cfg.insert("before".to_string(), json!(before_sig));
        } else if let Some((ref head_sig, scanned_limit)) = sync_state
            && effective_limit <= scanned_limit
        {
            cfg.insert("until".to_string(), json!(head_sig));
        }

        let res = self
            .solana_rpc(
                "getSignaturesForAddress",
                json!([table_pda, Value::Object(cfg)]),
            )
            .await?;
        let Some(entries) = res.as_array() else {
            return Ok(Vec::new());
        };
        let non_row_sigs = self
            .cache
            .list_solana_table_non_row_sigs(table_pda)
            .unwrap_or_default();

        let mut discovered = Vec::new();
        let mut new_non_row_sigs = Vec::new();
        let mut first_sig: Option<String> = None;
        let mut had_transient_error = false;
        for entry in entries {
            let Some(sig) = entry.get("signature").and_then(Value::as_str) else {
                continue;
            };
            if first_sig.is_none() {
                first_sig = Some(sig.to_string());
            }
            if entry.get("err").is_some_and(|e| !e.is_null()) {
                if !non_row_sigs.contains(sig) {
                    new_non_row_sigs.push(sig.to_string());
                }
                continue;
            }
            if known_tx_ids.contains(sig) || non_row_sigs.contains(sig) {
                continue;
            }
            match self.verify_solana_notify_tx(table_pda, sig).await {
                NotifyVerification::Verified {
                    row,
                    signer,
                    block_time,
                } => {
                    discovered.push((sig.to_string(), row, signer, block_time));
                }
                NotifyVerification::FailedOnChain(_) | NotifyVerification::ForeignTable(_) => {
                    new_non_row_sigs.push(sig.to_string());
                }
                NotifyVerification::Unindexed | NotifyVerification::TransientRpcError(_) => {
                    had_transient_error = true;
                }
            }
        }
        if !new_non_row_sigs.is_empty() {
            let _ = self
                .cache
                .record_solana_table_non_row_sigs(table_pda, &new_non_row_sigs);
        }
        if before_trimmed.is_none()
            && !had_transient_error
            && let Some(head_sig) = first_sig
        {
            let new_scanned =
                sync_state.map_or(effective_limit, |(_, prev)| prev.max(effective_limit));
            let _ = self
                .cache
                .set_solana_table_sync_state(table_pda, &head_sig, new_scanned);
        }
        Ok(discovered)
    }

    /// Cryptographically Verified Staged Ingest (0 `getTransaction` chunk reads,
    /// zero full-payload string concatenation):
    /// 1. Fetches ONLY `src_sig` via `getTransaction` to extract `(session_pda, total_chunks, writer)`.
    /// 2. Verifies every staged `0.tx..(total_chunks-1).tx` one at a time via
    ///    `TxAllowlistFilter::validate_tx` (Ed25519 signature, IQLabs program ID,
    ///    `feePayer == writer`, `session_pda`, `index == i`), retaining ONLY per-chunk
    ///    tx signatures and 32-byte raw SHA-256 digests (dropping chunk strings immediately).
    /// 3. Confirms all chunk signatures landed (`err == null`, `confirmed|finalized`) via bounded
    ///    `getSignaturesForAddress(session_pda, limit: 1000)` with `getSignatureStatuses` fallback.
    ///
    /// Returns `None` (clean fallback to normal chain read, zero cache poisoning) on any failure.
    pub async fn try_read_verified_staged_media(
        &self,
        src_sig: &str,
    ) -> Option<VerifiedStagedSession> {
        self.try_read_verified_staged_media_with_patches(src_sig, None, None)
            .await
    }

    /// Like `try_read_verified_staged_media`, optionally overlaying `iq-session-patch-v1`
    /// chunk replacements onto missing/unlanded indices (ignoring `rejectedUnlanded` for any
    /// index supplied by `patches`) while still failing closed if even 1 chunk is missing.
    pub async fn try_read_verified_staged_media_with_patches(
        &self,
        src_sig: &str,
        patches: Option<&HashMap<usize, String>>,
        expected_total_chunks: Option<usize>,
    ) -> Option<VerifiedStagedSession> {
        let stage_dir = self.effective_stage_dir.get()?.as_path();
        self.staged_stats.attempts.fetch_add(1, Ordering::Relaxed);

        let src_tx = match self
            .solana_rpc(
                "getTransaction",
                json!([src_sig, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 1 }]),
            )
            .await
        {
            Ok(val) => val,
            Err(_) => {
                self.record_staged_fallback();
                return None;
            }
        };
        let Some(pointer) = extract_finalized_session_pointer(&src_tx) else {
            self.record_staged_fallback();
            return None;
        };

        if !is_valid_solana_pubkey(&pointer.session_pda) {
            self.reject_staged(&self.staged_stats.rejected_mismatch);
            return None;
        }
        if let Some(exp_total) = expected_total_chunks
            && pointer.total_chunks != exp_total
        {
            self.reject_staged(&self.staged_stats.rejected_mismatch);
            return None;
        }

        let session_dir = stage_dir.join(&pointer.session_pda);
        let session_dir_bg = session_dir.clone();
        let pointer_bg = pointer.clone();
        let patch_indices_bg: HashSet<usize> = patches
            .map(|p| p.keys().copied().collect())
            .unwrap_or_default();
        let verified_chunks = tokio::task::spawn_blocking(move || {
            verify_staged_chunks_on_disk(&session_dir_bg, &pointer_bg, &patch_indices_bg)
        })
        .await;

        let VerifiedStagedDiskChunks {
            tx_sigs,
            mut chunk_sha256s,
        } = match verified_chunks {
            Ok(Ok(chunks)) => chunks,
            Ok(Err(StagedDiskReject::Missing)) => {
                self.staged_stats
                    .missing_chunk_fallbacks
                    .fetch_add(1, Ordering::Relaxed);
                self.record_staged_fallback();
                return None;
            }
            Ok(Err(StagedDiskReject::Mismatch)) => {
                self.reject_staged(&self.staged_stats.rejected_mismatch);
                return None;
            }
            Ok(Err(StagedDiskReject::Tampered)) => {
                self.reject_staged(&self.staged_stats.rejected_tampered);
                return None;
            }
            Err(_) => {
                self.record_staged_fallback();
                return None;
            }
        };

        // Confirm all staged chunk signatures landed via bounded getSignaturesForAddress(session_pda),
        // with automatic getSignatureStatuses confirmation and selective getTransaction fallback
        // ONLY for the small subset of indices whose staged file was missing or held an unlanded
        // resigned duplicate signature while another signature for that chunk landed on-chain.
        let has_missing_on_disk = tx_sigs
            .iter()
            .enumerate()
            .any(|(idx, s)| s.is_none() && !patches.is_some_and(|p| p.contains_key(&idx)));
        let mut remaining_staged: HashSet<String> =
            tx_sigs.iter().filter_map(|s| s.clone()).collect();
        let mut landed_sigs: HashSet<String> = HashSet::with_capacity(pointer.total_chunks + 64);
        let mut landed_sigs_order: Vec<String> = Vec::with_capacity(pointer.total_chunks + 64);
        let mut sig_address_pages = 0usize;
        let mut status_batches = 0usize;

        let max_pages = pointer.total_chunks.div_ceil(SIGS_FOR_ADDRESS_PAGE_SIZE)
            + SIGS_FOR_ADDRESS_EXTRA_PAGES;
        let mut before: Option<String> = None;
        for _ in 0..max_pages {
            if remaining_staged.is_empty() && !has_missing_on_disk {
                break;
            }
            let opts = match &before {
                Some(b) => json!({ "limit": SIGS_FOR_ADDRESS_PAGE_SIZE, "before": b }),
                None => json!({ "limit": SIGS_FOR_ADDRESS_PAGE_SIZE }),
            };
            let mut page_res = None;
            for attempt in 0..4usize {
                match self
                    .solana_rpc(
                        "getSignaturesForAddress",
                        json!([pointer.session_pda, opts]),
                    )
                    .await
                {
                    Ok(val) => {
                        page_res = Some(val);
                        break;
                    }
                    Err(_) if attempt + 1 < 4 => {
                        tokio::time::sleep(Duration::from_millis(250 * (attempt as u64 + 1))).await;
                    }
                    Err(_) => break,
                }
            }
            let Some(res) = page_res else {
                eprintln!(
                    "[stagedIngest] getSignaturesForAddress failed after retries at page {sig_address_pages} (remaining_staged={})",
                    remaining_staged.len()
                );
                break;
            };
            sig_address_pages += 1;
            self.staged_stats
                .total_sig_address_pages
                .fetch_add(1, Ordering::Relaxed);
            let Some(entries) = res.as_array() else {
                break;
            };
            if entries.is_empty() {
                break;
            }
            for entry in entries {
                let Some(sig) = entry.get("signature").and_then(Value::as_str) else {
                    continue;
                };
                if entry.get("err").is_some_and(|e| !e.is_null()) {
                    continue;
                }
                if is_confirmed_rpc_status(entry) {
                    if landed_sigs.insert(sig.to_string()) {
                        landed_sigs_order.push(sig.to_string());
                    }
                    remaining_staged.remove(sig);
                }
            }
            if (remaining_staged.is_empty() && !has_missing_on_disk)
                || entries.len() < SIGS_FOR_ADDRESS_PAGE_SIZE
            {
                break;
            }
            let last_sig = entries
                .last()
                .and_then(|e| e.get("signature"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            if last_sig.is_none() || last_sig == before {
                break;
            }
            before = last_sig;
        }

        if !remaining_staged.is_empty() {
            let unconfirmed_sigs: Vec<String> = tx_sigs
                .iter()
                .filter_map(|s| s.as_ref())
                .filter(|s| remaining_staged.contains(*s))
                .cloned()
                .collect();
            for batch in unconfirmed_sigs.chunks(STATUS_BATCH_SIZE) {
                let mut confirmed_flags = None;
                for attempt in 0..4usize {
                    match self.check_confirmed_signatures(batch).await {
                        Ok(flags) => {
                            confirmed_flags = Some(flags);
                            break;
                        }
                        Err(_) if attempt + 1 < 4 => {
                            tokio::time::sleep(Duration::from_millis(250 * (attempt as u64 + 1)))
                                .await;
                        }
                        Err(_) => break,
                    }
                }
                let Some(flags) = confirmed_flags else {
                    eprintln!(
                        "[stagedIngest] getSignatureStatuses failed after retries at batch {status_batches} (remaining_staged={})",
                        remaining_staged.len()
                    );
                    break;
                };
                status_batches += 1;
                self.staged_stats
                    .total_status_batches
                    .fetch_add(1, Ordering::Relaxed);
                for (sig, confirmed) in batch.iter().zip(flags) {
                    if confirmed {
                        if landed_sigs.insert(sig.clone()) {
                            landed_sigs_order.push(sig.clone());
                        }
                        remaining_staged.remove(sig);
                    }
                }
            }
        }

        let mut needed_indices: HashSet<usize> = HashSet::new();
        let mut matched_staged_sigs: HashSet<String> = HashSet::with_capacity(pointer.total_chunks);
        for (idx, maybe_sig) in tx_sigs.iter().enumerate() {
            if patches.is_some_and(|p| p.contains_key(&idx)) {
                continue;
            }
            match maybe_sig {
                Some(sig) if landed_sigs.contains(sig) => {
                    matched_staged_sigs.insert(sig.clone());
                }
                _ => {
                    needed_indices.insert(idx);
                }
            }
        }

        let mut rpc_fallback_chunks: HashMap<usize, String> = HashMap::new();
        if !needed_indices.is_empty() {
            if needed_indices.len() > MAX_STAGED_SELECTIVE_FALLBACK_CHUNKS {
                eprintln!(
                    "[stagedIngest] rejectedUnlanded: needed_indices={} > max={} (pages={sig_address_pages}, status_batches={status_batches}, landed={})",
                    needed_indices.len(),
                    MAX_STAGED_SELECTIVE_FALLBACK_CHUNKS,
                    landed_sigs.len()
                );
                self.reject_staged(&self.staged_stats.rejected_unlanded);
                return None;
            }
            let unmatched_landed_sigs: Vec<String> = landed_sigs_order
                .into_iter()
                .filter(|sig| sig != src_sig && !matched_staged_sigs.contains(sig))
                .collect();
            if unmatched_landed_sigs.is_empty()
                || unmatched_landed_sigs.len() > MAX_STAGED_SELECTIVE_FALLBACK_CHUNKS * 2
            {
                eprintln!(
                    "[stagedIngest] rejectedUnlanded: unmatched_landed_sigs={} (needed={}, pages={sig_address_pages}, landed={})",
                    unmatched_landed_sigs.len(),
                    needed_indices.len(),
                    landed_sigs.len()
                );
                self.reject_staged(&self.staged_stats.rejected_unlanded);
                return None;
            }
            let concurrency = if self.config.helius_enabled {
                SESSION_FETCH_CONCURRENCY_HELIUS
            } else {
                SESSION_FETCH_CONCURRENCY_PUBLIC
            };
            let selective_rpc_reads = u64::try_from(unmatched_landed_sigs.len()).unwrap_or(0);
            self.staged_stats
                .get_transaction_chunk_reads
                .fetch_add(selective_rpc_reads, Ordering::Relaxed);
            let fetched_txs: Vec<Option<Value>> = stream::iter(unmatched_landed_sigs)
                .map(|sig| async move {
                    for attempt in 0..CHUNK_RPC_MAX_RETRIES {
                        match self
                            .solana_rpc(
                                "getTransaction",
                                json!([sig, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 1 }]),
                            )
                            .await
                        {
                            Ok(tx) if !tx.is_null() => return Some(tx),
                            _ if attempt + 1 < CHUNK_RPC_MAX_RETRIES => {
                                tokio::time::sleep(Duration::from_millis(150 * (attempt as u64 + 1)))
                                    .await;
                            }
                            _ => return None,
                        }
                    }
                    None
                })
                .buffer_unordered(concurrency)
                .collect()
                .await;

            for tx in fetched_txs.into_iter().flatten() {
                for decoded in extract_post_chunks_from_rpc_tx(
                    &tx,
                    &pointer.writer_pubkey,
                    &pointer.session_pda,
                ) {
                    let Ok(idx) = usize::try_from(decoded.index) else {
                        continue;
                    };
                    if needed_indices.remove(&idx) {
                        rpc_fallback_chunks.insert(idx, decoded.chunk);
                        if let Some(slot) = chunk_sha256s.get_mut(idx) {
                            *slot = None;
                        }
                    }
                }
            }

            if !needed_indices.is_empty() {
                eprintln!(
                    "[stagedIngest] rejectedUnlanded: {} indices still unresolved after {} selective getTransaction reads (pages={sig_address_pages})",
                    needed_indices.len(),
                    selective_rpc_reads
                );
                self.reject_staged(&self.staged_stats.rejected_unlanded);
                return None;
            }
        }

        if let Some(patch_map) = patches {
            for (&idx, chunk_str) in patch_map {
                if idx < pointer.total_chunks {
                    rpc_fallback_chunks.insert(idx, chunk_str.clone());
                    if let Some(slot) = chunk_sha256s.get_mut(idx) {
                        *slot = None;
                    }
                }
            }
        }

        // Fail closed if even 1 chunk index 0..total_chunks is missing from both staged NVMe and overlays.
        for idx in 0..pointer.total_chunks {
            if !rpc_fallback_chunks.contains_key(&idx)
                && chunk_sha256s
                    .get(idx)
                    .and_then(|opt| opt.as_ref())
                    .is_none()
            {
                self.reject_staged(&self.staged_stats.rejected_unlanded);
                return None;
            }
        }

        self.staged_stats.verified.fetch_add(1, Ordering::Relaxed);
        self.staged_stats.total_chunks_verified.fetch_add(
            u64::try_from(pointer.total_chunks).unwrap_or(0),
            Ordering::Relaxed,
        );
        self.metrics
            .staged_ingest_verified_total
            .fetch_add(1, Ordering::Relaxed);

        Some(VerifiedStagedSession {
            session_dir,
            total_chunks: pointer.total_chunks,
            chunk_sha256s,
            rpc_fallback_chunks,
        })
    }

    pub fn record_staged_stream_tamper_fallback(&self) {
        self.reject_staged(&self.staged_stats.rejected_tampered);
    }

    /// Resolves `<label>.sol` on-chain SNS V2 `Record.TXT` (with V1 `TXT` fallback)
    /// to a Solana IQ Git Pages tree transaction signature.
    pub async fn resolve_sns_txt_tree_sig(&self, label: &str) -> ReadOutcome<String> {
        let Some(v2_pda) = derive_sns_txt_v2_pda(label) else {
            return ReadOutcome::PermanentMiss;
        };
        match self.fetch_sns_account_bytes(&v2_pda).await {
            ReadOutcome::Found(raw) => {
                if let Some(txt) = parse_sns_txt_v2_account_data(&raw)
                    && let Some(sig) = extract_sns_tree_sig(&txt)
                {
                    return ReadOutcome::Found(sig);
                }
            }
            ReadOutcome::TransientError(err) => return ReadOutcome::TransientError(err),
            ReadOutcome::PermanentMiss => {}
        }

        let Some(v1_pda) = derive_sns_txt_v1_pda(label) else {
            return ReadOutcome::PermanentMiss;
        };
        match self.fetch_sns_account_bytes(&v1_pda).await {
            ReadOutcome::Found(raw) => {
                if let Some(txt) = parse_sns_txt_v1_account_data(&raw)
                    && let Some(sig) = extract_sns_tree_sig(&txt)
                {
                    return ReadOutcome::Found(sig);
                }
                ReadOutcome::PermanentMiss
            }
            ReadOutcome::TransientError(err) => ReadOutcome::TransientError(err),
            ReadOutcome::PermanentMiss => ReadOutcome::PermanentMiss,
        }
    }

    async fn fetch_sns_account_bytes(&self, pda: &str) -> ReadOutcome<Vec<u8>> {
        let res = match self
            .solana_rpc("getAccountInfo", json!([pda, { "encoding": "base64" }]))
            .await
        {
            Ok(v) => v,
            Err(err) => return ReadOutcome::TransientError(err),
        };
        let Some(value) = res.get("value").filter(|v| !v.is_null()) else {
            return ReadOutcome::PermanentMiss;
        };
        if value.get("owner").and_then(Value::as_str) != Some(SNS_NAME_PROGRAM_ID_STR) {
            return ReadOutcome::PermanentMiss;
        }
        let Some(b64) = value
            .get("data")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
        else {
            return ReadOutcome::PermanentMiss;
        };
        match BASE64_STD.decode(b64) {
            Ok(bytes) => ReadOutcome::Found(bytes),
            Err(_) => ReadOutcome::PermanentMiss,
        }
    }

    fn reject_staged(&self, counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .staged_ingest_rejected_total
            .fetch_add(1, Ordering::Relaxed);
        self.record_staged_fallback();
    }

    fn record_staged_fallback(&self) {
        self.staged_stats.fallbacks.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .staged_ingest_fallbacks_total
            .fetch_add(1, Ordering::Relaxed);
    }
}

enum StagedDiskReject {
    Missing,
    Mismatch,
    Tampered,
}

struct VerifiedStagedDiskChunks {
    tx_sigs: Vec<Option<String>>,
    chunk_sha256s: Vec<Option<[u8; 32]>>,
}

fn verify_staged_chunks_on_disk(
    session_dir: &std::path::Path,
    pointer: &FinalizedSessionPointer,
    patch_indices: &HashSet<usize>,
) -> Result<VerifiedStagedDiskChunks, StagedDiskReject> {
    let all_patched =
        pointer.total_chunks > 0 && (0..pointer.total_chunks).all(|i| patch_indices.contains(&i));
    if !all_patched {
        let dir_meta = fs::symlink_metadata(session_dir).map_err(|_| StagedDiskReject::Missing)?;
        if !dir_meta.file_type().is_dir() || dir_meta.file_type().is_symlink() {
            return Err(StagedDiskReject::Mismatch);
        }
    }

    let filter = TxAllowlistFilter::default_iqlabs();
    let mut tx_sigs: Vec<Option<String>> = Vec::with_capacity(pointer.total_chunks);
    let mut chunk_sha256s: Vec<Option<[u8; 32]>> = Vec::with_capacity(pointer.total_chunks);
    let mut missing_count = 0usize;
    let mut present_count = 0usize;
    for i in 0..pointer.total_chunks {
        if patch_indices.contains(&i) {
            tx_sigs.push(None);
            chunk_sha256s.push(None);
            continue;
        }
        let path = session_dir.join(format!("{i}.tx"));
        let Ok(meta) = fs::symlink_metadata(&path) else {
            missing_count += 1;
            if missing_count > MAX_STAGED_SELECTIVE_FALLBACK_CHUNKS {
                return Err(StagedDiskReject::Missing);
            }
            tx_sigs.push(None);
            chunk_sha256s.push(None);
            continue;
        };
        let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
        if meta.file_type().is_symlink() {
            return Err(StagedDiskReject::Mismatch);
        }
        if !meta.file_type().is_file() || len == 0 || len > MAX_TX_V1_SIZE {
            missing_count += 1;
            if missing_count > MAX_STAGED_SELECTIVE_FALLBACK_CHUNKS {
                return Err(StagedDiskReject::Missing);
            }
            tx_sigs.push(None);
            chunk_sha256s.push(None);
            continue;
        }
        let Ok(raw) = fs::read(&path) else {
            missing_count += 1;
            if missing_count > MAX_STAGED_SELECTIVE_FALLBACK_CHUNKS {
                return Err(StagedDiskReject::Missing);
            }
            tx_sigs.push(None);
            chunk_sha256s.push(None);
            continue;
        };
        let raw_hash: [u8; 32] = Sha256::digest(&raw).into();
        let validated = filter.validate_tx(&raw).map_err(|rej| {
            if matches!(
                rej.reason,
                FilterRejectReason::NonAllowlistedProgram
                    | FilterRejectReason::V0AltUnsupported
                    | FilterRejectReason::NoIqlabsInstruction
            ) {
                StagedDiskReject::Mismatch
            } else {
                StagedDiskReject::Tampered
            }
        })?;
        let post_chunk = validated.post_chunk.ok_or(StagedDiskReject::Mismatch)?;
        let expected_idx = u32::try_from(i).unwrap_or(u32::MAX);
        if validated.fee_payer_bs58 != pointer.writer_pubkey
            || post_chunk.user_bs58 != pointer.writer_pubkey
            || post_chunk.session_pda_bs58 != pointer.session_pda
            || post_chunk.index != expected_idx
        {
            return Err(StagedDiskReject::Mismatch);
        }
        present_count += 1;
        tx_sigs.push(Some(validated.tx_sig_bs58));
        chunk_sha256s.push(Some(raw_hash));
    }
    if present_count == 0 && !all_patched {
        return Err(StagedDiskReject::Missing);
    }
    Ok(VerifiedStagedDiskChunks {
        tx_sigs,
        chunk_sha256s,
    })
}

fn is_confirmed_rpc_status(entry: &Value) -> bool {
    if entry.is_null() {
        return false;
    }
    if entry.get("err").is_some_and(|e| !e.is_null()) {
        return false;
    }
    matches!(
        entry.get("confirmationStatus").and_then(Value::as_str),
        Some("confirmed" | "finalized")
    )
}

fn resolve_ix_program_id<'a>(ix: &'a Value, keys: &'a [String]) -> Option<&'a str> {
    ix.get("programId").and_then(Value::as_str).or_else(|| {
        ix.get("programIdIndex")
            .and_then(Value::as_u64)
            .and_then(|idx| keys.get(usize::try_from(idx).ok()?).map(String::as_str))
    })
}

fn resolve_ix_accounts(ix: &Value, keys: &[String]) -> Vec<String> {
    ix.get("accounts")
        .or_else(|| ix.get("accountKeyIndexes"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_str().map(ToOwned::to_owned).or_else(|| {
                        v.as_u64()
                            .and_then(|idx| keys.get(usize::try_from(idx).ok()?).cloned())
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn extract_solana_tx_instructions(tx: &Value) -> Option<&Vec<Value>> {
    tx.pointer("/transaction/message/instructions")
        .or_else(|| tx.pointer("/transaction/message/compiledInstructions"))
        .and_then(Value::as_array)
}

fn extract_solana_signers(tx: &Value, keys: &[String]) -> HashSet<String> {
    let mut signers = HashSet::new();
    let static_arr = tx
        .pointer("/transaction/message/accountKeys")
        .or_else(|| tx.pointer("/transaction/message/staticAccountKeys"))
        .and_then(Value::as_array);
    if let Some(arr) = static_arr {
        let mut saw_obj = false;
        for item in arr {
            if item.is_object() {
                saw_obj = true;
                if item.get("signer").and_then(Value::as_bool) == Some(true)
                    && let Some(pk) = item.get("pubkey").and_then(Value::as_str)
                {
                    signers.insert(pk.to_string());
                }
            }
        }
        if saw_obj {
            return signers;
        }
    }
    let static_len = static_arr.map_or(0, Vec::len);
    let num_req = tx
        .pointer("/transaction/message/header/numRequiredSignatures")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0);
    for pk in keys.iter().take(static_len.min(num_req)) {
        signers.insert(pk.clone());
    }
    signers
}

fn extract_solana_code_in_tx(tx: &Value) -> Option<DecodedSolanaCodeInTx> {
    if tx.is_null() || tx.pointer("/meta/err").is_some_and(|e| !e.is_null()) {
        return None;
    }
    let keys = collect_solana_account_keys(tx);
    let writer_pubkey = keys.first()?.clone();
    if !is_valid_solana_pubkey(&writer_pubkey) {
        return None;
    }
    for ix in extract_solana_tx_instructions(tx)? {
        if resolve_ix_program_id(ix, &keys) != Some(IQLABS_PROGRAM_ID_STR) {
            continue;
        }
        let Some(raw_b58) = ix.get("data").and_then(Value::as_str) else {
            continue;
        };
        let Ok(raw_bytes) = bs58::decode(raw_b58).into_vec() else {
            continue;
        };
        if let Some(decoded) = decode_code_in_instruction(&raw_bytes) {
            let ix_accounts = resolve_ix_accounts(ix, &keys);
            return Some(DecodedSolanaCodeInTx {
                decoded,
                writer_pubkey,
                ix_accounts,
            });
        }
    }
    None
}

fn validate_code_in_session_accounts(ci: &DecodedSolanaCodeInTx) -> bool {
    if ci.ix_accounts.first().map(String::as_str) != Some(ci.writer_pubkey.as_str()) {
        return false;
    }
    if let Some(session_acct) = ci.ix_accounts.get(4)
        && session_acct != IQLABS_PROGRAM_ID_STR
        && session_acct != &ci.decoded.on_chain_path
    {
        return false;
    }
    true
}

fn extract_post_chunks_from_rpc_tx(
    tx: &Value,
    expected_writer: &str,
    expected_session_pda: &str,
) -> Vec<DecodedPostChunkArgs> {
    if tx.is_null() || tx.pointer("/meta/err").is_some_and(|e| !e.is_null()) {
        return Vec::new();
    }
    let keys = collect_solana_account_keys(tx);
    if !extract_solana_signers(tx, &keys).contains(expected_writer) {
        return Vec::new();
    }
    let Some(ixs) = extract_solana_tx_instructions(tx) else {
        return Vec::new();
    };
    let mut chunks = Vec::new();
    for ix in ixs {
        if resolve_ix_program_id(ix, &keys) != Some(IQLABS_PROGRAM_ID_STR) {
            continue;
        }
        let Some(raw_b58) = ix.get("data").and_then(Value::as_str) else {
            continue;
        };
        let Ok(raw_bytes) = bs58::decode(raw_b58).into_vec() else {
            continue;
        };
        let Some(decoded) = decode_post_chunk_instruction(&raw_bytes) else {
            continue;
        };
        let ix_accounts = resolve_ix_accounts(ix, &keys);
        if ix_accounts.first().map(String::as_str) != Some(expected_writer)
            || ix_accounts.get(1).map(String::as_str) != Some(expected_session_pda)
        {
            continue;
        }
        chunks.push(decoded);
    }
    chunks
}

fn extract_send_code_from_rpc_tx(tx: &Value, expected_writer: &str) -> Option<DecodedSendCodeArgs> {
    if tx.is_null() || tx.pointer("/meta/err").is_some_and(|e| !e.is_null()) {
        return None;
    }
    let keys = collect_solana_account_keys(tx);
    if !extract_solana_signers(tx, &keys).contains(expected_writer) {
        return None;
    }
    for ix in extract_solana_tx_instructions(tx)? {
        if resolve_ix_program_id(ix, &keys) != Some(IQLABS_PROGRAM_ID_STR) {
            continue;
        }
        let Some(raw_b58) = ix.get("data").and_then(Value::as_str) else {
            continue;
        };
        let Ok(raw_bytes) = bs58::decode(raw_b58).into_vec() else {
            continue;
        };
        if let Some(decoded) = decode_send_code_instruction(&raw_bytes) {
            return Some(decoded);
        }
    }
    None
}

/// Extracts canonical `(session_pda, total_chunks, writer_pubkey)` from a confirmed
/// on-chain `code_in` transaction (supporting Anchor Borsh instructions in Solana RPC JSON).
pub fn extract_finalized_session_pointer(tx: &Value) -> Option<FinalizedSessionPointer> {
    let ci = extract_solana_code_in_tx(tx)?;
    if !is_valid_solana_pubkey(&ci.decoded.on_chain_path) || !validate_code_in_session_accounts(&ci)
    {
        return None;
    }
    let total_chunks = ci.decoded.parse_total_chunks()?;
    Some(FinalizedSessionPointer {
        session_pda: ci.decoded.on_chain_path,
        total_chunks,
        writer_pubkey: ci.writer_pubkey,
    })
}

pub fn parse_u128_decimal_or_hex(raw: &str) -> Option<u128> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex_str) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if hex_str.is_empty() {
            return Some(0);
        }
        // Strip leading zeros for 32-byte ABI uint256 hex outputs that fit in u128.
        let stripped = hex_str.trim_start_matches('0');
        if stripped.is_empty() {
            return Some(0);
        }
        u128::from_str_radix(stripped, 16).ok()
    } else {
        trimmed.parse::<u128>().ok()
    }
}

fn collect_solana_account_keys(tx: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(arr) = tx
        .pointer("/transaction/message/accountKeys")
        .or_else(|| tx.pointer("/transaction/message/staticAccountKeys"))
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(s) = item.as_str() {
                keys.push(s.to_string());
            } else if let Some(pk) = item.get("pubkey").and_then(Value::as_str) {
                keys.push(pk.to_string());
            }
        }
    }
    for sub in [
        "/meta/loadedAddresses/writable",
        "/meta/loadedAddresses/readonly",
    ] {
        if let Some(arr) = tx.pointer(sub).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    keys.push(s.to_string());
                }
            }
        }
    }
    keys
}

fn extract_solana_signer(tx: &Value) -> Option<String> {
    let arr = tx.pointer("/transaction/message/accountKeys")?.as_array()?;
    for item in arr {
        if item.get("signer").and_then(Value::as_bool) == Some(true)
            && let Some(pk) = item.get("pubkey").and_then(Value::as_str)
        {
            return Some(pk.to_string());
        }
    }
    arr.first()
        .and_then(|v| {
            v.as_str()
                .or_else(|| v.get("pubkey").and_then(Value::as_str))
        })
        .map(ToOwned::to_owned)
}

fn extract_legacy_solana_tx_payload(tx: &Value) -> (Option<String>, String) {
    if let Some(iq) = tx.get("iq") {
        let data = iq
            .get("data")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let metadata = iq
            .get("metadata")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if data.is_some() {
            return (data, metadata);
        }
    }
    if let Some(ixs) = tx
        .pointer("/transaction/message/instructions")
        .and_then(Value::as_array)
    {
        for ix in ixs {
            if let Some(parsed_data) = ix.pointer("/parsed/info/data").and_then(Value::as_str) {
                let meta = ix
                    .pointer("/parsed/info/metadata")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                return (Some(parsed_data.to_string()), meta);
            }
            if let Some(raw_b58) = ix.get("data").and_then(Value::as_str)
                && let Ok(decoded) = bs58::decode(raw_b58).into_vec()
                && let Ok(text) = String::from_utf8(decoded)
            {
                return (Some(text), String::new());
            }
        }
    }
    if let Some(logs) = tx.pointer("/meta/logMessages").and_then(Value::as_array) {
        for log in logs {
            if let Some(line) = log.as_str()
                && let Some(rest) = line.strip_prefix("Program data: ")
                && let Ok(decoded) = BASE64_STD.decode(rest.trim())
                && let Ok(text) = String::from_utf8(decoded)
            {
                return (Some(text), String::new());
            }
        }
    }
    (None, String::new())
}

fn evm_tx_input_hex(tx: &Value) -> Option<&str> {
    tx.get("input")
        .or_else(|| tx.get("data"))
        .and_then(Value::as_str)
        .filter(|s| s.len() >= 10)
}

fn classify_evm_call(tx: &Value) -> VerifiedEvmCallKind {
    let fn_name = tx
        .pointer("/iq/fnName")
        .or_else(|| tx.get("fnName"))
        .and_then(Value::as_str)
        .unwrap_or("dbCodeIn");
    match fn_name {
        "dbCodeIn" => VerifiedEvmCallKind::EvmDbCodeIn,
        "dbInstructionCodeIn" => VerifiedEvmCallKind::EvmDbInstructionCodeIn,
        "walletConnectionCodeIn" => VerifiedEvmCallKind::EvmWalletConnectionCodeIn,
        _ => VerifiedEvmCallKind::EvmOtherFn,
    }
}

fn extract_evm_tx_payload(tx: &Value, data_arg_idx: usize) -> Option<String> {
    if let Some(data) = tx.pointer("/iq/data").and_then(Value::as_str) {
        return Some(data.to_string());
    }
    if let Some(args) = tx.get("decodedArgs").and_then(Value::as_array)
        && let Some(data) = args.get(data_arg_idx).and_then(Value::as_str)
    {
        return Some(data.to_string());
    }
    if let Some(input_hex) = tx.get("input").and_then(Value::as_str)
        && let Some(stripped) = input_hex.strip_prefix("0x")
        && stripped.len() > 8
        && let Ok(bytes) = hex::decode(stripped)
        && !bytes.contains(&0)
        && let Ok(text) = String::from_utf8(bytes)
    {
        return Some(text);
    }
    None
}

fn extract_spl_token_balance_u128(token_res: &Value) -> u128 {
    let Some(list) = token_res.get("value").and_then(Value::as_array) else {
        return 0;
    };
    let mut total = 0_u128;
    for acct in list {
        if let Some(amt_str) = acct
            .pointer("/account/data/parsed/info/tokenAmount/amount")
            .and_then(Value::as_str)
            && let Some(val) = parse_u128_decimal_or_hex(amt_str)
        {
            total = total.saturating_add(val);
        }
    }
    total
}

const SNS_NAME_PROGRAM_ID_STR: &str = "namesLPneVptA9Z5rqUDD9tMTWEJwofgaYwp8cawRkX";
const SNS_ROOT_DOMAIN_STR: &str = "58PwtjSDuFHuUkYjH9BYnnQKHfwo9reZhC2zMJv9JPkx";
const SNS_RECORDS_CENTRAL_STATE_STR: &str = "2pMnqHvei2N5oDcVGCRdZx48gqti199wr5CsyTTafsbo";
const SNS_HASH_PREFIX: &str = "SPL Name Service";

fn decode_pubkey_bytes(b58: &str) -> Option<[u8; 32]> {
    let raw = bs58::decode(b58).into_vec().ok()?;
    <[u8; 32]>::try_from(raw.as_slice()).ok()
}

fn find_program_address(seeds: &[&[u8]], program_id: &[u8; 32]) -> Option<[u8; 32]> {
    for bump in (0u8..=255u8).rev() {
        let mut hasher = Sha256::new();
        for seed in seeds {
            hasher.update(seed);
        }
        hasher.update([bump]);
        hasher.update(program_id);
        hasher.update(b"ProgramDerivedAddress");
        let candidate: [u8; 32] = hasher.finalize().into();
        if ed25519_dalek::VerifyingKey::from_bytes(&candidate).is_err() {
            return Some(candidate);
        }
    }
    None
}

fn sns_hashed_name(name: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(SNS_HASH_PREFIX.as_bytes());
    hasher.update(name.as_bytes());
    hasher.finalize().into()
}

pub fn derive_sns_domain_pda(label: &str) -> Option<[u8; 32]> {
    let program_id = decode_pubkey_bytes(SNS_NAME_PROGRAM_ID_STR)?;
    let root = decode_pubkey_bytes(SNS_ROOT_DOMAIN_STR)?;
    let hashed = sns_hashed_name(&label.to_ascii_lowercase());
    let zero = [0u8; 32];
    find_program_address(&[&hashed, &zero, &root], &program_id)
}

pub fn derive_sns_txt_v2_pda(label: &str) -> Option<String> {
    let program_id = decode_pubkey_bytes(SNS_NAME_PROGRAM_ID_STR)?;
    let central_state = decode_pubkey_bytes(SNS_RECORDS_CENTRAL_STATE_STR)?;
    let domain_pda = derive_sns_domain_pda(label)?;
    let hashed = sns_hashed_name("\x02TXT");
    let pda = find_program_address(&[&hashed, &central_state, &domain_pda], &program_id)?;
    Some(bs58::encode(pda).into_string())
}

pub fn derive_sns_txt_v1_pda(label: &str) -> Option<String> {
    let program_id = decode_pubkey_bytes(SNS_NAME_PROGRAM_ID_STR)?;
    let domain_pda = derive_sns_domain_pda(label)?;
    let hashed = sns_hashed_name("\x01TXT");
    let zero = [0u8; 32];
    let pda = find_program_address(&[&hashed, &zero, &domain_pda], &program_id)?;
    Some(bs58::encode(pda).into_string())
}

pub fn parse_sns_txt_v2_account_data(raw: &[u8]) -> Option<String> {
    if raw.len() < 104 {
        return None;
    }
    let len_bytes: [u8; 4] = raw[100..104].try_into().ok()?;
    let content_len = usize::try_from(u32::from_le_bytes(len_bytes)).ok()?;
    let end = 104usize.checked_add(content_len)?;
    let slice = raw.get(104..end)?;
    let text = std::str::from_utf8(slice).ok()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

pub fn parse_sns_txt_v1_account_data(raw: &[u8]) -> Option<String> {
    if raw.len() <= 96 {
        return None;
    }
    let body = &raw[96..];
    let end = body.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let text = std::str::from_utf8(&body[..end]).ok()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

pub fn extract_sns_tree_sig(txt: &str) -> Option<String> {
    let trimmed = txt.trim();
    let candidate = trimmed
        .strip_prefix("iq:")
        .or_else(|| trimmed.strip_prefix("tx:"))
        .unwrap_or(trimmed)
        .trim()
        .trim_end_matches('-');
    is_valid_solana_signature(candidate).then(|| candidate.to_string())
}

/// Returns true when Code-In metadata marks an IQ Git Pages base64 blob
/// (`{"filename":"iqgit-blob:...","filetype":"application/octet-stream"}`).
pub fn is_iqgit_blob_metadata(metadata: &str) -> bool {
    if metadata.trim().is_empty() {
        return false;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(metadata) else {
        return false;
    };
    let Some(obj) = parsed.as_object() else {
        return false;
    };
    let is_octet = obj
        .get("filetype")
        .and_then(Value::as_str)
        .is_some_and(|ft| ft == "application/octet-stream");
    let has_prefix = obj
        .get("filename")
        .and_then(Value::as_str)
        .is_some_and(|name| name.starts_with("iqgit-blob:"));
    is_octet && has_prefix
}

/// Decodes asset data string into raw bytes, unwrapping IQ Git Pages `iqgit-blob:` base64 payloads
/// when marked by metadata, or `base64`, `z85`, or `base128` data URLs.
pub fn decode_asset_bytes_with_metadata(
    data: &str,
    metadata: Option<&str>,
) -> Result<Vec<u8>, &'static str> {
    if metadata.is_some_and(is_iqgit_blob_metadata) {
        return BASE64_STD
            .decode(data.trim())
            .map_err(|_| "invalid IQ Git blob encoding");
    }
    Ok(decode_asset_bytes(data))
}

/// Decodes asset data string into raw bytes, unwrapping `base64`, `z85`, or `base128` data URLs.
pub fn decode_asset_bytes(data: &str) -> Vec<u8> {
    if let Some((_mime, decoded)) = decode_inline_data_url(data, 100 * 1024 * 1024) {
        return decoded;
    }
    if let Some(rest) = data.strip_prefix("data:")
        && let Some((header, payload)) = rest.split_once(',')
        && header.to_ascii_lowercase().contains(";base64")
        && let Ok(decoded) = BASE64_STD.decode(payload.trim())
    {
        return decoded;
    }
    data.as_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tx_filter::SEND_CODE_DISCRIMINATOR;

    fn encode_test_send_code(code: &str, before_tx: &str) -> String {
        let mut out = Vec::new();
        out.extend_from_slice(&SEND_CODE_DISCRIMINATOR);
        let code_len = u32::try_from(code.len()).unwrap_or(0);
        out.extend_from_slice(&code_len.to_le_bytes());
        out.extend_from_slice(code.as_bytes());
        let before_len = u32::try_from(before_tx.len()).unwrap_or(0);
        out.extend_from_slice(&before_len.to_le_bytes());
        out.extend_from_slice(before_tx.as_bytes());
        out.push(0);
        out.push(0);
        bs58::encode(out).into_string()
    }

    #[test]
    fn send_code_hop_requires_expected_writer_signer() {
        let writer = bs58::encode([11u8; 32]).into_string();
        let attacker = bs58::encode([22u8; 32]).into_string();
        let data_b58 = encode_test_send_code("chunk-body", "Genesis");

        let valid_parsed = json!({
            "meta": { "err": Value::Null },
            "transaction": {
                "message": {
                    "accountKeys": [
                        { "pubkey": writer, "signer": true, "writable": true },
                        { "pubkey": IQLABS_PROGRAM_ID_STR, "signer": false, "writable": false }
                    ],
                    "instructions": [{
                        "programId": IQLABS_PROGRAM_ID_STR,
                        "data": data_b58
                    }]
                }
            }
        });
        assert_eq!(
            extract_send_code_from_rpc_tx(&valid_parsed, &writer).map(|s| (s.code, s.before_tx)),
            Some(("chunk-body".to_string(), "Genesis".to_string()))
        );

        let valid_compiled_v1 = json!({
            "version": 1,
            "meta": {
                "err": Value::Null,
                "loadedAddresses": {
                    "writable": [],
                    "readonly": [IQLABS_PROGRAM_ID_STR]
                }
            },
            "transaction": {
                "message": {
                    "header": { "numRequiredSignatures": 1 },
                    "staticAccountKeys": [writer],
                    "compiledInstructions": [{
                        "programIdIndex": 1,
                        "data": data_b58
                    }]
                }
            }
        });
        assert_eq!(
            extract_send_code_from_rpc_tx(&valid_compiled_v1, &writer)
                .map(|s| (s.code, s.before_tx)),
            Some(("chunk-body".to_string(), "Genesis".to_string()))
        );

        let spoofed_parsed = json!({
            "meta": { "err": Value::Null },
            "transaction": {
                "message": {
                    "accountKeys": [
                        { "pubkey": attacker, "signer": true, "writable": true },
                        { "pubkey": writer, "signer": false, "writable": false },
                        { "pubkey": IQLABS_PROGRAM_ID_STR, "signer": false, "writable": false }
                    ],
                    "instructions": [{
                        "programId": IQLABS_PROGRAM_ID_STR,
                        "data": data_b58
                    }]
                }
            }
        });
        assert!(extract_send_code_from_rpc_tx(&spoofed_parsed, &writer).is_none());

        let spoofed_loaded_alt = json!({
            "version": 0,
            "meta": {
                "err": Value::Null,
                "loadedAddresses": {
                    "writable": [writer],
                    "readonly": [IQLABS_PROGRAM_ID_STR]
                }
            },
            "transaction": {
                "message": {
                    "header": { "numRequiredSignatures": 2 },
                    "staticAccountKeys": [attacker],
                    "compiledInstructions": [{
                        "programIdIndex": 2,
                        "data": data_b58
                    }]
                }
            }
        });
        assert!(extract_send_code_from_rpc_tx(&spoofed_loaded_alt, &writer).is_none());

        let unsigned_hop = json!({
            "meta": { "err": Value::Null },
            "transaction": {
                "message": {
                    "header": { "numRequiredSignatures": 0 },
                    "staticAccountKeys": [writer, IQLABS_PROGRAM_ID_STR],
                    "compiledInstructions": [{
                        "programIdIndex": 1,
                        "data": data_b58
                    }]
                }
            }
        });
        assert!(extract_send_code_from_rpc_tx(&unsigned_hop, &writer).is_none());
    }

    fn encode_test_post_chunk(index: u32, chunk: &str) -> String {
        let mut out = Vec::new();
        out.extend_from_slice(&crate::tx_filter::POST_CHUNK_DISCRIMINATOR);
        out.extend_from_slice(&index.to_le_bytes());
        let len = u32::try_from(chunk.len()).unwrap_or(0);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(chunk.as_bytes());
        out.push(0);
        out.push(0);
        bs58::encode(out).into_string()
    }

    #[tokio::test]
    async fn gtfa_retries_short_pages_and_fallback_skips_cached_sigs() {
        use axum::{Router, extract::State, http::StatusCode, routing::post};
        use std::sync::atomic::AtomicUsize;

        let writer = bs58::encode([33u8; 32]).into_string();
        let session = bs58::encode([44u8; 32]).into_string();
        let sig0 = bs58::encode([50u8; 64]).into_string();
        let sig1 = bs58::encode([51u8; 64]).into_string();
        let sig2 = bs58::encode([52u8; 64]).into_string();

        let make_tx = |sig: &str, idx: u32, text: &str| {
            json!({
                "slot": 100u64 + u64::from(idx),
                "meta": { "err": Value::Null },
                "transaction": {
                    "signatures": [sig],
                    "message": {
                        "header": { "numRequiredSignatures": 1 },
                        "accountKeys": [
                            { "pubkey": writer, "signer": true, "writable": true },
                            { "pubkey": session, "signer": false, "writable": true },
                            { "pubkey": IQLABS_PROGRAM_ID_STR, "signer": false, "writable": false }
                        ],
                        "instructions": [{
                            "programId": IQLABS_PROGRAM_ID_STR,
                            "accounts": [writer, session],
                            "data": encode_test_post_chunk(idx, text)
                        }]
                    }
                }
            })
        };

        #[derive(Clone)]
        struct MockState {
            gtfa_page2_attempts: Arc<AtomicUsize>,
            get_tx_sigs: Arc<std::sync::Mutex<Vec<String>>>,
            tx0: Value,
            tx1: Value,
            tx2: Value,
            sig0: String,
            sig1: String,
            sig2: String,
        }

        let mock_state = MockState {
            gtfa_page2_attempts: Arc::new(AtomicUsize::new(0)),
            get_tx_sigs: Arc::new(std::sync::Mutex::new(Vec::new())),
            tx0: make_tx(&sig0, 0, "hello "),
            tx1: make_tx(&sig1, 1, "solana "),
            tx2: make_tx(&sig2, 2, "world"),
            sig0: sig0.clone(),
            sig1: sig1.clone(),
            sig2: sig2.clone(),
        };

        let app = Router::new()
            .route(
                "/helius-rpc.com",
                post(
                    |State(st): State<MockState>, axum::Json(body): axum::Json<Value>| async move {
                        let method = body
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        match method {
                            "getTransactionsForAddress" => {
                                let tok = body
                                    .pointer("/params/1/paginationToken")
                                    .and_then(Value::as_str);
                                match tok {
                                    None => (
                                        StatusCode::OK,
                                        axum::Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": 1,
                                            "result": {
                                                "data": [st.tx0],
                                                "paginationToken": "cursor-2"
                                            }
                                        })),
                                    ),
                                    Some("cursor-2") => {
                                        let n =
                                            st.gtfa_page2_attempts.fetch_add(1, Ordering::SeqCst);
                                        if n == 0 {
                                            return (
                                                StatusCode::SERVICE_UNAVAILABLE,
                                                axum::Json(json!({ "error": "503" })),
                                            );
                                        }
                                        // Return chunk 1 only so chunk 2 exercises the cached-sig-skipping fallback
                                        (
                                            StatusCode::OK,
                                            axum::Json(json!({
                                                "jsonrpc": "2.0",
                                                "id": 1,
                                                "result": {
                                                    "data": [st.tx1]
                                                }
                                            })),
                                        )
                                    }
                                    _ => (
                                        StatusCode::OK,
                                        axum::Json(json!({
                                            "jsonrpc": "2.0",
                                            "id": 1,
                                            "result": { "data": [] }
                                        })),
                                    ),
                                }
                            }
                            "getSignaturesForAddress" => (
                                StatusCode::OK,
                                axum::Json(json!({
                                    "jsonrpc": "2.0",
                                    "id": 1,
                                    "result": [
                                        { "signature": st.sig2, "err": Value::Null },
                                        { "signature": st.sig1, "err": Value::Null },
                                        { "signature": st.sig0, "err": Value::Null }
                                    ]
                                })),
                            ),
                            "getTransaction" => {
                                let sig = body
                                    .pointer("/params/0")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();
                                if let Ok(mut guard) = st.get_tx_sigs.lock() {
                                    guard.push(sig.clone());
                                }
                                let tx = if sig == st.sig2 {
                                    st.tx2
                                } else if sig == st.sig1 {
                                    st.tx1
                                } else {
                                    st.tx0
                                };
                                (
                                    StatusCode::OK,
                                    axum::Json(json!({
                                        "jsonrpc": "2.0",
                                        "id": 1,
                                        "result": tx
                                    })),
                                )
                            }
                            _ => (
                                StatusCode::OK,
                                axum::Json(
                                    json!({ "jsonrpc": "2.0", "id": 1, "result": Value::Null }),
                                ),
                            ),
                        }
                    },
                ),
            )
            .with_state(mock_state.clone());

        let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
            return;
        };
        let Ok(addr) = listener.local_addr() else {
            return;
        };
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir();
        let Ok(tmp) = tmp else {
            server_task.abort();
            return;
        };
        let metrics = Arc::new(crate::metrics::GatewayMetrics::default());
        let verified = Arc::new(crate::verified::VerifiedControllers::new(Arc::clone(
            &metrics,
        )));
        let Ok(cache) = crate::cache::CacheStore::open(
            tmp.path().to_path_buf(),
            64 * 1024 * 1024,
            Arc::clone(&metrics),
            Arc::clone(&verified),
        ) else {
            server_task.abort();
            return;
        };
        let cache = Arc::new(cache);
        let cfg = GatewayConfig {
            cache_dir: tmp.path().to_path_buf(),
            helius_enabled: true,
            solana_rpc_endpoints: vec![format!("http://{addr}/helius-rpc.com")],
            ..GatewayConfig::default()
        };
        let Ok(client) = ChainClient::new(cfg, Arc::clone(&cache), metrics, verified) else {
            server_task.abort();
            return;
        };

        let outcome = client
            .ensure_session_chunks_in_cache(&session, &writer, None)
            .await;
        assert!(matches!(outcome, ReadOutcome::Found(3)));

        // Page 2 had to retry once after 503 (2 attempts total) despite short page 1 (< 1000 items)
        assert_eq!(mock_state.gtfa_page2_attempts.load(Ordering::SeqCst), 2);
        // Chunks 0 and 1 were cached by gTFA, so fallback getTransaction MUST ONLY fetch sig2!
        let fetched = mock_state
            .get_tx_sigs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        assert_eq!(fetched, vec![sig2.clone()]);

        let cached_sigs = cache
            .present_session_chunk_sigs(&session, &writer)
            .unwrap_or_default();
        assert_eq!(cached_sigs.len(), 3);
        assert!(cached_sigs.contains(&sig0));
        assert!(cached_sigs.contains(&sig1));
        assert!(cached_sigs.contains(&sig2));

        server_task.abort();
    }
}
