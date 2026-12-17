use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::ProtoError;

type HmacSha256 = Hmac<Sha256>;

/// Magic bytes for RustDesk-style zero-copy Raw TCP Relay protocol multiplexing on port 8443.
/// Distinct from TLS ClientHello (`0x16`) so `relay-server` serves WSS and Raw TCP on one port.
pub const RAW_TCP_MAGIC: [u8; 4] = *b"RPT1";

/// Server challenge + reflected NAT external TCP address magic (`"RPN1"`).
pub const RAW_TCP_CHALLENGE_MAGIC: [u8; 4] = *b"RPN1";

/// Client/Host HMAC-authenticated Raw TCP register magic (`"RPR1"`).
pub const RAW_TCP_REGISTER_MAGIC: [u8; 4] = *b"RPR1";

/// Server mutual-authentication HMAC proof magic (`"RPS1"`) immediately following initial `RelayReply` on `RPT1`.
pub const RAW_TCP_SERVER_PROOF_MAGIC: [u8; 4] = *b"RPS1";

/// Fixed wire length of [`RawTcpServerProof`]: `magic(4) + server_mac(32) = 36`.
pub const RAW_TCP_SERVER_PROOF_LEN: usize = 36;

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

/// Backward-compatible capability tag appended inside UTF-8 `RelayReply.reason` on `RPT1`
/// registrations by relays that swallow 0-length (`[0, 0, 0, 0]`) Control keepalive probes.
pub const RAW_TCP_KEEPALIVE_CAP_TAG: &str = "rpt-ka=1";

/// Backward-compatible metadata tag appended inside UTF-8 `RelayReply.reason` on `PeerPaired`
/// notifications sent to Host so standby Host `open_media()` binds explicitly to the paired
/// client's `conn_id` instead of ambiguously sending `conn_id = 0`.
pub const RELAY_PEER_CONN_ID_TAG_PREFIX: &str = "peer_conn_id=";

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

mod serde_relay_bounded {
    use serde::de::Visitor;
    use serde::Deserializer;

    pub fn deserialize_string<'de, const MAX: usize, D>(deserializer: D) -> Result<String, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V<const MAX: usize>;
        impl<'de, const MAX: usize> Visitor<'de> for V<MAX> {
            type Value = String;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "a UTF-8 string of at most {MAX} bytes")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v.len() > MAX {
                    return Err(E::custom(format!(
                        "string length {} exceeds maximum {MAX}",
                        v.len()
                    )));
                }
                Ok(v.to_owned())
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                if v.len() > MAX {
                    return Err(E::custom(format!(
                        "string length {} exceeds maximum {MAX}",
                        v.len()
                    )));
                }
                Ok(v)
            }
        }
        deserializer.deserialize_str(V::<MAX>)
    }
}

/// Postcard-serialized registration metadata visible to `relay-server`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayRegisterPayload {
    #[serde(deserialize_with = "serde_relay_bounded::deserialize_string::<MAX_ROOM_ID_LEN, _>")]
    pub room_id: String,
    #[serde(
        deserialize_with = "serde_relay_bounded::deserialize_string::<MAX_RELAY_TOKEN_LEN, _>"
    )]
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
    /// Returns `true` if the relay advertised `rpt-ka=1` standby keepalive support in `reason`.
    pub fn supports_raw_tcp_keepalive(&self) -> bool {
        self.reason
            .split(';')
            .any(|part| part.trim() == RAW_TCP_KEEPALIVE_CAP_TAG)
    }

    /// Constructs a `RelayReply` carrying an explicit non-zero `peer_conn_id=<u64>` tag in `reason`.
    pub fn with_peer_conn_id(status: RelayStatus, reason: impl Into<String>, conn_id: u64) -> Self {
        let mut reply = Self {
            status,
            reason: reason.into(),
        };
        reply.append_peer_conn_id(conn_id);
        reply
    }

    /// Appends `;peer_conn_id=<conn_id>` to `reason` when `conn_id != 0` and not already present.
    pub fn append_peer_conn_id(&mut self, conn_id: u64) {
        if conn_id == 0 || self.peer_conn_id().is_some() {
            return;
        }
        if !self.reason.is_empty() {
            self.reason.push(';');
        }
        self.reason
            .push_str(&format!("{RELAY_PEER_CONN_ID_TAG_PREFIX}{conn_id}"));
    }

    /// Extracts an explicit non-zero `peer_conn_id` advertised by `relay-server` in `reason`.
    pub fn peer_conn_id(&self) -> Option<u64> {
        self.reason.split(';').find_map(|part| {
            part.trim()
                .strip_prefix(RELAY_PEER_CONN_ID_TAG_PREFIX)
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&id| id != 0)
        })
    }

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

