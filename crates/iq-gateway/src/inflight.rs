use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::{Mutex, Notify};

use crate::metrics::GatewayMetrics;

#[derive(Clone)]
enum FlightOutcome<T> {
    Ready(T),
    Aborted,
}

struct FlightSlot<T> {
    notify: Notify,
    result: Mutex<Option<FlightOutcome<T>>>,
}

struct FlightCleanupGuard<T: Clone + Send + Sync + 'static> {
    flights: Arc<Mutex<HashMap<String, Arc<FlightSlot<T>>>>>,
    key: String,
    slot: Arc<FlightSlot<T>>,
    armed: bool,
}

impl<T: Clone + Send + Sync + 'static> Drop for FlightCleanupGuard<T> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let flights = Arc::clone(&self.flights);
        let key = std::mem::take(&mut self.key);
        let slot = Arc::clone(&self.slot);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                {
                    let mut map = flights.lock().await;
                    map.remove(&key);
                }
                {
                    let mut guard = slot.result.lock().await;
                    if guard.is_none() {
                        *guard = Some(FlightOutcome::Aborted);
                    }
                }
                slot.notify.notify_waiters();
            });
        }
    }
}

/// Universal async single-flight deduplicator (Tapedrive pattern).
/// Concurrent requests for the same key share one detached leader execution
/// with zero missed wakeups, surviving client disconnects without wedging the
/// slot and cleaning up cleanly on completion or panic.
pub struct InflightFetches<T: Clone + Send + Sync + 'static> {
    flights: Arc<Mutex<HashMap<String, Arc<FlightSlot<T>>>>>,
    metrics: Arc<GatewayMetrics>,
}

impl<T: Clone + Send + Sync + 'static> InflightFetches<T> {
    pub fn new(metrics: Arc<GatewayMetrics>) -> Self {
        Self {
            flights: Arc::new(Mutex::new(HashMap::new())),
            metrics,
        }
    }

    pub async fn active_count(&self) -> usize {
        self.flights.lock().await.len()
    }

    pub async fn is_active(&self, key: &str) -> bool {
        self.flights.lock().await.contains_key(key)
    }

    /// Executes `leader_fn` once per key in a detached task while callers await
    /// the leader's result. If a caller drops its future (e.g. HTTP/CDN timeout),
    /// the leader keeps running to completion and cleans up the slot cleanly.
    /// Returns `(value, was_coalesced_waiter)`.
    pub async fn run<F, Fut>(&self, key: &str, leader_fn: F) -> (T, bool)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T> + Send + 'static,
    {
        let (slot, was_coalesced) = {
            let mut map = self.flights.lock().await;
            if let Some(slot) = map.get(key) {
                (Arc::clone(slot), true)
            } else {
                let slot = Arc::new(FlightSlot {
                    notify: Notify::new(),
                    result: Mutex::new(None),
                });
                map.insert(key.to_string(), Arc::clone(&slot));
                let fut = leader_fn();
                let flights = Arc::clone(&self.flights);
                let key_owned = key.to_string();
                let slot_bg = Arc::clone(&slot);
                tokio::spawn(async move {
                    let mut guard = FlightCleanupGuard {
                        flights: Arc::clone(&flights),
                        key: key_owned.clone(),
                        slot: Arc::clone(&slot_bg),
                        armed: true,
                    };
                    let value = fut.await;
                    {
                        let mut map = flights.lock().await;
                        map.remove(&key_owned);
                    }
                    {
                        let mut res = slot_bg.result.lock().await;
                        *res = Some(FlightOutcome::Ready(value));
                    }
                    guard.armed = false;
                    slot_bg.notify.notify_waiters();
                });
                (slot, false)
            }
        };

        if was_coalesced {
            self.metrics
                .inflight_coalesced_total
                .fetch_add(1, Ordering::Relaxed);
        }

        loop {
            let notified = slot.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(outcome) = slot.result.lock().await.clone() {
                match outcome {
                    FlightOutcome::Ready(val) => return (val, was_coalesced),
                    FlightOutcome::Aborted => panic!("inflight leader task aborted for key '{key}'"),
                }
            }
            notified.await;
        }
    }
}
