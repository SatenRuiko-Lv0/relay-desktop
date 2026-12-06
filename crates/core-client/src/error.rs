use core_proto::{AuthRejectCode, Channel, FrameType, ProtoError};
use core_transport::TransportError;
use thiserror::Error;

/// Errors produced by `core-client` session, pairing, trust, and reconnect engines.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),

    #[error("transport error: {0}")]
    Transport(String),

    #[error("relay rejected connection: {0}")]
    RelayAuthRejected(String),

    #[error("peer rejected authentication ({code:?}): {reason}")]
    AuthRejected {
        code: AuthRejectCode,
        reason: String,
    },

    #[error("pairing failed: {0}")]
    PairingFailed(String),

    #[error("channel mismatch for {frame_type:?}: expected {expected:?}, got {actual:?}")]
    ChannelMismatch {
        frame_type: FrameType,
        expected: Option<Channel>,
        actual: Channel,
    },

    #[error("cleartext Mode A frame rejected after session established (frame_type=0x{0:02x})")]
    CleartextRejectedPostAuth(u8),

    #[error("peer disconnected: {0}")]
    PeerDisconnected(String),

    #[error("session replaced by newer authenticated client")]
    ReplacedByNewSession,

    #[error("heartbeat timeout after {elapsed_ms}ms")]
    HeartbeatTimeout { elapsed_ms: u64 },

    #[error("handshake timeout")]
    HandshakeTimeout,

    #[error("session closed")]
    Closed,

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("session not connected")]
    NotConnected,
}

impl From<TransportError> for ClientError {
    fn from(err: TransportError) -> Self {
        match err {
            TransportError::Proto(p) => Self::Proto(p),
            TransportError::RelayAuthRejected { reason } => Self::RelayAuthRejected(reason),
            TransportError::PeerDisconnected { reason } => Self::PeerDisconnected(reason),
            TransportError::ReplacedByNewSession { .. } => Self::ReplacedByNewSession,
            TransportError::InvalidConfig(msg) => Self::InvalidConfig(msg),
            TransportError::InsecureNonLocalRejected(host) => Self::InvalidConfig(format!(
                "insecure local TLS/ws rejected for non-local host '{host}'"
            )),
            TransportError::Closed => Self::Closed,
            other => Self::Transport(other.to_string()),
        }
    }
}

impl ClientError {
    /// Returns `true` if this error is fatal for authentication/authorization/config
    /// and MUST halt automatic reconnect rather than retrying.
    pub fn is_fatal_auth_or_kick(&self) -> bool {
        match self {
            Self::RelayAuthRejected(_) | Self::ReplacedByNewSession | Self::InvalidConfig(_) => {
                true
            }
            Self::AuthRejected { code, .. } => matches!(
                code,
                AuthRejectCode::UnknownDevice
                    | AuthRejectCode::InvalidSignature
                    | AuthRejectCode::DeviceRevoked
                    | AuthRejectCode::InvalidMac
                    | AuthRejectCode::RoomMismatch
            ),
            _ => false,
        }
    }
}