/// Server challenge sent immediately after receiving [`RAW_TCP_MAGIC`] (`"RPT1"`).
///
/// Format: `[b"RPN1", nonce(16), family(0|4|6), ip_bytes(0|4|16), port_be(0|2)]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTcpChallenge {
    pub nonce: [u8; 16],
    pub reflected_addr: Option<SocketAddr>,
}

impl RawTcpChallenge {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(40);
        out.extend_from_slice(&RAW_TCP_CHALLENGE_MAGIC);
        out.extend_from_slice(&self.nonce);
        match self.reflected_addr {
            None => out.push(0),
            Some(SocketAddr::V4(v4)) => {
                out.push(4);
                out.extend_from_slice(&v4.ip().octets());
                out.extend_from_slice(&v4.port().to_be_bytes());
            }
            Some(SocketAddr::V6(v6)) => {
                if let Some(mapped) = v6.ip().to_ipv4_mapped() {
                    out.push(4);
                    out.extend_from_slice(&mapped.octets());
                    out.extend_from_slice(&v6.port().to_be_bytes());
                } else {
                    out.push(6);
                    out.extend_from_slice(&v6.ip().octets());
                    out.extend_from_slice(&v6.port().to_be_bytes());
                }
            }
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < 21 {
            return Err(ProtoError::Truncated {
                expected: 21,
                actual: buf.len(),
            });
        }
        if buf[0..4] != RAW_TCP_CHALLENGE_MAGIC {
            return Err(ProtoError::InvalidMagic);
        }
        let mut nonce = [0u8; 16];
        nonce.copy_from_slice(&buf[4..20]);
        let family = buf[20];
        let reflected_addr = match family {
            0 => {
                if buf.len() != 21 {
                    return Err(ProtoError::TrailingBytes);
                }
                None
            }
            4 => {
                if buf.len() != 27 {
                    return Err(ProtoError::Truncated {
                        expected: 27,
                        actual: buf.len(),
                    });
                }
                let ip = Ipv4Addr::new(buf[21], buf[22], buf[23], buf[24]);
                let port = u16::from_be_bytes([buf[25], buf[26]]);
                Some(SocketAddr::new(IpAddr::V4(ip), port))
            }
            6 => {
                if buf.len() != 39 {
                    return Err(ProtoError::Truncated {
                        expected: 39,
                        actual: buf.len(),
                    });
                }
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&buf[21..37]);
                let ip = Ipv6Addr::from(octets);
                let port = u16::from_be_bytes([buf[37], buf[38]]);
                Some(SocketAddr::new(IpAddr::V6(ip), port))
            }
            other => {
                return Err(ProtoError::InvalidPayload(format!(
                    "invalid raw tcp reflected addr family {other}"
                )));
            }
        };
        Ok(Self {
            nonce,
            reflected_addr,
        })
    }
}

