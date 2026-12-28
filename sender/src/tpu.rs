use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use bytes::Bytes;
use ed25519_dalek::SigningKey;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{
    ClientConfig, Connection, Endpoint, EndpointConfig, IdleTimeout, ServerConfig, TokioRuntime,
    TransportConfig, VarInt,
};
use rand::rngs::OsRng;
use rayon::prelude::*;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    DigitallySignedStruct, DistinguishedName, Error as RustlsError, NamedGroup, SignatureScheme,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::sync::{Mutex, Notify, Semaphore, watch};

use crate::config::{TpuConfig, TpuMode};
use crate::sink::{StageSink, StageSinkHealth, StageableChunk};
use crate::tx_filter::{
    FilterRejectReason, FilterRejection, MAX_TX_V1_SIZE, RecentSigDedup, TxAllowlistFilter,
    ValidatedTx,
};

#[derive(Debug, Default)]
pub struct TpuMetrics {
    pub batches_total: AtomicU64,
    pub txs_blasted_total: AtomicU64,
    pub txs_rejected_total: AtomicU64,
    pub txs_deduped_total: AtomicU64,
    pub txs_staged_total: AtomicU64,
}

const JSONRPC_ERR_PARSE: i64 = -32700;
const JSONRPC_ERR_INVALID_REQUEST: i64 = -32600;
const JSONRPC_ERR_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_ERR_INVALID_PARAMS: i64 = -32602;
const JSONRPC_ERR_TX_REJECTED: i64 = -32003;
const JSONRPC_ERR_NODE_UNHEALTHY: i64 = -32005;
const MAX_ENCODED_BASE58_TX_LEN: usize = 8192;

const SOLANA_TPU_ALPN: &[u8] = b"solana-tpu";
const WAKE_FAILED_MSG: &str = "TPU sender wake failed; fall back to RPC";
const MOCK_DELIVERY_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
pub const TPU_ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(1600);
pub const TPU_IDLE_POLL_INTERVAL: Duration = Duration::from_secs(20);
pub const TPU_ACTIVE_WINDOW: Duration = Duration::from_secs(60);
pub const TPU_CLUSTER_NODES_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
pub const TPU_ERROR_BACKOFF_MAX: Duration = Duration::from_secs(60);
pub const TPU_WAKE_TIMEOUT: Duration = Duration::from_secs(4);
pub const TPU_TOPOLOGY_MAX_AGE: Duration = Duration::from_secs(15);

fn elapsed_ms(started_at: Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Returns whether a blast was observed within `window` (`last_blast_at_ms == 0` is idle).
pub fn is_tpu_active_within(last_blast_at_ms: u64, now_offset_ms: u64, window: Duration) -> bool {
    let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
    last_blast_at_ms > 0 && now_offset_ms.saturating_sub(last_blast_at_ms) <= window_ms
}

/// Returns whether a blast was observed within `TPU_ACTIVE_WINDOW` (`last_blast_at_ms == 0` is idle).
pub fn is_tpu_active(last_blast_at_ms: u64, now_offset_ms: u64) -> bool {
    is_tpu_active_within(last_blast_at_ms, now_offset_ms, TPU_ACTIVE_WINDOW)
}

/// Computes the next TPU leader-schedule poll delay with idle slowdown and capped exponential error backoff.
pub fn tpu_poll_delay(is_active: bool, consecutive_errors: u32) -> Duration {
    let base = if is_active {
        TPU_ACTIVE_POLL_INTERVAL
    } else {
        TPU_IDLE_POLL_INTERVAL
    };
    let shift = consecutive_errors.min(6);
    base.saturating_mul(1u32 << shift)
        .min(TPU_ERROR_BACKOFF_MAX)
}
const BUFFER_SIZE_LADDER: [usize; 4] = [
    8 * 1024 * 1024,
    7 * 1024 * 1024,
    4 * 1024 * 1024,
    2 * 1024 * 1024,
];

const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

const CERT_DER_PREFIX: [u8; 100] = [
    0x30, 0x81, 0xf6, 0x30, 0x81, 0xa9, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x08, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x01, 0x01, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x30, 0x16, 0x31, 0x14,
    0x30, 0x12, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x0b, 0x53, 0x6f, 0x6c, 0x61, 0x6e, 0x61, 0x20,
    0x6e, 0x6f, 0x64, 0x65, 0x30, 0x20, 0x17, 0x0d, 0x37, 0x30, 0x30, 0x31, 0x30, 0x31, 0x30, 0x30,
    0x30, 0x30, 0x30, 0x30, 0x5a, 0x18, 0x0f, 0x34, 0x30, 0x39, 0x36, 0x30, 0x31, 0x30, 0x31, 0x30,
    0x30, 0x30, 0x30, 0x30, 0x30, 0x5a, 0x30, 0x00, 0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65,
    0x70, 0x03, 0x21, 0x00,
];

const CERT_DER_EXTENSION: [u8; 117] = [
    0xa3, 0x29, 0x30, 0x27, 0x30, 0x17, 0x06, 0x03, 0x55, 0x1d, 0x11, 0x01, 0x01, 0xff, 0x04, 0x0d,
    0x30, 0x0b, 0x82, 0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x30, 0x0c, 0x06,
    0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x02, 0x30, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b,
    0x65, 0x70, 0x03, 0x41, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff,
];

fn solana_crypto_provider() -> Arc<CryptoProvider> {
    // Solana TPU validators use X25519-only TLS 1.3 (no post-quantum ML-KEM), matching Agave.
    #[allow(deprecated)]
    let mut provider = rustls::crypto::ring::default_provider();
    provider
        .kx_groups
        .retain(|kx| kx.name() == NamedGroup::X25519);
    Arc::new(provider)
}

const MAX_KEYPAIR_FILE_BYTES: u64 = 4096;

#[derive(Clone)]
pub struct QuicIdentity {
    cert_der: Vec<u8>,
    pkcs8_der: Vec<u8>,
    pubkey_bs58: String,
}

impl fmt::Debug for QuicIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicIdentity")
            .field("pubkey_bs58", &self.pubkey_bs58)
            .finish_non_exhaustive()
    }
}

impl QuicIdentity {
    fn from_signing_key(signing_key: &SigningKey) -> Self {
        let secret = signing_key.to_bytes();
        let pubkey = signing_key.verifying_key().to_bytes();

        let mut pkcs8_der = Vec::with_capacity(PKCS8_PREFIX.len() + secret.len());
        pkcs8_der.extend_from_slice(&PKCS8_PREFIX);
        pkcs8_der.extend_from_slice(&secret);

        let mut cert_der =
            Vec::with_capacity(CERT_DER_PREFIX.len() + pubkey.len() + CERT_DER_EXTENSION.len());
        cert_der.extend_from_slice(&CERT_DER_PREFIX);
        cert_der.extend_from_slice(&pubkey);
        cert_der.extend_from_slice(&CERT_DER_EXTENSION);

        Self {
            cert_der,
            pkcs8_der,
            pubkey_bs58: bs58::encode(pubkey).into_string(),
        }
    }

    pub fn generate_random() -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        Self::from_signing_key(&signing_key)
    }

    /// Builds a Solana QUIC Ed25519 client identity from standard 64-byte Solana keypair bytes
    /// (`[0..32]` Ed25519 seed, `[32..64]` public key), rejecting mismatched public keys.
    pub fn from_solana_keypair_bytes(bytes: &[u8; 64]) -> Result<Self, String> {
        let seed: [u8; 32] = bytes[..32]
            .try_into()
            .map_err(|_| "invalid Solana keypair seed slice".to_string())?;
        let expected_pubkey: [u8; 32] = bytes[32..64]
            .try_into()
            .map_err(|_| "invalid Solana keypair public key slice".to_string())?;
        let signing_key = SigningKey::from_bytes(&seed);
        let derived_pubkey = signing_key.verifying_key().to_bytes();
        if derived_pubkey != expected_pubkey {
            return Err(
                "Solana keypair public key bytes [32..64] do not match derived Ed25519 public key"
                    .to_string(),
            );
        }
        Ok(Self::from_signing_key(&signing_key))
    }

    /// Loads a standard `solana-keygen` 64-byte JSON integer array keypair file for staked swQoS.
    pub fn from_solana_keypair_file(path: &Path) -> Result<Self, String> {
        let meta = fs::metadata(path)
            .map_err(|e| format!("read TPU identity keypair metadata {}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "TPU identity keypair path {} is not a regular file",
                path.display()
            ));
        }
        if meta.len() > MAX_KEYPAIR_FILE_BYTES {
            return Err(format!(
                "TPU identity keypair file {} exceeds {MAX_KEYPAIR_FILE_BYTES} bytes",
                path.display()
            ));
        }
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("read TPU identity keypair file {}: {e}", path.display()))?;
        let parsed: Vec<u8> = serde_json::from_str(raw.trim()).map_err(|_| {
            format!(
                "invalid JSON in TPU identity keypair file {} (expected 64-byte integer array)",
                path.display()
            )
        })?;
        let keypair_bytes: [u8; 64] = parsed.try_into().map_err(|v: Vec<u8>| {
            format!(
                "invalid Solana keypair length in {}: expected 64 bytes, got {}",
                path.display(),
                v.len()
            )
        })?;
        Self::from_solana_keypair_bytes(&keypair_bytes)
    }

    pub fn pubkey_bs58(&self) -> &str {
        &self.pubkey_bs58
    }

    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    pub fn build_client_crypto(&self) -> Result<QuicClientConfig, String> {
        let provider = solana_crypto_provider();
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| format!("configure TLS 1.3 client: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(SkipServerVerification(provider)))
            .with_client_auth_cert(
                vec![CertificateDer::from(self.cert_der.clone())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.pkcs8_der.clone())),
            )
            .map_err(|e| format!("configure Ed25519 client cert: {e}"))?;
        tls.enable_early_data = false;
        tls.alpn_protocols = vec![SOLANA_TPU_ALPN.to_vec()];
        QuicClientConfig::try_from(tls).map_err(|e| format!("build quinn client config: {e}"))
    }

    fn build_server_crypto(&self) -> Result<QuicServerConfig, String> {
        let provider = solana_crypto_provider();
        let mut tls = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| format!("configure TLS 1.3 server: {e}"))?
            .with_client_cert_verifier(Arc::new(SkipClientVerification(provider)))
            .with_single_cert(
                vec![CertificateDer::from(self.cert_der.clone())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.pkcs8_der.clone())),
            )
            .map_err(|e| format!("configure Ed25519 server cert: {e}"))?;
        tls.alpn_protocols = vec![SOLANA_TPU_ALPN.to_vec()];
        QuicServerConfig::try_from(tls).map_err(|e| format!("build quinn server config: {e}"))
    }
}

#[derive(Debug)]
struct SkipServerVerification(Arc<CryptoProvider>);

impl ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Debug)]
struct SkipClientVerification(Arc<CryptoProvider>);

