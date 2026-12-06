use core_client::ClientError;
use core_proto::{AuthRejectCode, ProtoError};
use core_transport::TransportError;

/// Canonical authentication rejection codes mirrored for UniFFI consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAuthRejectCode {
    UnknownDevice,
    InvalidSignature,
    DeviceRevoked,
    InvalidMac,
    RoomMismatch,
    ProtocolError,
    RateLimited,
}

impl From<AuthRejectCode> for FfiAuthRejectCode {
    fn from(value: AuthRejectCode) -> Self {
        match value {
            AuthRejectCode::UnknownDevice => Self::UnknownDevice,
            AuthRejectCode::InvalidSignature => Self::InvalidSignature,
            AuthRejectCode::DeviceRevoked => Self::DeviceRevoked,
            AuthRejectCode::InvalidMac => Self::InvalidMac,
            AuthRejectCode::RoomMismatch => Self::RoomMismatch,
            AuthRejectCode::ProtocolError => Self::ProtocolError,
            AuthRejectCode::RateLimited => Self::RateLimited,
        }
    }
}

impl From<FfiAuthRejectCode> for AuthRejectCode {
    fn from(value: FfiAuthRejectCode) -> Self {
        match value {
            FfiAuthRejectCode::UnknownDevice => Self::UnknownDevice,
            FfiAuthRejectCode::InvalidSignature => Self::InvalidSignature,
            FfiAuthRejectCode::DeviceRevoked => Self::DeviceRevoked,
            FfiAuthRejectCode::InvalidMac => Self::InvalidMac,
            FfiAuthRejectCode::RoomMismatch => Self::RoomMismatch,
            FfiAuthRejectCode::ProtocolError => Self::ProtocolError,
            FfiAuthRejectCode::RateLimited => Self::RateLimited,
        }
    }
}

/// Structured error surfaced across the UniFFI boundary without panicking.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("invalid URI: {reason}")]
    InvalidUri { reason: String },

    #[error("invalid input: {reason}")]
    InvalidInput { reason: String },

    #[error("invalid transport mode value: {value}")]
    InvalidTransportMode { value: i32 },

    #[error("relay rejected connection: {reason}")]
    RelayAuthRejected { reason: String },

    #[error("authentication rejected ({code:?}): {reason}")]
    AuthRejected {
        code: FfiAuthRejectCode,
        reason: String,
    },

    #[error("pairing failed: {reason}")]
    PairingFailed { reason: String },

    #[error("peer disconnected: {reason}")]
    PeerDisconnected { reason: String },

    #[error("session replaced by newer authenticated client")]
    ReplacedByNewSession,

    #[error("session not connected")]
    NotConnected,

    #[error("transport error: {reason}")]
    Transport { reason: String },

    #[error("storage error: {reason}")]
    Storage { reason: String },

    #[error("operation timed out: {reason}")]
    Timeout { reason: String },

    #[error("protocol error: {reason}")]
    Protocol { reason: String },
}

impl From<ProtoError> for FfiError {
    fn from(err: ProtoError) -> Self {
        match err {
            ProtoError::InvalidUri(reason) => Self::InvalidUri { reason },
            ProtoError::PairingError(reason) => Self::PairingFailed { reason },
            ProtoError::InvalidPayload(reason) => Self::InvalidInput { reason },
            ProtoError::AuthRejected { code, reason } => Self::AuthRejected {
                code: code.into(),
                reason,
            },
            other => Self::Protocol {
                reason: other.to_string(),
            },
        }
    }
}

impl From<TransportError> for FfiError {
    fn from(err: TransportError) -> Self {
        match err {
            TransportError::Proto(p) => p.into(),
            TransportError::InvalidConfig(reason) => Self::InvalidInput { reason },
            TransportError::InsecureNonLocalRejected(host) => Self::InvalidInput {
                reason: format!("insecure local TLS/ws rejected for non-local host '{host}'"),
            },
            TransportError::RelayAuthRejected { reason } => Self::RelayAuthRejected { reason },
            TransportError::PeerDisconnected { reason } => Self::PeerDisconnected { reason },
            TransportError::ReplacedByNewSession { .. } => Self::ReplacedByNewSession,
            TransportError::Timeout { .. } => Self::Timeout {
                reason: err.to_string(),
            },
            TransportError::Closed => Self::NotConnected,
            other => Self::Transport {
                reason: other.to_string(),
            },
        }
    }
}

impl From<ClientError> for FfiError {
    fn from(err: ClientError) -> Self {
        match err {
            ClientError::Proto(p) => p.into(),
            ClientError::Transport(reason) => Self::Transport { reason },
            ClientError::RelayAuthRejected(reason) => Self::RelayAuthRejected { reason },
            ClientError::AuthRejected { code, reason } => Self::AuthRejected {
                code: code.into(),
                reason,
            },
            ClientError::PairingFailed(reason) => Self::PairingFailed { reason },
            ClientError::PeerDisconnected(reason) => Self::PeerDisconnected { reason },
            ClientError::ReplacedByNewSession => Self::ReplacedByNewSession,
            ClientError::HeartbeatTimeout { .. } | ClientError::HandshakeTimeout => Self::Timeout {
                reason: err.to_string(),
            },
            ClientError::InvalidConfig(reason) => Self::InvalidInput { reason },
            ClientError::Storage(reason) => Self::Storage { reason },
            ClientError::NotConnected | ClientError::Closed => Self::NotConnected,
            ClientError::ChannelMismatch { .. } | ClientError::CleartextRejectedPostAuth(_) => {
                Self::Protocol {
                    reason: err.to_string(),
                }
            }
        }
    }
}
