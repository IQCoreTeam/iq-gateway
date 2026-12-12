use std::sync::Arc;

use iq_gateway_rust_gen::cache_lifecycle::{
    CacheActor, CacheLifecycleState, EntryKind, ModerationStatus, SnapshotPhase, SnapshotRequest,
    ValidSnapshotRequest,
};
use iq_gateway_rust_gen::cache_lifecycle_machine;
use iq_gateway_rust_gen::notify_and_index::{
    ChainRowProof, IngestChain, NotifyAndIndexState, NotifyDecision, NotifyPayloadMeta,
    max_notify_body_bytes, page_limit, valid_chain_row_proof, valid_notify_payload,
};
use iq_gateway_rust_gen::notify_and_index_machine;
use iq_gateway_rust_gen::site_routing::{
    ByteRangeSpec, CachePolicy, ContentKind, CspPolicy, HostClass, PathClass, ProtoHeader,
    RangeOutcome, RouteTarget, SiteRoutingState, valid_byte_range,
};
use iq_gateway_rust_gen::site_routing_machine;
use iq_gateway_rust_gen::txv1_read::{
    CacheWriteDisposition, ChainKind, EvmCallKind, GateCheckResult, LookupResolution, ReadPhase,
    SplGateSpec, TxExecOutcome, Txv1ReadState, evm_data_arg_index, evm_on_chain_path_arg_index,
    valid_spl_gate,
};
use iq_gateway_rust_gen::txv1_read_machine;
use serde::Serialize;

use crate::auth::{AdminOperatorSender, PublicReaderSender, public_reader};
use crate::config::MAX_NOTIFY_BODY_BYTES_HTTP;
use crate::metrics::GatewayMetrics;

const SAFE_INT_MOD: u128 = 1_u128 << 53;

#[derive(Debug, Clone, Serialize)]
pub struct VerifiedRuntimeSnapshot {
    pub snapshot_phase: SnapshotPhase,
    pub active_snapshots: i64,
    pub raw_wal_copy_used: bool,
    pub cache_rpc_calls_issued: i64,
    pub durable_index_rows: i64,
    pub notify_indexed_count: i64,
    pub notify_unverified_writes: i64,
    pub notify_body_row_trusted: bool,
    pub transitions_executed: u64,
}

/// Live runtime bridge driving all 4 Dafny-verified Vibestack Rust state machines
/// generated in `iq_gateway_rust_gen`:
/// 1. `txv1_read_machine` (Solana/EVM chunk walk, ALT checks, BigInt SPL gates, fail-closed outcomes)
/// 2. `cache_lifecycle_machine` (single-flight, 451 denial, WAL-safe snapshot lock & cleanup)
/// 3. `site_routing_machine` (host/path routing, /.well-known reservation, Manifest v2, Range 206/416, SVG CSP, proto allowlist)
/// 4. `notify_and_index_machine` (body-size 413 guard, fail-closed chain proof, cursor preservation)
pub struct VerifiedControllers {
    cache_machine: cache_lifecycle_machine::Machine,
    notify_machine: notify_and_index_machine::Machine,
    metrics: Arc<GatewayMetrics>,
}

impl VerifiedControllers {
    pub fn new(metrics: Arc<GatewayMetrics>) -> Self {
        Self {
            cache_machine: cache_lifecycle_machine::Machine::new(),
            notify_machine: notify_and_index_machine::Machine::new(),
            metrics,
        }
    }

