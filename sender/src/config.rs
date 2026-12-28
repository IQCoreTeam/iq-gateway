use std::path::PathBuf;

pub const DEFAULT_SOLANA_RPC: &str = "https://api.mainnet-beta.solana.com";
pub const DEFAULT_SENDER_HOST: &str = "0.0.0.0";
pub const DEFAULT_SENDER_PORT: u16 = 3001;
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
pub const DEFAULT_TPU_IDLE_SLEEP_SECS: u64 = 60;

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
    pub idle_sleep_secs: u64,
    pub identity_keypair_path: Option<PathBuf>,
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
            idle_sleep_secs: DEFAULT_TPU_IDLE_SLEEP_SECS,
            identity_keypair_path: None,
        }
    }
}

pub fn is_env_truthy(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

fn is_env_falsy(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim),
        Some("0" | "false" | "FALSE" | "no" | "NO")
    )
}

impl TpuConfig {
    /// Parses TPU relay configuration from environment variables.
    ///
    /// When `default_mainnet_if_unset` is `false` (embedded `iq-gateway`), TPU stays
    /// `TpuMode::Disabled` unless `IQ_TPU_MODE` or `TPU_BLAST_ENABLED=true` opts in.
    /// When `default_mainnet_if_unset` is `true` (standalone `iq-sender`), omitting both
    /// defaults to mainnet mode (dry-run unless `IQ_TPU_CONFIRM_MAINNET_SEND=1`).
    pub fn from_env_with<F>(
        mut get_env: F,
        fallback_rpc: Option<&str>,
        default_mainnet_if_unset: bool,
    ) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut cfg = Self::default();

        if let Some(raw) = get_env("IQ_TPU_STAGE_MAX_FILES")
            && let Ok(n) = raw.trim().parse::<usize>()
            && n > 0
        {
            cfg.stage_max_files = n;
        }
        if let Some(raw) = get_env("IQ_TPU_STAGE_MAX_BYTES")
            && let Some(bytes) = parse_size_bytes(&raw)
            && bytes > 0
        {
            cfg.stage_max_bytes = bytes;
        }
        if let Some(raw) = get_env("IQ_TPU_MAX_INFLIGHT")
            && let Ok(n) = raw.trim().parse::<usize>()
            && n > 0
        {
            cfg.max_inflight_requests = n;
        }
        if let Some(raw) = get_env("IQ_TPU_IDLE_SLEEP_SECS")
            && let Ok(secs) = raw.trim().parse::<u64>()
        {
            cfg.idle_sleep_secs = secs;
        }
        if let Some(path) = get_env("TPU_IDENTITY_KEYPAIR_PATH")
            && !path.trim().is_empty()
        {
            cfg.identity_keypair_path = Some(PathBuf::from(path.trim()));
        }

        let build_mainnet = |get_env: &mut F, confirm_mainnet_send: bool| {
            let rpc_url = get_env("IQ_TPU_RPC_URL")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    get_env("SOLANA_RPC_URL")
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    fallback_rpc
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(|| DEFAULT_SOLANA_RPC.to_string());
            let lookahead_slots = get_env("IQ_TPU_LOOKAHEAD_SLOTS")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|&n| n >= 4)
                .unwrap_or(16);
            let prefer_forwards = is_env_truthy(get_env("IQ_TPU_PREFER_FORWARDS").as_deref());
            TpuMode::Mainnet {
                rpc_url,
                confirm_mainnet_send,
                lookahead_slots,
                prefer_forwards,
            }
        };

        let explicit_mode = get_env("IQ_TPU_MODE")
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        if let Some(trimmed) = explicit_mode {
            match trimmed.as_str() {
                "disabled" => {
                    cfg.mode = TpuMode::Disabled;
                }
                "local-mock" => {
                    let validators = get_env("IQ_TPU_MOCK_VALIDATORS")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .filter(|&n| n > 0)
                        .unwrap_or(2);
                    cfg.mode = TpuMode::LocalMock { validators };
                }
                "mainnet" | "mainnet-dry-run" => {
                    let confirm = trimmed == "mainnet"
                        && is_env_truthy(get_env("IQ_TPU_CONFIRM_MAINNET_SEND").as_deref());
                    cfg.mode = build_mainnet(&mut get_env, confirm);
                }
                _ => {}
            }
        } else {
            let blast_env = get_env("TPU_BLAST_ENABLED");
            if is_env_truthy(blast_env.as_deref()) {
                let confirm = !is_env_falsy(get_env("IQ_TPU_CONFIRM_MAINNET_SEND").as_deref());
                cfg.mode = build_mainnet(&mut get_env, confirm);
            } else if !is_env_falsy(blast_env.as_deref()) && default_mainnet_if_unset {
                let confirm = is_env_truthy(get_env("IQ_TPU_CONFIRM_MAINNET_SEND").as_deref());
                cfg.mode = build_mainnet(&mut get_env, confirm);
            }
        }

        cfg
    }
}

