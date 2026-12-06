use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::HeaderValue;
use axum::middleware::Next;
use axum::response::Response;

#[derive(Debug, Default)]
pub struct GatewayMetrics {
    pub http_requests_total: AtomicU64,
    pub http_errors_5xx_total: AtomicU64,
    pub cache_hits_total: AtomicU64,
    pub cache_misses_total: AtomicU64,
    pub cache_negative_hits_total: AtomicU64,
    pub inflight_coalesced_total: AtomicU64,
    pub moderation_blocked_451_total: AtomicU64,
    pub rpc_calls_total: AtomicU64,
    pub rpc_errors_total: AtomicU64,
    pub snapshots_completed_total: AtomicU64,
    pub snapshots_failed_total: AtomicU64,
    pub sse_connections_active: AtomicU64,
    pub sse_rejected_503_total: AtomicU64,
    pub verified_transitions_total: AtomicU64,
    pub total_request_duration_us: AtomicU64,
}

impl GatewayMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn inc_verified_transition(&self) {
        self.verified_transitions_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn render_prometheus(&self, uptime_secs: u64, tracked_disk_bytes: u64, cached_entries: u64) -> String {
        let mut out = String::with_capacity(2048);
        let push_counter = |buf: &mut String, name: &str, help: &str, val: u64| {
            buf.push_str("# HELP ");
            buf.push_str(name);
            buf.push(' ');
            buf.push_str(help);
            buf.push('\n');
            buf.push_str("# TYPE ");
            buf.push_str(name);
            buf.push_str(" counter\n");
            buf.push_str(name);
            buf.push(' ');
            buf.push_str(&val.to_string());
            buf.push('\n');
        };
        let push_gauge = |buf: &mut String, name: &str, help: &str, val: u64| {
            buf.push_str("# HELP ");
            buf.push_str(name);
            buf.push(' ');
            buf.push_str(help);
            buf.push('\n');
            buf.push_str("# TYPE ");
            buf.push_str(name);
            buf.push_str(" gauge\n");
            buf.push_str(name);
            buf.push(' ');
            buf.push_str(&val.to_string());
            buf.push('\n');
        };

        push_gauge(
            &mut out,
            "iq_gateway_uptime_seconds",
            "Process uptime in seconds.",
            uptime_secs,
        );
        push_counter(
            &mut out,
            "iq_gateway_http_requests_total",
            "Total HTTP requests handled.",
            self.http_requests_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_http_errors_5xx_total",
            "Total HTTP 5xx responses.",
            self.http_errors_5xx_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_cache_hits_total",
            "Total cache hits across memory and disk tiers.",
            self.cache_hits_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_cache_misses_total",
            "Total cache misses triggering chain reads.",
            self.cache_misses_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_cache_negative_hits_total",
            "Total permanent-miss negative cache hits.",
            self.cache_negative_hits_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_inflight_coalesced_total",
            "Total concurrent requests coalesced onto an active single-flight leader.",
            self.inflight_coalesced_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_moderation_blocked_451_total",
            "Total HTTP 451 responses served for blocked content.",
            self.moderation_blocked_451_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_rpc_calls_total",
            "Total upstream Solana and EVM RPC requests issued.",
            self.rpc_calls_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_rpc_errors_total",
            "Total upstream RPC errors observed.",
            self.rpc_errors_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_snapshots_completed_total",
            "Total WAL-safe cache snapshots completed.",
            self.snapshots_completed_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_snapshots_failed_total",
            "Total WAL-safe cache snapshots aborted.",
            self.snapshots_failed_total.load(Ordering::Relaxed),
        );
        push_gauge(
            &mut out,
            "iq_gateway_sse_connections_active",
            "Currently open SSE table subscriptions.",
            self.sse_connections_active.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_sse_rejected_503_total",
            "Total SSE subscribe requests rejected due to connection caps.",
            self.sse_rejected_503_total.load(Ordering::Relaxed),
        );
        push_gauge(
            &mut out,
            "iq_gateway_cache_disk_bytes",
            "Tracked disk cache size in bytes.",
            tracked_disk_bytes,
        );
        push_gauge(
            &mut out,
            "iq_gateway_cache_entries",
            "Tracked disk cache entry count.",
            cached_entries,
        );
        push_counter(
            &mut out,
            "iq_gateway_verified_transitions_total",
            "Total Dafny-verified Vibestack state machine transitions executed at runtime.",
            self.verified_transitions_total.load(Ordering::Relaxed),
        );
        push_counter(
            &mut out,
            "iq_gateway_http_duration_microseconds_total",
            "Cumulative HTTP request handling time in microseconds.",
            self.total_request_duration_us.load(Ordering::Relaxed),
        );
        out
    }
}

pub async fn server_timing_middleware(
    State(metrics): State<Arc<GatewayMetrics>>,
    req: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let mut response = next.run(req).await;
    let elapsed = started.elapsed();
    let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    let dur_ms = (micros as f64) / 1000.0;

    metrics.http_requests_total.fetch_add(1, Ordering::Relaxed);
    metrics
        .total_request_duration_us
        .fetch_add(micros, Ordering::Relaxed);
    if response.status().is_server_error() {
        metrics.http_errors_5xx_total.fetch_add(1, Ordering::Relaxed);
    }

    let timing_header = format!("total;dur={dur_ms:.2}");
    if let Ok(value) = HeaderValue::from_str(&timing_header) {
        response.headers_mut().insert("server-timing", value);
    }
    response
}
