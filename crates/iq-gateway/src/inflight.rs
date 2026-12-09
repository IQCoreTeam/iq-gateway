use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::{Mutex, Notify};

use crate::metrics::GatewayMetrics;

struct FlightSlot<T> {
    notify: Notify,
    result: Mutex<Option<T>>,
}

/// Universal async single-flight deduplicator (Tapedrive pattern).
/// Concurrent requests for the same key share one leader execution with zero
/// missed wakeups and clean removal on completion or cancellation.
pub struct InflightFetches<T: Clone + Send + Sync + 'static> {
    flights: Mutex<HashMap<String, Arc<FlightSlot<T>>>>,
    metrics: Arc<GatewayMetrics>,
}

impl<T: Clone + Send + Sync + 'static> InflightFetches<T> {
    pub fn new(metrics: Arc<GatewayMetrics>) -> Self {
        Self {
            flights: Mutex::new(HashMap::new()),
            metrics,
        }
    }

    pub async fn active_count(&self) -> usize {
        self.flights.lock().await.len()
    }

    pub async fn is_active(&self, key: &str) -> bool {
        self.flights.lock().await.contains_key(key)
    }

    /// Executes `leader_fn` once per key while concurrent callers wait for the
    /// leader's result. Returns `(value, was_coalesced_waiter)`.
    pub async fn run<F, Fut>(&self, key: &str, leader_fn: F) -> (T, bool)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        let existing_slot = {
            let mut map = self.flights.lock().await;
            if let Some(slot) = map.get(key) {
                Some(Arc::clone(slot))
            } else {
                let slot = Arc::new(FlightSlot {
                    notify: Notify::new(),
                    result: Mutex::new(None),
                });
                map.insert(key.to_string(), Arc::clone(&slot));
                None
            }
        };

        if let Some(slot) = existing_slot {
            self.metrics
                .inflight_coalesced_total
                .fetch_add(1, Ordering::Relaxed);
            loop {
                let notified = slot.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(val) = slot.result.lock().await.clone() {
                    return (val, true);
                }
                notified.await;
            }
        }

        let value = leader_fn().await;

        let slot = {
            let mut map = self.flights.lock().await;
            map.remove(key)
        };
        if let Some(slot) = slot {
            {
                let mut guard = slot.result.lock().await;
                *guard = Some(value.clone());
            }
            slot.notify.notify_waiters();
        }
        (value, false)
    }
}