impl ClientCertVerifier for SkipClientVerification {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, RustlsError> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Binds a non-blocking UDP socket with large send/recv buffers (up to 8 MiB).
/// Passed to `quinn::Endpoint::new`, which uses `quinn-udp`'s `fast-apple-datapath`
/// (`sendmsg_x`/`recvmsg_x`) on macOS and UDP GSO/GRO on Linux with zero `unsafe` here.
fn bind_tuned_udp_socket(bind_addr: SocketAddr) -> Result<UdpSocket, String> {
    let domain = Domain::for_address(bind_addr);
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| format!("create UDP socket: {e}"))?;
    socket
        .set_nonblocking(true)
        .map_err(|e| format!("set UDP nonblocking: {e}"))?;
    for size in BUFFER_SIZE_LADDER {
        if socket.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
    for size in BUFFER_SIZE_LADDER {
        if socket.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    socket
        .bind(&SockAddr::from(bind_addr))
        .map_err(|e| format!("bind UDP {bind_addr}: {e}"))?;
    Ok(UdpSocket::from(socket))
}

struct QuicEndpointSlot {
    endpoint: Endpoint,
    conns: ArcSwap<HashMap<SocketAddr, Connection>>,
    control_lock: Mutex<()>,
}

struct TpuQuicPool {
    endpoints: Vec<QuicEndpointSlot>,
    rr_cursor: AtomicUsize,
    handshake_timeout: Duration,
    streams_sent: AtomicU64,
    streams_failed: AtomicU64,
}

impl TpuQuicPool {
    fn new(
        num_endpoints: usize,
        bind_ip: IpAddr,
        local_mode: bool,
        staked_identity: Option<&QuicIdentity>,
    ) -> Result<Arc<Self>, String> {
        let count = num_endpoints.max(1);
        let mut transport = TransportConfig::default();
        transport.datagram_receive_buffer_size(None);
        transport.max_concurrent_bidi_streams(0u32.into());
        transport.max_concurrent_uni_streams(0u32.into());
        let idle = IdleTimeout::try_from(Duration::from_secs(10))
            .map_err(|e| format!("invalid idle timeout: {e}"))?;
        transport.max_idle_timeout(Some(idle));
        transport.keep_alive_interval(Some(Duration::from_secs(1)));
        transport.send_fairness(false);
        transport.enable_segmentation_offload(true);
        transport.initial_mtu(1200);
        transport.initial_rtt(Duration::from_millis(if local_mode { 5 } else { 50 }));
        transport.send_window(if local_mode {
            32 * 1024 * 1024
        } else {
            16 * 1024 * 1024
        });
        let transport = Arc::new(transport);

        let mut endpoints = Vec::with_capacity(count);
        for _ in 0..count {
            let crypto = match staked_identity {
                Some(identity) => identity.build_client_crypto()?,
                None => QuicIdentity::generate_random().build_client_crypto()?,
            };
            let mut client_cfg = ClientConfig::new(Arc::new(crypto));
            client_cfg.transport_config(Arc::clone(&transport));

            let udp = bind_tuned_udp_socket(SocketAddr::new(bind_ip, 0))?;
            let mut endpoint =
                Endpoint::new(EndpointConfig::default(), None, udp, Arc::new(TokioRuntime))
                    .map_err(|e| format!("create quinn endpoint: {e}"))?;
            endpoint.set_default_client_config(client_cfg);
            endpoints.push(QuicEndpointSlot {
                endpoint,
                conns: ArcSwap::from_pointee(HashMap::new()),
                control_lock: Mutex::new(()),
            });
        }

        Ok(Arc::new(Self {
            endpoints,
            rr_cursor: AtomicUsize::new(0),
            handshake_timeout: Duration::from_secs(3),
            streams_sent: AtomicU64::new(0),
            streams_failed: AtomicU64::new(0),
        }))
    }

    async fn prewarm_peer(&self, peer: SocketAddr) -> usize {
        let sni = format!("{}.{}.sol", peer.ip(), peer.port());
        let timeout_dur = self.handshake_timeout;
        let mut handles = Vec::with_capacity(self.endpoints.len());

        for (idx, ep) in self.endpoints.iter().enumerate() {
            if let Some(conn) = ep.conns.load().get(&peer)
                && conn.close_reason().is_none()
            {
                handles.push(tokio::spawn(async move {
                    Ok::<(usize, Option<Connection>), ()>((idx, None))
                }));
                continue;
            }
            let endpoint = ep.endpoint.clone();
            let sni_clone = sni.clone();
            handles.push(tokio::spawn(async move {
                let connecting = endpoint.connect(peer, &sni_clone).map_err(|_| ())?;
                let conn = tokio::time::timeout(timeout_dur, connecting)
                    .await
                    .map_err(|_| ())?
                    .map_err(|_| ())?;
                Ok((idx, Some(conn)))
            }));
        }

        let mut connected = 0usize;
        for handle in handles {
            if let Ok(Ok((idx, maybe_conn))) = handle.await {
                connected += 1;
                if let Some(conn) = maybe_conn {
                    let ep = &self.endpoints[idx];
                    let _guard = ep.control_lock.lock().await;
                    let mut next = (**ep.conns.load()).clone();
                    next.insert(peer, conn);
                    ep.conns.store(Arc::new(next));
                }
            }
        }
        connected
    }

    async fn prewarm_peers(self: &Arc<Self>, peers: &[SocketAddr]) -> usize {
        let mut tasks = Vec::with_capacity(peers.len());
        for &peer in peers {
            let pool = Arc::clone(self);
            tasks.push(tokio::spawn(async move { pool.prewarm_peer(peer).await }));
        }
        let mut warmed = 0usize;
        for t in tasks {
            if let Ok(n) = t.await
                && n > 0
            {
                warmed += 1;
            }
        }
        warmed
    }

    async fn prune_closed(&self) {
        for ep in &self.endpoints {
            let current = ep.conns.load();
            if current.values().any(|c| c.close_reason().is_some()) {
                let _guard = ep.control_lock.lock().await;
                let mut next = (**ep.conns.load()).clone();
                next.retain(|_, c| c.close_reason().is_none());
                ep.conns.store(Arc::new(next));
            }
        }
    }

    fn count_warm_peers(&self, peers: &[SocketAddr]) -> usize {
        peers
            .iter()
            .filter(|peer| {
                self.endpoints.iter().any(|ep| {
                    ep.conns
                        .load()
                        .get(peer)
                        .is_some_and(|c| c.close_reason().is_none())
                })
            })
            .count()
    }

    fn get_warm_connection(&self, peer: SocketAddr) -> Option<Connection> {
        let len = self.endpoints.len();
        let start = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % len;
        for offset in 0..len {
            let ep = &self.endpoints[(start + offset) % len];
            if let Some(conn) = ep.conns.load().get(&peer)
                && conn.close_reason().is_none()
            {
                return Some(conn.clone());
            }
        }
        None
    }

    async fn send_tx_to_peer(&self, peer: SocketAddr, tx: Bytes) -> bool {
        let Some(conn) = self.get_warm_connection(peer) else {
            self.streams_failed.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        let sent = async {
            let mut stream = conn.open_uni().await.ok()?;
            stream.write_chunk(tx).await.ok()?;
            stream.finish().ok()?;
            Some(())
        }
        .await
        .is_some();
        if sent {
            self.streams_sent.fetch_add(1, Ordering::Relaxed);
        } else {
            self.streams_failed.fetch_add(1, Ordering::Relaxed);
        }
        sent
    }

    async fn close_connections(&self) {
        for ep in &self.endpoints {
            let _guard = ep.control_lock.lock().await;
            let prev = ep.conns.swap(Arc::new(HashMap::new()));
            for conn in prev.values() {
                conn.close(0u32.into(), b"idle-sleep");
            }
        }
    }

    fn close_all(&self) {
        for ep in &self.endpoints {
            ep.endpoint.close(0u32.into(), b"shutdown");
        }
    }
}

struct MockTpuValidator {
    addr: SocketAddr,
    endpoint: Endpoint,
    streams_received: Arc<AtomicU64>,
    valid_txs: Arc<AtomicU64>,
    invalid_txs: Arc<AtomicU64>,
    streams_notify: Arc<Notify>,
    target_streams: Arc<AtomicU64>,
}

impl MockTpuValidator {
    fn start(filter: TxAllowlistFilter) -> Result<Self, String> {
        let identity = QuicIdentity::generate_random();
        let crypto = identity.build_server_crypto()?;
        let mut transport = TransportConfig::default();
        transport.max_concurrent_bidi_streams(0u32.into());
        transport.max_concurrent_uni_streams(VarInt::from_u32(4096));
        transport.receive_window(VarInt::from_u32(64 * 1024 * 1024));
        transport.stream_receive_window(VarInt::from_u32(1024 * 1024));
        let idle = IdleTimeout::try_from(Duration::from_secs(30))
            .map_err(|e| format!("invalid mock idle timeout: {e}"))?;
        transport.max_idle_timeout(Some(idle));
        transport.initial_mtu(1200);
        transport.initial_rtt(Duration::from_millis(5));
        transport.enable_segmentation_offload(true);

        let mut server_cfg = ServerConfig::with_crypto(Arc::new(crypto));
        server_cfg.transport_config(Arc::new(transport));

        let udp = bind_tuned_udp_socket(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
        let addr = udp
            .local_addr()
            .map_err(|e| format!("mock validator local_addr: {e}"))?;
        let endpoint = Endpoint::new(
            EndpointConfig::default(),
            Some(server_cfg),
            udp,
            Arc::new(TokioRuntime),
        )
        .map_err(|e| format!("start mock validator endpoint: {e}"))?;

        let streams_received = Arc::new(AtomicU64::new(0));
        let valid_txs = Arc::new(AtomicU64::new(0));
        let invalid_txs = Arc::new(AtomicU64::new(0));
        let streams_notify = Arc::new(Notify::new());
        let target_streams = Arc::new(AtomicU64::new(u64::MAX));

        let ep_accept = endpoint.clone();
        let sr_accept = Arc::clone(&streams_received);
        let vt_accept = Arc::clone(&valid_txs);
        let it_accept = Arc::clone(&invalid_txs);
        let sn_accept = Arc::clone(&streams_notify);
        let ts_accept = Arc::clone(&target_streams);
        let filter_arc = Arc::new(filter);

        tokio::spawn(async move {
            while let Some(incoming) = ep_accept.accept().await {
                let sr_conn = Arc::clone(&sr_accept);
                let vt_conn = Arc::clone(&vt_accept);
                let it_conn = Arc::clone(&it_accept);
                let sn_conn = Arc::clone(&sn_accept);
                let ts_conn = Arc::clone(&ts_accept);
                let f_conn = Arc::clone(&filter_arc);
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else {
                        return;
                    };
                    loop {
                        let Ok(mut recv) = conn.accept_uni().await else {
                            break;
                        };
                        let sr_s = Arc::clone(&sr_conn);
                        let vt_s = Arc::clone(&vt_conn);
                        let it_s = Arc::clone(&it_conn);
                        let sn_s = Arc::clone(&sn_conn);
                        let ts_s = Arc::clone(&ts_conn);
                        let f_s = Arc::clone(&f_conn);
                        tokio::spawn(async move {
                            match recv.read_to_end(MAX_TX_V1_SIZE + 1).await {
                                Ok(buf) if f_s.validate_tx(&buf).is_ok() => {
                                    vt_s.fetch_add(1, Ordering::Relaxed);
                                }
                                _ => {
                                    it_s.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            let prev = sr_s.fetch_add(1, Ordering::Relaxed);
                            if prev + 1 >= ts_s.load(Ordering::Relaxed) {
                                sn_s.notify_waiters();
                            }
                        });
                    }
                });
            }
        });

        Ok(Self {
            addr,
            endpoint,
            streams_received,
            valid_txs,
            invalid_txs,
            streams_notify,
            target_streams,
        })
    }

    async fn wait_until_streams_received(&self, target: u64, timeout: Duration) {
        self.target_streams.store(target, Ordering::Relaxed);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.streams_received.load(Ordering::Relaxed) >= target {
                return;
            }
            let notified = self.streams_notify.notified();
            if self.streams_received.load(Ordering::Relaxed) >= target {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }

    fn shutdown(&self) {
        self.endpoint.close(0u32.into(), b"done");
    }
}

#[derive(Debug, Clone)]
struct ValidatorContact {
    tpu_quic: Option<SocketAddr>,
    tpu_forwards_quic: Option<SocketAddr>,
}

#[derive(Debug, Clone, Default)]
struct TopologySnapshot {
    leaders: Vec<(Option<SocketAddr>, Option<SocketAddr>)>,
    refreshed_at: Option<Instant>,
}

impl TopologySnapshot {
    fn is_fresh(&self) -> bool {
        !self.leaders.is_empty()
            && self
                .refreshed_at
                .is_some_and(|t| t.elapsed() < TPU_TOPOLOGY_MAX_AGE)
    }

    fn target_addrs(&self, fanout: usize, prefer_forwards: bool) -> Vec<SocketAddr> {
        let mut out = Vec::with_capacity(fanout);
        let mut seen = HashSet::with_capacity(fanout * 2);
        for &(tpu, fwd) in &self.leaders {
            let addr = if prefer_forwards {
                fwd.or(tpu)
            } else {
                tpu.or(fwd)
            };
            if let Some(a) = addr
                && seen.insert(a)
            {
                out.push(a);
                if out.len() >= fanout {
                    break;
                }
            }
        }
        out
    }
}

async fn fetch_rpc_result<T: for<'de> Deserialize<'de>>(
    http: &reqwest::Client,
    rpc_url: &str,
    method: &str,
    params: Value,
) -> Result<T, String> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let resp = http
        .post(rpc_url)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("RPC {method} transport error: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("RPC {method} HTTP {}", resp.status()));
    }
    let val: Value = resp
        .json()
        .await
        .map_err(|e| format!("RPC {method} JSON decode error: {e}"))?;
    if let Some(err) = val.get("error") {
        return Err(format!("RPC {method} error: {err}"));
    }
    let result = val
        .get("result")
        .cloned()
        .ok_or_else(|| format!("RPC {method} missing result"))?;
    serde_json::from_value(result).map_err(|e| format!("RPC {method} parse result: {e}"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawClusterNode {
    pubkey: String,
    tpu_quic: Option<String>,
    tpu_forwards_quic: Option<String>,
}

async fn fetch_cluster_nodes(
    http: &reqwest::Client,
    rpc_url: &str,
) -> Result<HashMap<String, ValidatorContact>, String> {
    let raw: Vec<RawClusterNode> =
        fetch_rpc_result(http, rpc_url, "getClusterNodes", json!([])).await?;
    let mut map = HashMap::with_capacity(raw.len());
    for node in raw {
        let tpu_quic = node.tpu_quic.as_deref().and_then(|s| s.parse().ok());
        let tpu_forwards_quic = node
            .tpu_forwards_quic
            .as_deref()
            .and_then(|s| s.parse().ok());
        map.insert(
            node.pubkey,
            ValidatorContact {
                tpu_quic,
                tpu_forwards_quic,
            },
        );
    }
    Ok(map)
}

async fn refresh_topology(
    http: &reqwest::Client,
    rpc_url: &str,
    nodes: &HashMap<String, ValidatorContact>,
    lookahead_slots: u64,
) -> Result<TopologySnapshot, String> {
    let slot: u64 = fetch_rpc_result(
        http,
        rpc_url,
        "getSlot",
        json!([{"commitment": "processed"}]),
    )
    .await?;
    let slot_leaders: Vec<String> = fetch_rpc_result(
        http,
        rpc_url,
        "getSlotLeaders",
        json!([slot, lookahead_slots.max(4)]),
    )
    .await?;
    let mut leaders = Vec::new();
    let mut prev: Option<&str> = None;
    for pubkey in &slot_leaders {
        if prev == Some(pubkey.as_str()) {
            continue;
        }
        prev = Some(pubkey.as_str());
        let contact = nodes.get(pubkey);
        leaders.push((
            contact.and_then(|c| c.tpu_quic),
            contact.and_then(|c| c.tpu_forwards_quic),
        ));
    }
    Ok(TopologySnapshot {
        leaders,
        refreshed_at: Some(Instant::now()),
    })
}

struct ClusterNodesCache {
    nodes: HashMap<String, ValidatorContact>,
    refreshed_at: Option<Instant>,
}

struct MainnetState {
    http: reqwest::Client,
    rpc_url: String,
    lookahead_slots: u64,
    prewarm_fanout: usize,
    dispatch_fanout: usize,
    prefer_forwards: bool,
    confirm_mainnet_send: bool,
    idle_sleep_secs: u64,
    topology: ArcSwap<TopologySnapshot>,
    cluster_nodes: Mutex<ClusterNodesCache>,
    wake_lock: Mutex<()>,
    awake: AtomicBool,
    last_topology_refresh_ms: AtomicU64,
}

async fn load_or_refresh_cluster_nodes(
    state: &MainnetState,
) -> Result<(HashMap<String, ValidatorContact>, bool), String> {
    let (cached, need_refresh) = {
        let guard = state.cluster_nodes.lock().await;
        let stale = guard.nodes.is_empty()
            || guard
                .refreshed_at
                .is_none_or(|t| t.elapsed() >= TPU_CLUSTER_NODES_REFRESH_INTERVAL);
        (guard.nodes.clone(), stale)
    };
    if !need_refresh {
        return Ok((cached, true));
    }
    match fetch_cluster_nodes(&state.http, &state.rpc_url).await {
        Ok(fresh) if !fresh.is_empty() => {
            let mut guard = state.cluster_nodes.lock().await;
            guard.nodes = fresh.clone();
            guard.refreshed_at = Some(Instant::now());
            Ok((fresh, true))
        }
        Ok(_) if !cached.is_empty() => Ok((cached, false)),
        Err(_) if !cached.is_empty() => Ok((cached, false)),
        Ok(_) => Err("getClusterNodes returned empty validator list".to_string()),
        Err(e) => Err(e),
    }
}

async fn refresh_mainnet_background(
    state: &MainnetState,
    pool: &Arc<TpuQuicPool>,
    started_at: Instant,
) -> bool {
    let Ok((nodes, nodes_ok)) = load_or_refresh_cluster_nodes(state).await else {
        return false;
    };
    match refresh_topology(&state.http, &state.rpc_url, &nodes, state.lookahead_slots).await {
        Ok(snap) => {
            let targets = snap.target_addrs(state.prewarm_fanout, state.prefer_forwards);
            pool.prune_closed().await;
            let _ = pool.prewarm_peers(&targets).await;
            state.topology.store(Arc::new(snap));
            state
                .last_topology_refresh_ms
                .store(elapsed_ms(started_at).max(1), Ordering::Release);
            nodes_ok
        }
        Err(_) => false,
    }
}

async fn try_enter_idle_sleep(
    state: &MainnetState,
    pool: &TpuQuicPool,
    last_blast_at_ms: &AtomicU64,
    started_at: Instant,
    idle_window: Duration,
) -> bool {
    let _wake_guard = state.wake_lock.lock().await;
    if is_tpu_active_within(
        last_blast_at_ms.load(Ordering::SeqCst),
        elapsed_ms(started_at).max(1),
        idle_window,
    ) {
        return false;
    }
    state.awake.store(false, Ordering::SeqCst);
    // Dekker re-check against a request that updated last_blast_at_ms right before reading awake.
    if is_tpu_active_within(
        last_blast_at_ms.load(Ordering::SeqCst),
        elapsed_ms(started_at).max(1),
        idle_window,
    ) {
        state.awake.store(true, Ordering::SeqCst);
        return false;
    }
    state.topology.store(Arc::new(TopologySnapshot::default()));
    pool.close_connections().await;
    true
}

enum RelayBackend {
    LocalMock {
        validators: Vec<MockTpuValidator>,
        addrs: Vec<SocketAddr>,
    },
    Mainnet(Arc<MainnetState>),
}

impl RelayBackend {
    fn mode_name(&self) -> &'static str {
        match self {
            Self::LocalMock { .. } => "local-mock",
            Self::Mainnet(state) if state.confirm_mainnet_send => "mainnet",
            Self::Mainnet(_) => "mainnet-dry-run",
        }
    }
}

#[derive(Deserialize)]
struct BlastJsonRequest {
    txs: Vec<String>,
}

#[derive(Serialize)]
struct BlastErrorPayload {
    ok: bool,
    error: String,
    rejected_index: Option<usize>,
    reason: String,
    program_id: Option<String>,
}

#[derive(Serialize)]
struct BlastResponse {
    ok: bool,
    mode: &'static str,
    txs_blasted: usize,
    txs_deduped: usize,
    txs_staged: usize,
    streams_ok: u64,
    streams_err: u64,
    elapsed_ms: f64,
    dispatch_tps: f64,
    mock_leaders_received: u64,
}

fn blast_ok(resp: BlastResponse) -> (StatusCode, Value) {
    (
        StatusCode::OK,
        serde_json::to_value(resp).unwrap_or_else(|_| json!({ "ok": true })),
    )
}

fn blast_empty(mode: &'static str, txs_deduped: usize) -> (StatusCode, Value) {
    blast_ok(BlastResponse {
        ok: true,
        mode,
        txs_blasted: 0,
        txs_deduped,
        txs_staged: 0,
        streams_ok: 0,
        streams_err: 0,
        elapsed_ms: 0.0,
        dispatch_tps: 0.0,
        mock_leaders_received: 0,
    })
}

fn blast_error(
    status: StatusCode,
    error: impl Into<String>,
    rejected_index: Option<usize>,
    reason: impl Into<String>,
    program_id: Option<String>,
) -> (StatusCode, Value) {
    let payload = BlastErrorPayload {
        ok: false,
        error: error.into(),
        rejected_index,
        reason: reason.into(),
        program_id,
    };
    (
        status,
        serde_json::to_value(payload).unwrap_or_else(|_| json!({ "ok": false })),
    )
}

fn jsonrpc_result(id: Value, result: impl Into<Value>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result.into(),
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

fn jsonrpc_tx_rejected(id: Value, rejection: &FilterRejection) -> Value {
    let data = match &rejection.program_id {
        Some(program_id) => json!({
            "reason": format!("{:?}", rejection.reason),
            "program_id": program_id,
        }),
        None => json!({
            "reason": format!("{:?}", rejection.reason),
        }),
    };
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": JSONRPC_ERR_TX_REJECTED,
            "message": rejection.message,
            "data": data,
        },
    })
}

fn jsonrpc_oversized_tx(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": JSONRPC_ERR_TX_REJECTED,
            "message": format!("transaction exceeds maximum {MAX_TX_V1_SIZE} bytes"),
            "data": {
                "reason": format!("{:?}", FilterRejectReason::OversizedTransaction),
            },
        },
    })
}

struct DispatchOutcome {
    txs_blasted: usize,
    txs_staged: usize,
    streams_ok: u64,
    streams_err: u64,
    elapsed_ms: f64,
    dispatch_tps: f64,
    mock_leaders_received: u64,
    per_tx_ok: Vec<bool>,
}

enum RpcTxEncoding {
    Base64,
    Base58,
    Auto,
}

enum DecodedRpcTx {
    Exact(Bytes),
    Ambiguous { base64: Bytes, base58: Bytes },
}

struct ParsedRpcTx {
    slot_index: usize,
    id: Value,
    decoded: DecodedRpcTx,
}

struct AcceptedRpcTx {
    slot_index: usize,
    id: Value,
    raw: Bytes,
    meta: ValidatedTx,
}

/// In-process native TPU QUIC relay mounted directly on Axum (`/tpu/blast`, `/tpu/rpc`, `/tpu/health`)
/// with zero sidecar hop, strict IQLabs Ed25519 filtering, bounded dedup/concurrency,
/// optional staked swQoS client identity, and pluggable `StageSink` (local disk staging or remote handoff).
pub struct TpuRelay {
    backend: RelayBackend,
    pool: Arc<TpuQuicPool>,
    filter: TxAllowlistFilter,
    dedup: RecentSigDedup,
    stage_sink: Option<Arc<dyn StageSink>>,
    metrics: Arc<TpuMetrics>,
    quic_identity_pubkey: Option<String>,
    fanout: usize,
    max_batch: usize,
    max_body_bytes: usize,
    inflight_sem: Arc<Semaphore>,
    stream_sem: Arc<Semaphore>,
    total_stage_quota_drops: AtomicU64,
    last_dispatch_tps_bits: AtomicU64,
    started_at: Instant,
    last_blast_at_ms: Arc<AtomicU64>,
    poll_wake: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
}

impl TpuRelay {
    pub async fn start(
        cfg: &TpuConfig,
        stage_sink: Option<Arc<dyn StageSink>>,
        metrics: Arc<TpuMetrics>,
    ) -> Result<Option<Arc<Self>>, String> {
        if matches!(cfg.mode, TpuMode::Disabled) {
            return Ok(None);
        }

        let staked_identity = match cfg.identity_keypair_path.as_deref() {
            Some(path) => {
                let id = QuicIdentity::from_solana_keypair_file(path)?;
                tracing::info!(
                    "loaded TPU QUIC swQoS identity keypair (pubkey={})",
                    id.pubkey_bs58()
                );
                Some(id)
            }
            None => None,
        };
        let quic_identity_pubkey = staked_identity
            .as_ref()
            .map(|id| id.pubkey_bs58().to_string());

        let filter = TxAllowlistFilter::default_iqlabs();
        let endpoints = cfg.endpoints.max(1);
        let fanout = cfg.fanout.max(1);
        let concurrency = cfg.concurrency.max(1);
        let max_inflight = cfg.max_inflight_requests.max(1);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let started_at = Instant::now();
        let last_blast_at_ms = Arc::new(AtomicU64::new(0));
        let poll_wake = Arc::new(Notify::new());

        let (pool, backend) = match &cfg.mode {
            TpuMode::Disabled => return Ok(None),
            TpuMode::LocalMock { validators: count } => {
                let n = (*count).max(1);
                let mut validators = Vec::with_capacity(n);
                for _ in 0..n {
                    validators.push(MockTpuValidator::start(filter.clone())?);
                }
                let addrs: Vec<SocketAddr> = validators.iter().map(|v| v.addr).collect();
                let pool = TpuQuicPool::new(
                    endpoints,
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    true,
                    staked_identity.as_ref(),
                )?;
                let warmed = pool.prewarm_peers(&addrs).await;
                if warmed == 0 {
                    return Err("failed to pre-warm local mock QUIC leaders".to_string());
                }
                (pool, RelayBackend::LocalMock { validators, addrs })
            }
            TpuMode::Mainnet {
                rpc_url,
                confirm_mainnet_send,
                lookahead_slots,
                prefer_forwards,
            } => {
                let pool = TpuQuicPool::new(
                    endpoints,
                    IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    false,
                    staked_identity.as_ref(),
                )?;
                let http = reqwest::Client::builder()
                    .timeout(Duration::from_secs(15))
                    .build()
                    .map_err(|e| format!("build TPU control HTTP client: {e}"))?;

                let idle_sleep_secs = cfg.idle_sleep_secs;
                let state = Arc::new(MainnetState {
                    http,
                    rpc_url: rpc_url.clone(),
                    lookahead_slots: *lookahead_slots,
                    prewarm_fanout: fanout + 2,
                    dispatch_fanout: fanout,
                    prefer_forwards: *prefer_forwards,
                    confirm_mainnet_send: *confirm_mainnet_send,
                    idle_sleep_secs,
                    topology: ArcSwap::from_pointee(TopologySnapshot::default()),
                    cluster_nodes: Mutex::new(ClusterNodesCache {
                        nodes: HashMap::new(),
                        refreshed_at: None,
                    }),
                    wake_lock: Mutex::new(()),
                    awake: AtomicBool::new(idle_sleep_secs == 0),
                    last_topology_refresh_ms: AtomicU64::new(0),
                });

                let initial_ok = if idle_sleep_secs == 0 {
                    refresh_mainnet_background(&state, &pool, started_at).await
                } else {
                    true
                };

                let bg_state = Arc::clone(&state);
                let bg_pool = Arc::clone(&pool);
                let bg_last_blast_at = Arc::clone(&last_blast_at_ms);
                let bg_wake = Arc::clone(&poll_wake);
                let mut bg_shutdown = shutdown_rx;

                tokio::spawn(async move {
                    let mut consecutive_errors: u32 = u32::from(!initial_ok);
                    let mut last_poll_ms =
                        bg_state.last_topology_refresh_ms.load(Ordering::Acquire);
                    loop {
                        if *bg_shutdown.borrow() {
                            break;
                        }

                        if idle_sleep_secs > 0 && !bg_state.awake.load(Ordering::Acquire) {
                            tokio::select! {
                                _ = bg_shutdown.changed() => {
                                    if *bg_shutdown.borrow() {
                                        break;
                                    }
                                }
                                () = bg_wake.notified() => {}
                            }
                            consecutive_errors = 0;
                            last_poll_ms =
                                bg_state.last_topology_refresh_ms.load(Ordering::Acquire);
                            continue;
                        }

                        let now_ms = elapsed_ms(started_at).max(1);
                        let last_blast = bg_last_blast_at.load(Ordering::Acquire);
                        let sleep_dur = if idle_sleep_secs > 0 {
                            let idle_window = Duration::from_secs(idle_sleep_secs);
                            let idle_window_ms =
                                u64::try_from(idle_window.as_millis()).unwrap_or(u64::MAX);
                            if !is_tpu_active_within(last_blast, now_ms, idle_window) {
                                if try_enter_idle_sleep(
                                    &bg_state,
                                    &bg_pool,
                                    &bg_last_blast_at,
                                    started_at,
                                    idle_window,
                                )
                                .await
                                {
                                    consecutive_errors = 0;
                                }
                                continue;
                            }
                            let remaining_idle_ms =
                                idle_window_ms.saturating_sub(now_ms.saturating_sub(last_blast));
                            let poll_delay = tpu_poll_delay(true, consecutive_errors);
                            let poll_delay_ms =
                                u64::try_from(poll_delay.as_millis()).unwrap_or(u64::MAX);
                            let effective_last_poll_ms = last_poll_ms
                                .max(bg_state.last_topology_refresh_ms.load(Ordering::Acquire));
                            let until_poll_ms = poll_delay_ms
                                .saturating_sub(now_ms.saturating_sub(effective_last_poll_ms));
                            Duration::from_millis(
                                until_poll_ms.min(remaining_idle_ms.saturating_add(1)),
                            )
                        } else {
                            let active = is_tpu_active(last_blast, now_ms);
                            tpu_poll_delay(active, consecutive_errors)
                        };

                        let wake_on_activity = idle_sleep_secs == 0
                            && !is_tpu_active(last_blast, now_ms)
                            && consecutive_errors == 0;

                        if !sleep_dur.is_zero() {
                            tokio::select! {
                                _ = bg_shutdown.changed() => {
                                    if *bg_shutdown.borrow() {
                                        break;
                                    }
                                }
                                () = tokio::time::sleep(sleep_dur) => {}
                                () = bg_wake.notified(), if wake_on_activity => {}
                            }
                        }
                        if *bg_shutdown.borrow() {
                            break;
                        }

                        if idle_sleep_secs > 0 {
                            let idle_window = Duration::from_secs(idle_sleep_secs);
                            let now_ms = elapsed_ms(started_at).max(1);
                            if !is_tpu_active_within(
                                bg_last_blast_at.load(Ordering::Acquire),
                                now_ms,
                                idle_window,
                            ) {
                                if try_enter_idle_sleep(
                                    &bg_state,
                                    &bg_pool,
                                    &bg_last_blast_at,
                                    started_at,
                                    idle_window,
                                )
                                .await
                                {
                                    consecutive_errors = 0;
                                }
                                continue;
                            }
                            let poll_delay = tpu_poll_delay(true, consecutive_errors);
                            let poll_delay_ms =
                                u64::try_from(poll_delay.as_millis()).unwrap_or(u64::MAX);
                            let effective_last_poll_ms = last_poll_ms
                                .max(bg_state.last_topology_refresh_ms.load(Ordering::Acquire));
                            if now_ms.saturating_sub(effective_last_poll_ms) < poll_delay_ms {
                                continue;
                            }
                        }

                        let tick_ok =
                            refresh_mainnet_background(&bg_state, &bg_pool, started_at).await;
                        last_poll_ms = elapsed_ms(started_at).max(1);
                        if tick_ok {
                            consecutive_errors = 0;
                        } else {
                            consecutive_errors = consecutive_errors.saturating_add(1);
                        }
                    }
                });

                (pool, RelayBackend::Mainnet(state))
            }
        };

        Ok(Some(Arc::new(Self {
            backend,
            pool,
            filter,
            dedup: RecentSigDedup::new(
                cfg.dedup_max_entries,
                Duration::from_secs(cfg.dedup_ttl_secs),
            ),
            stage_sink,
            metrics,
            quic_identity_pubkey,
            fanout,
            max_batch: cfg.max_batch.max(1),
            max_body_bytes: cfg.max_body_bytes.max(1024),
            inflight_sem: Arc::new(Semaphore::new(max_inflight)),
            stream_sem: Arc::new(Semaphore::new(concurrency)),
            total_stage_quota_drops: AtomicU64::new(0),
            last_dispatch_tps_bits: AtomicU64::new(0.0_f64.to_bits()),
            started_at,
            last_blast_at_ms,
            poll_wake,
            shutdown_tx,
        })))
    }