    pub fn snapshot(&self) -> VerifiedRuntimeSnapshot {
        let cache = self
            .cache_machine
            .get()
            .unwrap_or_else(|_| iq_gateway_rust_gen::cache_lifecycle::initial());
        let notify = self
            .notify_machine
            .get()
            .unwrap_or_else(|_| iq_gateway_rust_gen::notify_and_index::initial());
        VerifiedRuntimeSnapshot {
            snapshot_phase: cache.snapshot_phase,
            active_snapshots: cache.active_snapshots,
            raw_wal_copy_used: cache.raw_wal_copy_used,
            cache_rpc_calls_issued: cache.rpc_calls_issued,
            durable_index_rows: cache.durable_index_rows,
            notify_indexed_count: notify.indexed_count,
            notify_unverified_writes: notify.unverified_writes,
            notify_body_row_trusted: notify.body_row_trusted,
            transitions_executed: self
                .metrics
                .verified_transitions_total
                .load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    // ---- 1. txv1_read_machine: per-request on-chain read & gate verifier ----

    pub fn verify_solana_read_walk(
        &self,
        total_chunks: i64,
        is_versioned_v0: bool,
        alt_lookups_provided: bool,
        outcomes: &[TxExecOutcome],
    ) -> Result<Txv1ReadState, &'static str> {
        let machine = txv1_read_machine::Machine::new();
        machine
            .send_resolve_table_root(ChainKind::ChainSolana, total_chunks.max(1))
            .map_err(|_| "resolve_table_root rejected")?;
        self.metrics.inc_verified_transition();

        if is_versioned_v0 && !alt_lookups_provided {
            let aborted = machine
                .send_abort_missing_alt()
                .map_err(|_| "abort_missing_alt rejected")?;
            self.metrics.inc_verified_transition();
            return Ok(aborted);
        }

        machine
            .send_begin_chunk_walk(is_versioned_v0, alt_lookups_provided, EvmCallKind::EvmNone)
            .map_err(|_| "begin_chunk_walk rejected")?;
        self.metrics.inc_verified_transition();

        let mut latest = machine.get().map_err(|_| "txv1 state poisoned")?;
        for &outcome in outcomes {
            if latest.phase != ReadPhase::ReadWalkingChain {
                break;
            }
            latest = machine
                .send_walk_next_chunk(outcome)
                .map_err(|_| "walk_next_chunk rejected")?;
            self.metrics.inc_verified_transition();
        }
        Ok(latest)
    }

    pub fn verify_evm_read_walk(
        &self,
        total_chunks: i64,
        fn_kind: EvmCallKind,
        outcomes: &[TxExecOutcome],
    ) -> Result<(Txv1ReadState, i64, i64), &'static str> {
        let path_idx = evm_on_chain_path_arg_index(fn_kind);
        let data_idx = evm_data_arg_index(fn_kind);
        if path_idx < 2 || data_idx != path_idx + 1 {
            return Err("unrecognized EVM code-in ABI function");
        }
        let machine = txv1_read_machine::Machine::new();
        machine
            .send_resolve_table_root(ChainKind::ChainEvm, total_chunks.max(1))
            .map_err(|_| "resolve_table_root rejected")?;
        self.metrics.inc_verified_transition();
        machine
            .send_begin_chunk_walk(false, false, fn_kind)
            .map_err(|_| "begin_chunk_walk rejected")?;
        self.metrics.inc_verified_transition();

        let mut latest = machine.get().map_err(|_| "txv1 state poisoned")?;
        for &outcome in outcomes {
            if latest.phase != ReadPhase::ReadWalkingChain {
                break;
            }
            latest = machine
                .send_walk_next_chunk(outcome)
                .map_err(|_| "walk_next_chunk rejected")?;
            self.metrics.inc_verified_transition();
        }
        Ok((latest, path_idx, data_idx))
    }

