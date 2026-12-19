use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_HOST: &str = "0.0.0.0";
pub const DEFAULT_PORT: u16 = 3000;
pub const DEFAULT_CACHE_DIR: &str = "./cache";
pub const DEFAULT_MAX_CACHE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
pub const DEFAULT_SOLANA_RPC: &str = "https://api.mainnet-beta.solana.com";
pub const DEFAULT_SSE_MAX_PER_TABLE: usize = 64;
pub const DEFAULT_SSE_MAX_GLOBAL: usize = 1024;
pub const MAX_NOTIFY_BODY_BYTES_HTTP: usize = 64 * 1024;
pub const DEFAULT_MAX_MEDIA_MIB: u64 = 100;
pub const MAX_ALLOWED_MEDIA_MIB: u64 = 1024;
pub const DEFAULT_TPU_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_TPU_MAX_BATCH: usize = 512;
pub const DEFAULT_TPU_ENDPOINTS: usize = 5;
pub const DEFAULT_TPU_FANOUT: usize = 4;
pub const DEFAULT_TPU_CONCURRENCY: usize = 256;
pub const DEFAULT_TPU_MAX_INFLIGHT: usize = 16;
pub const DEFAULT_STAGE_MAX_FILES: usize = 500_000;
pub const DEFAULT_STAGE_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const DEFAULT_TPU_DEDUP_TTL_SECS: u64 = 2;
pub const DEFAULT_TPU_DEDUP_MAX_ENTRIES: usize = 65_536;
pub const DEFAULT_SITE_CHUNK_CACHE_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_BLOCKZILLA_TIMEOUT_MS: u64 = 2_500;
pub const DEFAULT_BLOCKZILLA_ARCHIVE_URL: &str =
    "https://pub-97348740d6ef467aa2f1b4b62daa98dc.r2.dev/compact-v2/blockzilla-20261004";
pub const DEFAULT_BSC_DEPLOY_BLOCK: u64 = 140_027_903;
pub const DEFAULT_EVM_LOGS_SPAN: u64 = 50_000;
pub const DEFAULT_EVM_LOGS_MIN_SPAN: u64 = 50;
pub const DEFAULT_EVM_LOGS_MAX_CHUNKS: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum NetworkMode {
    Solana,
    Sepolia,
    Monad,
    MonadTestnet,
    Robinhood,
    Bsc,
}