    pub fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }

    pub fn leaders_warmed(&self) -> usize {
        match &self.backend {
            RelayBackend::LocalMock { addrs, .. } => self.pool.count_warm_peers(addrs),
            RelayBackend::Mainnet(state) => {
                let targets = state
                    .topology
                    .load()
                    .target_addrs(self.fanout.max(1) + 4, state.prefer_forwards);
                self.pool.count_warm_peers(&targets)
            }
        }
    }

    fn total_mock_received(&self) -> (u64, u64) {
        match &self.backend {
            RelayBackend::LocalMock { validators, .. } => (
                validators
                    .iter()
                    .map(|v| v.valid_txs.load(Ordering::Relaxed))
                    .sum(),
                validators
                    .iter()
                    .map(|v| v.invalid_txs.load(Ordering::Relaxed))
                    .sum(),
            ),
            RelayBackend::Mainnet(_) => (0, 0),
        }
    }

    pub fn health(&self) -> Value {
        let sink_health = self
            .stage_sink
            .as_ref()
            .map_or_else(StageSinkHealth::default, |s| s.health());
        let (mock_valid, mock_invalid) = self.total_mock_received();
        let (awake, idle_sleep_secs) = match &self.backend {
            RelayBackend::LocalMock { .. } => (true, 0),
            RelayBackend::Mainnet(state) => {
                (state.awake.load(Ordering::Acquire), state.idle_sleep_secs)
            }
        };
        let transport = if cfg!(target_os = "macos") {
            "quinn-udp-fast-apple-datapath-sendmsg_x"
        } else {
            "quinn-udp-gso"
        };
        json!({
            "ok": true,
            "enabled": true,
            "inProcess": true,
            "mode": self.backend.mode_name(),
            "awake": awake,
            "idle_sleep_secs": idle_sleep_secs,
            "transport": transport,
            "json_rpc_batch": true,
            "rpc_endpoint": "/tpu/rpc",
            "swqos_identity_configured": self.quic_identity_pubkey.is_some(),
            "quic_identity_pubkey": self.quic_identity_pubkey,
            "allowlist": self.filter.allowlist_strings(),
            "leaders_warmed": self.leaders_warmed(),
            "total_batches": self.metrics.batches_total.load(Ordering::Relaxed),
            "total_txs_blasted": self.metrics.txs_blasted_total.load(Ordering::Relaxed),
            "total_txs_rejected": self.metrics.txs_rejected_total.load(Ordering::Relaxed),
            "total_txs_deduped": self.metrics.txs_deduped_total.load(Ordering::Relaxed),
            "total_txs_staged": self.metrics.txs_staged_total.load(Ordering::Relaxed),
            "total_stage_quota_drops": self.total_stage_quota_drops.load(Ordering::Relaxed),
            "stage_enabled": sink_health.stage_enabled,
            "staged_files": sink_health.staged_files,
            "staged_bytes": sink_health.staged_bytes,
            "handoff_enabled": sink_health.handoff_enabled,
            "handoff_enqueued": sink_health.handoff_enqueued,
            "handoff_sent": sink_health.handoff_sent,
            "handoff_dropped": sink_health.handoff_dropped,
            "handoff_errors": sink_health.handoff_errors,
            "total_mock_received": mock_valid,
            "total_mock_invalid": mock_invalid,
            "last_dispatch_tps": f64::from_bits(self.last_dispatch_tps_bits.load(Ordering::Relaxed)),
        })
    }