    /// Evaluates a token gate threshold and balance using 128-bit arithmetic split
    /// across `(hi, lo)` limbs in the verified `txv1_read_machine`.
    pub fn verify_bigint_token_gate(
        &self,
        threshold: u128,
        balance: u128,
    ) -> Result<GateCheckResult, &'static str> {
        let (amt_hi, amt_lo) = split_u128_safe_limbs(threshold);
        let (bal_hi, bal_lo) = split_u128_safe_limbs(balance);
        let spec = SplGateSpec {
            has_mint: true,
            amount_raw_lo: amt_lo,
            amount_raw_hi: amt_hi,
            use_big_int_compare: true,
        };
        if !valid_spl_gate(&spec) {
            return Err("invalid gate spec");
        }
        let machine = txv1_read_machine::Machine::new();
        machine
            .send_resolve_table_root(ChainKind::ChainSolana, 1)
            .map_err(|_| "resolve_table_root rejected")?;
        self.metrics.inc_verified_transition();
        let state = machine
            .send_verify_spl_gate(amt_hi, amt_lo, bal_hi, bal_lo, true)
            .map_err(|_| "verify_spl_gate rejected")?;
        self.metrics.inc_verified_transition();
        Ok(state.gate_result)
    }

    // ---- 2. cache_lifecycle_machine: moderation, single-flight, and WAL-safe snapshot lock ----

    pub fn try_begin_snapshot(
        &self,
        admin: &AdminOperatorSender,
        busy_timeout_ms: i64,
    ) -> Result<CacheLifecycleState, &'static str> {
        let req = SnapshotRequest {
            actor: CacheActor::AdminOperator,
            has_valid_bearer: true,
            busy_timeout_ms,
        };
        let valid_req = ValidSnapshotRequest::try_from(req)
            .map_err(|_| "snapshot request failed ValidSnapshotRequest check")?;
        let state = self
            .cache_machine
            .send_begin_snapshot(
                admin,
                valid_req.as_inner().has_valid_bearer,
                valid_req.as_inner().busy_timeout_ms,
            )
            .map_err(|_| "snapshot already in progress")?;
        self.metrics.inc_verified_transition();
        Ok(state)
    }

    pub fn mark_snapshot_streaming(
        &self,
        admin: &AdminOperatorSender,
    ) -> Result<CacheLifecycleState, &'static str> {
        let state = self
            .cache_machine
            .send_stream_snapshot_tar(admin)
            .map_err(|_| "cannot stream snapshot tar from current phase")?;
        self.metrics.inc_verified_transition();
        Ok(state)
    }

    pub fn complete_snapshot(
        &self,
        admin: &AdminOperatorSender,
    ) -> Result<CacheLifecycleState, &'static str> {
        let state = self
            .cache_machine
            .send_complete_snapshot(admin)
            .map_err(|_| "cannot complete snapshot from current phase")?;
        self.metrics.inc_verified_transition();
        Ok(state)
    }

    pub fn abort_snapshot_vacuum_failure(
        &self,
        admin: &AdminOperatorSender,
    ) -> Result<CacheLifecycleState, &'static str> {
        let aborted = self
            .cache_machine
            .send_abort_vacuum_failure(admin)
            .map_err(|_| "cannot abort vacuum from current phase")?;
        self.metrics.inc_verified_transition();
        let _ = self.cache_machine.send_clear_aborted_snapshot(admin);
        self.metrics.inc_verified_transition();
        Ok(aborted)
    }

    /// Runs a fresh per-key cache lifecycle check proving writeUnlessDenied,
    /// single-flight coalescing, and admin-only 451 denial.
    pub fn verify_key_single_flight_write(
        &self,
        reader: &PublicReaderSender,
        waiters: usize,
        kind: EntryKind,
        denied: bool,
        admin_if_denied: Option<&AdminOperatorSender>,
        blob_units: i64,
    ) -> Result<CacheLifecycleState, &'static str> {
        let key_machine = cache_lifecycle_machine::Machine::new();
        key_machine
            .send_start_single_flight(reader)
            .map_err(|_| "start_single_flight rejected")?;
        self.metrics.inc_verified_transition();

        for _ in 0..waiters.min(16) {
            key_machine
                .send_coalesce_waiter(reader)
                .map_err(|_| "coalesce_waiter rejected")?;
            self.metrics.inc_verified_transition();
        }

        if denied {
            if let Some(admin) = admin_if_denied {
                key_machine
                    .send_deny_content451(admin)
                    .map_err(|_| "deny_content451 rejected")?;
                self.metrics.inc_verified_transition();
            }
            let state = key_machine
                .send_abort_single_flight(reader)
                .map_err(|_| "abort_single_flight rejected")?;
            self.metrics.inc_verified_transition();
            return Ok(state);
        }

        let bounded_units = blob_units.clamp(
            1,
            iq_gateway_rust_gen::cache_lifecycle::prune_watermark_units(),
        );
        let state = key_machine
            .send_complete_single_flight_write(reader, kind, bounded_units)
            .map_err(|_| "complete_single_flight_write rejected")?;
        self.metrics.inc_verified_transition();
        Ok(state)
    }

    pub fn verify_admin_deny_451(
        &self,
        admin: &AdminOperatorSender,
    ) -> Result<CacheLifecycleState, &'static str> {
        let key_machine = cache_lifecycle_machine::Machine::new();
        let state = key_machine
            .send_deny_content451(admin)
            .map_err(|_| "deny_content451 rejected")?;
        self.metrics.inc_verified_transition();
        Ok(state)
    }

    pub fn record_durable_index_row(&self) {
        let reader = public_reader();
        if self.cache_machine.send_record_durable_row(&reader).is_ok() {
            self.metrics.inc_verified_transition();
        }
    }
}

