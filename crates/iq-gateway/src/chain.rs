use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cache::ReadOutcome;
use crate::config::{GatewayConfig, NetworkMode};
use crate::metrics::GatewayMetrics;
use crate::verified::{
    VerifiedCacheWriteDisposition, VerifiedControllers, VerifiedEvmCallKind,
    VerifiedGateCheckResult, VerifiedTxExecOutcome,
};

const RPC_TIMEOUT_SECS: u64 = 15;
const LAMPORTS_PER_SOL: f64 = 1_000_000_000.0;
const MIN_SOL_FOR_POST_LAMPORTS: u64 = 5_000_000;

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
        let hex_part = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X"))?;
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

pub struct ChainClient {
    http: Client,
    config: GatewayConfig,
    solana_rr: AtomicUsize,
    metrics: Arc<GatewayMetrics>,
    verified: Arc<VerifiedControllers>,
}

impl ChainClient {
    pub fn new(
        config: GatewayConfig,
        metrics: Arc<GatewayMetrics>,
        verified: Arc<VerifiedControllers>,
    ) -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            .timeout(Duration::from_secs(RPC_TIMEOUT_SECS))
            .build()?;
        Ok(Self {
            http,
            config,
            solana_rr: AtomicUsize::new(0),
            metrics,
            verified,
        })
    }

    async fn solana_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let endpoints = &self.config.solana_rpc_endpoints;
        if endpoints.is_empty() {
            return Err("no Solana RPC endpoints configured".to_string());
        }
        let start = self.solana_rr.fetch_add(1, Ordering::Relaxed) % endpoints.len();
        let mut last_err = String::from("solana rpc request failed");

        for offset in 0..endpoints.len() {
            let idx = (start + offset) % endpoints.len();
            let Some(url) = endpoints.get(idx) else {
                continue;
            };
            self.metrics.rpc_calls_total.fetch_add(1, Ordering::Relaxed);
            let payload = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params,
            });
            match self.http.post(url).json(&payload).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.as_u16() == 429 || status.is_server_error() {
                        self.metrics.rpc_errors_total.fetch_add(1, Ordering::Relaxed);
                        last_err = format!("solana rpc http {}", status.as_u16());
                        continue;
                    }
                    match resp.json::<Value>().await {
                        Ok(body) => {
                            if let Some(err) = body.get("error") {
                                self.metrics.rpc_errors_total.fetch_add(1, Ordering::Relaxed);
                                last_err = format!("solana rpc error: {err}");
                                continue;
                            }
                            return Ok(body.get("result").cloned().unwrap_or(Value::Null));
                        }
                        Err(e) => {
                            self.metrics.rpc_errors_total.fetch_add(1, Ordering::Relaxed);
                            last_err = format!("solana rpc json decode error: {e}");
                        }
                    }
                }
                Err(e) => {
                    self.metrics.rpc_errors_total.fetch_add(1, Ordering::Relaxed);
                    last_err = format!("solana rpc transport error: {e}");
                }
            }
        }
        Err(last_err)
    }

    async fn evm_rpc(&self, net: NetworkMode, method: &str, params: Value) -> Result<Value, String> {
        let url = self
            .config
            .evm_rpc_url(net)
            .ok_or_else(|| format!("no EVM RPC configured for {}", net.as_str()))?;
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
                self.metrics.rpc_errors_total.fetch_add(1, Ordering::Relaxed);
                format!("evm rpc transport error: {e}")
            })?;
        let status = resp.status();
        if status.as_u16() == 429 || status.is_server_error() {
            self.metrics.rpc_errors_total.fetch_add(1, Ordering::Relaxed);
            return Err(format!("evm rpc http {}", status.as_u16()));
        }
        let body = resp.json::<Value>().await.map_err(|e| {
            self.metrics.rpc_errors_total.fetch_add(1, Ordering::Relaxed);
            format!("evm rpc json decode error: {e}")
        })?;
        if let Some(err) = body.get("error") {
            self.metrics.rpc_errors_total.fetch_add(1, Ordering::Relaxed);
            return Err(format!("evm rpc error: {err}"));
        }
        Ok(body.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Reads an asset payload on Solana or EVM, driving `txv1_read_machine` to enforce
    /// fail-closed `meta.err` / `receipt.status == 1`, ALT lookup safety, and zero
    /// transient-error negative-cache poisoning.
    pub async fn read_asset(&self, net: NetworkMode, id: &str) -> ReadOutcome<ChainAsset> {
        if net.is_evm() {
            self.read_evm_asset(net, id).await
        } else {
            self.read_solana_asset(id).await
        }
    }

    async fn read_solana_asset(&self, sig: &str) -> ReadOutcome<ChainAsset> {
        let tx = match self
            .solana_rpc(
                "getTransaction",
                json!([sig, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 0 }]),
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
        let has_loaded_alt = tx.pointer("/meta/loadedAddresses").is_some_and(|v| !v.is_null());

        if is_v0 && !has_loaded_alt {
            let _ = self
                .verified
                .verify_solana_read_walk(1, true, false, &[]);
            return ReadOutcome::TransientError(
                "versioned Solana transaction missing meta.loadedAddresses".to_string(),
            );
        }

        let has_err = tx
            .pointer("/meta/err")
            .is_some_and(|e| !e.is_null());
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
            Ok(state) if state.cache_disposition == VerifiedCacheWriteDisposition::CacheStoreVerified => {}
            _ => return ReadOutcome::TransientError("txv1 verification did not reach reassembled".to_string()),
        }

        let (data, metadata) = extract_solana_tx_payload(&tx);
        let Some(data) = data else {
            return ReadOutcome::PermanentMiss;
        };
        let signer = extract_solana_signer(&tx);
        let block_time = tx.get("blockTime").and_then(Value::as_i64);
        let slot = tx.get("slot").and_then(Value::as_u64);

        ReadOutcome::Found(ChainAsset {
            id: sig.to_string(),
            chain: NetworkMode::Solana.as_str().to_string(),
            data,
            metadata,
            signer,
            block_time,
            slot,
        })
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

        let fn_kind = classify_evm_call(&tx);
        let walk = self.verified.verify_evm_read_walk(
            1,
            fn_kind,
            &[VerifiedTxExecOutcome::TxConfirmedOk],
        );
        let Ok((state, _path_idx, data_idx)) = walk else {
            return ReadOutcome::PermanentMiss;
        };
        if state.cache_disposition != VerifiedCacheWriteDisposition::CacheStoreVerified {
            return ReadOutcome::TransientError("evm txv1 read did not verify".to_string());
        }

        let Some(data) = extract_evm_tx_payload(&tx, usize::try_from(data_idx).unwrap_or(3)) else {
            return ReadOutcome::PermanentMiss;
        };
        let signer = tx.get("from").and_then(Value::as_str).map(ToOwned::to_owned);
        let slot = receipt
            .get("blockNumber")
            .and_then(Value::as_str)
            .and_then(parse_u128_decimal_or_hex)
            .and_then(|v| u64::try_from(v).ok());

        ReadOutcome::Found(ChainAsset {
            id: tx_hash.to_string(),
            chain: net.as_str().to_string(),
            data,
            metadata: String::new(),
            signer,
            block_time: None,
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
                json!([tx_sig, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 0 }]),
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
            return NotifyVerification::FailedOnChain("solana transaction failed (meta.err != null)".to_string());
        }

        let keys = collect_solana_account_keys(&tx);
        if !keys.iter().any(|k| k == table_pda) {
            return NotifyVerification::ForeignTable(format!(
                "transaction does not reference table PDA {table_pda}"
            ));
        }

        let (payload, _meta) = extract_solana_tx_payload(&tx);
        let Some(payload_str) = payload else {
            return NotifyVerification::FailedOnChain("transaction contains no decodable IQ row".to_string());
        };
        let signer = extract_solana_signer(&tx);
        let block_time = tx.get("blockTime").and_then(Value::as_i64);

        let mut row = match serde_json::from_str::<Value>(&payload_str) {
            Ok(Value::Object(map)) => Value::Object(map),
            _ => json!({ "body": payload_str }),
        };
        if let Value::Object(ref mut map) = row {
            map.insert("__txSignature".to_string(), Value::String(tx_sig.to_string()));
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
    /// - Decodes the row strictly from chain data.
    pub async fn verify_evm_notify_tx(
        &self,
        net: NetworkMode,
        db_root: &str,
        table_name: &str,
        tx_hash: &str,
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
            return NotifyVerification::FailedOnChain("evm transaction reverted (receipt.status != 1)".to_string());
        }

        if let Some(expected_contract) = self.config.evm_contract_address(net) {
            let actual_to = tx.get("to").and_then(Value::as_str).unwrap_or("");
            if !actual_to.eq_ignore_ascii_case(expected_contract) {
                return NotifyVerification::ForeignTable(format!(
                    "transaction target {actual_to} does not match contract {expected_contract}"
                ));
            }
        }

        if let Some(iq_obj) = tx.get("iq") {
            let tx_root = iq_obj.get("dbRootId").and_then(Value::as_str).unwrap_or("");
            let tx_table = iq_obj.get("tableName").and_then(Value::as_str).unwrap_or("");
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
        let data_idx = usize::try_from(
            iq_gateway_rust_gen::txv1_read::evm_data_arg_index(fn_kind).max(3),
        )
        .unwrap_or(3);
        let Some(payload_str) = extract_evm_tx_payload(&tx, data_idx) else {
            return NotifyVerification::FailedOnChain("evm transaction contains no decodable IQ row".to_string());
        };
        let signer = tx.get("from").and_then(Value::as_str).map(ToOwned::to_owned);

        let mut row = match serde_json::from_str::<Value>(&payload_str) {
            Ok(Value::Object(map)) => Value::Object(map),
            _ => json!({ "body": payload_str }),
        };
        if let Value::Object(ref mut map) = row {
            map.insert("__txHash".to_string(), Value::String(tx_hash.to_string()));
            if let Some(ref s) = signer {
                map.insert("__signer".to_string(), Value::String(s.clone()));
            }
        }

        NotifyVerification::Verified {
            row,
            signer,
            block_time: None,
        }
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
        let meta = self
            .solana_rpc("iq_getTableMeta", json!([table_pda]))
            .await?;
        if meta.is_null() {
            return Ok(None);
        }

        let lamports_res = self
            .solana_rpc("getBalance", json!([wallet]))
            .await?;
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
                gate_result: if meets_sol { "GateAllowed" } else { "GateDenied" }.to_string(),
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
}

pub fn parse_u128_decimal_or_hex(raw: &str) -> Option<u128> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex_str) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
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
    if let Some(arr) = tx.pointer("/transaction/message/accountKeys").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                keys.push(s.to_string());
            } else if let Some(pk) = item.get("pubkey").and_then(Value::as_str) {
                keys.push(pk.to_string());
            }
        }
    }
    for sub in ["/meta/loadedAddresses/writable", "/meta/loadedAddresses/readonly"] {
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
        .and_then(|v| v.as_str().or_else(|| v.get("pubkey").and_then(Value::as_str)))
        .map(ToOwned::to_owned)
}

fn extract_solana_tx_payload(tx: &Value) -> (Option<String>, String) {
    if let Some(iq) = tx.get("iq") {
        let data = iq.get("data").and_then(Value::as_str).map(ToOwned::to_owned);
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

/// Decodes asset data string into raw bytes, unwrapping data URLs or base64 if encoded.
pub fn decode_asset_bytes(data: &str) -> Vec<u8> {
    if let Some(rest) = data.strip_prefix("data:")
        && let Some((header, payload)) = rest.split_once(',')
        && header.to_ascii_lowercase().contains(";base64")
        && let Ok(decoded) = BASE64_STD.decode(payload.trim())
    {
        return decoded;
    }
    data.as_bytes().to_vec()
}
