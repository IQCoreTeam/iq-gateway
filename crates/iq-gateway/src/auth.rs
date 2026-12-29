use axum::http::{HeaderMap, header};
use iq_gateway_rust_gen::_machine::{Sender, TypedSender};
use iq_gateway_rust_gen::cache_lifecycle::{CacheActor, role_markers};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Sole sender authentication module (enforced by Vibestack machine/senders policy lint).
pub type PublicReaderSender = TypedSender<CacheActor, role_markers::PublicReader>;
pub type AdminOperatorSender = TypedSender<CacheActor, role_markers::AdminOperator>;

pub fn public_reader() -> PublicReaderSender {
    TypedSender::authenticated(CacheActor::PublicReader)
}

pub fn raw_public_sender() -> Sender<CacheActor> {
    Sender::authenticated(CacheActor::PublicReader)
}

/// Constant-time bearer verification using SHA-256 digests so neither token length
/// nor prefix matches leak via timing side channels.
pub fn constant_time_token_eq(expected: &str, presented: &str) -> bool {
    if expected.is_empty() || presented.is_empty() {
        return false;
    }
    let expected_digest = Sha256::digest(expected.as_bytes());
    let presented_digest = Sha256::digest(presented.as_bytes());
    bool::from(expected_digest.ct_eq(&presented_digest))
}

pub fn authenticate_admin_header(
    configured_token: Option<&str>,
    headers: &HeaderMap,
) -> Option<AdminOperatorSender> {
    let expected = configured_token?;
    let raw_header = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let presented = raw_header.strip_prefix("Bearer ")?;
    if constant_time_token_eq(expected, presented) {
        Some(TypedSender::authenticated(CacheActor::AdminOperator))
    } else {
        None
    }
}

/// Constant-time verification for `IQ_HANDOFF_TOKEN` on `POST /tpu/handoff`.
/// Fails closed unless `Authorization: Bearer <token>` or `x-iq-handoff-token: <token>`
/// matches the configured non-empty secret.
pub fn authenticate_handoff_header(expected: &str, headers: &HeaderMap) -> bool {
    if let Some(presented) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        && constant_time_token_eq(expected, presented)
    {
        return true;
    }
    if let Some(presented) = headers
        .get("x-iq-handoff-token")
        .and_then(|v| v.to_str().ok())
        && constant_time_token_eq(expected, presented)
    {
        return true;
    }
    false
}