    pub async fn blast(&self, content_type: Option<&str>, body: &[u8]) -> (StatusCode, Value) {
        let Ok(_inflight_permit) = Arc::clone(&self.inflight_sem).try_acquire_owned() else {
            return blast_error(
                StatusCode::TOO_MANY_REQUESTS,
                "relay saturated: too many concurrent blast requests",
                None,
                "RateLimited",
                None,
            );
        };

        if body.len() > self.max_body_bytes {
            return blast_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "request body size {} exceeds max_body_bytes {}",
                    body.len(),
                    self.max_body_bytes
                ),
                None,
                "PayloadTooLarge",
                None,
            );
        }

        let txs = match decode_blast_payload(content_type, body, self.max_batch) {
            Ok(txs) => txs,
            Err(err) => {
                self.metrics
                    .txs_rejected_total
                    .fetch_add(1, Ordering::Relaxed);
                return err;
            }
        };

        // Atomically validate EVERY tx (structure + IQLabs allowlist + Ed25519) before any send or stage.
        let validated = match self.filter.validate_batch(&txs) {
            Ok(v) => v,
            Err((rejected_index, rejection)) => {
                self.metrics
                    .txs_rejected_total
                    .fetch_add(u64::try_from(txs.len()).unwrap_or(0), Ordering::Relaxed);
                let status = StatusCode::from_u16(rejection.reason.http_status_code())
                    .unwrap_or(StatusCode::FORBIDDEN);
                return blast_error(
                    status,
                    format!(
                        "transaction {rejected_index} rejected: {}",
                        rejection.message
                    ),
                    Some(rejected_index),
                    format!("{:?}", rejection.reason),
                    rejection.program_id,
                );
            }
        };

        self.record_blast_activity();
        if let Err(msg) = self.ensure_warm().await {
            return blast_error(
                StatusCode::SERVICE_UNAVAILABLE,
                msg,
                None,
                "WakeFailed",
                None,
            );
        }

        // Strict safety gate: mainnet-dry-run validates everything and sends ZERO datagrams / stages ZERO files.
        if self.is_mainnet_dry_run() {
            self.metrics.batches_total.fetch_add(1, Ordering::Relaxed);
            return blast_empty(self.backend.mode_name(), 0);
        }

        let mainnet_targets = match self.resolve_mainnet_targets() {
            Ok(targets) => targets,
            Err(msg) => {
                return blast_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    msg,
                    None,
                    "NoWarmLeaders",
                    None,
                );
            }
        };

        let mut to_dispatch: Vec<(Bytes, ValidatedTx)> = Vec::with_capacity(txs.len());
        let mut txs_deduped = 0usize;
        for (tx, meta) in txs.into_iter().zip(validated) {
            if self.dedup.check_and_insert(meta.tx_sig) {
                txs_deduped += 1;
            } else {
                to_dispatch.push((tx, meta));
            }
        }
        if txs_deduped > 0 {
            self.metrics
                .txs_deduped_total
                .fetch_add(u64::try_from(txs_deduped).unwrap_or(0), Ordering::Relaxed);
        }

        if to_dispatch.is_empty() {
            self.metrics.batches_total.fetch_add(1, Ordering::Relaxed);
            return blast_empty(self.backend.mode_name(), txs_deduped);
        }

        let outcome = self.stage_and_dispatch(to_dispatch, mainnet_targets).await;
        blast_ok(BlastResponse {
            ok: true,
            mode: self.backend.mode_name(),
            txs_blasted: outcome.txs_blasted,
            txs_deduped,
            txs_staged: outcome.txs_staged,
            streams_ok: outcome.streams_ok,
            streams_err: outcome.streams_err,
            elapsed_ms: outcome.elapsed_ms,
            dispatch_tps: outcome.dispatch_tps,
            mock_leaders_received: outcome.mock_leaders_received,
        })
    }

    pub async fn rpc(&self, content_type: Option<&str>, body: &[u8]) -> (StatusCode, Value) {
        let Ok(_inflight_permit) = Arc::clone(&self.inflight_sem).try_acquire_owned() else {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                jsonrpc_error(
                    Value::Null,
                    JSONRPC_ERR_NODE_UNHEALTHY,
                    "relay saturated: too many concurrent requests",
                ),
            );
        };

        if body.len() > self.max_body_bytes {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                jsonrpc_error(
                    Value::Null,
                    JSONRPC_ERR_INVALID_REQUEST,
                    format!(
                        "request body size {} exceeds max_body_bytes {}",
                        body.len(),
                        self.max_body_bytes
                    ),
                ),
            );
        }

        let media_type = content_type
            .and_then(|ct| ct.split(';').next())
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if media_type != "application/json" {
            return (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                jsonrpc_error(
                    Value::Null,
                    JSONRPC_ERR_INVALID_REQUEST,
                    "unsupported Content-Type: expected application/json",
                ),
            );
        }

        let parsed: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    jsonrpc_error(Value::Null, JSONRPC_ERR_PARSE, format!("Parse error: {e}")),
                );
            }
        };

        let (is_batch, items) = match parsed {
            Value::Object(_) => (false, vec![parsed]),
            Value::Array(arr) => {
                if arr.is_empty() {
                    return (
                        StatusCode::BAD_REQUEST,
                        jsonrpc_error(
                            Value::Null,
                            JSONRPC_ERR_INVALID_REQUEST,
                            "Invalid Request: batch must not be empty",
                        ),
                    );
                }
                if arr.len() > self.max_batch {
                    return (
                        StatusCode::BAD_REQUEST,
                        jsonrpc_error(
                            Value::Null,
                            JSONRPC_ERR_INVALID_REQUEST,
                            format!(
                                "Invalid Request: batch of {} exceeds max_batch limit {}",
                                arr.len(),
                                self.max_batch
                            ),
                        ),
                    );
                }
                (true, arr)
            }
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    jsonrpc_error(
                        Value::Null,
                        JSONRPC_ERR_INVALID_REQUEST,
                        "Invalid Request: expected JSON-RPC 2.0 object or batch array",
                    ),
                );
            }
        };

        let mut responses: Vec<Option<Value>> = vec![None; items.len()];
        let mut candidates: Vec<ParsedRpcTx> = Vec::with_capacity(items.len());
        let mut rejected_count = 0u64;

        for (slot_index, item) in items.into_iter().enumerate() {
            match parse_jsonrpc_item(item) {
                Ok((id, decoded)) => candidates.push(ParsedRpcTx {
                    slot_index,
                    id,
                    decoded,
                }),
                Err((err_val, count_as_tx_reject)) => {
                    if count_as_tx_reject {
                        rejected_count += 1;
                    }
                    if let Some(slot) = responses.get_mut(slot_index) {
                        *slot = Some(err_val);
                    }
                }
            }
        }

        let validate_one = |c: ParsedRpcTx| {
            let res = validate_decoded_rpc_tx(&self.filter, c.decoded);
            (c.slot_index, c.id, res)
        };
        let validated_results = if candidates.len() < 16 {
            candidates.into_iter().map(validate_one).collect::<Vec<_>>()
        } else {
            candidates
                .into_par_iter()
                .map(validate_one)
                .collect::<Vec<_>>()
        };

        let mut accepted: Vec<AcceptedRpcTx> = Vec::with_capacity(validated_results.len());
        for (slot_index, id, res) in validated_results {
            match res {
                Ok((raw, meta)) => accepted.push(AcceptedRpcTx {
                    slot_index,
                    id,
                    raw,
                    meta,
                }),
                Err(rejection) => {
                    rejected_count += 1;
                    if let Some(slot) = responses.get_mut(slot_index) {
                        *slot = Some(jsonrpc_tx_rejected(id, &rejection));
                    }
                }
            }
        }

        if rejected_count > 0 {
            self.metrics
                .txs_rejected_total
                .fetch_add(rejected_count, Ordering::Relaxed);
        }

        if accepted.is_empty() {
            return (StatusCode::OK, finalize_rpc_responses(is_batch, responses));
        }

        self.record_blast_activity();
        if let Err(msg) = self.ensure_warm().await {
            for item in accepted {
                if let Some(slot) = responses.get_mut(item.slot_index) {
                    *slot = Some(jsonrpc_error(item.id, JSONRPC_ERR_NODE_UNHEALTHY, msg));
                }
            }
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                finalize_rpc_responses(is_batch, responses),
            );
        }

        // Strict safety gate: mainnet-dry-run validates everything and sends ZERO datagrams / stages ZERO files.
        if self.is_mainnet_dry_run() {
            self.metrics.batches_total.fetch_add(1, Ordering::Relaxed);
            for item in accepted {
                if let Some(slot) = responses.get_mut(item.slot_index) {
                    *slot = Some(jsonrpc_result(item.id, item.meta.tx_sig_bs58));
                }
            }
            return (StatusCode::OK, finalize_rpc_responses(is_batch, responses));
        }

        let mainnet_targets = match self.resolve_mainnet_targets() {
            Ok(targets) => targets,
            Err(msg) => {
                for item in accepted {
                    if let Some(slot) = responses.get_mut(item.slot_index) {
                        *slot = Some(jsonrpc_error(item.id, JSONRPC_ERR_NODE_UNHEALTHY, msg));
                    }
                }
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    finalize_rpc_responses(is_batch, responses),
                );
            }
        };

        let mut to_dispatch: Vec<(Bytes, ValidatedTx)> = Vec::with_capacity(accepted.len());
        let mut dispatch_slots: Vec<(usize, Value, String)> = Vec::with_capacity(accepted.len());
        let mut txs_deduped = 0usize;

        for item in accepted {
            if self.dedup.check_and_insert(item.meta.tx_sig) {
                txs_deduped += 1;
                if let Some(slot) = responses.get_mut(item.slot_index) {
                    *slot = Some(jsonrpc_result(item.id, item.meta.tx_sig_bs58));
                }
            } else {
                let sig = item.meta.tx_sig_bs58.clone();
                dispatch_slots.push((item.slot_index, item.id, sig));
                to_dispatch.push((item.raw, item.meta));
            }
        }
        if txs_deduped > 0 {
            self.metrics
                .txs_deduped_total
                .fetch_add(u64::try_from(txs_deduped).unwrap_or(0), Ordering::Relaxed);
        }

        if to_dispatch.is_empty() {
            self.metrics.batches_total.fetch_add(1, Ordering::Relaxed);
            return (StatusCode::OK, finalize_rpc_responses(is_batch, responses));
        }

        let outcome = self.stage_and_dispatch(to_dispatch, mainnet_targets).await;
        for ((slot_index, id, sig), ok) in dispatch_slots.into_iter().zip(outcome.per_tx_ok) {
            if let Some(slot) = responses.get_mut(slot_index) {
                *slot = Some(if ok {
                    jsonrpc_result(id, sig)
                } else {
                    jsonrpc_error(
                        id,
                        JSONRPC_ERR_NODE_UNHEALTHY,
                        "failed to dispatch transaction to any QUIC TPU leader",
                    )
                });
            }
        }

        (StatusCode::OK, finalize_rpc_responses(is_batch, responses))
    }

    fn is_mainnet_dry_run(&self) -> bool {
        matches!(
            &self.backend,
            RelayBackend::Mainnet(state) if !state.confirm_mainnet_send
        )
    }

    fn is_mainnet_warm(&self, state: &MainnetState) -> bool {
        if !state.awake.load(Ordering::SeqCst) {
            return false;
        }
        let snap = state.topology.load();
        if !snap.is_fresh() {
            return false;
        }
        let targets = snap.target_addrs(state.dispatch_fanout, state.prefer_forwards);
        if targets.is_empty() {
            return false;
        }
        !state.confirm_mainnet_send || self.pool.count_warm_peers(&targets) > 0
    }

    async fn ensure_warm(&self) -> Result<(), &'static str> {
        let RelayBackend::Mainnet(state) = &self.backend else {
            return Ok(());
        };
        if self.is_mainnet_warm(state) {
            return Ok(());
        }

        let deadline = tokio::time::Instant::now() + TPU_WAKE_TIMEOUT;
        let Ok(_guard) = tokio::time::timeout_at(deadline, state.wake_lock.lock()).await else {
            return Err(WAKE_FAILED_MSG);
        };

        // Re-check after acquiring wake_lock so concurrent requests coalesce into one refresh.
        if self.is_mainnet_warm(state) {
            return Ok(());
        }

        let wake_res = tokio::time::timeout_at(deadline, async {
            let (nodes, _) = load_or_refresh_cluster_nodes(state).await?;
            let snap = refresh_topology(&state.http, &state.rpc_url, &nodes, state.lookahead_slots)
                .await?;
            let dispatch_targets = snap.target_addrs(state.dispatch_fanout, state.prefer_forwards);
            if dispatch_targets.is_empty() {
                return Err(
                    "no upcoming mainnet leaders resolved with QUIC TPU addresses".to_string(),
                );
            }
            let prewarm_targets = snap.target_addrs(state.prewarm_fanout, state.prefer_forwards);
            Ok((snap, dispatch_targets, prewarm_targets))
        })
        .await;

        let (snap, dispatch_targets, prewarm_targets) = match wake_res {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                tracing::warn!("TPU sender cold wake RPC refresh failed: {e}");
                return Err(WAKE_FAILED_MSG);
            }
            Err(_) => {
                tracing::warn!(
                    "TPU sender cold wake timed out after {:?}",
                    TPU_WAKE_TIMEOUT
                );
                return Err(WAKE_FAILED_MSG);
            }
        };

        self.pool.prune_closed().await;
        let _ = tokio::time::timeout_at(deadline, self.pool.prewarm_peers(&prewarm_targets)).await;

        if state.confirm_mainnet_send && self.pool.count_warm_peers(&dispatch_targets) == 0 {
            tracing::warn!(
                "TPU sender cold wake produced 0 warm QUIC connections across {} leaders",
                dispatch_targets.len()
            );
            return Err(WAKE_FAILED_MSG);
        }

        state.topology.store(Arc::new(snap));
        state
            .last_topology_refresh_ms
            .store(elapsed_ms(self.started_at).max(1), Ordering::Release);
        state.awake.store(true, Ordering::SeqCst);
        self.touch_blast_activity();
        self.poll_wake.notify_one();
        Ok(())
    }

    fn resolve_mainnet_targets(&self) -> Result<Option<Vec<SocketAddr>>, &'static str> {
        match &self.backend {
            RelayBackend::Mainnet(state) if state.confirm_mainnet_send => {
                let targets = state
                    .topology
                    .load()
                    .target_addrs(state.dispatch_fanout, state.prefer_forwards);
                if targets.is_empty() {
                    return Err(WAKE_FAILED_MSG);
                }
                Ok(Some(targets))
            }
            _ => Ok(None),
        }
    }

    async fn stage_and_dispatch(
        &self,
        to_dispatch: Vec<(Bytes, ValidatedTx)>,
        mainnet_targets: Option<Vec<SocketAddr>>,
    ) -> DispatchOutcome {
        let txs_count = to_dispatch.len();
        let mut per_tx_ok = vec![false; txs_count];

        match &self.backend {
            RelayBackend::LocalMock { validators, addrs } => {
                if self.pool.count_warm_peers(addrs) < addrs.len() {
                    let _ = self.pool.prewarm_peers(addrs).await;
                }
                let effective_fanout = self.fanout.clamp(1, addrs.len());
                let before_streams: Vec<u64> = validators
                    .iter()
                    .map(|v| v.streams_received.load(Ordering::Relaxed))
                    .collect();
                let before_valid: Vec<u64> = validators
                    .iter()
                    .map(|v| v.valid_txs.load(Ordering::Relaxed))
                    .collect();

                let t0 = Instant::now();
                let mut handles = Vec::with_capacity(txs_count * effective_fanout);
                for (tx_idx, (tx, _)) in to_dispatch.iter().enumerate() {
                    for f in 0..effective_fanout {
                        let v_idx = (tx_idx + f) % addrs.len();
                        let peer = addrs[v_idx];
                        let Ok(permit) = Arc::clone(&self.stream_sem).acquire_owned().await else {
                            continue;
                        };
                        let pool = Arc::clone(&self.pool);
                        let payload = tx.clone();
                        handles.push(tokio::spawn(async move {
                            let ok = pool.send_tx_to_peer(peer, payload).await;
                            drop(permit);
                            (tx_idx, v_idx, ok)
                        }));
                    }
                }

                let mut streams_ok = 0u64;
                let mut streams_err = 0u64;
                let mut per_validator_ok = vec![0u64; validators.len()];
                for handle in handles {
                    if let Ok((tx_idx, v_idx, true)) = handle.await {
                        streams_ok += 1;
                        if let Some(count) = per_validator_ok.get_mut(v_idx) {
                            *count += 1;
                        }
                        if let Some(flag) = per_tx_ok.get_mut(tx_idx) {
                            *flag = true;
                        }
                    } else {
                        streams_err += 1;
                    }
                }

                for (idx, v) in validators.iter().enumerate() {
                    let expected_delta = per_validator_ok.get(idx).copied().unwrap_or(0);
                    let baseline = before_streams.get(idx).copied().unwrap_or(0);
                    if expected_delta > 0 {
                        v.wait_until_streams_received(
                            baseline + expected_delta,
                            MOCK_DELIVERY_WAIT_TIMEOUT,
                        )
                        .await;
                    }
                }

                let elapsed = t0.elapsed();
                let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
                let dispatch_tps = (txs_count as f64) / elapsed.as_secs_f64().max(1e-9);
                let mock_leaders_received: u64 = validators
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        let before = before_valid.get(i).copied().unwrap_or(0);
                        v.valid_txs.load(Ordering::Relaxed).saturating_sub(before)
                    })
                    .sum();

                let txs_staged = self.stage_post_chunks(&to_dispatch, &per_tx_ok).await;
                self.record_blast_stats(txs_count, dispatch_tps);
                DispatchOutcome {
                    txs_blasted: txs_count,
                    txs_staged,
                    streams_ok,
                    streams_err,
                    elapsed_ms,
                    dispatch_tps,
                    mock_leaders_received,
                    per_tx_ok,
                }
            }
            RelayBackend::Mainnet(state) if state.confirm_mainnet_send => {
                let targets = mainnet_targets.unwrap_or_default();
                let t0 = Instant::now();
                let mut handles = Vec::with_capacity(txs_count * targets.len());
                for (tx_idx, (tx, _)) in to_dispatch.iter().enumerate() {
                    for &peer in &targets {
                        let Ok(permit) = Arc::clone(&self.stream_sem).acquire_owned().await else {
                            continue;
                        };
                        let pool = Arc::clone(&self.pool);
                        let payload = tx.clone();
                        handles.push(tokio::spawn(async move {
                            let ok = pool.send_tx_to_peer(peer, payload).await;
                            drop(permit);
                            (tx_idx, ok)
                        }));
                    }
                }

                let mut streams_ok = 0u64;
                let mut streams_err = 0u64;
                for handle in handles {
                    if let Ok((tx_idx, true)) = handle.await {
                        streams_ok += 1;
                        if let Some(flag) = per_tx_ok.get_mut(tx_idx) {
                            *flag = true;
                        }
                    } else {
                        streams_err += 1;
                    }
                }

                let elapsed = t0.elapsed();
                let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
                let dispatch_tps = (txs_count as f64) / elapsed.as_secs_f64().max(1e-9);
                let txs_staged = self.stage_post_chunks(&to_dispatch, &per_tx_ok).await;
                self.record_blast_stats(txs_count, dispatch_tps);
                DispatchOutcome {
                    txs_blasted: txs_count,
                    txs_staged,
                    streams_ok,
                    streams_err,
                    elapsed_ms,
                    dispatch_tps,
                    mock_leaders_received: 0,
                    per_tx_ok,
                }
            }
            RelayBackend::Mainnet(_) => DispatchOutcome {
                txs_blasted: 0,
                txs_staged: 0,
                streams_ok: 0,
                streams_err: 0,
                elapsed_ms: 0.0,
                dispatch_tps: 0.0,
                mock_leaders_received: 0,
                per_tx_ok,
            },
        }
    }

    async fn stage_post_chunks(
        &self,
        to_dispatch: &[(Bytes, ValidatedTx)],
        per_tx_ok: &[bool],
    ) -> usize {
        let Some(sink) = self.stage_sink.as_ref().map(Arc::clone) else {
            return 0;
        };
        let stage_items: Vec<StageableChunk> = to_dispatch
            .iter()
            .zip(per_tx_ok.iter().copied())
            .filter_map(|((raw, meta), ok)| {
                if !ok {
                    return None;
                }
                let post_chunk = meta.post_chunk.clone()?;
                Some(StageableChunk {
                    signature: meta.tx_sig_bs58.clone(),
                    raw_tx: raw.clone(),
                    post_chunk,
                })
            })
            .collect();
        if stage_items.is_empty() {
            return 0;
        }

        let stats = if sink.is_blocking() {
            tokio::task::spawn_blocking(move || sink.on_verified_batch(&stage_items))
                .await
                .unwrap_or_default()
        } else {
            sink.on_verified_batch(&stage_items)
        };

        if stats.staged > 0 {
            self.metrics
                .txs_staged_total
                .fetch_add(u64::try_from(stats.staged).unwrap_or(0), Ordering::Relaxed);
        }
        if stats.quota_drops > 0 {
            self.total_stage_quota_drops
                .fetch_add(stats.quota_drops, Ordering::Relaxed);
        }
        stats.staged
    }

    fn touch_blast_activity(&self) -> u64 {
        let now_ms = elapsed_ms(self.started_at).max(1);
        self.last_blast_at_ms.swap(now_ms, Ordering::SeqCst)
    }

    fn record_blast_activity(&self) {
        let prev = self.touch_blast_activity();
        if let RelayBackend::Mainnet(state) = &self.backend
            && state.idle_sleep_secs == 0
            && !is_tpu_active(prev, elapsed_ms(self.started_at).max(1))
        {
            self.poll_wake.notify_one();
        }
    }

    fn record_blast_stats(&self, txs_count: usize, dispatch_tps: f64) {
        self.record_blast_activity();
        self.metrics.batches_total.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .txs_blasted_total
            .fetch_add(u64::try_from(txs_count).unwrap_or(0), Ordering::Relaxed);
        self.last_dispatch_tps_bits
            .store(dispatch_tps.to_bits(), Ordering::Relaxed);
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(ref sink) = self.stage_sink {
            sink.shutdown();
        }
        self.pool.close_all();
        if let RelayBackend::LocalMock { validators, .. } = &self.backend {
            for v in validators {
                v.shutdown();
            }
        }
    }
}