impl NetworkMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Solana => "solana",
            Self::Sepolia => "sepolia",
            Self::Monad => "monad",
            Self::MonadTestnet => "monadTestnet",
            Self::Robinhood => "robinhood",
            Self::Bsc => "bsc",
        }
    }

    pub fn is_evm(self) -> bool {
        !matches!(self, Self::Solana)
    }

    pub fn all_names() -> &'static [&'static str] {
        &[
            "solana",
            "sepolia",
            "monad",
            "monadTestnet",
            "robinhood",
            "bsc",
        ]
    }

    pub fn evm_networks() -> &'static [NetworkMode] {
        &[
            Self::Sepolia,
            Self::Monad,
            Self::MonadTestnet,
            Self::Robinhood,
            Self::Bsc,
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvmNetworkSpec {
    pub network: NetworkMode,
    pub chain_id: u64,
    pub default_rpc: &'static str,
    pub contract_address: &'static str,
    pub currency: &'static str,
    pub explorer: &'static str,
}

pub fn evm_network_spec(network: NetworkMode) -> Option<EvmNetworkSpec> {
    match network {
        NetworkMode::Solana => None,
        NetworkMode::Sepolia => Some(EvmNetworkSpec {
            network: NetworkMode::Sepolia,
            chain_id: 11_155_111,
            default_rpc: "https://ethereum-sepolia-rpc.publicnode.com",
            contract_address: "0x246A08D9fdD9b3990A88eD1f2DF1A87239839F07",
            currency: "ETH",
            explorer: "https://sepolia.etherscan.io",
        }),
        NetworkMode::Monad => Some(EvmNetworkSpec {
            network: NetworkMode::Monad,
            chain_id: 143,
            default_rpc: "https://rpc.monad.xyz",
            contract_address: "0x7ae06f87Cf93606DA2BD6A281afB28028cAE233D",
            currency: "MON",
            explorer: "https://monadvision.com",
        }),
        NetworkMode::MonadTestnet => Some(EvmNetworkSpec {
            network: NetworkMode::MonadTestnet,
            chain_id: 10_143,
            default_rpc: "https://testnet-rpc.monad.xyz",
            contract_address: "0x3379883538C068978e199472b5D127055c734867",
            currency: "MON",
            explorer: "https://testnet.monadexplorer.com",
        }),
        NetworkMode::Robinhood => Some(EvmNetworkSpec {
            network: NetworkMode::Robinhood,
            chain_id: 4_663,
            default_rpc: "https://rpc.mainnet.chain.robinhood.com",
            contract_address: "0x88af59e58C7E5DcbE7cc12972B90cff3fEEF7223",
            currency: "ETH",
            explorer: "https://robinhoodchain.blockscout.com",
        }),
        NetworkMode::Bsc => Some(EvmNetworkSpec {
            network: NetworkMode::Bsc,
            chain_id: 56,
            default_rpc: "https://bsc-dataseed.bnbchain.org",
            contract_address: "0x88af59e58C7E5DcbE7cc12972B90cff3fEEF7223",
            currency: "BNB",
            explorer: "https://bscscan.com",
        }),
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum NetworkError {
    #[error(
        "invalid network '{0}': expected one of solana, sepolia, monad, monadTestnet, robinhood, bsc"
    )]
    UnknownNetwork(String),
    #[error("network '{0}' is not an EVM network")]
    ExpectedEvmNetwork(String),
}

/// Strictly validates network names using an explicit match table so prototype
/// or injection keys like "__proto__", "constructor", or "toString" always fail closed.
pub fn parse_network(raw: &str) -> Result<NetworkMode, NetworkError> {
    match raw {
        "solana" => Ok(NetworkMode::Solana),
        "sepolia" => Ok(NetworkMode::Sepolia),
        "monad" => Ok(NetworkMode::Monad),
        "monadTestnet" => Ok(NetworkMode::MonadTestnet),
        "robinhood" => Ok(NetworkMode::Robinhood),
        "bsc" => Ok(NetworkMode::Bsc),
        other => Err(NetworkError::UnknownNetwork(other.to_string())),
    }
}

pub fn parse_evm_network(
    raw: Option<&str>,
    default_net: NetworkMode,
) -> Result<NetworkMode, NetworkError> {
    let net = match raw {
        Some(value) if !value.is_empty() => parse_network(value)?,
        _ => default_net,
    };
    if !net.is_evm() {
        return Err(NetworkError::ExpectedEvmNetwork(net.as_str().to_string()));
    }
    Ok(net)
}

pub fn is_valid_evm_tx_hash(s: &str) -> bool {
    let Some(hex_part) = s.strip_prefix("0x") else {
        return false;
    };
    hex_part.len() == 64 && hex_part.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn is_valid_evm_address(s: &str) -> bool {
    let Some(hex_part) = s.strip_prefix("0x") else {
        return false;
    };
    hex_part.len() == 40 && hex_part.bytes().all(|b| b.is_ascii_hexdigit())
}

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

/// Resolves the target chain from an identifier and optional `?network=` query.
/// An explicit `?network=` is ALWAYS strictly validated first (returning 400 on unknown values).
pub fn resolve_network_for_id(
    id: &str,
    network_param: Option<&str>,
    default_evm: NetworkMode,
) -> Result<NetworkMode, NetworkError> {
    if let Some(raw) = network_param
        && !raw.is_empty()
    {
        return parse_network(raw);
    }
    if id.starts_with("0x") || id.starts_with("0X") {
        if default_evm.is_evm() {
            Ok(default_evm)
        } else {
            Ok(NetworkMode::Sepolia)
        }
    } else {
        Ok(NetworkMode::Solana)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TpuMode {
    Disabled,
    LocalMock {
        validators: usize,
    },
    Mainnet {
        rpc_url: String,
        confirm_mainnet_send: bool,
        lookahead_slots: u64,
        prefer_forwards: bool,
    },
}

#[derive(Debug, Clone)]
pub struct TpuConfig {
    pub mode: TpuMode,
    pub endpoints: usize,
    pub fanout: usize,
    pub concurrency: usize,
    pub max_batch: usize,
    pub max_body_bytes: usize,
    pub max_inflight_requests: usize,
    pub stage_max_files: usize,
    pub stage_max_bytes: u64,
    pub dedup_ttl_secs: u64,
    pub dedup_max_entries: usize,
}

impl Default for TpuConfig {
    fn default() -> Self {
        Self {
            mode: TpuMode::Disabled,
            endpoints: DEFAULT_TPU_ENDPOINTS,
            fanout: DEFAULT_TPU_FANOUT,
            concurrency: DEFAULT_TPU_CONCURRENCY,
            max_batch: DEFAULT_TPU_MAX_BATCH,
            max_body_bytes: DEFAULT_TPU_MAX_BODY_BYTES,
            max_inflight_requests: DEFAULT_TPU_MAX_INFLIGHT,
            stage_max_files: DEFAULT_STAGE_MAX_FILES,
            stage_max_bytes: DEFAULT_STAGE_MAX_BYTES,
            dedup_ttl_secs: DEFAULT_TPU_DEDUP_TTL_SECS,
            dedup_max_entries: DEFAULT_TPU_DEDUP_MAX_ENTRIES,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub host: String,
    pub port: u16,
    pub cache_dir: PathBuf,
    pub max_cache_bytes: u64,
    pub site_chunk_cache_bytes: u64,
    pub max_media_mib: u64,
    pub staged_chunk_dir: Option<PathBuf>,
    pub tpu: TpuConfig,
    pub admin_token: Option<String>,
    pub site_sandbox_domain: Option<String>,
    pub solana_rpc_endpoints: Vec<String>,
    pub solana_backup_rpc_url: Option<String>,
    pub rpc_hedge_delay_ms: u64,
    pub helius_enabled: bool,
    pub blockzilla_getblock_url: Option<String>,
    pub blockzilla_timeout_ms: u64,
    pub blockzilla_archive_url: String,
    pub evm_rpc_endpoints: BTreeMap<NetworkMode, String>,
    pub evm_contract_overrides: BTreeMap<NetworkMode, String>,
    pub evm_deploy_blocks: BTreeMap<NetworkMode, u64>,
    pub evm_logs_span: u64,
    pub evm_logs_min_span: u64,
    pub default_evm_network: NetworkMode,
    pub sse_max_per_table: usize,
    pub sse_max_global: usize,
    pub bt_peer_bind: Option<String>,
    pub bt_public_addr: Option<String>,
    pub bt_upstream_gateway: Option<String>,
    pub bt_peer_only: bool,
    pub version: String,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        let mut evm_rpc_endpoints = BTreeMap::new();
        for &net in NetworkMode::evm_networks() {
            if let Some(spec) = evm_network_spec(net) {
                evm_rpc_endpoints.insert(net, spec.default_rpc.to_string());
            }
        }
        let mut evm_deploy_blocks = BTreeMap::new();
        evm_deploy_blocks.insert(NetworkMode::Bsc, DEFAULT_BSC_DEPLOY_BLOCK);
        Self {
            host: DEFAULT_HOST.to_string(),
            port: DEFAULT_PORT,
            cache_dir: PathBuf::from(DEFAULT_CACHE_DIR),
            max_cache_bytes: DEFAULT_MAX_CACHE_BYTES,
            site_chunk_cache_bytes: DEFAULT_SITE_CHUNK_CACHE_BYTES,
            max_media_mib: DEFAULT_MAX_MEDIA_MIB,
            staged_chunk_dir: None,
            tpu: TpuConfig::default(),
            admin_token: None,
            site_sandbox_domain: None,
            solana_rpc_endpoints: vec![DEFAULT_SOLANA_RPC.to_string()],
            solana_backup_rpc_url: None,
            rpc_hedge_delay_ms: 0,
            helius_enabled: false,
            blockzilla_getblock_url: None,
            blockzilla_timeout_ms: DEFAULT_BLOCKZILLA_TIMEOUT_MS,
            blockzilla_archive_url: DEFAULT_BLOCKZILLA_ARCHIVE_URL.to_string(),
            evm_rpc_endpoints,
            evm_contract_overrides: BTreeMap::new(),
            evm_deploy_blocks,
            evm_logs_span: DEFAULT_EVM_LOGS_SPAN,
            evm_logs_min_span: DEFAULT_EVM_LOGS_MIN_SPAN,
            default_evm_network: NetworkMode::Sepolia,
            sse_max_per_table: DEFAULT_SSE_MAX_PER_TABLE,
            sse_max_global: DEFAULT_SSE_MAX_GLOBAL,
            bt_peer_bind: None,
            bt_public_addr: None,
            bt_upstream_gateway: None,
            bt_peer_only: false,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

impl GatewayConfig {
    pub fn from_env() -> Self {
        Self::from_env_with(|key| std::env::var(key).ok())
    }

    pub fn from_env_with<F>(mut get_env: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut cfg = Self::default();

        if let Some(host) = get_env("HOST")
            && !host.trim().is_empty()
        {
            cfg.host = host.trim().to_string();
        }
        if let Some(port_str) = get_env("PORT")
            && let Ok(port) = port_str.trim().parse::<u16>()
        {
            cfg.port = port;
        }
        if let Some(dir) = get_env("CACHE_DIR")
            && !dir.trim().is_empty()
        {
            cfg.cache_dir = PathBuf::from(dir.trim());
        }
        if let Some(size_str) = get_env("MAX_CACHE_SIZE")
            && let Some(bytes) = parse_size_bytes(&size_str)
        {
            cfg.max_cache_bytes = bytes;
        }
        if let Some(raw) = get_env("SITE_CHUNK_CACHE_BYTES")
            && let Ok(bytes) = raw.trim().parse::<u64>()
        {
            cfg.site_chunk_cache_bytes = bytes;
        }
        if let Some(mib_str) = get_env("IQ_MAX_MEDIA_MIB")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| get_env("MAX_MEDIA_MIB").filter(|s| !s.trim().is_empty()))
            && let Some(mib) = parse_media_mib(&mib_str)
        {
            cfg.max_media_mib = mib;
        }
        if let Some(dir) = get_env("IQ_STAGED_CHUNK_DIR")
            && !dir.trim().is_empty()
        {
            cfg.staged_chunk_dir = Some(PathBuf::from(dir.trim()));
        }
        if let Some(raw) = get_env("IQ_TPU_STAGE_MAX_FILES")
            && let Ok(n) = raw.trim().parse::<usize>()
            && n > 0
        {
            cfg.tpu.stage_max_files = n;
        }
        if let Some(raw) = get_env("IQ_TPU_STAGE_MAX_BYTES")
            && let Some(bytes) = parse_size_bytes(&raw)
            && bytes > 0
        {
            cfg.tpu.stage_max_bytes = bytes;
        }
        if let Some(tpu_mode) = get_env("IQ_TPU_MODE") {
            let trimmed = tpu_mode.trim().to_ascii_lowercase();
            match trimmed.as_str() {
                "local-mock" => {
                    let validators = get_env("IQ_TPU_MOCK_VALIDATORS")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .filter(|&n| n > 0)
                        .unwrap_or(2);
                    cfg.tpu.mode = TpuMode::LocalMock { validators };
                }
                "mainnet" | "mainnet-dry-run" => {
                    let rpc_url = get_env("IQ_TPU_RPC_URL")
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| DEFAULT_SOLANA_RPC.to_string());
                    let confirm_mainnet_send = trimmed == "mainnet"
                        && matches!(
                            get_env("IQ_TPU_CONFIRM_MAINNET_SEND")
                                .as_deref()
                                .map(str::trim),
                            Some("1" | "true" | "TRUE" | "yes")
                        );
                    let lookahead_slots = get_env("IQ_TPU_LOOKAHEAD_SLOTS")
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .filter(|&n| n >= 4)
                        .unwrap_or(16);
                    let prefer_forwards = matches!(
                        get_env("IQ_TPU_PREFER_FORWARDS").as_deref().map(str::trim),
                        Some("1" | "true" | "TRUE")
                    );
                    cfg.tpu.mode = TpuMode::Mainnet {
                        rpc_url,
                        confirm_mainnet_send,
                        lookahead_slots,
                        prefer_forwards,
                    };
                }
                _ => {}
            }
        }
        if let Some(token) = get_env("ADMIN_TOKEN") {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                cfg.admin_token = Some(trimmed.to_string());
            }
        }
        if let Some(domain) = get_env("SITE_SANDBOX_DOMAIN") {
            let normalized = domain.trim().trim_start_matches('.').to_ascii_lowercase();
            if !normalized.is_empty() {
                cfg.site_sandbox_domain = Some(normalized);
            }
        }
        let cluster = get_env("SOLANA_CLUSTER")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "mainnet-beta".to_string());
        let helius_base = match cluster.as_str() {
            "mainnet-beta" | "mainnet" => Some("https://mainnet.helius-rpc.com"),
            "devnet" => Some("https://devnet.helius-rpc.com"),
            _ => None,
        };
        let mut solana_urls: Vec<String> = Vec::new();
        let mut push_unique = |url: String| {
            let trimmed = url.trim().to_string();
            if !trimmed.is_empty() && !solana_urls.contains(&trimmed) {
                solana_urls.push(trimmed);
            }
        };
        if let Some(base) = helius_base {
            let raw_keys = get_env("HELIUS_API_KEYS")
                .filter(|s| !s.trim().is_empty())
                .or_else(|| get_env("HELIUS_API_KEY").filter(|s| !s.trim().is_empty()));
            if let Some(keys_str) = raw_keys {
                for key in keys_str.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    push_unique(format!("{base}/?api-key={key}"));
                    cfg.helius_enabled = true;
                }
            }
        }
        if let Some(list) = get_env("SOLANA_RPC_ENDPOINTS") {
            for url in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                push_unique(url.to_string());
            }
        } else if let Some(single) = get_env("SOLANA_RPC_ENDPOINT")
            && !single.trim().is_empty()
        {
            push_unique(single);
        }
        if !solana_urls.is_empty() {
            cfg.solana_rpc_endpoints = solana_urls;
        }
        if let Some(backup) = get_env("SOLANA_BACKUP_RPC_URL")
            && !backup.trim().is_empty()
        {
            cfg.solana_backup_rpc_url = Some(backup.trim().to_string());
        }
        if let Some(delay_str) = get_env("RPC_HEDGE_DELAY_MS")
            && let Ok(ms) = delay_str.trim().parse::<u64>()
        {
            cfg.rpc_hedge_delay_ms = ms;
        }
        if let Some(url) = get_env("BLOCKZILLA_GETBLOCK_URL") {
            let trimmed = url.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                cfg.blockzilla_getblock_url = Some(trimmed.to_string());
            }
        }
        if let Some(raw) = get_env("BLOCKZILLA_TIMEOUT_MS")
            && let Ok(ms) = raw.trim().parse::<u64>()
            && ms >= 100
        {
            cfg.blockzilla_timeout_ms = ms;
        }
        if let Some(url) = get_env("BLOCKZILLA_ARCHIVE_URL") {
            let trimmed = url.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                cfg.blockzilla_archive_url = trimmed.to_string();
            }
        }

        let fallback_evm = get_env("IQETH_RPC_ENDPOINT")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let env_keys = [
            (NetworkMode::Sepolia, "IQETH_RPC_SEPOLIA"),
            (NetworkMode::Monad, "IQETH_RPC_MONAD"),
            (NetworkMode::MonadTestnet, "IQETH_RPC_MONADTESTNET"),
            (NetworkMode::Robinhood, "IQETH_RPC_ROBINHOOD"),
            (NetworkMode::Bsc, "IQETH_RPC_BSC"),
        ];
        for (net, key) in env_keys {
            if let Some(url) = get_env(key)
                && !url.trim().is_empty()
            {
                cfg.evm_rpc_endpoints.insert(net, url.trim().to_string());
            } else if let Some(ref fb) = fallback_evm {
                cfg.evm_rpc_endpoints.insert(net, fb.clone());
            }
        }

        let deploy_block_keys = [
            (NetworkMode::Sepolia, "IQETH_DEPLOY_BLOCK_SEPOLIA"),
            (NetworkMode::Monad, "IQETH_DEPLOY_BLOCK_MONAD"),
            (NetworkMode::MonadTestnet, "IQETH_DEPLOY_BLOCK_MONADTESTNET"),
            (NetworkMode::Robinhood, "IQETH_DEPLOY_BLOCK_ROBINHOOD"),
            (NetworkMode::Bsc, "IQETH_DEPLOY_BLOCK_BSC"),
        ];
        for (net, key) in deploy_block_keys {
            if let Some(raw) = get_env(key)
                && let Ok(block) = raw.trim().parse::<u64>()
            {
                cfg.evm_deploy_blocks.insert(net, block);
            }
        }

        if let Some(raw) = get_env("IQETH_LOGS_SPAN")
            && let Ok(span) = raw.trim().parse::<u64>()
            && span >= 1
        {
            cfg.evm_logs_span = span;
        }
        if let Some(raw) = get_env("IQETH_LOGS_MIN_SPAN")
            && let Ok(min_span) = raw.trim().parse::<u64>()
            && min_span >= 1
        {
            cfg.evm_logs_min_span = min_span;
        }

        if let Some(def_net) = get_env("IQETH_DEFAULT_NETWORK")
            && let Ok(parsed) = parse_network(def_net.trim())
            && parsed.is_evm()
        {
            cfg.default_evm_network = parsed;
        }

        if let Some(v) = get_env("SSE_MAX_PER_TABLE")
            && let Ok(n) = v.trim().parse::<usize>()
            && n > 0
        {
            cfg.sse_max_per_table = n;
        }
        if let Some(v) = get_env("SSE_MAX_GLOBAL")
            && let Ok(n) = v.trim().parse::<usize>()
            && n > 0
        {
            cfg.sse_max_global = n;
        }
        if let Some(v) = get_env("IQ_BT_PEER_BIND")
            && !v.trim().is_empty()
        {
            cfg.bt_peer_bind = Some(v.trim().to_string());
        }
        if let Some(v) = get_env("IQ_BT_PUBLIC_ADDR")
            && !v.trim().is_empty()
        {
            cfg.bt_public_addr = Some(v.trim().to_string());
        }
        if let Some(v) = get_env("IQ_BT_UPSTREAM_GATEWAY") {
            let trimmed = v.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                cfg.bt_upstream_gateway = Some(trimmed.to_string());
            }
        }
        if let Some(v) = get_env("IQ_BT_PEER_ONLY")
            && matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES")
        {
            cfg.bt_peer_only = true;
        }
        if let Some(v) = get_env("VERSION")
            && !v.trim().is_empty()
        {
            cfg.version = v.trim().to_string();
        }

        cfg
    }

    pub fn evm_rpc_url(&self, net: NetworkMode) -> Option<&str> {
        self.evm_rpc_endpoints.get(&net).map(String::as_str)
    }

    pub fn evm_deploy_block(&self, net: NetworkMode) -> Option<u64> {
        self.evm_deploy_blocks.get(&net).copied()
    }

    pub fn evm_contract_address(&self, net: NetworkMode) -> Option<&str> {
        if let Some(custom) = self.evm_contract_overrides.get(&net) {
            return Some(custom.as_str());
        }
        evm_network_spec(net).map(|s| s.contract_address)
    }

    pub fn effective_max_media_mib(&self) -> u64 {
        if self.max_media_mib == 0 {
            (self.max_cache_bytes / (1024 * 1024)).max(1)
        } else {
            self.max_media_mib
        }
    }

    pub fn max_media_bytes(&self) -> usize {
        let bytes = self.effective_max_media_mib().saturating_mul(1024 * 1024);
        usize::try_from(bytes).unwrap_or(usize::MAX)
    }

    /// Applies optional CLI overrides (`--stage-dir`, `--tpu-mode`, `--tpu-rpc`,
    /// `--confirm-mainnet-send`, `--max-media-mib`) on top of environment defaults.
    pub fn apply_cli_args(&mut self, args: impl IntoIterator<Item = String>) -> Result<(), String> {
        let mut iter = args.into_iter();
        let mut confirm_flag = false;
        let mut explicit_dry_run = false;
        let mut tpu_rpc_override: Option<String> = None;

        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--stage-dir" => {
                    let val = iter
                        .next()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "--stage-dir requires a directory path".to_string())?;
                    self.staged_chunk_dir = Some(PathBuf::from(val.trim()));
                }
                "--max-media-mib" => {
                    let raw = iter
                        .next()
                        .ok_or_else(|| "--max-media-mib requires an integer value".to_string())?;
                    let mib = parse_media_mib(&raw)
                        .ok_or_else(|| format!("invalid --max-media-mib value '{raw}'"))?;
                    self.max_media_mib = mib;
                }
                "--tpu-mode" => {
                    let mode = iter.next().ok_or_else(|| {
                        "--tpu-mode requires disabled|local-mock|mainnet|mainnet-dry-run"
                            .to_string()
                    })?;
                    let normalized = mode.trim().to_ascii_lowercase();
                    match normalized.as_str() {
                        "disabled" => {
                            explicit_dry_run = false;
                            self.tpu.mode = TpuMode::Disabled;
                        }
                        "local-mock" => {
                            explicit_dry_run = false;
                            self.tpu.mode = TpuMode::LocalMock { validators: 2 };
                        }
                        "mainnet" | "mainnet-dry-run" => {
                            explicit_dry_run = normalized == "mainnet-dry-run";
                            let rpc_url = tpu_rpc_override
                                .clone()
                                .or_else(|| self.solana_rpc_endpoints.first().cloned())
                                .unwrap_or_else(|| DEFAULT_SOLANA_RPC.to_string());
                            self.tpu.mode = TpuMode::Mainnet {
                                rpc_url,
                                confirm_mainnet_send: false,
                                lookahead_slots: 16,
                                prefer_forwards: false,
                            };
                        }
                        other => return Err(format!("unsupported --tpu-mode '{other}'")),
                    }
                }
                "--tpu-rpc" => {
                    let url = iter
                        .next()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "--tpu-rpc requires a URL".to_string())?;
                    tpu_rpc_override = Some(url.trim().to_string());
                }
                "--confirm-mainnet-send" => {
                    confirm_flag = true;
                }
                "--bt-peer-bind" => {
                    let val = iter
                        .next()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "--bt-peer-bind requires host:port".to_string())?;
                    self.bt_peer_bind = Some(val.trim().to_string());
                }
                "--bt-public-addr" => {
                    let val = iter
                        .next()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "--bt-public-addr requires host:port".to_string())?;
                    self.bt_public_addr = Some(val.trim().to_string());
                }
                "--bt-upstream-gateway" => {
                    let val = iter
                        .next()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "--bt-upstream-gateway requires a base URL".to_string())?;
                    self.bt_upstream_gateway = Some(val.trim().trim_end_matches('/').to_string());
                }
                "--bt-peer-only" => {
                    self.bt_peer_only = true;
                }
                _ => {}
            }
        }

        if confirm_flag {
            if explicit_dry_run {
                return Err(
                    "--confirm-mainnet-send cannot be combined with --tpu-mode mainnet-dry-run"
                        .to_string(),
                );
            }
            if !matches!(self.tpu.mode, TpuMode::Mainnet { .. }) {
                return Err("--confirm-mainnet-send requires --tpu-mode mainnet".to_string());
            }
        }

        if let TpuMode::Mainnet {
            ref mut rpc_url,
            ref mut confirm_mainnet_send,
            ..
        } = self.tpu.mode
        {
            if let Some(url) = tpu_rpc_override {
                *rpc_url = url;
            }
            if confirm_flag {
                *confirm_mainnet_send = true;
            }
        }
        Ok(())
    }
}

pub fn parse_media_mib(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok()
}

pub fn parse_size_bytes(raw: &str) -> Option<u64> {
    let trimmed = raw.trim().to_ascii_uppercase();
    if trimmed.is_empty() {
        return None;
    }
    let (num_str, mult): (&str, u64) = if let Some(s) = trimmed.strip_suffix("GB") {
        (s, 1024 * 1024 * 1024)
    } else if let Some(s) = trimmed.strip_suffix("MB") {
        (s, 1024 * 1024)
    } else if let Some(s) = trimmed.strip_suffix("KB") {
        (s, 1024)
    } else if let Some(s) = trimmed.strip_suffix('B') {
        (s, 1)
    } else {
        (trimmed.as_str(), 1)
    };
    let val = num_str.trim().parse::<u64>().ok()?;
    val.checked_mul(mult)
}
