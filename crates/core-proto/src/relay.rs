use serde::{Deserialize, Serialize};

use crate::error::ProtoError;

/// Magic bytes for relay registration packets (`"RP"`).
pub const RELAY_REGISTER_MAGIC: [u8; 2] = *b"RP";

/// Magic bytes for relay reply envelopes (`"RR"`).
pub const RELAY_REPLY_MAGIC: [u8; 2] = *b"RR";

/// Relay handshake wire version (`0x01`).
pub const RELAY_VERSION: u8 = 0x01;

/// Fixed byte length of the relay registration header.
pub const RELAY_REGISTER_HEADER_LEN: usize = 7;

/// Fixed byte length of the relay reply header.
pub const RELAY_REPLY_HEADER_LEN: usize = 6;

/// Maximum permitted serialized `RelayRegisterPayload` length.
pub const MAX_RELAY_REGISTER_LEN: usize = 4096;

/// Maximum permitted `RelayReply` reason string length.
pub const MAX_RELAY_REPLY_MSG_LEN: usize = 4096;

/// Maximum permitted `room_id` byte length.
pub const MAX_ROOM_ID_LEN: usize = 128;

/// Maximum permitted `relay_token` byte length.
pub const MAX_RELAY_TOKEN_LEN: usize = 512;

/// Endpoint role in the relay handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Role {
    Host = 0,
    Client = 1,
}

impl TryFrom<u8> for Role {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Host),
            1 => Ok(Self::Client),
            other => Err(ProtoError::InvalidRole(other)),
        }
    }
}

/// Logical dual-channel identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Channel {
    Control = 0,
    Media = 1,
}

impl TryFrom<u8> for Channel {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Control),
            1 => Ok(Self::Media),
            other => Err(ProtoError::InvalidChannel(other)),
        }
    }
}

/// Postcard-serialized registration metadata visible to `relay-server`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayRegisterPayload {
    pub room_id: String,
    pub relay_token: String,
    pub conn_id: u64,
}

impl RelayRegisterPayload {
    /// Validates field length constraints.
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.room_id.is_empty() || self.room_id.len() > MAX_ROOM_ID_LEN {
            return Err(ProtoError::InvalidPayload(format!(
                "room_id length {} must be in 1..={MAX_ROOM_ID_LEN}",
                self.room_id.len()
            )));
        }
        if self.relay_token.len() > MAX_RELAY_TOKEN_LEN {
            return Err(ProtoError::InvalidPayload(format!(
                "relay_token length {} exceeds {MAX_RELAY_TOKEN_LEN}",
                self.relay_token.len()
            )));
        }
        Ok(())
    }
}

/// Relay registration packet sent as the first message on WSS or QUIC streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayRegisterPacket {
    pub role: Role,
    pub channel: Channel,
    pub payload: RelayRegisterPayload,
}

impl RelayRegisterPacket {
    /// Encodes the 7-byte header followed by Postcard-encoded `RelayRegisterPayload`.
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        self.payload.validate()?;
        let body = postcard::to_allocvec(&self.payload)?;
        if body.len() > MAX_RELAY_REGISTER_LEN {
            return Err(ProtoError::OversizedPayload {
                len: body.len(),
                max: MAX_RELAY_REGISTER_LEN,
            });
        }
        let payload_len = u16::try_from(body.len()).map_err(|_| ProtoError::OversizedPayload {
            len: body.len(),
            max: MAX_RELAY_REGISTER_LEN,
        })?;

        let mut out = Vec::with_capacity(RELAY_REGISTER_HEADER_LEN + body.len());
        out.extend_from_slice(&RELAY_REGISTER_MAGIC);
        out.push(RELAY_VERSION);
        out.push(self.role as u8);
        out.push(self.channel as u8);
        out.extend_from_slice(&payload_len.to_be_bytes());
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Decodes a prefix from a byte stream and returns `(packet, bytes_consumed)`.
    pub fn decode_prefix(buf: &[u8]) -> Result<(Self, usize), ProtoError> {
        if buf.len() < RELAY_REGISTER_HEADER_LEN {
            return Err(ProtoError::Truncated {
                expected: RELAY_REGISTER_HEADER_LEN,
                actual: buf.len(),
            });
        }
        if buf[0..2] != RELAY_REGISTER_MAGIC {
            return Err(ProtoError::InvalidMagic);
        }
        if buf[2] != RELAY_VERSION {
            return Err(ProtoError::UnsupportedVersion(buf[2]));
        }
        let role = Role::try_from(buf[3])?;
        let channel = Channel::try_from(buf[4])?;
        let payload_len = u16::from_be_bytes([buf[5], buf[6]]) as usize;
        if payload_len > MAX_RELAY_REGISTER_LEN {
            return Err(ProtoError::OversizedPayload {
                len: payload_len,
                max: MAX_RELAY_REGISTER_LEN,
            });
        }
        let total_len = RELAY_REGISTER_HEADER_LEN + payload_len;
        if buf.len() < total_len {
            return Err(ProtoError::Truncated {
                expected: total_len,
                actual: buf.len(),
            });
        }
        let (payload, rest) =
            postcard::take_from_bytes::<RelayRegisterPayload>(&buf[RELAY_REGISTER_HEADER_LEN..total_len])?;
        if !rest.is_empty() {
            return Err(ProtoError::InvalidPayload(format!(
                "{} trailing bytes inside RelayRegisterPayload",
                rest.len()
            )));
        }
        payload.validate()?;
        Ok((
            Self {
                role,
                channel,
                payload,
            },
            total_len,
        ))
    }