fn decode_blast_payload(
    content_type: Option<&str>,
    body: &[u8],
    max_batch: usize,
) -> Result<Vec<Bytes>, (StatusCode, Value)> {
    let media_type = content_type
        .and_then(|ct| ct.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    match media_type.as_str() {
        "application/octet-stream" => decode_binary_bundle(body, max_batch),
        "application/json" => decode_json_batch(body, max_batch),
        _ => Err(blast_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported Content-Type: expected application/octet-stream or application/json",
            None,
            "UnsupportedMediaType",
            None,
        )),
    }
}

fn decode_binary_bundle(body: &[u8], max_batch: usize) -> Result<Vec<Bytes>, (StatusCode, Value)> {
    if body.is_empty() {
        return Err(blast_error(
            StatusCode::BAD_REQUEST,
            "empty binary transaction bundle",
            None,
            "EmptyBatch",
            None,
        ));
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < body.len() {
        let tx_index = out.len();
        if tx_index >= max_batch {
            return Err(blast_error(
                StatusCode::BAD_REQUEST,
                format!("batch exceeds max_batch limit of {max_batch} transactions"),
                Some(tx_index),
                "BatchTooLarge",
                None,
            ));
        }
        if pos + 2 > body.len() {
            return Err(blast_error(
                StatusCode::BAD_REQUEST,
                "truncated u16 length prefix in binary bundle",
                Some(tx_index),
                "MalformedTransaction",
                None,
            ));
        }
        let frame_len = usize::from(u16::from_le_bytes([body[pos], body[pos + 1]]));
        pos += 2;
        if frame_len == 0 {
            return Err(blast_error(
                StatusCode::BAD_REQUEST,
                "zero-length transaction frame in binary bundle",
                Some(tx_index),
                "MalformedTransaction",
                None,
            ));
        }
        if frame_len > MAX_TX_V1_SIZE {
            return Err(blast_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("transaction frame size {frame_len} exceeds max {MAX_TX_V1_SIZE} bytes"),
                Some(tx_index),
                format!("{:?}", FilterRejectReason::OversizedTransaction),
                None,
            ));
        }
        if pos + frame_len > body.len() {
            return Err(blast_error(
                StatusCode::BAD_REQUEST,
                "truncated transaction frame in binary bundle",
                Some(tx_index),
                "MalformedTransaction",
                None,
            ));
        }
        out.push(Bytes::copy_from_slice(&body[pos..pos + frame_len]));
        pos += frame_len;
    }
    Ok(out)
}

