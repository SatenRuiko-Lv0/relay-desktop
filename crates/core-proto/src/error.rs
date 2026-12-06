use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical authentication rejection codes carried in `AUTH_REJECT` (`0x0B`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum AuthRejectCode {
    UnknownDevice = 0,
    InvalidSignature = 1,
    DeviceRevoked = 2,
    InvalidMac = 3,
    RoomMismatch = 4,
    ProtocolError = 5,
    RateLimited = 6,
}

impl TryFrom<u8> for AuthRejectCode {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::UnknownDevice),
            1 => Ok(Self::InvalidSignature),
            2 => Ok(Self::DeviceRevoked),
            3 => Ok(Self::InvalidMac),
            4 => Ok(Self::RoomMismatch),
            5 => Ok(Self::ProtocolError),
            6 => Ok(Self::RateLimited),
            other => Err(ProtoError::InvalidRejectCode(other)),
        }
    }
}

/// Typed protocol, framing, cryptographic, pairing, and flow-control errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtoError {
    #[error("buffer truncated: expected at least {expected} bytes, got {actual}")]
    Truncated { expected: usize, actual: usize },

    #[error("unexpected trailing bytes after decoded message")]
    TrailingBytes,

    #[error("payload length {len} exceeds maximum allowed {max}")]
    OversizedPayload { len: usize, max: usize },

    #[error("payload length mismatch: header declares {header} bytes, actual {actual} bytes")]
    PayloadLengthMismatch { header: u32, actual: usize },

    #[error("invalid magic bytes")]
    InvalidMagic,

    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),

    #[error("invalid relay role: {0}")]
    InvalidRole(u8),

    #[error("invalid logical channel: {0}")]
    InvalidChannel(u8),

    #[error("invalid relay reply status: {0}")]
    InvalidRelayStatus(u8),

    #[error("invalid frame type: 0x{0:02x}")]
    InvalidFrameType(u8),

    #[error("invalid outer envelope kind: 0x{0:02x}")]
    InvalidEnvelopeKind(u8),

    #[error("invalid video codec: {0}")]
    InvalidCodec(u8),

    #[error("invalid audio codec: {0}")]
    InvalidAudioCodec(u8),

    #[error("invalid auth reject code: {0}")]
    InvalidRejectCode(u8),

    #[error("invalid IDR request reason: {0}")]
    InvalidIdrReason(u8),

    #[error("invalid mouse button: {0}")]
    InvalidMouseButton(u8),

    #[error("invalid touch phase: {0}")]
    InvalidTouchPhase(u8),

    #[error("invalid UTF-8 string")]
    InvalidUtf8,

    #[error("postcard serialization/deserialization failed: {0}")]
    Postcard(String),

    #[error("invalid payload: {0}")]
    InvalidPayload(String),

    #[error("frame type 0x{0:02x} is forbidden in cleartext Mode A")]
    CleartextFrameForbidden(u8),

    #[error("cleartext Mode A frames are forbidden on this channel/context")]
    CleartextForbiddenOnChannel,

    #[error("replayed or non-monotonic nonce {nonce} (last accepted {last})")]
    ReplayNonce { nonce: u64, last: u64 },

    #[error("AEAD authentication/decryption failed")]
    AeadError,

    #[error("AEAD nonce counter exhausted (u64::MAX)")]
    NonceOverflow,

    #[error("invalid key material or degenerate Diffie-Hellman shared secret")]
    InvalidKeyOrDh,

    #[error("Ed25519 signature verification failed")]
    InvalidSignature,

    #[error("HMAC verification failed")]
    InvalidMac,

    #[error("authentication rejected ({code:?}): {reason}")]
    AuthRejected {
        code: AuthRejectCode,
        reason: String,
    },

    #[error("pairing error: {0}")]
    PairingError(String),

    #[error("invalid URI: {0}")]
    InvalidUri(String),

    #[error("invalid flow controller configuration: {0}")]
    InvalidFlowConfig(String),
}

impl From<postcard::Error> for ProtoError {
    fn from(err: postcard::Error) -> Self {
        Self::Postcard(err.to_string())
    }
}
