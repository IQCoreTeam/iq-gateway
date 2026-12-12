use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::broadcast;

use crate::metrics::GatewayMetrics;

#[derive(Debug)]
struct HubInner {
    global_active: usize,
    per_table_active: HashMap<String, usize>,
    channels: HashMap<String, broadcast::Sender<String>>,
}

/// Bounded Server-Sent Events hub enforcing both per-table and global subscriber caps.
/// Returns `None` (HTTP 503) when either cap is reached, and releases slots via RAII.
pub struct SseHub {
    max_per_table: usize,
    max_global: usize,
    inner: Arc<Mutex<HubInner>>,
    metrics: Arc<GatewayMetrics>,
}

pub struct SseSubscription {
    table_key: String,
    rx: broadcast::Receiver<String>,
    inner: Arc<Mutex<HubInner>>,
    metrics: Arc<GatewayMetrics>,
}

impl SseSubscription {
    pub async fn recv(&mut self) -> Result<String, broadcast::error::RecvError> {
        self.rx.recv().await
    }
}

impl Drop for SseSubscription {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.global_active = guard.global_active.saturating_sub(1);
            let mut remove_table = false;
            if let Some(count) = guard.per_table_active.get_mut(&self.table_key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    remove_table = true;
                }
            }
            if remove_table {
                guard.per_table_active.remove(&self.table_key);
                guard.channels.remove(&self.table_key);
            }
            self.metrics.sse_connections_active.store(
                u64::try_from(guard.global_active).unwrap_or(0),
                Ordering::Relaxed,
            );
        }
    }
}

impl SseHub {
    pub fn new(max_per_table: usize, max_global: usize, metrics: Arc<GatewayMetrics>) -> Self {
        Self {
            max_per_table: max_per_table.max(1),
            max_global: max_global.max(1),
            inner: Arc::new(Mutex::new(HubInner {
                global_active: 0,
                per_table_active: HashMap::new(),
                channels: HashMap::new(),
            })),
            metrics,
        }
    }

    pub fn subscribe(&self, table_key: &str) -> Option<SseSubscription> {
        let mut guard = self.inner.lock().ok()?;
        let table_count = guard.per_table_active.get(table_key).copied().unwrap_or(0);
        if guard.global_active >= self.max_global || table_count >= self.max_per_table {
            self.metrics
                .sse_rejected_503_total
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }

        guard.global_active += 1;
        guard
            .per_table_active
            .insert(table_key.to_string(), table_count + 1);
        let sender = guard
            .channels
            .entry(table_key.to_string())
            .or_insert_with(|| broadcast::channel(64).0);
        let rx = sender.subscribe();

        self.metrics.sse_connections_active.store(
            u64::try_from(guard.global_active).unwrap_or(0),
            Ordering::Relaxed,
        );

        Some(SseSubscription {
            table_key: table_key.to_string(),
            rx,
            inner: Arc::clone(&self.inner),
            metrics: Arc::clone(&self.metrics),
        })
    }

    pub fn publish_row(&self, table_key: &str, row: &Value) {
        let Ok(guard) = self.inner.lock() else {
            return;
        };
        if let Some(tx) = guard.channels.get(table_key)
            && let Ok(payload) = serde_json::to_string(&serde_json::json!({ "row": row }))
        {
            let _ = tx.send(payload);
        }
    }

    pub fn active_counts(&self) -> (usize, usize) {
        let Ok(guard) = self.inner.lock() else {
            return (0, 0);
        };
        (guard.global_active, guard.per_table_active.len())
    }
}