fn decode_json_batch(body: &[u8], max_batch: usize) -> Result<Vec<Bytes>, (StatusCode, Value)> {
    let parsed: BlastJsonRequest = serde_json::from_slice(body).map_err(|e| {
        blast_error(
            StatusCode::BAD_REQUEST,
            format!("invalid JSON body (expected {{\"txs\": [\"<base64>\", ...]}}): {e}"),
            None,
            "MalformedTransaction",
            None,
        )
    })?;
    if parsed.txs.is_empty() {
        return Err(blast_error(
            StatusCode::BAD_REQUEST,
            "txs array must not be empty",
            None,
            "EmptyBatch",
            None,
        ));
    }
    if parsed.txs.len() > max_batch {
        return Err(blast_error(
            StatusCode::BAD_REQUEST,
            format!(
                "batch of {} transactions exceeds max_batch limit {max_batch}",
                parsed.txs.len()
            ),
            Some(max_batch),
            "BatchTooLarge",
            None,
        ));
    }
    let mut out = Vec::with_capacity(parsed.txs.len());
    for (idx, b64) in parsed.txs.iter().enumerate() {
        let raw = BASE64_STD.decode(b64.trim()).map_err(|e| {
            blast_error(
                StatusCode::BAD_REQUEST,
                format!("invalid base64 transaction at index {idx}: {e}"),
                Some(idx),
                "MalformedTransaction",
                None,
            )
        })?;
        out.push(Bytes::from(raw));
    }
    Ok(out)
}