/// Computes the client/host-to-server HMAC-SHA256 authentication tag for a Raw TCP Relay
/// registration (`RPR1`) so `relay_token` never traverses the wire in cleartext.
pub fn compute_raw_tcp_mac(
    relay_token: &str,
    server_nonce: &[u8; 16],
    client_nonce: &[u8; 16],
    role: Role,
    channel: Channel,
    conn_id: u64,
    room_id: &str,
) -> [u8; 32] {
    let mut mac =
        HmacSha256::new_from_slice(relay_token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"rp-tcp-c2s-v2");
    mac.update(server_nonce);
    mac.update(client_nonce);
    mac.update(&[role as u8, channel as u8]);
    mac.update(&conn_id.to_be_bytes());
    mac.update(&(room_id.len() as u16).to_be_bytes());
    mac.update(room_id.as_bytes());
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

/// Computes the server-to-client/host mutual-authentication HMAC-SHA256 proof (`RPS1`)
/// authenticating `relay-server`'s possession of `relay_token` and binding the initial
/// `RelayReply` (`status` + `reason`) to both nonces and registration parameters.
#[allow(clippy::too_many_arguments)]
pub fn compute_raw_tcp_server_mac(
    relay_token: &str,
    server_nonce: &[u8; 16],
    client_nonce: &[u8; 16],
    role: Role,
    channel: Channel,
    conn_id: u64,
    room_id: &str,
    reply_status: RelayStatus,
    reply_reason: &str,
) -> [u8; 32] {
    let mut mac =
        HmacSha256::new_from_slice(relay_token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"rp-tcp-s2c-v2");
    mac.update(server_nonce);
    mac.update(client_nonce);
    mac.update(&[role as u8, channel as u8]);
    mac.update(&conn_id.to_be_bytes());
    mac.update(&(room_id.len() as u16).to_be_bytes());
    mac.update(room_id.as_bytes());
    mac.update(&[reply_status as u8]);
    mac.update(&(reply_reason.len() as u16).to_be_bytes());
    mac.update(reply_reason.as_bytes());
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

/// Mutual-authentication server proof (`[b"RPS1", server_mac(32)]`) sent by `relay-server`
/// immediately after every accepted initial `RelayReply` on `RPT1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawTcpServerProof {
    pub server_mac: [u8; 32],
}

impl RawTcpServerProof {
    #[allow(clippy::too_many_arguments)]
    pub fn new_signed(
        relay_token: &str,
        server_nonce: &[u8; 16],
        client_nonce: &[u8; 16],
        role: Role,
        channel: Channel,
        conn_id: u64,
        room_id: &str,
        reply: &RelayReply,
    ) -> Self {
        let server_mac = compute_raw_tcp_server_mac(
            relay_token,
            server_nonce,
            client_nonce,
            role,
            channel,
            conn_id,
            room_id,
            reply.status,
            &reply.reason,
        );
        Self { server_mac }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn verify(
        &self,
        relay_token: &str,
        server_nonce: &[u8; 16],
        client_nonce: &[u8; 16],
        role: Role,
        channel: Channel,
        conn_id: u64,
        room_id: &str,
        reply: &RelayReply,
    ) -> bool {
        if relay_token.is_empty() {
            return false;
        }
        let expected = compute_raw_tcp_server_mac(
            relay_token,
            server_nonce,
            client_nonce,
            role,
            channel,
            conn_id,
            room_id,
            reply.status,
            &reply.reason,
        );
        bool::from(self.server_mac.ct_eq(&expected))
    }

    pub fn encode(&self) -> [u8; RAW_TCP_SERVER_PROOF_LEN] {
        let mut out = [0u8; RAW_TCP_SERVER_PROOF_LEN];
        out[0..4].copy_from_slice(&RAW_TCP_SERVER_PROOF_MAGIC);
        out[4..36].copy_from_slice(&self.server_mac);
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < RAW_TCP_SERVER_PROOF_LEN {
            return Err(ProtoError::Truncated {
                expected: RAW_TCP_SERVER_PROOF_LEN,
                actual: buf.len(),
            });
        }
        if buf.len() > RAW_TCP_SERVER_PROOF_LEN {
            return Err(ProtoError::TrailingBytes);
        }
        if buf[0..4] != RAW_TCP_SERVER_PROOF_MAGIC {
            return Err(ProtoError::InvalidMagic);
        }
        let mut server_mac = [0u8; 32];
        server_mac.copy_from_slice(&buf[4..36]);
        Ok(Self { server_mac })
    }
}

/// Fixed header length of [`RawTcpRegisterPacket`] before `room_id`:
/// `magic(4) + version(1) + role(1) + channel(1) + conn_id(8) + client_nonce(16) + auth_mac(32) + room_len(2) = 65`.
pub const RAW_TCP_REGISTER_HEADER_LEN: usize = 65;

/// HMAC-authenticated Raw TCP Relay registration packet (`"RPR1"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTcpRegisterPacket {
    pub role: Role,
    pub channel: Channel,
    pub conn_id: u64,
    pub client_nonce: [u8; 16],
    pub room_id: String,
    pub auth_mac: [u8; 32],
}

impl RawTcpRegisterPacket {
    pub fn new_signed(
        role: Role,
        channel: Channel,
        conn_id: u64,
        room_id: impl Into<String>,
        relay_token: &str,
        server_nonce: &[u8; 16],
        client_nonce: [u8; 16],
    ) -> Result<Self, ProtoError> {
        let room_id = room_id.into();
        if room_id.is_empty() || room_id.len() > MAX_ROOM_ID_LEN {
            return Err(ProtoError::InvalidPayload(format!(
                "room_id length {} must be in 1..={MAX_ROOM_ID_LEN}",
                room_id.len()
            )));
        }
        let auth_mac = compute_raw_tcp_mac(
            relay_token,
            server_nonce,
            &client_nonce,
            role,
            channel,
            conn_id,
            &room_id,
        );
        Ok(Self {
            role,
            channel,
            conn_id,
            client_nonce,
            room_id,
            auth_mac,
        })
    }

    pub fn verify_mac(&self, relay_token: &str, server_nonce: &[u8; 16]) -> bool {
        if relay_token.is_empty() {
            return false;
        }
        let expected = compute_raw_tcp_mac(
            relay_token,
            server_nonce,
            &self.client_nonce,
            self.role,
            self.channel,
            self.conn_id,
            &self.room_id,
        );
        bool::from(self.auth_mac.ct_eq(&expected))
    }

    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        if self.room_id.is_empty() || self.room_id.len() > MAX_ROOM_ID_LEN {
            return Err(ProtoError::InvalidPayload(format!(
                "room_id length {} must be in 1..={MAX_ROOM_ID_LEN}",
                self.room_id.len()
            )));
        }
        let room_bytes = self.room_id.as_bytes();
        let mut out = Vec::with_capacity(RAW_TCP_REGISTER_HEADER_LEN + room_bytes.len());
        out.extend_from_slice(&RAW_TCP_REGISTER_MAGIC);
        out.push(RELAY_VERSION);
        out.push(self.role as u8);
        out.push(self.channel as u8);
        out.extend_from_slice(&self.conn_id.to_be_bytes());
        out.extend_from_slice(&self.client_nonce);
        out.extend_from_slice(&self.auth_mac);
        out.extend_from_slice(&(room_bytes.len() as u16).to_be_bytes());
        out.extend_from_slice(room_bytes);
        Ok(out)
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < RAW_TCP_REGISTER_HEADER_LEN {
            return Err(ProtoError::Truncated {
                expected: RAW_TCP_REGISTER_HEADER_LEN,
                actual: buf.len(),
            });
        }
        if buf[0..4] != RAW_TCP_REGISTER_MAGIC {
            return Err(ProtoError::InvalidMagic);
        }
        if buf[4] != RELAY_VERSION {
            return Err(ProtoError::UnsupportedVersion(buf[4]));
        }
        let role = Role::try_from(buf[5])?;
        let channel = Channel::try_from(buf[6])?;
        let conn_id = u64::from_be_bytes(buf[7..15].try_into().unwrap());
        let mut client_nonce = [0u8; 16];
        client_nonce.copy_from_slice(&buf[15..31]);
        let mut auth_mac = [0u8; 32];
        auth_mac.copy_from_slice(&buf[31..63]);
        let room_len = u16::from_be_bytes([buf[63], buf[64]]) as usize;
        if room_len == 0 || room_len > MAX_ROOM_ID_LEN {
            return Err(ProtoError::InvalidPayload(format!(
                "room_id length {room_len} must be in 1..={MAX_ROOM_ID_LEN}"
            )));
        }
        let total = RAW_TCP_REGISTER_HEADER_LEN + room_len;
        if buf.len() < total {
            return Err(ProtoError::Truncated {
                expected: total,
                actual: buf.len(),
            });
        }
        if buf.len() > total {
            return Err(ProtoError::TrailingBytes);
        }
        let room_id = std::str::from_utf8(&buf[RAW_TCP_REGISTER_HEADER_LEN..total])
            .map_err(|_| ProtoError::InvalidUtf8)?
            .to_owned();
        Ok(Self {
            role,
            channel,
            conn_id,
            client_nonce,
            room_id,
            auth_mac,
        })
    }
}