#[derive(Debug, Clone)]
pub struct SenderConfig {
    pub bind_addr: String,
    pub tpu: TpuConfig,
    pub handoff_url: Option<String>,
    pub handoff_token: Option<String>,
    pub version: String,
}

impl Default for SenderConfig {
    fn default() -> Self {
        Self {
            bind_addr: format!("{DEFAULT_SENDER_HOST}:{DEFAULT_SENDER_PORT}"),
            tpu: TpuConfig::default(),
            handoff_url: None,
            handoff_token: None,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

impl SenderConfig {
    pub fn from_env() -> Self {
        Self::from_env_with(|key| std::env::var(key).ok())
    }

    pub fn from_env_with<F>(mut get_env: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut cfg = Self::default();

        if let Some(addr) = get_env("BIND_ADDR")
            && !addr.trim().is_empty()
        {
            cfg.bind_addr = addr.trim().to_string();
        } else {
            let host = get_env("HOST")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_SENDER_HOST.to_string());
            let port = get_env("PORT")
                .and_then(|s| s.trim().parse::<u16>().ok())
                .unwrap_or(DEFAULT_SENDER_PORT);
            cfg.bind_addr = format!("{host}:{port}");
        }

        let fallback_rpc = get_env("SOLANA_RPC_ENDPOINT")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        cfg.tpu = TpuConfig::from_env_with(&mut get_env, fallback_rpc.as_deref(), true);

        if let Some(url) = get_env("IQ_GATEWAY_HANDOFF_URL") {
            let trimmed = url.trim();
            if !trimmed.is_empty() {
                cfg.handoff_url = Some(trimmed.to_string());
            }
        }
        if let Some(tok) = get_env("IQ_HANDOFF_TOKEN") {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                cfg.handoff_token = Some(trimmed.to_string());
            }
        }
        if let Some(v) = get_env("VERSION")
            && !v.trim().is_empty()
        {
            cfg.version = v.trim().to_string();
        }

        cfg
    }

    pub fn apply_cli_args(&mut self, args: impl IntoIterator<Item = String>) -> Result<(), String> {
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            if arg == "--tpu-identity-keypair" {
                let path = iter
                    .next()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "--tpu-identity-keypair requires a file path".to_string())?;
                self.tpu.identity_keypair_path = Some(PathBuf::from(path.trim()));
            }
        }
        Ok(())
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
    } else if let Some(s) = trimmed.strip_suffix('G') {
        (s, 1024 * 1024 * 1024)
    } else if let Some(s) = trimmed.strip_suffix('M') {
        (s, 1024 * 1024)
    } else if let Some(s) = trimmed.strip_suffix('K') {
        (s, 1024)
    } else if let Some(s) = trimmed.strip_suffix('B') {
        (s, 1)
    } else {
        (trimmed.as_str(), 1)
    };
    let num: u64 = num_str.trim().parse().ok()?;
    num.checked_mul(mult)
}