// ---- 3. site_routing_machine: host/path routing, Manifest v2, Range 206/416, SVG CSP, proto allowlist ----

#[derive(Debug, Clone, Copy)]
pub struct SiteRequestDecisionInput {
    pub host: HostClass,
    pub path: PathClass,
    pub manifest_ver: i64,
    pub direct_found: bool,
    pub spa_fallback: bool,
    pub version_query: bool,
    pub kind: ContentKind,
    pub range: Option<(i64, i64)>,
    pub asset_size: i64,
}

impl VerifiedControllers {
    pub fn evaluate_site_request(
        &self,
        input: SiteRequestDecisionInput,
    ) -> Result<SiteRoutingState, &'static str> {
        let machine = site_routing_machine::Machine::new();
        let routed = machine
            .send_route_request(input.host, input.path)
            .map_err(|_| "route_request rejected")?;
        self.metrics.inc_verified_transition();

        if routed.route_target != RouteTarget::TargetTenantSite {
            return Ok(routed);
        }

        let resolved = machine
            .send_resolve_manifest(
                input.manifest_ver,
                input.direct_found,
                input.spa_fallback,
                input.version_query,
            )
            .map_err(|_| "resolve_manifest rejected")?;
        self.metrics.inc_verified_transition();

        if !resolved.manifest_resolved {
            return Ok(resolved);
        }

