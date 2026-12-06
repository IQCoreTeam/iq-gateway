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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum NetworkMode {
    Solana,
    Sepolia,
    Monad,
    MonadTestnet,
    Robinhood,
}

impl NetworkMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Solana => "solana",
            Self::Sepolia => "sepolia",
            Self::Monad => "monad",
            Self::MonadTestnet => "monadTestnet",
            Self::Robinhood => "robinhood",
        }
    }

    pub fn is_evm(self) -> bool {
        !matches!(self, Self::Solana)
    }

    pub fn all_names() -> &'static [&'static str] {
        &["solana", "sepolia", "monad", "monadTestnet", "robinhood"]
    }

    pub fn evm_networks() -> &'static [NetworkMode] {
        &[
            Self::Sepolia,
            Self::Monad,
            Self::MonadTestnet,
            Self::Robinhood,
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
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum NetworkError {
    #[error("invalid network '{0}': expected one of solana, sepolia, monad, monadTestnet, robinhood")]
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
        other => Err(NetworkError::UnknownNetwork(other.to_string())),
    }
}

pub fn parse_evm_network(raw: Option<&str>, default_net: NetworkMode) -> Result<NetworkMode, NetworkError> {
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

#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub host: String,
    pub port: u16,
    pub cache_dir: PathBuf,
    pub max_cache_bytes: u64,
    pub admin_token: Option<String>,
    pub site_sandbox_domain: Option<String>,
    pub solana_rpc_endpoints: Vec<String>,
    pub evm_rpc_endpoints: BTreeMap<NetworkMode, String>,
    pub evm_contract_overrides: BTreeMap<NetworkMode, String>,
    pub default_evm_network: NetworkMode,
    pub sse_max_per_table: usize,
    pub sse_max_global: usize,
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
        Self {
            host: DEFAULT_HOST.to_string(),
            port: DEFAULT_PORT,
            cache_dir: PathBuf::from(DEFAULT_CACHE_DIR),
            max_cache_bytes: DEFAULT_MAX_CACHE_BYTES,
            admin_token: None,
            site_sandbox_domain: None,
            solana_rpc_endpoints: vec![DEFAULT_SOLANA_RPC.to_string()],
            evm_rpc_endpoints,
            evm_contract_overrides: BTreeMap::new(),
            default_evm_network: NetworkMode::Sepolia,
            sse_max_per_table: DEFAULT_SSE_MAX_PER_TABLE,
            sse_max_global: DEFAULT_SSE_MAX_GLOBAL,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

impl GatewayConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();

        if let Ok(host) = std::env::var("HOST")
            && !host.trim().is_empty()
        {
            cfg.host = host.trim().to_string();
        }
        if let Ok(port_str) = std::env::var("PORT")
            && let Ok(port) = port_str.trim().parse::<u16>()
        {
            cfg.port = port;
        }
        if let Ok(dir) = std::env::var("CACHE_DIR")
            && !dir.trim().is_empty()
        {
            cfg.cache_dir = PathBuf::from(dir.trim());
        }
        if let Ok(size_str) = std::env::var("MAX_CACHE_SIZE")
            && let Some(bytes) = parse_size_bytes(&size_str)
        {
            cfg.max_cache_bytes = bytes;
        }
        if let Ok(token) = std::env::var("ADMIN_TOKEN") {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                cfg.admin_token = Some(trimmed.to_string());
            }
        }
        if let Ok(domain) = std::env::var("SITE_SANDBOX_DOMAIN") {
            let normalized = domain.trim().trim_start_matches('.').to_ascii_lowercase();
            if !normalized.is_empty() {
                cfg.site_sandbox_domain = Some(normalized);
            }
        }
        if let Ok(list) = std::env::var("SOLANA_RPC_ENDPOINTS") {
            let endpoints: Vec<String> = list
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if !endpoints.is_empty() {
                cfg.solana_rpc_endpoints = endpoints;
            }
        } else if let Ok(single) = std::env::var("SOLANA_RPC_ENDPOINT")
            && !single.trim().is_empty()
        {
            cfg.solana_rpc_endpoints = vec![single.trim().to_string()];
        }

        let fallback_evm = std::env::var("IQETH_RPC_ENDPOINT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let env_keys = [
            (NetworkMode::Sepolia, "IQETH_RPC_SEPOLIA"),
            (NetworkMode::Monad, "IQETH_RPC_MONAD"),
            (NetworkMode::MonadTestnet, "IQETH_RPC_MONADTESTNET"),
            (NetworkMode::Robinhood, "IQETH_RPC_ROBINHOOD"),
        ];
        for (net, key) in env_keys {
            if let Ok(url) = std::env::var(key)
                && !url.trim().is_empty()
            {
                cfg.evm_rpc_endpoints.insert(net, url.trim().to_string());
            } else if let Some(ref fb) = fallback_evm {
                cfg.evm_rpc_endpoints.insert(net, fb.clone());
            }
        }

        if let Ok(def_net) = std::env::var("IQETH_DEFAULT_NETWORK")
            && let Ok(parsed) = parse_network(def_net.trim())
            && parsed.is_evm()
        {
            cfg.default_evm_network = parsed;
        }

        if let Ok(v) = std::env::var("SSE_MAX_PER_TABLE")
            && let Ok(n) = v.trim().parse::<usize>()
            && n > 0
        {
            cfg.sse_max_per_table = n;
        }
        if let Ok(v) = std::env::var("SSE_MAX_GLOBAL")
            && let Ok(n) = v.trim().parse::<usize>()
            && n > 0
        {
            cfg.sse_max_global = n;
        }
        if let Ok(v) = std::env::var("VERSION")
            && !v.trim().is_empty()
        {
            cfg.version = v.trim().to_string();
        }

        cfg
    }

    pub fn evm_rpc_url(&self, net: NetworkMode) -> Option<&str> {
        self.evm_rpc_endpoints.get(&net).map(String::as_str)
    }

    pub fn evm_contract_address(&self, net: NetworkMode) -> Option<&str> {
        if let Some(custom) = self.evm_contract_overrides.get(&net) {
            return Some(custom.as_str());
        }
        evm_network_spec(net).map(|s| s.contract_address)
    }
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