    /// Decodes an exact-length packet, rejecting any trailing bytes.
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        let (pkt, consumed) = Self::decode_prefix(buf)?;
        if consumed != buf.len() {
            return Err(ProtoError::TrailingBytes);
        }
        Ok(pkt)
    }
}

/// Relay status code returned in `RelayReply`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum RelayStatus {
    RegisteredWaiting = 0x00,
    PeerPaired = 0x01,
    AuthRejected = 0x02,
    MediaBound = 0x03,
    PeerDisconnected = 0x04,
    ReplacedByNewSession = 0x05,
}

/// Alias matching specification terminology.
pub type RelayReplyStatus = RelayStatus;

impl TryFrom<u8> for RelayStatus {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(Self::RegisteredWaiting),
            0x01 => Ok(Self::PeerPaired),
            0x02 => Ok(Self::AuthRejected),
            0x03 => Ok(Self::MediaBound),
            0x04 => Ok(Self::PeerDisconnected),
            0x05 => Ok(Self::ReplacedByNewSession),
            other => Err(ProtoError::InvalidRelayStatus(other)),
        }
    }
}

/// Relay reply envelope sent back by `relay-server`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayReply {
    pub status: RelayStatus,
    pub reason: String,
}

impl RelayReply {
    /// Encodes the 6-byte header followed by UTF-8 `reason`.
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        if self.reason.len() > MAX_RELAY_REPLY_MSG_LEN {
            return Err(ProtoError::OversizedPayload {
                len: self.reason.len(),
                max: MAX_RELAY_REPLY_MSG_LEN,
            });
        }
        let msg_len =
            u16::try_from(self.reason.len()).map_err(|_| ProtoError::OversizedPayload {
                len: self.reason.len(),
                max: MAX_RELAY_REPLY_MSG_LEN,
            })?;
        let mut out = Vec::with_capacity(RELAY_REPLY_HEADER_LEN + self.reason.len());
        out.extend_from_slice(&RELAY_REPLY_MAGIC);
        out.push(RELAY_VERSION);
        out.push(self.status as u8);
        out.extend_from_slice(&msg_len.to_be_bytes());
        out.extend_from_slice(self.reason.as_bytes());
        Ok(out)
    }

    /// Decodes a prefix from a byte stream and returns `(reply, bytes_consumed)`.
    pub fn decode_prefix(buf: &[u8]) -> Result<(Self, usize), ProtoError> {
        if buf.len() < RELAY_REPLY_HEADER_LEN {
            return Err(ProtoError::Truncated {
                expected: RELAY_REPLY_HEADER_LEN,
                actual: buf.len(),
            });
        }
        if buf[0..2] != RELAY_REPLY_MAGIC {
            return Err(ProtoError::InvalidMagic);
        }
        if buf[2] != RELAY_VERSION {
            return Err(ProtoError::UnsupportedVersion(buf[2]));
        }
        let status = RelayStatus::try_from(buf[3])?;
        let msg_len = u16::from_be_bytes([buf[4], buf[5]]) as usize;
        if msg_len > MAX_RELAY_REPLY_MSG_LEN {
            return Err(ProtoError::OversizedPayload {
                len: msg_len,
                max: MAX_RELAY_REPLY_MSG_LEN,
            });
        }
        let total_len = RELAY_REPLY_HEADER_LEN + msg_len;
        if buf.len() < total_len {
            return Err(ProtoError::Truncated {
                expected: total_len,
                actual: buf.len(),
            });
        }
        let reason = std::str::from_utf8(&buf[RELAY_REPLY_HEADER_LEN..total_len])
            .map_err(|_| ProtoError::InvalidUtf8)?
            .to_owned();
        Ok((Self { status, reason }, total_len))
    }

    /// Decodes an exact-length reply, rejecting any trailing bytes.
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        let (reply, consumed) = Self::decode_prefix(buf)?;
        if consumed != buf.len() {
            return Err(ProtoError::TrailingBytes);
        }
        Ok(reply)
    }
}