        let (want_range, start, end) = match input.range {
            Some((s, e)) => (true, s, e),
            None => (false, 0, 0),
        };
        let served = machine
            .send_serve_site_file(input.kind, want_range, start, end, input.asset_size)
            .map_err(|_| "serve_site_file rejected")?;
        self.metrics.inc_verified_transition();
        Ok(served)
    }

    pub fn evaluate_well_known_route(
        &self,
        host: HostClass,
    ) -> Result<SiteRoutingState, &'static str> {
        let machine = site_routing_machine::Machine::new();
        let routed = machine
            .send_route_request(host, PathClass::PathWellKnown)
            .map_err(|_| "well-known route rejected")?;
        self.metrics.inc_verified_transition();
        Ok(routed)
    }

    pub fn evaluate_gateway_image(&self, is_svg: bool) -> Result<SiteRoutingState, &'static str> {
        let machine = site_routing_machine::Machine::new();
        machine
            .send_route_request(HostClass::HostGatewayApex, PathClass::PathReservedApi)
            .map_err(|_| "route_request rejected")?;
        self.metrics.inc_verified_transition();
        let kind = if is_svg {
            ContentKind::ContentSvg
        } else {
            ContentKind::ContentRasterImage
        };
        let served = machine
            .send_serve_gateway_image(kind)
            .map_err(|_| "serve_gateway_image rejected")?;
        self.metrics.inc_verified_transition();
        Ok(served)
    }

    pub fn evaluate_view_console(
        &self,
        raw_proto: Option<&str>,
    ) -> Result<(SiteRoutingState, &'static str), &'static str> {
        let proto_header = match raw_proto.map(str::trim) {
            None | Some("") | Some("https") => ProtoHeader::ProtoHttps,
            Some("http") => ProtoHeader::ProtoHttp,
            Some(_) => ProtoHeader::ProtoInjectedPayload,
        };
        let machine = site_routing_machine::Machine::new();
        machine
            .send_route_request(HostClass::HostGatewayApex, PathClass::PathReservedApi)
            .map_err(|_| "route_request rejected")?;
        self.metrics.inc_verified_transition();
        let served = machine
            .send_serve_view_console(proto_header)
            .map_err(|_| "serve_view_console rejected")?;
        self.metrics.inc_verified_transition();
        let safe_proto = match served.effective_proto {
            ProtoHeader::ProtoHttp => "http",
            ProtoHeader::ProtoHttps | ProtoHeader::ProtoInjectedPayload => "https",
        };
        Ok((served, safe_proto))
    }

    pub fn check_byte_range(&self, start: i64, end: i64, asset_size: i64) -> bool {
        valid_byte_range(&ByteRangeSpec {
            range_start: start,
            range_end: end,
            asset_size,
        })
    }

    // ---- 4. notify_and_index_machine: 413 body cap, fail-closed chain verification, cursor integrity ----

    /// Maps the HTTP 64 KiB body cap onto the formal spec's `max_notify_body_bytes()` boundary:
    /// bodies strictly above `MAX_NOTIFY_BODY_BYTES_HTTP` map to `max_notify_body_bytes() + 1`
    /// (guaranteeing `413`), while within-cap bodies map cleanly into `[0, max_notify_body_bytes()]`.
    fn map_notify_body_bytes(actual_len: usize) -> i64 {
        let spec_max = max_notify_body_bytes();
        if actual_len > MAX_NOTIFY_BODY_BYTES_HTTP {
            spec_max.saturating_add(1)
        } else {
            i64::try_from(actual_len).unwrap_or(spec_max).min(spec_max)
        }
    }

    pub fn evaluate_notify_oversize(
        &self,
        actual_len: usize,
    ) -> Result<NotifyAndIndexState, &'static str> {
        let mapped = Self::map_notify_body_bytes(actual_len);
        let state = self
            .notify_machine
            .send_reject_oversize_notify(mapped)
            .map_err(|_| "reject_oversize_notify rejected")?;
        self.metrics.inc_verified_transition();
        Ok(state)
    }

    pub fn evaluate_notify_malformed(
        &self,
        actual_len: usize,
    ) -> Result<NotifyAndIndexState, &'static str> {
        let mapped = Self::map_notify_body_bytes(actual_len);
        let state = self
            .notify_machine
            .send_reject_malformed_notify(mapped)
            .map_err(|_| "reject_malformed_notify rejected")?;
        self.metrics.inc_verified_transition();
        Ok(state)
    }

    pub fn evaluate_notify_chain_proof(
        &self,
        chain: IngestChain,
        actual_len: usize,
        tx_found: bool,
        receipt_succeeded: bool,
        contract_matched: bool,
        table_matched: bool,
    ) -> Result<NotifyAndIndexState, &'static str> {
        let mapped = Self::map_notify_body_bytes(actual_len);
        let payload = NotifyPayloadMeta {
            body_bytes: mapped,
            has_valid_tx_id: true,
        };
        if !valid_notify_payload(&payload) {
            return self.evaluate_notify_oversize(actual_len);
        }
        let proof = ChainRowProof {
            proof_chain: chain,
            tx_found,
            receipt_succeeded,
            contract_matched,
            table_matched,
            decoded_from_chain: true,
        };
        let state = if valid_chain_row_proof(&proof) {
            self.notify_machine
                .send_ingest_verified_notify(
                    chain,
                    mapped,
                    tx_found,
                    receipt_succeeded,
                    contract_matched,
                    table_matched,
                )
                .map_err(|_| "ingest_verified_notify rejected")?
        } else {
            self.notify_machine
                .send_reject_unverified_notify(
                    chain,
                    mapped,
                    tx_found,
                    receipt_succeeded,
                    contract_matched,
                    table_matched,
                )
                .map_err(|_| "reject_unverified_notify rejected")?
        };
        self.metrics.inc_verified_transition();
        Ok(state)
    }

    pub fn record_table_page_scan(
        &self,
        chain: IngestChain,
        scanned_sigs: usize,
        decoded_rows: usize,
        older_history_exists: bool,
    ) -> Result<NotifyAndIndexState, &'static str> {
        let limit = usize::try_from(page_limit()).unwrap_or(5);
        let clamped_scanned = i64::try_from(scanned_sigs.min(limit)).unwrap_or(page_limit());
        let clamped_decoded = i64::try_from(decoded_rows.min(scanned_sigs).min(limit)).unwrap_or(0);
        let state = self
            .notify_machine
            .send_scan_table_page(
                chain,
                clamped_scanned,
                clamped_decoded,
                older_history_exists,
            )
            .map_err(|_| "scan_table_page rejected")?;
        self.metrics.inc_verified_transition();
        Ok(state)
    }
}