fn is_base58_byte(b: u8) -> bool {
    matches!(
        b,
        b'1'..=b'9' | b'A'..=b'H' | b'J'..=b'N' | b'P'..=b'Z' | b'a'..=b'k' | b'm'..=b'z'
    )
}

fn parse_jsonrpc_item(item: Value) -> Result<(Value, DecodedRpcTx), (Value, bool)> {
    let Some(obj) = item.as_object() else {
        return Err((
            jsonrpc_error(
                Value::Null,
                JSONRPC_ERR_INVALID_REQUEST,
                "Invalid Request: expected JSON object",
            ),
            false,
        ));
    };

    let id = match obj.get("id") {
        None => Value::Null,
        Some(v @ (Value::Null | Value::String(_) | Value::Number(_))) => v.clone(),
        Some(_) => {
            return Err((
                jsonrpc_error(
                    Value::Null,
                    JSONRPC_ERR_INVALID_REQUEST,
                    "Invalid Request: id must be a string, number, or null",
                ),
                false,
            ));
        }
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err((
            jsonrpc_error(
                id,
                JSONRPC_ERR_INVALID_REQUEST,
                "Invalid Request: jsonrpc must be \"2.0\"",
            ),
            false,
        ));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Err((
            jsonrpc_error(
                id,
                JSONRPC_ERR_INVALID_REQUEST,
                "Invalid Request: missing or non-string method",
            ),
            false,
        ));
    };

    if method != "sendTransaction" {
        return Err((
            jsonrpc_error(
                id,
                JSONRPC_ERR_METHOD_NOT_FOUND,
                "Method not found (send-only TPU endpoint)",
            ),
            false,
        ));
    }

    let Some(params) = obj.get("params").and_then(Value::as_array) else {
        return Err((
            jsonrpc_error(
                id,
                JSONRPC_ERR_INVALID_PARAMS,
                "Invalid params: expected [encodedTransaction, config?]",
            ),
            false,
        ));
    };
    if params.is_empty() || params.len() > 2 {
        return Err((
            jsonrpc_error(
                id,
                JSONRPC_ERR_INVALID_PARAMS,
                "Invalid params: expected 1 or 2 parameters",
            ),
            false,
        ));
    }

    let Some(raw_tx_str) = params.first().and_then(Value::as_str) else {
        return Err((
            jsonrpc_error(
                id,
                JSONRPC_ERR_INVALID_PARAMS,
                "Invalid params: params[0] must be an encoded transaction string",
            ),
            false,
        ));
    };
    let trimmed = raw_tx_str.trim();
    if trimmed.is_empty() {
        return Err((
            jsonrpc_error(
                id,
                JSONRPC_ERR_INVALID_PARAMS,
                "Invalid params: encoded transaction must not be empty",
            ),
            false,
        ));
    }

    let encoding = match params.get(1) {
        None | Some(Value::Null) => RpcTxEncoding::Auto,
        Some(Value::Object(cfg)) => match cfg.get("encoding") {
            None | Some(Value::Null) => RpcTxEncoding::Auto,
            Some(Value::String(enc)) => match enc.as_str() {
                "base64" => RpcTxEncoding::Base64,
                "base58" => RpcTxEncoding::Base58,
                other => {
                    return Err((
                        jsonrpc_error(
                            id,
                            JSONRPC_ERR_INVALID_PARAMS,
                            format!(
                                "Invalid params: unsupported encoding \"{other}\" (expected \"base64\" or \"base58\")"
                            ),
                        ),
                        false,
                    ));
                }
            },
            Some(_) => {
                return Err((
                    jsonrpc_error(
                        id,
                        JSONRPC_ERR_INVALID_PARAMS,
                        "Invalid params: encoding must be a string",
                    ),
                    false,
                ));
            }
        },
        Some(_) => {
            return Err((
                jsonrpc_error(
                    id,
                    JSONRPC_ERR_INVALID_PARAMS,
                    "Invalid params: params[1] must be a config object or null",
                ),
                false,
            ));
        }
    };

    let decoded = decode_rpc_tx_str(&id, trimmed, encoding)?;
    Ok((id, decoded))
}

fn decode_rpc_tx_str(
    id: &Value,
    trimmed: &str,
    encoding: RpcTxEncoding,
) -> Result<DecodedRpcTx, (Value, bool)> {
    match encoding {
        RpcTxEncoding::Base64 => BASE64_STD
            .decode(trimmed)
            .map(|raw| DecodedRpcTx::Exact(Bytes::from(raw)))
            .map_err(|e| {
                (
                    jsonrpc_error(
                        id.clone(),
                        JSONRPC_ERR_INVALID_PARAMS,
                        format!("Invalid params: invalid base64 transaction: {e}"),
                    ),
                    true,
                )
            }),
        RpcTxEncoding::Base58 => {
            if trimmed.len() > MAX_ENCODED_BASE58_TX_LEN {
                if trimmed.bytes().all(is_base58_byte) {
                    return Err((jsonrpc_oversized_tx(id.clone()), true));
                }
                return Err((
                    jsonrpc_error(
                        id.clone(),
                        JSONRPC_ERR_INVALID_PARAMS,
                        "Invalid params: invalid base58 transaction",
                    ),
                    true,
                ));
            }
            bs58::decode(trimmed)
                .into_vec()
                .map(|raw| DecodedRpcTx::Exact(Bytes::from(raw)))
                .map_err(|e| {
                    (
                        jsonrpc_error(
                            id.clone(),
                            JSONRPC_ERR_INVALID_PARAMS,
                            format!("Invalid params: invalid base58 transaction: {e}"),
                        ),
                        true,
                    )
                })
        }
        RpcTxEncoding::Auto => {
            let b64 = BASE64_STD.decode(trimmed).ok();
            if trimmed.len() > MAX_ENCODED_BASE58_TX_LEN {
                if let Some(raw64) = b64 {
                    return Ok(DecodedRpcTx::Exact(Bytes::from(raw64)));
                }
                if trimmed.bytes().all(is_base58_byte) {
                    return Err((jsonrpc_oversized_tx(id.clone()), true));
                }
                return Err((
                    jsonrpc_error(
                        id.clone(),
                        JSONRPC_ERR_INVALID_PARAMS,
                        "Invalid params: transaction is neither valid base64 nor base58",
                    ),
                    true,
                ));
            }

            let b58 = bs58::decode(trimmed).into_vec().ok();
            match (b64, b58) {
                (Some(raw64), None) => Ok(DecodedRpcTx::Exact(Bytes::from(raw64))),
                (None, Some(raw58)) => Ok(DecodedRpcTx::Exact(Bytes::from(raw58))),
                (Some(raw64), Some(raw58)) => Ok(DecodedRpcTx::Ambiguous {
                    base64: Bytes::from(raw64),
                    base58: Bytes::from(raw58),
                }),
                (None, None) => Err((
                    jsonrpc_error(
                        id.clone(),
                        JSONRPC_ERR_INVALID_PARAMS,
                        "Invalid params: transaction is neither valid base64 nor base58",
                    ),
                    true,
                )),
            }
        }
    }
}

fn validate_decoded_rpc_tx(
    filter: &TxAllowlistFilter,
    decoded: DecodedRpcTx,
) -> Result<(Bytes, ValidatedTx), FilterRejection> {
    match decoded {
        DecodedRpcTx::Exact(raw) => {
            let meta = filter.validate_tx(&raw)?;
            Ok((raw, meta))
        }
        DecodedRpcTx::Ambiguous { base64, base58 } => match filter.validate_tx(&base64) {
            Ok(meta) => Ok((base64, meta)),
            Err(err64) => match filter.validate_tx(&base58) {
                Ok(meta) => Ok((base58, meta)),
                Err(err58) => {
                    if err64.reason != FilterRejectReason::MalformedTransaction {
                        Err(err64)
                    } else if err58.reason != FilterRejectReason::MalformedTransaction {
                        Err(err58)
                    } else {
                        Err(err64)
                    }
                }
            },
        },
    }
}

