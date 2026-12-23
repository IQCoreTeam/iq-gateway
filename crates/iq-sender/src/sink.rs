use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::tx_filter::{ChunkStageStore, PostChunkPayload};

pub const HANDOFF_MAX_BATCH: usize = 256;
pub const HANDOFF_MAX_BODY_BYTES: usize = 512 * 1024;
const HANDOFF_TARGET_BODY_BYTES: usize = HANDOFF_MAX_BODY_BYTES - 4096;
const HANDOFF_JSON_WRAPPER_BYTES: usize = 32;
const HANDOFF_JSON_ENTRY_OVERHEAD_BYTES: usize = 40;
const HANDOFF_QUEUE_CAPACITY: usize = 4096;
const HANDOFF_HTTP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct StageableChunk {
    pub signature: String,
    pub raw_tx: Bytes,
    pub post_chunk: PostChunkPayload,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StageBatchStats {
    pub staged: usize,
    pub quota_drops: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StageSinkHealth {
    pub stage_enabled: bool,
    pub staged_files: usize,
    pub staged_bytes: u64,
    pub handoff_enabled: bool,
    pub handoff_enqueued: u64,
    pub handoff_sent: u64,
    pub handoff_dropped: u64,
    pub handoff_errors: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffTxPayload {
    pub signature: String,
    pub raw_tx: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffBatchPayload {
    pub transactions: Vec<HandoffTxPayload>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HandoffResponsePayload {
    pub accepted: usize,
    pub staged: usize,
    pub unconfirmed: usize,
    pub rejected: usize,
    pub rpc_calls: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unconfirmed_signatures: Vec<String>,
}

/// Decouples verified `post_chunk` staging/handoff from the QUIC TPU relay.
///
/// `iq-gateway` plugs in `ChunkStageStore` directly for zero-network disk staging, while
/// standalone `iq-sender` plugs in `RemoteHandoffSink` to POST verified `(signature, rawTx)`
/// batches asynchronously to `iq-gateway`'s `POST /tpu/handoff`.
pub trait StageSink: Send + Sync {
    fn on_verified_batch(&self, items: &[StageableChunk]) -> StageBatchStats;

    fn is_blocking(&self) -> bool {
        false
    }

    fn health(&self) -> StageSinkHealth {
        StageSinkHealth::default()
    }

    fn shutdown(&self) {}
}

impl StageSink for ChunkStageStore {
    fn on_verified_batch(&self, items: &[StageableChunk]) -> StageBatchStats {
        let mut stats = StageBatchStats::default();
        for item in items {
            match self.stage_tx(&item.post_chunk, &item.raw_tx) {
                Ok(true) => stats.staged += 1,
                Ok(false) => stats.quota_drops += 1,
                Err(e) => {
                    tracing::warn!(
                        "failed staging chunk {}/{}: {e}",
                        item.post_chunk.session_pda_bs58,
                        item.post_chunk.index
                    );
                }
            }
        }
        stats
    }

    fn is_blocking(&self) -> bool {
        true
    }

    fn health(&self) -> StageSinkHealth {
        let (staged_files, staged_bytes) = self.tracked_counts();
        StageSinkHealth {
            stage_enabled: true,
            staged_files,
            staged_bytes,
            ..StageSinkHealth::default()
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct HandoffRetryTiming {
    pub initial_delay: Duration,
    pub retry_backoff: Duration,
    pub max_attempts: u8,
}

impl Default for HandoffRetryTiming {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(800),
            retry_backoff: Duration::from_millis(1000),
            max_attempts: 4,
        }
    }
}

#[derive(Default)]
struct HandoffCounters {
    enqueued: AtomicU64,
    sent: AtomicU64,
    dropped: AtomicU64,
    errors: AtomicU64,
}

struct PendingHandoffItem {
    signature: String,
    raw_tx: Bytes,
    ready_at: Instant,
    attempts: u8,
}

fn estimated_entry_json_bytes(signature: &str, raw_tx_len: usize) -> usize {
    HANDOFF_JSON_ENTRY_OVERHEAD_BYTES
        .saturating_add(signature.len())
        .saturating_add(raw_tx_len.div_ceil(3).saturating_mul(4))
}

fn pop_ready_batch(
    pending: &mut VecDeque<PendingHandoffItem>,
    now: Instant,
    ignore_ready_at: bool,
) -> Vec<PendingHandoffItem> {
    let mut batch = Vec::new();
    let mut deferred = VecDeque::with_capacity(pending.len());
    let mut estimated_bytes = HANDOFF_JSON_WRAPPER_BYTES;

    while let Some(item) = pending.pop_front() {
        let ready = ignore_ready_at || item.ready_at <= now;
        if ready && batch.len() < HANDOFF_MAX_BATCH {
            let entry_bytes = estimated_entry_json_bytes(&item.signature, item.raw_tx.len());
            if batch.is_empty()
                || estimated_bytes.saturating_add(entry_bytes) <= HANDOFF_TARGET_BODY_BYTES
            {
                estimated_bytes = estimated_bytes.saturating_add(entry_bytes);
                batch.push(item);
                continue;
            }
        }
        deferred.push_back(item);
    }

    *pending = deferred;
    batch
}

enum PostBatchOutcome {
    Ok(HandoffResponsePayload),
    TransientError,
    PermanentError,
}

/// Non-blocking bounded async handoff sink that waits for Solana confirmation, splits
/// batches within both `HANDOFF_MAX_BATCH` (256) and `HANDOFF_MAX_BODY_BYTES` (512 KiB),
/// retries unconfirmed or transiently failed items with bounded backoff, and never blocks
/// `sendTransaction` responses.
pub struct RemoteHandoffSink {
    tx: mpsc::Sender<(String, Bytes)>,
    counters: Arc<HandoffCounters>,
    shutdown_tx: watch::Sender<bool>,
}

impl RemoteHandoffSink {
    pub fn new(handoff_url: String, bearer_token: Option<String>) -> Result<Arc<Self>, String> {
        Self::with_timing(handoff_url, bearer_token, HandoffRetryTiming::default())
    }

    pub fn with_timing(
        handoff_url: String,
        bearer_token: Option<String>,
        timing: HandoffRetryTiming,
    ) -> Result<Arc<Self>, String> {
        let http = reqwest::Client::builder()
            .timeout(HANDOFF_HTTP_TIMEOUT)
            .build()
            .map_err(|e| format!("build remote handoff HTTP client: {e}"))?;

        let (tx, mut rx) = mpsc::channel::<(String, Bytes)>(HANDOFF_QUEUE_CAPACITY);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let counters = Arc::new(HandoffCounters::default());
        let bg_counters = Arc::clone(&counters);
        let max_attempts = timing.max_attempts.max(1);

        tokio::spawn(async move {
            let mut pending: VecDeque<PendingHandoffItem> = VecDeque::new();
            let push_incoming = |pending: &mut VecDeque<PendingHandoffItem>,
                                 sig: String,
                                 raw: Bytes,
                                 now: Instant| {
                if pending.len() >= HANDOFF_QUEUE_CAPACITY {
                    bg_counters.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                pending.push_back(PendingHandoffItem {
                    signature: sig,
                    raw_tx: raw,
                    ready_at: now + timing.initial_delay,
                    attempts: 0,
                });
            };

            loop {
                if *shutdown_rx.borrow() {
                    break;
                }

                let now = Instant::now();
                while let Ok((sig, raw)) = rx.try_recv() {
                    push_incoming(&mut pending, sig, raw, now);
                }

                let earliest_ready = pending.iter().map(|i| i.ready_at).min();
                let Some(next_ready) = earliest_ready else {
                    tokio::select! {
                        biased;
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                        maybe = rx.recv() => match maybe {
                            Some((sig, raw)) => push_incoming(&mut pending, sig, raw, Instant::now()),
                            None => break,
                        }
                    }
                    continue;
                };

                if next_ready > Instant::now() {
                    tokio::select! {
                        biased;
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                        maybe = rx.recv() => match maybe {
                            Some((sig, raw)) => push_incoming(&mut pending, sig, raw, Instant::now()),
                            None => break,
                        },
                        _ = tokio::time::sleep_until(next_ready) => {}
                    }
                    continue;
                }

                let batch = pop_ready_batch(&mut pending, Instant::now(), false);
                if batch.is_empty() {
                    continue;
                }

                match post_handoff_batch(&http, &handoff_url, bearer_token.as_deref(), &batch).await
                {
                    PostBatchOutcome::Ok(resp) => {
                        let unconfirmed_set: HashSet<&str> = resp
                            .unconfirmed_signatures
                            .iter()
                            .map(String::as_str)
                            .collect();
                        let mut delivered = 0u64;
                        let retry_now = Instant::now();
                        for mut item in batch {
                            let still_unconfirmed = if !unconfirmed_set.is_empty() {
                                unconfirmed_set.contains(item.signature.as_str())
                            } else {
                                resp.unconfirmed > 0 && resp.accepted == 0 && resp.rejected == 0
                            };
                            if still_unconfirmed {
                                item.attempts = item.attempts.saturating_add(1);
                                if item.attempts < max_attempts
                                    && pending.len() < HANDOFF_QUEUE_CAPACITY
                                {
                                    let backoff = timing
                                        .retry_backoff
                                        .saturating_mul(u32::from(item.attempts));
                                    item.ready_at = retry_now + backoff;
                                    pending.push_back(item);
                                } else {
                                    bg_counters.dropped.fetch_add(1, Ordering::Relaxed);
                                }
                            } else {
                                delivered += 1;
                            }
                        }
                        if delivered > 0 {
                            bg_counters.sent.fetch_add(delivered, Ordering::Relaxed);
                        }
                    }
                    PostBatchOutcome::TransientError => {
                        bg_counters.errors.fetch_add(1, Ordering::Relaxed);
                        let retry_now = Instant::now();
                        for mut item in batch {
                            item.attempts = item.attempts.saturating_add(1);
                            if item.attempts < max_attempts
                                && pending.len() < HANDOFF_QUEUE_CAPACITY
                            {
                                let backoff = timing
                                    .retry_backoff
                                    .saturating_mul(u32::from(item.attempts));
                                item.ready_at = retry_now + backoff;
                                pending.push_back(item);
                            } else {
                                bg_counters.dropped.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    PostBatchOutcome::PermanentError => {
                        bg_counters.errors.fetch_add(1, Ordering::Relaxed);
                        bg_counters
                            .dropped
                            .fetch_add(u64::try_from(batch.len()).unwrap_or(0), Ordering::Relaxed);
                    }
                }
            }

            // Final best-effort bounded drain on shutdown without sleeping.
            let flush_now = Instant::now();
            while let Ok((sig, raw)) = rx.try_recv() {
                push_incoming(&mut pending, sig, raw, flush_now);
            }
            while !pending.is_empty() {
                let batch = pop_ready_batch(&mut pending, flush_now, true);
                if batch.is_empty() {
                    break;
                }
                match post_handoff_batch(&http, &handoff_url, bearer_token.as_deref(), &batch).await
                {
                    PostBatchOutcome::Ok(resp) => {
                        let delivered = batch.len().saturating_sub(resp.unconfirmed);
                        if delivered > 0 {
                            bg_counters.sent.fetch_add(
                                u64::try_from(delivered).unwrap_or(0),
                                Ordering::Relaxed,
                            );
                        }
                        if resp.unconfirmed > 0 {
                            bg_counters.dropped.fetch_add(
                                u64::try_from(resp.unconfirmed).unwrap_or(0),
                                Ordering::Relaxed,
                            );
                        }
                    }
                    PostBatchOutcome::TransientError | PostBatchOutcome::PermanentError => {
                        bg_counters.errors.fetch_add(1, Ordering::Relaxed);
                        bg_counters
                            .dropped
                            .fetch_add(u64::try_from(batch.len()).unwrap_or(0), Ordering::Relaxed);
                    }
                }
            }
        });

        Ok(Arc::new(Self {
            tx,
            counters,
            shutdown_tx,
        }))
    }
}

async fn post_handoff_batch(
    http: &reqwest::Client,
    handoff_url: &str,
    bearer_token: Option<&str>,
    batch: &[PendingHandoffItem],
) -> PostBatchOutcome {
    let payload = HandoffBatchPayload {
        transactions: batch
            .iter()
            .map(|item| HandoffTxPayload {
                signature: item.signature.clone(),
                raw_tx: BASE64_STD.encode(&item.raw_tx),
            })
            .collect(),
    };
    let mut req = http.post(handoff_url).json(&payload);
    if let Some(tok) = bearer_token {
        req = req.bearer_auth(tok);
    }
    match req.send().await {
        Ok(resp) if resp.status().is_success() => {
            let parsed = resp
                .json::<HandoffResponsePayload>()
                .await
                .unwrap_or_default();
            PostBatchOutcome::Ok(parsed)
        }
        Ok(resp) => {
            let status = resp.status();
            tracing::warn!("remote handoff POST to {handoff_url} returned HTTP {status}");
            if status.as_u16() == 429 || status.is_server_error() {
                PostBatchOutcome::TransientError
            } else {
                PostBatchOutcome::PermanentError
            }
        }
        Err(e) => {
            tracing::warn!("remote handoff POST to {handoff_url} failed: {e}");
            PostBatchOutcome::TransientError
        }
    }
}

impl StageSink for RemoteHandoffSink {
    fn on_verified_batch(&self, items: &[StageableChunk]) -> StageBatchStats {
        for item in items {
            match self
                .tx
                .try_send((item.signature.clone(), item.raw_tx.clone()))
            {
                Ok(()) => {
                    self.counters.enqueued.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        StageBatchStats::default()
    }

    fn health(&self) -> StageSinkHealth {
        StageSinkHealth {
            handoff_enabled: true,
            handoff_enqueued: self.counters.enqueued.load(Ordering::Relaxed),
            handoff_sent: self.counters.sent.load(Ordering::Relaxed),
            handoff_dropped: self.counters.dropped.load(Ordering::Relaxed),
            handoff_errors: self.counters.errors.load(Ordering::Relaxed),
            ..StageSinkHealth::default()
        }
    }

    fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}