/// Splits an arbitrary `u128` into `(hi, lo)` limbs bounded by `SafeInt` (`2^53 - 1`)
/// while preserving total lexicographic ordering for `verify_spl_gate`.
pub fn split_u128_safe_limbs(v: u128) -> (i64, i64) {
    let hi_raw = v / SAFE_INT_MOD;
    let lo_raw = v % SAFE_INT_MOD;
    let max_safe = iq_gateway_rust_gen::_machine::SAFE_INT_MAX as u128;
    let hi =
        i64::try_from(hi_raw.min(max_safe)).unwrap_or(iq_gateway_rust_gen::_machine::SAFE_INT_MAX);
    let lo =
        i64::try_from(lo_raw.min(max_safe)).unwrap_or(iq_gateway_rust_gen::_machine::SAFE_INT_MAX);
    (hi, lo)
}

pub fn csp_header_value(policy: CspPolicy) -> Option<&'static str> {
    match policy {
        CspPolicy::CspNone => None,
        CspPolicy::CspSvgSandbox => Some("default-src 'none'; sandbox"),
        CspPolicy::CspViewStrict => Some(
            "default-src 'self'; img-src 'self' data: https:; style-src 'unsafe-inline'; script-src 'none'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
        ),
    }
}

pub fn cache_control_value(policy: CachePolicy) -> &'static str {
    match policy {
        CachePolicy::CacheNoStore => "no-store",
        CachePolicy::CacheMutableShort => "public, max-age=300, must-revalidate",
        CachePolicy::CacheImmutableYear => "public, max-age=31536000, immutable",
    }
}

pub use iq_gateway_rust_gen::cache_lifecycle::EntryKind as VerifiedEntryKind;
pub use iq_gateway_rust_gen::cache_lifecycle::ModerationStatus as VerifiedModerationStatus;
pub use iq_gateway_rust_gen::notify_and_index::IngestChain as VerifiedIngestChain;
pub use iq_gateway_rust_gen::notify_and_index::NotifyDecision as VerifiedNotifyDecision;
pub use iq_gateway_rust_gen::site_routing::ContentKind as VerifiedContentKind;
pub use iq_gateway_rust_gen::site_routing::CspPolicy as VerifiedCspPolicy;
pub use iq_gateway_rust_gen::site_routing::HostClass as VerifiedHostClass;
pub use iq_gateway_rust_gen::site_routing::PathClass as VerifiedPathClass;
pub use iq_gateway_rust_gen::site_routing::RangeOutcome as VerifiedRangeOutcome;
pub use iq_gateway_rust_gen::site_routing::RouteTarget as VerifiedRouteTarget;
pub use iq_gateway_rust_gen::txv1_read::CacheWriteDisposition as VerifiedCacheWriteDisposition;
pub use iq_gateway_rust_gen::txv1_read::EvmCallKind as VerifiedEvmCallKind;
pub use iq_gateway_rust_gen::txv1_read::GateCheckResult as VerifiedGateCheckResult;
pub use iq_gateway_rust_gen::txv1_read::LookupResolution as VerifiedLookupResolution;
pub use iq_gateway_rust_gen::txv1_read::ReadPhase as VerifiedReadPhase;
pub use iq_gateway_rust_gen::txv1_read::TxExecOutcome as VerifiedTxExecOutcome;

pub fn is_mod_denied(status: ModerationStatus) -> bool {
    status == ModerationStatus::ModDenied451
}

pub fn is_notify_accepted(decision: NotifyDecision) -> bool {
    decision == NotifyDecision::NotifyAcceptedIndexed
}

pub fn is_cache_skip_transient(disp: CacheWriteDisposition) -> bool {
    disp == CacheWriteDisposition::CacheSkipTransientError
}

pub fn is_alt_missing(res: LookupResolution) -> bool {
    res == LookupResolution::AltMissingLookups
}

pub fn is_range_206(out: RangeOutcome) -> bool {
    out == RangeOutcome::RangeSatisfiable206
}
