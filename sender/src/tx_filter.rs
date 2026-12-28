use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use rayon::prelude::*;
use serde::Serialize;
use serde_json::Value;

pub fn is_valid_solana_pubkey(s: &str) -> bool {
    if !(32..=44).contains(&s.len()) {
        return false;
    }
    match bs58::decode(s).into_vec() {
        Ok(bytes) => bytes.len() == 32,
        Err(_) => false,
    }
}

pub fn is_valid_solana_signature(s: &str) -> bool {
    if !(64..=96).contains(&s.len()) {
        return false;
    }
    match bs58::decode(s).into_vec() {
        Ok(bytes) => bytes.len() == 64,
        Err(_) => false,
    }
}

/// Official IQLabs Code-In on-chain program ID.
pub const IQLABS_PROGRAM_ID_STR: &str = "9KLLchQVJpGkw4jPuUmnvqESdR7mtNCYr3qS4iQLabs";

/// Official Solana ComputeBudget program ID (optional helper alongside IQLabs instructions).
pub const COMPUTE_BUDGET_PROGRAM_ID_STR: &str = "ComputeBudget111111111111111111111111111111";

pub const IQLABS_PROGRAM_ID_BYTES: [u8; 32] = [
    2, 33, 96, 74, 73, 58, 64, 41, 140, 191, 64, 41, 80, 96, 116, 124, 105, 110, 162, 48, 210, 121,
    142, 219, 78, 36, 252, 115, 23, 38, 118, 210,
];

pub const COMPUTE_BUDGET_PROGRAM_ID_BYTES: [u8; 32] = [
    3, 6, 70, 111, 229, 33, 23, 50, 255, 236, 173, 186, 114, 195, 155, 231, 188, 140, 229, 187,
    197, 247, 18, 107, 44, 67, 155, 58, 64, 0, 0, 0,
];

/// Anchor 8-byte discriminator for `code_in::post_chunk`.
pub const POST_CHUNK_DISCRIMINATOR: [u8; 8] = [209, 8, 101, 123, 165, 205, 108, 54];

/// Anchor 8-byte discriminator for `code_in::send_code`.
pub const SEND_CODE_DISCRIMINATOR: [u8; 8] = [239, 129, 35, 208, 62, 168, 110, 201];

/// Anchor 8-byte account discriminator for `SessionAccount`.
pub const SESSION_ACCOUNT_DISCRIMINATOR: [u8; 8] = [74, 34, 65, 133, 96, 163, 80, 69];

/// Anchor 8-byte discriminators for the 5 session-finalizing `code_in` instructions.
const DISC_USER_INVENTORY_CODE_IN: [u8; 8] = [81, 177, 5, 122, 213, 125, 21, 238];
const DISC_USER_INVENTORY_CODE_IN_FREE: [u8; 8] = [24, 194, 135, 247, 125, 51, 67, 47];
const DISC_DB_CODE_IN: [u8; 8] = [38, 100, 165, 242, 99, 137, 206, 108];
const DISC_DB_INSTRUCTION_CODE_IN: [u8; 8] = [30, 11, 100, 201, 224, 121, 37, 163];
const DISC_WALLET_CONNECTION_CODE_IN: [u8; 8] = [204, 215, 244, 145, 49, 183, 94, 148];

pub const MAX_TX_V1_SIZE: usize = 4096;
pub const MAX_LEGACY_TX_SIZE: usize = 1232;
pub const V1_VERSION_BYTE: u8 = 0x81;
pub const V0_MESSAGE_PREFIX: u8 = 0x80;
pub const CONFIG_BIT_PRIORITY_FEE: u32 = 0x3;
pub const MAX_ACCOUNTS: usize = 64;
pub const MAX_INSTRUCTIONS: usize = 64;
pub const SIGNATURE_LEN: usize = 64;
pub const MAX_STAGED_CHUNK_INDEX: u32 = 1_000_000;
const STAGE_STALE_TTL: Duration = Duration::from_secs(15 * 60);
const STAGE_RECLAIM_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum FilterRejectReason {
    NonAllowlistedProgram,
    V0AltUnsupported,
    NoIqlabsInstruction,
    InvalidSignature,
    MalformedTransaction,
    OversizedTransaction,
}

