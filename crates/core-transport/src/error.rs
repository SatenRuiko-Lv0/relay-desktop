use core_proto::{ProtoError, RelayStatus};
use thiserror::Error;

/// Errors produced by the pluggable dual-channel transport layer.
#[derive(Debug, Error)]
pub enum TransportError {
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid transport configuration: {0}")]
    InvalidConfig(String),

    #[error("TLS verification failed: {0}")]
    TlsVerification(String),

    #[error("insecure local TLS/ws rejected for non-local host '{0}'")]
    InsecureNonLocalRejected(String),

    #[error("websocket error: {0}")]
    WebSocket(String),

    #[error("QUIC error: {0}")]
    Quic(String),

    #[error("relay rejected registration: {reason}")]
    RelayAuthRejected { reason: String },

    #[error("unexpected relay status {status:?}: {reason}")]
    UnexpectedRelayStatus { status: RelayStatus, reason: String },

    #[error("peer disconnected: {reason}")]
    PeerDisconnected { reason: String },

    #[error("session replaced by new session: {reason}")]
    ReplacedByNewSession { reason: String },

    #[error("media channel is not open")]
    MediaNotOpen,

    #[error("media channel is already open")]
    MediaAlreadyOpen,

    #[error("transport operation '{stage}' timed out after {timeout_ms}ms")]
    Timeout { stage: &'static str, timeout_ms: u64 },

    #[error("transport closed")]
    Closed,

    #[error("all transport candidates failed: {0:?}")]
    AllFailed(Vec<String>),
}