fn finalize_rpc_responses(is_batch: bool, responses: Vec<Option<Value>>) -> Value {
    let filled: Vec<Value> = responses
        .into_iter()
        .map(|entry| {
            entry.unwrap_or_else(|| {
                jsonrpc_error(
                    Value::Null,
                    JSONRPC_ERR_NODE_UNHEALTHY,
                    "internal error: missing JSON-RPC response slot",
                )
            })
        })
        .collect();
    if is_batch {
        Value::Array(filled)
    } else {
        filled.into_iter().next().unwrap_or_else(|| {
            jsonrpc_error(
                Value::Null,
                JSONRPC_ERR_NODE_UNHEALTHY,
                "internal error: empty JSON-RPC response",
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tx_filter::{IQLABS_PROGRAM_ID_BYTES, POST_CHUNK_DISCRIMINATOR};
    use axum::extract::State;
    use axum::routing::post;
    use axum::{Json, Router};
    use ed25519_dalek::Signer;
    use tokio::net::TcpListener;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn build_signed_iq_tx(signer: &SigningKey, index: u32) -> (Vec<u8>, String) {
        let mut ix_data = Vec::with_capacity(24);
        ix_data.extend_from_slice(&POST_CHUNK_DISCRIMINATOR);
        ix_data.extend_from_slice(&index.to_le_bytes());
        let chunk = format!("chunk-{index}");
        ix_data.extend_from_slice(&u32::try_from(chunk.len()).unwrap_or(0).to_le_bytes());
        ix_data.extend_from_slice(chunk.as_bytes());
        ix_data.extend_from_slice(&[0u8, 0u8]);

        let payer = signer.verifying_key().to_bytes();
        let mut msg = vec![1, 0, 1, 3];
        msg.extend_from_slice(&payer);
        msg.extend_from_slice(&[9u8; 32]);
        msg.extend_from_slice(&IQLABS_PROGRAM_ID_BYTES);
        msg.extend_from_slice(&[7u8; 32]);
        msg.push(1);
        msg.push(2);
        msg.push(2);
        msg.push(0);
        msg.push(1);
        msg.push(u8::try_from(ix_data.len()).unwrap_or(0));
        msg.extend_from_slice(&ix_data);

        let sig = signer.sign(&msg).to_bytes();
        let mut raw = Vec::with_capacity(1 + 64 + msg.len());
        raw.push(1);
        raw.extend_from_slice(&sig);
        raw.extend_from_slice(&msg);
        (raw, bs58::encode(sig).into_string())
    }

    #[tokio::test]
    async fn test_mainnet_cold_wake_coalesce_active_poll_sleep_and_rewake() -> TestResult {
        struct MockRpcState {
            leader_addr: SocketAddr,
            cluster_nodes: AtomicUsize,
            slot: AtomicUsize,
            slot_leaders: AtomicUsize,
            cluster_delay_ms: u64,
        }

        let validator = MockTpuValidator::start(TxAllowlistFilter::default_iqlabs())?;
        let rpc_state = Arc::new(MockRpcState {
            leader_addr: validator.addr,
            cluster_nodes: AtomicUsize::new(0),
            slot: AtomicUsize::new(0),
            slot_leaders: AtomicUsize::new(0),
            cluster_delay_ms: 60,
        });

        let rpc_router = Router::new()
            .route(
                "/",
                post(
                    |State(s): State<Arc<MockRpcState>>, Json(body): Json<Value>| async move {
                        let id = body.get("id").cloned().unwrap_or_else(|| json!(1));
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                        let result = match method {
                            "getClusterNodes" => {
                                if s.cluster_delay_ms > 0 {
                                    tokio::time::sleep(Duration::from_millis(s.cluster_delay_ms))
                                        .await;
                                }
                                s.cluster_nodes.fetch_add(1, Ordering::SeqCst);
                                json!([{
                                    "pubkey": "Leader1111111111111111111111111111111111111",
                                    "tpuQuic": s.leader_addr.to_string(),
                                    "tpuForwardsQuic": s.leader_addr.to_string()
                                }])
                            }
                            "getSlot" => {
                                s.slot.fetch_add(1, Ordering::SeqCst);
                                json!(10_000u64)
                            }
                            "getSlotLeaders" => {
                                s.slot_leaders.fetch_add(1, Ordering::SeqCst);
                                json!(["Leader1111111111111111111111111111111111111"])
                            }
                            _ => Value::Null,
                        };
                        (
                            StatusCode::OK,
                            Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                        )
                    },
                ),
            )
            .with_state(Arc::clone(&rpc_state));

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let rpc_addr = listener.local_addr()?;
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, rpc_router).await;
        });

        let cfg = TpuConfig {
            mode: TpuMode::Mainnet {
                rpc_url: format!("http://{rpc_addr}"),
                confirm_mainnet_send: true,
                lookahead_slots: 8,
                prefer_forwards: false,
            },
            endpoints: 1,
            fanout: 1,
            idle_sleep_secs: 3,
            ..TpuConfig::default()
        };
        let relay = TpuRelay::start(&cfg, None, Arc::new(TpuMetrics::default()))
            .await?
            .ok_or("expected mainnet TpuRelay")?;

        // 1. Starts asleep: 0 RPC calls on boot, awake == false, leaders_warmed == 0.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(rpc_state.cluster_nodes.load(Ordering::SeqCst), 0);
        assert_eq!(rpc_state.slot.load(Ordering::SeqCst), 0);
        assert_eq!(rpc_state.slot_leaders.load(Ordering::SeqCst), 0);
        let h_boot = relay.health();
        assert_eq!(h_boot.get("awake").and_then(Value::as_bool), Some(false));
        assert_eq!(
            h_boot.get("idle_sleep_secs").and_then(Value::as_u64),
            Some(3)
        );
        assert_eq!(
            h_boot.get("leaders_warmed").and_then(Value::as_u64),
            Some(0)
        );

        // 2. Six concurrent requests coalesce behind wake_lock into ONE cold-wake refresh.
        let signer = SigningKey::from_bytes(&[42u8; 32]);
        let mut tasks = Vec::new();
        for i in 0..6u32 {
            let (raw, expected_sig) = build_signed_iq_tx(&signer, i);
            let body = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": i + 1,
                "method": "sendTransaction",
                "params": [BASE64_STD.encode(&raw), { "encoding": "base64" }]
            }))?;
            let r = Arc::clone(&relay);
            tasks.push(tokio::spawn(async move {
                let (status, payload) = r.rpc(Some("application/json"), &body).await;
                (status, payload, expected_sig)
            }));
        }
        for t in tasks {
            let (status, payload, expected_sig) = t.await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                payload.get("result").and_then(Value::as_str),
                Some(expected_sig.as_str())
            );
        }
        validator
            .wait_until_streams_received(6, Duration::from_secs(3))
            .await;
        assert_eq!(validator.valid_txs.load(Ordering::Relaxed), 6);
        assert_eq!(rpc_state.cluster_nodes.load(Ordering::SeqCst), 1);
        assert_eq!(rpc_state.slot.load(Ordering::SeqCst), 1);
        assert_eq!(rpc_state.slot_leaders.load(Ordering::SeqCst), 1);

        let h_awake = relay.health();
        assert_eq!(h_awake.get("awake").and_then(Value::as_bool), Some(true));
        assert!(
            h_awake
                .get("leaders_warmed")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                >= 1
        );

        // 3. Stays warm during active window and background loop refreshes leaders at ~1.6s
        // without re-fetching getClusterNodes (< 300s).
        tokio::time::sleep(Duration::from_millis(1850)).await;
        assert_eq!(
            relay.health().get("awake").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(rpc_state.cluster_nodes.load(Ordering::SeqCst), 1);
        assert!(rpc_state.slot.load(Ordering::SeqCst) >= 2);
        assert!(rpc_state.slot_leaders.load(Ordering::SeqCst) >= 2);

        // 4. After idle_sleep_secs (3s) with zero requests, returns cleanly to sleep, clears
        // expired topology, and makes 0 further RPC calls.
        let mut slept = false;
        for _ in 0..45 {
            if relay.health().get("awake").and_then(Value::as_bool) == Some(false) {
                slept = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(slept, "relay should return to sleep after idle_sleep_secs");
        assert_eq!(relay.leaders_warmed(), 0);
        if let RelayBackend::Mainnet(ref state) = relay.backend {
            assert!(
                state.topology.load().leaders.is_empty(),
                "expired topology must be cleared on idle sleep"
            );
        }

        let sleep_nodes = rpc_state.cluster_nodes.load(Ordering::SeqCst);
        let sleep_slots = rpc_state.slot.load(Ordering::SeqCst);
        let sleep_leaders = rpc_state.slot_leaders.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1800)).await;
        assert_eq!(rpc_state.cluster_nodes.load(Ordering::SeqCst), sleep_nodes);
        assert_eq!(rpc_state.slot.load(Ordering::SeqCst), sleep_slots);
        assert_eq!(rpc_state.slot_leaders.load(Ordering::SeqCst), sleep_leaders);

        // 5. Subsequent request cleanly wakes again (reusing cached cluster_nodes < 300s).
        let (raw7, sig7) = build_signed_iq_tx(&signer, 7);
        let body7 = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&raw7), { "encoding": "base64" }]
        }))?;
        let (status7, payload7) = relay.rpc(Some("application/json"), &body7).await;
        assert_eq!(status7, StatusCode::OK);
        assert_eq!(
            payload7.get("result").and_then(Value::as_str),
            Some(sig7.as_str())
        );
        validator
            .wait_until_streams_received(7, Duration::from_secs(3))
            .await;
        assert_eq!(validator.valid_txs.load(Ordering::Relaxed), 7);
        assert_eq!(rpc_state.cluster_nodes.load(Ordering::SeqCst), 1);
        assert_eq!(rpc_state.slot.load(Ordering::SeqCst), sleep_slots + 1);
        assert_eq!(
            rpc_state.slot_leaders.load(Ordering::SeqCst),
            sleep_leaders + 1
        );
        assert_eq!(
            relay.health().get("awake").and_then(Value::as_bool),
            Some(true)
        );

        relay.shutdown();
        validator.shutdown();
        server_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn test_mainnet_confirm_send_zero_warm_quic_fails_closed() -> TestResult {
        // Silent UDP socket drops all QUIC Initial packets so prewarm yields 0 warm connections.
        let silent_udp = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
        let dead_leader_addr = silent_udp.local_addr()?;

        let rpc_router = Router::new().route(
            "/",
            post(move |Json(body): Json<Value>| async move {
                let id = body.get("id").cloned().unwrap_or_else(|| json!(1));
                let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                let result = match method {
                    "getClusterNodes" => json!([{
                        "pubkey": "DeadLeader111111111111111111111111111111111",
                        "tpuQuic": dead_leader_addr.to_string(),
                        "tpuForwardsQuic": dead_leader_addr.to_string()
                    }]),
                    "getSlot" => json!(20_000u64),
                    "getSlotLeaders" => {
                        json!(["DeadLeader111111111111111111111111111111111"])
                    }
                    _ => Value::Null,
                };
                (
                    StatusCode::OK,
                    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let rpc_addr = listener.local_addr()?;
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, rpc_router).await;
        });

        let cfg = TpuConfig {
            mode: TpuMode::Mainnet {
                rpc_url: format!("http://{rpc_addr}"),
                confirm_mainnet_send: true,
                lookahead_slots: 8,
                prefer_forwards: false,
            },
            endpoints: 1,
            fanout: 1,
            idle_sleep_secs: 60,
            ..TpuConfig::default()
        };
        let relay = TpuRelay::start(&cfg, None, Arc::new(TpuMetrics::default()))
            .await?
            .ok_or("expected mainnet TpuRelay")?;

        let signer = SigningKey::from_bytes(&[77u8; 32]);
        let (raw, _) = build_signed_iq_tx(&signer, 0);
        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "sendTransaction",
            "params": [BASE64_STD.encode(&raw), { "encoding": "base64" }]
        }))?;

        let (status, payload) = relay.rpc(Some("application/json"), &body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(payload.get("result").is_none());
        assert_eq!(
            payload.pointer("/error/code").and_then(Value::as_i64),
            Some(JSONRPC_ERR_NODE_UNHEALTHY)
        );
        assert_eq!(
            payload.pointer("/error/message").and_then(Value::as_str),
            Some(WAKE_FAILED_MSG)
        );
        assert_eq!(
            relay.health().get("awake").and_then(Value::as_bool),
            Some(false)
        );

        relay.shutdown();
        drop(silent_udp);
        server_task.abort();
        Ok(())
    }
}