impl FilterRejectReason {
    pub const fn http_status_code(self) -> u16 {
        match self {
            Self::NonAllowlistedProgram
            | Self::V0AltUnsupported
            | Self::NoIqlabsInstruction
            | Self::InvalidSignature => 403,
            Self::MalformedTransaction => 400,
            Self::OversizedTransaction => 413,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterRejection {
    pub reason: FilterRejectReason,
    pub message: String,
    pub program_id: Option<String>,
}

impl FilterRejection {
    fn non_allowlisted(program_id: &[u8; 32]) -> Self {
        let bs58_id = bs58::encode(program_id).into_string();
        Self {
            reason: FilterRejectReason::NonAllowlistedProgram,
            message: format!("program {bs58_id} is not in the IQLabs allowlist"),
            program_id: Some(bs58_id),
        }
    }

    fn v0_alt_unsupported() -> Self {
        Self {
            reason: FilterRejectReason::V0AltUnsupported,
            message: "v0 versioned transactions with Address Lookup Tables are rejected by policy"
                .to_string(),
            program_id: None,
        }
    }

    fn no_iqlabs_instruction() -> Self {
        Self {
            reason: FilterRejectReason::NoIqlabsInstruction,
            message: format!(
                "transaction must contain at least one instruction targeting {IQLABS_PROGRAM_ID_STR}"
            ),
            program_id: None,
        }
    }

    fn invalid_signature(msg: impl Into<String>) -> Self {
        Self {
            reason: FilterRejectReason::InvalidSignature,
            message: msg.into(),
            program_id: None,
        }
    }

    fn malformed(msg: impl Into<String>) -> Self {
        Self {
            reason: FilterRejectReason::MalformedTransaction,
            message: msg.into(),
            program_id: None,
        }
    }

    fn oversized(len: usize, max: usize) -> Self {
        Self {
            reason: FilterRejectReason::OversizedTransaction,
            message: format!("transaction size {len} exceeds maximum {max} bytes"),
            program_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostChunkPayload {
    pub user_bs58: String,
    pub session_pda_bs58: String,
    pub index: u32,
    pub chunk: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedTx {
    pub tx_sig: [u8; SIGNATURE_LEN],
    pub tx_sig_bs58: String,
    pub fee_payer_bs58: String,
    pub post_chunk: Option<PostChunkPayload>,
}

/// Decoded Anchor Borsh arguments for any of the 5 `code_in` instructions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedCodeInArgs {
    pub instruction_name: &'static str,
    pub on_chain_path: String,
    pub metadata: String,
    pub session_total_chunks: Option<u32>,
}

impl DecodedCodeInArgs {
    /// Extracts inline payload data and cleaned metadata following canonical IQLabs rules:
    /// - When `on_chain_path` is empty, parses `metadata` JSON and extracts/strips `metadata.data`.
    /// - When `on_chain_path` is a valid Solana pubkey (session PDA) or signature (`send_code` tail),
    ///   returns `(None, metadata)` so callers resolve the multi-chunk payload.
    /// - Otherwise returns `on_chain_path` directly as legacy inline data.
    pub fn extract_inline_payload(&self) -> (Option<String>, String) {
        if self.on_chain_path.is_empty() {
            if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&self.metadata)
                && let Some(data_val) = map.remove("data")
            {
                let cleaned_meta =
                    serde_json::to_string(&map).unwrap_or_else(|_| self.metadata.clone());
                let data = match data_val {
                    Value::String(s) => Some(s),
                    Value::Null => None,
                    other => Some(other.to_string()),
                };
                return (data, cleaned_meta);
            }
            return (None, self.metadata.clone());
        }

        if is_valid_solana_pubkey(&self.on_chain_path)
            || is_valid_solana_signature(&self.on_chain_path)
        {
            return (None, self.metadata.clone());
        }

        (Some(self.on_chain_path.clone()), self.metadata.clone())
    }

    /// Parses and cross-checks `total_chunks` from `SessionFinalize` and JSON `metadata`,
    /// failing closed when both are present and disagree or exceed `MAX_STAGED_CHUNK_INDEX`.
    pub fn parse_total_chunks(&self) -> Option<usize> {
        let session_total = self.session_total_chunks.filter(|&n| n > 0);
        let meta_total = serde_json::from_str::<Value>(&self.metadata)
            .ok()
            .and_then(|v| {
                let raw = v.get("total_chunks")?;
                raw.as_u64()
                    .or_else(|| raw.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0);

        if let (Some(a), Some(b)) = (session_total, meta_total)
            && a != b
        {
            return None;
        }
        let total = session_total.or(meta_total)?;
        if total > MAX_STAGED_CHUNK_INDEX {
            return None;
        }
        usize::try_from(total).ok()
    }

    pub fn is_db_instruction(&self) -> bool {
        matches!(
            self.instruction_name,
            "db_code_in" | "db_instruction_code_in" | "wallet_connection_code_in"
        )
    }
}

/// Decoded Anchor Borsh arguments for `code_in::post_chunk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPostChunkArgs {
    pub index: u32,
    pub chunk: String,
}

/// Decoded Anchor Borsh arguments for `code_in::send_code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedSendCodeArgs {
    pub code: String,
    pub before_tx: String,
}

/// Decodes any of the 5 IQLabs `code_in` Anchor instructions from raw instruction bytes.
pub fn decode_code_in_instruction(data: &[u8]) -> Option<DecodedCodeInArgs> {
    if data.len() < 8 {
        return None;
    }
    let disc: [u8; 8] = data[..8].try_into().ok()?;
    let (instruction_name, leading_byte_fields) = match disc {
        DISC_USER_INVENTORY_CODE_IN => ("user_inventory_code_in", 0usize),
        DISC_USER_INVENTORY_CODE_IN_FREE => ("user_inventory_code_in_for_free", 0usize),
        DISC_DB_CODE_IN => ("db_code_in", 2usize),
        DISC_DB_INSTRUCTION_CODE_IN => ("db_instruction_code_in", 2usize),
        DISC_WALLET_CONNECTION_CODE_IN => ("wallet_connection_code_in", 2usize),
        _ => return None,
    };

    let mut offset = 8usize;
    for _ in 0..leading_byte_fields {
        let len = read_u32_le(data, &mut offset)? as usize;
        offset = offset.checked_add(len)?;
        if offset > data.len() {
            return None;
        }
    }

    let on_chain_path = read_borsh_string(data, &mut offset)?;
    let metadata = read_borsh_string(data, &mut offset)?;

    let session_total_chunks = if offset == data.len() {
        None
    } else {
        let session_tag = *data.get(offset)?;
        offset += 1;
        match session_tag {
            0 => None,
            1 => {
                // SessionFinalize { seq: u64, total_chunks: u32 }
                let seq_end = offset.checked_add(8)?;
                if seq_end > data.len() {
                    return None;
                }
                offset = seq_end;
                Some(read_u32_le(data, &mut offset)?)
            }
            _ => return None,
        }
    };

    Some(DecodedCodeInArgs {
        instruction_name,
        on_chain_path,
        metadata,
        session_total_chunks,
    })
}

/// Decodes an IQLabs `post_chunk` Anchor instruction from raw instruction bytes.
pub fn decode_post_chunk_instruction(data: &[u8]) -> Option<DecodedPostChunkArgs> {
    if data.len() < 18 || data[..8] != POST_CHUNK_DISCRIMINATOR {
        return None;
    }
    let mut offset = 8usize;
    let index = read_u32_le(data, &mut offset)?;
    let chunk = read_borsh_string(data, &mut offset)?;
    if offset.checked_add(2)? != data.len() {
        return None;
    }
    Some(DecodedPostChunkArgs { index, chunk })
}

/// Decodes an IQLabs `send_code` Anchor instruction from raw instruction bytes.
pub fn decode_send_code_instruction(data: &[u8]) -> Option<DecodedSendCodeArgs> {
    if data.len() < 18 || data[..8] != SEND_CODE_DISCRIMINATOR {
        return None;
    }
    let mut offset = 8usize;
    let code = read_borsh_string(data, &mut offset)?;
    let before_tx = read_borsh_string(data, &mut offset)?;
    if offset.checked_add(2)? != data.len() {
        return None;
    }
    Some(DecodedSendCodeArgs { code, before_tx })
}

/// Decodes `total_chunks` from a finalized on-chain `SessionAccount` (`status == 1`).
pub fn decode_session_account_total_chunks(data: &[u8]) -> Option<usize> {
    if data.len() < 14 || data[..8] != SESSION_ACCOUNT_DISCRIMINATOR || data[13] != 1 {
        return None;
    }
    let total = u32::from_le_bytes([data[9], data[10], data[11], data[12]]);
    if total == 0 || total > MAX_STAGED_CHUNK_INDEX {
        return None;
    }
    usize::try_from(total).ok()
}

fn read_u32_le(bytes: &[u8], offset: &mut usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = bytes.get(*offset..end)?;
    *offset = end;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_borsh_string(bytes: &[u8], offset: &mut usize) -> Option<String> {
    let len = read_u32_le(bytes, offset)? as usize;
    let end = offset.checked_add(len)?;
    let slice = bytes.get(*offset..end)?;
    *offset = end;
    std::str::from_utf8(slice).ok().map(ToOwned::to_owned)
}

/// Strictly validates Solana `txv1` (`0x81`) and legacy (`< 0x80`) wire transactions
/// against the IQLabs-only program allowlist, rejects `v0` (`0x80`) ALT transactions,
/// cryptographically verifies every Ed25519 signature, and extracts `post_chunk` data.
///
/// Reused by both the in-process TPU QUIC relay (`POST /tpu/blast`) and Verified Staged Ingest.
#[derive(Debug, Clone)]
pub struct TxAllowlistFilter {
    iqlabs_program_id: [u8; 32],
    compute_budget_program_id: [u8; 32],
}

impl Default for TxAllowlistFilter {
    fn default() -> Self {
        Self::default_iqlabs()
    }
}

impl TxAllowlistFilter {
    pub const fn default_iqlabs() -> Self {
        Self {
            iqlabs_program_id: IQLABS_PROGRAM_ID_BYTES,
            compute_budget_program_id: COMPUTE_BUDGET_PROGRAM_ID_BYTES,
        }
    }

    pub fn allowlist_strings(&self) -> Vec<String> {
        vec![
            IQLABS_PROGRAM_ID_STR.to_string(),
            COMPUTE_BUDGET_PROGRAM_ID_STR.to_string(),
        ]
    }

    #[inline]
    fn is_allowed(&self, program_id: &[u8; 32]) -> bool {
        *program_id == self.iqlabs_program_id || *program_id == self.compute_budget_program_id
    }

    pub fn validate_tx(&self, raw: &[u8]) -> Result<ValidatedTx, FilterRejection> {
        self.parse_tx_internal(raw, true)
    }

    /// Extracts `post_chunk` from raw transaction bytes whose Ed25519 signature and SHA-256
    /// digest have ALREADY been verified via `validate_tx`. Callers MUST verify the SHA-256
    /// digest before invoking this fast path.
    pub fn extract_post_chunk_from_verified_tx(
        &self,
        raw: &[u8],
    ) -> Result<PostChunkPayload, FilterRejection> {
        let parsed = self.parse_tx_internal(raw, false)?;
        parsed
            .post_chunk
            .ok_or_else(|| FilterRejection::malformed("verified transaction missing post_chunk"))
    }

    fn parse_tx_internal(
        &self,
        raw: &[u8],
        verify_signatures: bool,
    ) -> Result<ValidatedTx, FilterRejection> {
        if raw.is_empty() {
            return Err(FilterRejection::malformed("empty transaction"));
        }
        if raw.len() > MAX_TX_V1_SIZE {
            return Err(FilterRejection::oversized(raw.len(), MAX_TX_V1_SIZE));
        }
        let first = raw[0];
        if first == V1_VERSION_BYTE {
            return self.validate_v1(raw, verify_signatures);
        }
        if first >= V0_MESSAGE_PREFIX {
            return Err(FilterRejection::malformed(format!(
                "unsupported leading transaction byte 0x{first:02x}"
            )));
        }
        self.validate_legacy_or_reject_v0(raw, verify_signatures)
    }

    pub fn validate_each(&self, txs: &[Bytes]) -> Vec<Result<ValidatedTx, FilterRejection>> {
        if txs.len() < 16 {
            txs.iter().map(|tx| self.validate_tx(tx)).collect()
        } else {
            txs.par_iter().map(|tx| self.validate_tx(tx)).collect()
        }
    }

    pub fn validate_batch(
        &self,
        txs: &[Bytes],
    ) -> Result<Vec<ValidatedTx>, (usize, FilterRejection)> {
        if txs.len() < 16 {
            let mut validated = Vec::with_capacity(txs.len());
            for (idx, tx) in txs.iter().enumerate() {
                match self.validate_tx(tx) {
                    Ok(v) => validated.push(v),
                    Err(rej) => return Err((idx, rej)),
                }
            }
            return Ok(validated);
        }

        let results = self.validate_each(txs);
        let mut validated = Vec::with_capacity(results.len());
        for (idx, res) in results.into_iter().enumerate() {
            match res {
                Ok(v) => validated.push(v),
                Err(rej) => return Err((idx, rej)),
            }
        }
        Ok(validated)
    }

    fn validate_v1(
        &self,
        raw: &[u8],
        verify_signatures: bool,
    ) -> Result<ValidatedTx, FilterRejection> {
        if raw.len() < 42 {
            return Err(FilterRejection::malformed("txv1 truncated header"));
        }
        let num_required_signatures = raw[1];
        let num_readonly_signed_accounts = raw[2];
        let num_readonly_unsigned_accounts = raw[3];

        if num_required_signatures == 0 {
            return Err(FilterRejection::malformed("txv1 zero required signatures"));
        }

        let config_mask = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let fee_bits = config_mask & CONFIG_BIT_PRIORITY_FEE;
        if fee_bits != 0 && fee_bits != CONFIG_BIT_PRIORITY_FEE {
            return Err(FilterRejection::malformed(
                "txv1 invalid priority fee config mask bits",
            ));
        }
        if (config_mask & !0x1f) != 0 {
            return Err(FilterRejection::malformed("txv1 unknown config mask bits"));
        }

        let num_instructions = usize::from(raw[40]);
        let num_accounts = usize::from(raw[41]);
        if num_accounts > MAX_ACCOUNTS {
            return Err(FilterRejection::malformed("txv1 account count exceeds 64"));
        }
        if num_instructions > MAX_INSTRUCTIONS {
            return Err(FilterRejection::malformed(
                "txv1 instruction count exceeds 64",
            ));
        }
        let num_sigs = usize::from(num_required_signatures);
        if num_sigs > num_accounts {
            return Err(FilterRejection::malformed(
                "txv1 required signatures exceed account count",
            ));
        }
        if num_readonly_signed_accounts >= num_required_signatures {
            return Err(FilterRejection::malformed(
                "txv1 fee payer must be a writable signer",
            ));
        }
        if usize::from(num_readonly_unsigned_accounts) > (num_accounts - num_sigs) {
            return Err(FilterRejection::malformed(
                "txv1 readonly unsigned accounts exceed unsigned account count",
            ));
        }

        let mut offset = 42usize;
        let accounts_end = offset
            .checked_add(num_accounts * 32)
            .ok_or_else(|| FilterRejection::malformed("txv1 account offset overflow"))?;
        if accounts_end > raw.len() {
            return Err(FilterRejection::malformed("txv1 truncated account keys"));
        }
        let accounts_slice = &raw[offset..accounts_end];
        offset = accounts_end;

        let config_end = offset
            .checked_add((config_mask.count_ones() as usize) * 4)
            .ok_or_else(|| FilterRejection::malformed("txv1 config offset overflow"))?;
        if config_end > raw.len() {
            return Err(FilterRejection::malformed("txv1 truncated config values"));
        }
        offset = config_end;

        let ix_headers_end = offset
            .checked_add(num_instructions * 4)
            .ok_or_else(|| FilterRejection::malformed("txv1 instruction header overflow"))?;
        if ix_headers_end > raw.len() {
            return Err(FilterRejection::malformed(
                "txv1 truncated instruction headers",
            ));
        }
        let ix_headers = &raw[offset..ix_headers_end];
        offset = ix_headers_end;

        let mut program_indices = Vec::with_capacity(num_instructions);
        let mut ix_views: Vec<(usize, &[u8], &[u8])> = Vec::with_capacity(num_instructions);
        for i in 0..num_instructions {
            let h = &ix_headers[i * 4..(i + 1) * 4];
            let prog_idx = usize::from(h[0]);
            let acct_count = usize::from(h[1]);
            let data_len = usize::from(u16::from_le_bytes([h[2], h[3]]));

            if prog_idx >= num_accounts {
                return Err(FilterRejection::malformed(
                    "txv1 instruction program_id_index out of bounds",
                ));
            }
            let payload_end = offset
                .checked_add(acct_count)
                .and_then(|v| v.checked_add(data_len))
                .ok_or_else(|| FilterRejection::malformed("txv1 payload offset overflow"))?;
            if payload_end > raw.len() {
                return Err(FilterRejection::malformed(
                    "txv1 truncated instruction payload",
                ));
            }
            let ix_accts = &raw[offset..offset + acct_count];
            if ix_accts.iter().any(|&a| usize::from(a) >= num_accounts) {
                return Err(FilterRejection::malformed(
                    "txv1 instruction account index out of bounds",
                ));
            }
            let ix_data = &raw[offset + acct_count..payload_end];
            offset = payload_end;
            program_indices.push(prog_idx);
            ix_views.push((prog_idx, ix_accts, ix_data));
        }

        let expected_total = offset
            .checked_add(num_sigs * SIGNATURE_LEN)
            .ok_or_else(|| FilterRejection::malformed("txv1 total length overflow"))?;
        if expected_total != raw.len() {
            return Err(FilterRejection::malformed(
                "txv1 trailing or missing signature bytes",
            ));
        }

        self.finalize_validated(
            accounts_slice,
            &raw[offset..],
            &raw[..offset],
            num_sigs,
            &program_indices,
            &ix_views,
            verify_signatures,
        )
    }

    fn validate_legacy_or_reject_v0(
        &self,
        raw: &[u8],
        verify_signatures: bool,
    ) -> Result<ValidatedTx, FilterRejection> {
        let mut offset = 0usize;
        let sig_count = read_short_u16(raw, &mut offset)
            .ok_or_else(|| FilterRejection::malformed("invalid compact-u16 signature count"))?;
        if sig_count == 0 {
            return Err(FilterRejection::malformed(
                "transaction requires at least 1 signature",
            ));
        }

        let sigs_start = offset;
        let msg_start = sig_count
            .checked_mul(SIGNATURE_LEN)
            .and_then(|n| offset.checked_add(n))
            .ok_or_else(|| FilterRejection::malformed("signature offset overflow"))?;
        if msg_start >= raw.len() {
            return Err(FilterRejection::malformed(
                "truncated signature section or missing message",
            ));
        }
        let signatures_slice = &raw[sigs_start..msg_start];
        let message_bytes = &raw[msg_start..];
        offset = msg_start;

        let msg_prefix = raw[offset];
        if msg_prefix == V0_MESSAGE_PREFIX {
            return Err(FilterRejection::v0_alt_unsupported());
        }
        if msg_prefix > V0_MESSAGE_PREFIX {
            return Err(FilterRejection::malformed(format!(
                "unsupported versioned message prefix 0x{msg_prefix:02x}"
            )));
        }
        if raw.len() > MAX_LEGACY_TX_SIZE {
            return Err(FilterRejection::oversized(raw.len(), MAX_LEGACY_TX_SIZE));
        }

        if offset + 3 > raw.len() {
            return Err(FilterRejection::malformed(
                "truncated legacy message header",
            ));
        }
        let num_required_signatures = raw[offset];
        let num_readonly_signed_accounts = raw[offset + 1];
        let num_readonly_unsigned_accounts = raw[offset + 2];
        offset += 3;

        if usize::from(num_required_signatures) != sig_count {
            return Err(FilterRejection::malformed(format!(
                "signature count mismatch: header requires {num_required_signatures}, wire carries {sig_count}"
            )));
        }
        if num_readonly_signed_accounts >= num_required_signatures {
            return Err(FilterRejection::malformed(
                "legacy fee payer must be a writable signer",
            ));
        }

        let num_accounts = read_short_u16(raw, &mut offset)
            .ok_or_else(|| FilterRejection::malformed("invalid compact-u16 account count"))?;
        if num_accounts < sig_count {
            return Err(FilterRejection::malformed(
                "legacy account count is smaller than required signatures",
            ));
        }
        if usize::from(num_readonly_unsigned_accounts) > (num_accounts - sig_count) {
            return Err(FilterRejection::malformed(
                "legacy readonly unsigned accounts exceed unsigned account count",
            ));
        }
        let accounts_end = num_accounts
            .checked_mul(32)
            .and_then(|n| offset.checked_add(n))
            .ok_or_else(|| FilterRejection::malformed("legacy account offset overflow"))?;
        if accounts_end > raw.len() {
            return Err(FilterRejection::malformed("legacy truncated account keys"));
        }
        let accounts_slice = &raw[offset..accounts_end];
        offset = accounts_end;

        let bh_end = offset
            .checked_add(32)
            .ok_or_else(|| FilterRejection::malformed("legacy blockhash offset overflow"))?;
        if bh_end > raw.len() {
            return Err(FilterRejection::malformed("legacy truncated blockhash"));
        }
        offset = bh_end;

        let num_instructions = read_short_u16(raw, &mut offset)
            .ok_or_else(|| FilterRejection::malformed("invalid compact-u16 instruction count"))?;
        let mut program_indices = Vec::with_capacity(num_instructions.min(MAX_INSTRUCTIONS));
        let mut ix_views: Vec<(usize, &[u8], &[u8])> =
            Vec::with_capacity(num_instructions.min(MAX_INSTRUCTIONS));

        for _ in 0..num_instructions {
            let Some(&prog_byte) = raw.get(offset) else {
                return Err(FilterRejection::malformed(
                    "legacy truncated instruction program_id_index",
                ));
            };
            offset += 1;
            let prog_idx = usize::from(prog_byte);
            if prog_idx >= num_accounts {
                return Err(FilterRejection::malformed(
                    "legacy instruction program_id_index out of bounds",
                ));
            }

            let ix_acct_len = read_short_u16(raw, &mut offset).ok_or_else(|| {
                FilterRejection::malformed("legacy invalid compact-u16 instruction accounts len")
            })?;
            let ix_acct_end = offset
                .checked_add(ix_acct_len)
                .ok_or_else(|| FilterRejection::malformed("legacy ix accounts offset overflow"))?;
            if ix_acct_end > raw.len() {
                return Err(FilterRejection::malformed(
                    "legacy truncated instruction account indices",
                ));
            }
            let ix_accts = &raw[offset..ix_acct_end];
            if ix_accts.iter().any(|&a| usize::from(a) >= num_accounts) {
                return Err(FilterRejection::malformed(
                    "legacy instruction account index out of bounds",
                ));
            }
            offset = ix_acct_end;

            let ix_data_len = read_short_u16(raw, &mut offset).ok_or_else(|| {
                FilterRejection::malformed("legacy invalid compact-u16 instruction data len")
            })?;
            let ix_data_end = offset
                .checked_add(ix_data_len)
                .ok_or_else(|| FilterRejection::malformed("legacy ix data offset overflow"))?;
            if ix_data_end > raw.len() {
                return Err(FilterRejection::malformed(
                    "legacy truncated instruction data",
                ));
            }
            let ix_data = &raw[offset..ix_data_end];
            offset = ix_data_end;

            program_indices.push(prog_idx);
            ix_views.push((prog_idx, ix_accts, ix_data));
        }

        if offset != raw.len() {
            return Err(FilterRejection::malformed(
                "legacy transaction has trailing unparsed bytes",
            ));
        }

        self.finalize_validated(
            accounts_slice,
            signatures_slice,
            message_bytes,
            sig_count,
            &program_indices,
            &ix_views,
            verify_signatures,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_validated(
        &self,
        accounts_slice: &[u8],
        signatures_slice: &[u8],
        message_bytes: &[u8],
        num_sigs: usize,
        program_indices: &[usize],
        ix_views: &[(usize, &[u8], &[u8])],
        verify_signatures: bool,
    ) -> Result<ValidatedTx, FilterRejection> {
        self.check_program_allowlist(accounts_slice, program_indices)?;
        if verify_signatures {
            verify_ed25519_signatures(accounts_slice, signatures_slice, num_sigs, message_bytes)?;
        }

        let tx_sig: [u8; SIGNATURE_LEN] = signatures_slice[..SIGNATURE_LEN]
            .try_into()
            .map_err(|_| FilterRejection::malformed("primary signature slice error"))?;
        let tx_sig_bs58 = bs58::encode(tx_sig).into_string();
        let fee_payer_bs58 = bs58::encode(&accounts_slice[..32]).into_string();
        let post_chunk = self.extract_post_chunk(accounts_slice, num_sigs, ix_views);

        Ok(ValidatedTx {
            tx_sig,
            tx_sig_bs58,
            fee_payer_bs58,
            post_chunk,
        })
    }

    fn check_program_allowlist(
        &self,
        accounts_slice: &[u8],
        program_indices: &[usize],
    ) -> Result<(), FilterRejection> {
        let mut iqlabs_count = 0usize;
        for &prog_idx in program_indices {
            let start = prog_idx * 32;
            let pk: [u8; 32] = accounts_slice[start..start + 32]
                .try_into()
                .map_err(|_| FilterRejection::malformed("invalid account key slice"))?;
            if !self.is_allowed(&pk) {
                return Err(FilterRejection::non_allowlisted(&pk));
            }
            if pk == self.iqlabs_program_id {
                iqlabs_count += 1;
            }
        }
        if iqlabs_count == 0 {
            return Err(FilterRejection::no_iqlabs_instruction());
        }
        Ok(())
    }

    fn extract_post_chunk(
        &self,
        accounts_slice: &[u8],
        num_sigs: usize,
        ix_views: &[(usize, &[u8], &[u8])],
    ) -> Option<PostChunkPayload> {
        let mut found: Option<PostChunkPayload> = None;
        for &(prog_idx, ix_accts, ix_data) in ix_views {
            let p_start = prog_idx * 32;
            if &accounts_slice[p_start..p_start + 32] != self.iqlabs_program_id.as_slice() {
                continue;
            }
            if !ix_data.starts_with(&POST_CHUNK_DISCRIMINATOR) {
                continue;
            }
            if ix_accts.len() < 2 {
                return None;
            }
            let user_idx = usize::from(ix_accts[0]);
            let session_idx = usize::from(ix_accts[1]);
            if user_idx >= num_sigs {
                return None;
            }
            let decoded = decode_post_chunk_instruction(ix_data)?;

            let user_bs58 =
                bs58::encode(&accounts_slice[user_idx * 32..(user_idx + 1) * 32]).into_string();
            let session_pda_bs58 =
                bs58::encode(&accounts_slice[session_idx * 32..(session_idx + 1) * 32])
                    .into_string();

            if found.is_some() {
                return None;
            }
            found = Some(PostChunkPayload {
                user_bs58,
                session_pda_bs58,
                index: decoded.index,
                chunk: decoded.chunk,
            });
        }
        found
    }
}

fn verify_ed25519_signatures(
    accounts_slice: &[u8],
    signatures_slice: &[u8],
    num_sigs: usize,
    message_bytes: &[u8],
) -> Result<(), FilterRejection> {
    for s in 0..num_sigs {
        let pk_bytes: [u8; 32] = accounts_slice[s * 32..(s + 1) * 32]
            .try_into()
            .map_err(|_| FilterRejection::malformed("invalid signer pubkey slice"))?;
        let sig_bytes: [u8; 64] = signatures_slice[s * 64..(s + 1) * 64]
            .try_into()
            .map_err(|_| FilterRejection::malformed("invalid signature slice"))?;
        let vk = VerifyingKey::from_bytes(&pk_bytes).map_err(|_| {
            FilterRejection::invalid_signature(format!(
                "signer {s} public key is not valid Ed25519"
            ))
        })?;
        let sig = Signature::from_bytes(&sig_bytes);
        vk.verify(message_bytes, &sig).map_err(|_| {
            FilterRejection::invalid_signature(format!("Ed25519 signature {s} verification failed"))
        })?;
    }
    Ok(())
}

/// Strictly decodes a canonical Solana `short_u16` (compact-u16) length prefix.
pub fn read_short_u16(bytes: &[u8], offset: &mut usize) -> Option<usize> {
    let b0 = *bytes.get(*offset)?;
    *offset += 1;
    if b0 < 0x80 {
        return Some(usize::from(b0));
    }

    let b1 = *bytes.get(*offset)?;
    *offset += 1;
    if b1 == 0 {
        return None;
    }
    if b1 < 0x80 {
        return Some(usize::from(b0 & 0x7f) | (usize::from(b1) << 7));
    }

    let b2 = *bytes.get(*offset)?;
    *offset += 1;
    if b2 == 0 || b2 > 0x03 {
        return None;
    }
    Some(usize::from(b0 & 0x7f) | (usize::from(b1 & 0x7f) << 7) | (usize::from(b2) << 14))
}

/// Bounded in-memory recent-signature deduplication cache with short TTL.
pub struct RecentSigDedup {
    max_entries: usize,
    ttl: Duration,
    inner: Mutex<DedupInner>,
}

struct DedupEntry {
    expires_at: Instant,
    seq: u64,
}

struct DedupInner {
    next_seq: u64,
    entries: HashMap<[u8; SIGNATURE_LEN], DedupEntry>,
    order: VecDeque<([u8; SIGNATURE_LEN], u64)>,
}

impl RecentSigDedup {
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            max_entries,
            ttl,
            inner: Mutex::new(DedupInner {
                next_seq: 0,
                entries: HashMap::with_capacity(max_entries.min(1024)),
                order: VecDeque::with_capacity(max_entries.min(1024)),
            }),
        }
    }

    pub fn check_and_insert(&self, sig: [u8; SIGNATURE_LEN]) -> bool {
        self.check_and_insert_at(sig, Instant::now())
    }

    pub fn check_and_insert_at(&self, sig: [u8; SIGNATURE_LEN], now: Instant) -> bool {
        if self.max_entries == 0 || self.ttl.is_zero() {
            return false;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::prune_expired(&mut guard, now, 64);

        if let Some(existing) = guard.entries.get(&sig)
            && existing.expires_at > now
        {
            return true;
        }

        if guard.entries.len() >= self.max_entries {
            let order_len = guard.order.len();
            Self::prune_expired(&mut guard, now, order_len);
            while guard.entries.len() >= self.max_entries {
                let Some((old_sig, old_seq)) = guard.order.pop_front() else {
                    guard.entries.clear();
                    break;
                };
                if let Some(e) = guard.entries.get(&old_sig)
                    && e.seq == old_seq
                {
                    guard.entries.remove(&old_sig);
                }
            }
        }

        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.wrapping_add(1);
        guard.entries.insert(
            sig,
            DedupEntry {
                expires_at: now + self.ttl,
                seq,
            },
        );
        guard.order.push_back((sig, seq));

        if guard.order.len() > self.max_entries.saturating_mul(2) {
            let inner = &mut *guard;
            let entries = &inner.entries;
            inner
                .order
                .retain(|(k, s)| entries.get(k).is_some_and(|e| e.seq == *s));
        }

        false
    }

    fn prune_expired(inner: &mut DedupInner, now: Instant, max_steps: usize) {
        let mut steps = 0usize;
        while steps < max_steps {
            let Some(&(front_sig, front_seq)) = inner.order.front() else {
                break;
            };
            match inner.entries.get(&front_sig) {
                Some(entry) if entry.seq != front_seq => {
                    inner.order.pop_front();
                    steps += 1;
                }
                Some(entry) if entry.expires_at <= now => {
                    inner.order.pop_front();
                    inner.entries.remove(&front_sig);
                    steps += 1;
                }
                Some(_) => break,
                None => {
                    inner.order.pop_front();
                    steps += 1;
                }
            }
        }
    }
}

struct StagedEntry {
    path: PathBuf,
    bytes: u64,
    staged_at: Instant,
    stale_on_scan: bool,
    seq: u64,
}

fn staged_at_from_mtime(
    modified: Option<SystemTime>,
    sys_now: SystemTime,
    inst_now: Instant,
) -> (Instant, bool) {
    let Some(mtime) = modified else {
        return (inst_now, false);
    };
    match sys_now.duration_since(mtime) {
        Ok(age) => {
            let stale = age >= STAGE_STALE_TTL;
            let staged_at = inst_now
                .checked_sub(age)
                .or_else(|| inst_now.checked_sub(STAGE_STALE_TTL))
                .unwrap_or(inst_now);
            (staged_at, stale)
        }
        Err(_) => (inst_now, false),
    }
}

struct StageTracker {
    next_seq: u64,
    total_bytes: u64,
    entries: HashMap<(String, u32), StagedEntry>,
    order: VecDeque<((String, u32), u64)>,
    last_reclaim: Option<Instant>,
}

/// Bounded atomic raw-tx disk stage store (`<dir>/<session_pda>/<index>.tx`)
/// shared between the in-process TPU QUIC relay and Verified Staged Ingest.
pub struct ChunkStageStore {
    dir: PathBuf,
    max_files: usize,
    max_bytes: u64,
    write_seq: AtomicU64,
    tracker: Mutex<StageTracker>,
}

impl ChunkStageStore {
    pub fn open(dir: PathBuf, max_files: usize, max_bytes: u64) -> Result<Self, std::io::Error> {
        fs::create_dir_all(&dir)?;
        let mut tracker = StageTracker {
            next_seq: 0,
            total_bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
            last_reclaim: None,
        };
        Self::scan_existing(&dir, &mut tracker);
        Ok(Self {
            dir,
            max_files: max_files.max(1),
            max_bytes: max_bytes.max(1),
            write_seq: AtomicU64::new(1),
            tracker: Mutex::new(tracker),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn tracked_counts(&self) -> (usize, u64) {
        let g = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (g.entries.len(), g.total_bytes)
    }

    pub fn stage_tx(&self, meta: &PostChunkPayload, raw: &[u8]) -> Result<bool, std::io::Error> {
        if meta.index >= MAX_STAGED_CHUNK_INDEX || !is_valid_solana_pubkey(&meta.session_pda_bs58) {
            return Ok(false);
        }
        if raw.is_empty() || raw.len() > MAX_TX_V1_SIZE {
            return Ok(false);
        }

        let new_bytes = u64::try_from(raw.len()).unwrap_or(0);
        let key = (meta.session_pda_bs58.clone(), meta.index);
        let session_dir = self.dir.join(&meta.session_pda_bs58);
        let final_path = session_dir.join(format!("{}.tx", meta.index));
        let now = Instant::now();

        let (prev_entry, new_seq) = {
            let mut g = self
                .tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (need_files, need_bytes) = match g.entries.get(&key) {
                Some(old) => (0usize, new_bytes.saturating_sub(old.bytes)),
                None => (1usize, new_bytes),
            };
            if g.entries.len().saturating_add(need_files) > self.max_files
                || g.total_bytes.saturating_add(need_bytes) > self.max_bytes
            {
                let should_reclaim = g.last_reclaim.is_none_or(|prev| {
                    now.saturating_duration_since(prev) >= STAGE_RECLAIM_INTERVAL
                });
                if !should_reclaim {
                    return Ok(false);
                }
                g.last_reclaim = Some(now);
                Self::reclaim_deleted_or_stale(&mut g, now);
                let (need_files_after, need_bytes_after) = match g.entries.get(&key) {
                    Some(old) => (0usize, new_bytes.saturating_sub(old.bytes)),
                    None => (1usize, new_bytes),
                };
                if g.entries.len().saturating_add(need_files_after) > self.max_files
                    || g.total_bytes.saturating_add(need_bytes_after) > self.max_bytes
                {
                    return Ok(false);
                }
            }

            let seq = g.next_seq;
            g.next_seq = g.next_seq.wrapping_add(1);
            let prev = g.entries.insert(
                key.clone(),
                StagedEntry {
                    path: final_path.clone(),
                    bytes: new_bytes,
                    staged_at: now,
                    stale_on_scan: false,
                    seq,
                },
            );
            if let Some(ref old) = prev {
                g.total_bytes = g.total_bytes.saturating_sub(old.bytes);
            }
            g.total_bytes = g.total_bytes.saturating_add(new_bytes);
            g.order.push_back((key.clone(), seq));
            if g.order.len() > self.max_files.saturating_mul(2) {
                let tracker = &mut *g;
                let entries = &tracker.entries;
                tracker
                    .order
                    .retain(|(k, s)| entries.get(k).is_some_and(|e| e.seq == *s));
            }
            (prev, seq)
        };

        let write_result = (|| -> Result<(), std::io::Error> {
            if let Ok(meta) = fs::symlink_metadata(&session_dir)
                && (!meta.file_type().is_dir() || meta.file_type().is_symlink())
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to write through non-directory or symlinked session stage path",
                ));
            }
            fs::create_dir_all(&session_dir)?;
            let tmp_id = self.write_seq.fetch_add(1, Ordering::Relaxed);
            let tmp_path = session_dir.join(format!(
                ".{}.{}.{}.tmp",
                meta.index,
                std::process::id(),
                tmp_id
            ));
            fs::write(&tmp_path, raw)?;
            if let Err(e) = fs::rename(&tmp_path, &final_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(e);
            }
            Ok(())
        })();

        if let Err(e) = write_result {
            let mut g = self
                .tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.entries.get(&key).is_some_and(|cur| cur.seq == new_seq) {
                g.total_bytes = g.total_bytes.saturating_sub(new_bytes);
                if let Some(old) = prev_entry {
                    g.total_bytes = g.total_bytes.saturating_add(old.bytes);
                    g.entries.insert(key, old);
                } else {
                    g.entries.remove(&key);
                }
            }
            return Err(e);
        }

        Ok(true)
    }

    fn scan_existing(root: &Path, tracker: &mut StageTracker) {
        let now = Instant::now();
        let sys_now = SystemTime::now();
        let Ok(sessions) = fs::read_dir(root) else {
            return;
        };
        let mut scanned: Vec<((String, u32), StagedEntry)> = Vec::new();
        for session_entry in sessions.flatten() {
            let session_path = session_entry.path();
            if !session_path.is_dir() {
                continue;
            }
            let Some(session_name) = session_entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !is_valid_solana_pubkey(&session_name) {
                continue;
            }
            let Ok(files) = fs::read_dir(&session_path) else {
                continue;
            };
            for file_entry in files.flatten() {
                let path = file_entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(fname) = file_entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let Some(idx_str) = fname.strip_suffix(".tx") else {
                    continue;
                };
                let Ok(index) = idx_str.parse::<u32>() else {
                    continue;
                };
                let meta = file_entry.metadata().ok();
                let bytes = meta.as_ref().map_or(0, std::fs::Metadata::len);
                let modified = meta.and_then(|m| m.modified().ok());
                let (staged_at, stale_on_scan) = staged_at_from_mtime(modified, sys_now, now);
                scanned.push((
                    (session_name.clone(), index),
                    StagedEntry {
                        path,
                        bytes,
                        staged_at,
                        stale_on_scan,
                        seq: 0,
                    },
                ));
            }
        }
        // Sort oldest / already-stale entries first so FIFO reclamation always evicts stale files first.
        scanned.sort_by(|a, b| {
            b.1.stale_on_scan
                .cmp(&a.1.stale_on_scan)
                .then_with(|| a.1.staged_at.cmp(&b.1.staged_at))
        });
        for (key, mut entry) in scanned {
            let seq = tracker.next_seq;
            tracker.next_seq = tracker.next_seq.wrapping_add(1);
            tracker.total_bytes = tracker.total_bytes.saturating_add(entry.bytes);
            entry.seq = seq;
            tracker.entries.insert(key.clone(), entry);
            tracker.order.push_back((key, seq));
        }
    }

    fn reclaim_deleted_or_stale(tracker: &mut StageTracker, now: Instant) {
        let mut gone_keys = Vec::new();
        for (k, entry) in &tracker.entries {
            if !entry.path.exists() {
                gone_keys.push(k.clone());
            }
        }
        for k in gone_keys {
            if let Some(removed) = tracker.entries.remove(&k) {
                tracker.total_bytes = tracker.total_bytes.saturating_sub(removed.bytes);
            }
        }

        while let Some((front_key, front_seq)) = tracker.order.front().cloned() {
            match tracker.entries.get(&front_key) {
                Some(entry) if entry.seq != front_seq => {
                    tracker.order.pop_front();
                }
                Some(entry)
                    if entry.stale_on_scan
                        || now.saturating_duration_since(entry.staged_at) >= STAGE_STALE_TTL =>
                {
                    tracker.order.pop_front();
                    if let Some(removed) = tracker.entries.remove(&front_key) {
                        tracker.total_bytes = tracker.total_bytes.saturating_sub(removed.bytes);
                        let _ = fs::remove_file(&removed.path);
                        if let Some(parent) = removed.path.parent() {
                            let _ = fs::remove_dir(parent);
                        }
                    }
                }
                Some(_) => break,
                None => {
                    tracker.order.pop_front();
                }
            }
        }
    }
}