#[cfg(test)]
mod raw_tcp_tests {
    use super::*;

    #[test]
    fn raw_tcp_challenge_and_hmac_register_roundtrip() {
        let server_nonce = [0x42u8; 16];
        let client_nonce = [0x99u8; 16];
        let addr: SocketAddr = "203.0.113.9:54321".parse().unwrap();
        let chal = RawTcpChallenge {
            nonce: server_nonce,
            reflected_addr: Some(addr),
        };
        let dec = RawTcpChallenge::decode(&chal.encode()).unwrap();
        assert_eq!(dec, chal);

        let reg = RawTcpRegisterPacket::new_signed(
            Role::Client,
            Channel::Media,
            999,
            "room-alpha",
            "super-secret-token",
            &server_nonce,
            client_nonce,
        )
        .unwrap();
        let wire = reg.encode().unwrap();
        // Token must NEVER appear in cleartext on the wire!
        assert!(!wire.windows(6).any(|w| w == b"secret"));
        let dec_reg = RawTcpRegisterPacket::decode(&wire).unwrap();
        assert_eq!(dec_reg, reg);
        assert!(dec_reg.verify_mac("super-secret-token", &server_nonce));
        assert!(!dec_reg.verify_mac("wrong-token", &server_nonce));

        let reply = RelayReply::with_peer_conn_id(RelayStatus::PeerPaired, "peer paired", 777);
        assert_eq!(reply.peer_conn_id(), Some(777));
        let proof = RawTcpServerProof::new_signed(
            "super-secret-token",
            &server_nonce,
            &client_nonce,
            Role::Client,
            Channel::Media,
            999,
            "room-alpha",
            &reply,
        );
        let dec_proof = RawTcpServerProof::decode(&proof.encode()).unwrap();
        assert!(dec_proof.verify(
            "super-secret-token",
            &server_nonce,
            &client_nonce,
            Role::Client,
            Channel::Media,
            999,
            "room-alpha",
            &reply,
        ));
        assert!(!dec_proof.verify(
            "wrong-token",
            &server_nonce,
            &client_nonce,
            Role::Client,
            Channel::Media,
            999,
            "room-alpha",
            &reply,
        ));
    }
}
