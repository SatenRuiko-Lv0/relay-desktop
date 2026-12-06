use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use clap::{Parser, Subcommand};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use futures_util::{SinkExt, StreamExt};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as RustlsError, SignatureScheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519StaticSecret};

const RP_MAGIC: [u8; 2] = *b"RP";
const RR_MAGIC: [u8; 2] = *b"RR";
const PROTO_VERSION: u8 = 0x01;
#[allow(dead_code)]
const ENVELOPE_CLEARTEXT: u8 = 0x00;
const ENVELOPE_AEAD: u8 = 0x01;
const HKDF_INFO: &[u8] = b"rp-e2ee-v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayRegisterPayload {
    pub room_id: String,
    pub relay_token: String,
    pub conn_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayEndpointConfig {
    pub wss_url: String,
    pub quic_addr: Option<String>,
    pub relay_token: String,
    pub tls_sha256: Option<[u8; 32]>,
    pub allow_insecure_local: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayPairingUri {
    pub room_id: String,
    pub pairing_code: String,
    pub host_id_pub: [u8; 32],
    pub relay_config: RelayEndpointConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InnerHeader {
    pub frame_type: u8,
    pub flags: u8,
    pub reserved: u16,
    pub seq_id: u32,
    pub timestamp: u64,
    pub payload_length: u32,
}

impl InnerHeader {
    pub fn encode(&self) -> [u8; 20] {
        let mut out = [0u8; 20];
        out[0] = self.frame_type;
        out[1] = self.flags;
        out[2..4].copy_from_slice(&self.reserved.to_be_bytes());
        out[4..8].copy_from_slice(&self.seq_id.to_be_bytes());
        out[8..16].copy_from_slice(&self.timestamp.to_be_bytes());
        out[16..20].copy_from_slice(&self.payload_length.to_be_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 20 {
            return Err(format!("header truncated: {} < 20", bytes.len()));
        }
        Ok(Self {
            frame_type: bytes[0],
            flags: bytes[1],
            reserved: u16::from_be_bytes([bytes[2], bytes[3]]),
            seq_id: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            timestamp: u64::from_be_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
            ]),
            payload_length: u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
        })
    }
}

pub fn encode_relay_register(
    role: u8,
    channel: u8,
    payload: &RelayRegisterPayload,
) -> Result<Vec<u8>, String> {
    if role > 1 {
        return Err(format!("invalid role: {role}"));
    }
    if channel > 1 {
        return Err(format!("invalid channel: {channel}"));
    }
    let body = postcard::to_allocvec(payload).map_err(|e| format!("postcard encode: {e}"))?;
    let body_len = u16::try_from(body.len()).map_err(|_| "payload too large for u16".to_string())?;
    let mut out = Vec::with_capacity(7 + body.len());
    out.extend_from_slice(&RP_MAGIC);
    out.push(PROTO_VERSION);
    out.push(role);
    out.push(channel);
    out.extend_from_slice(&body_len.to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

pub fn decode_relay_register(buf: &[u8]) -> Result<(u8, u8, RelayRegisterPayload), String> {
    if buf.len() < 7 {
        return Err(format!("RP packet too short: {}", buf.len()));
    }
    if buf[0..2] != RP_MAGIC {
        return Err("invalid RP magic".to_string());
    }
    if buf[2] != PROTO_VERSION {
        return Err(format!("invalid RP version: {}", buf[2]));
    }
    let role = buf[3];
    let channel = buf[4];
    if role > 1 || channel > 1 {
        return Err(format!("invalid role/channel: {role}/{channel}"));
    }
    let len = u16::from_be_bytes([buf[5], buf[6]]) as usize;
    if buf.len() != 7 + len {
        return Err(format!("RP payload len mismatch: {} != {}", buf.len() - 7, len));
    }
    let (payload, rem): (RelayRegisterPayload, &[u8]) =
        postcard::take_from_bytes(&buf[7..]).map_err(|e| format!("postcard decode: {e}"))?;
    if !rem.is_empty() {
        return Err(format!("trailing bytes in RelayRegisterPayload: {}", rem.len()));
    }
    Ok((role, channel, payload))
}

pub fn decode_cfg_uri(uri: &str) -> Result<RelayEndpointConfig, String> {
    let b64 = uri
        .strip_prefix("rp-cfg://v1/")
        .ok_or_else(|| "invalid rp-cfg://v1/ prefix".to_string())?;
    let bytes = URL_SAFE_NO_PAD
        .decode(b64)
        .map_err(|e| format!("base64url decode: {e}"))?;
    let (cfg, rem): (RelayEndpointConfig, &[u8]) =
        postcard::take_from_bytes(&bytes).map_err(|e| format!("cfg postcard: {e}"))?;
    if !rem.is_empty() {
        return Err(format!("trailing bytes in rp-cfg:// payload: {}", rem.len()));
    }
    Ok(cfg)
}

pub fn decode_pair_uri(uri: &str) -> Result<RelayPairingUri, String> {
    let b64 = uri
        .strip_prefix("rp-pair://v1/")
        .ok_or_else(|| "invalid rp-pair://v1/ prefix".to_string())?;
    let bytes = URL_SAFE_NO_PAD
        .decode(b64)
        .map_err(|e| format!("base64url decode: {e}"))?;
    let (pair, rem): (RelayPairingUri, &[u8]) =
        postcard::take_from_bytes(&bytes).map_err(|e| format!("pair postcard: {e}"))?;
    if !rem.is_empty() {
        return Err(format!("trailing bytes in rp-pair:// payload: {}", rem.len()));
    }
    Ok(pair)
}

pub fn encode_relay_reply(status: u8, reason: &str) -> Result<Vec<u8>, String> {
    let msg = reason.as_bytes();
    let msg_len = u16::try_from(msg.len()).map_err(|_| "reason too long".to_string())?;
    let mut out = Vec::with_capacity(6 + msg.len());
    out.extend_from_slice(&RR_MAGIC);
    out.push(PROTO_VERSION);
    out.push(status);
    out.extend_from_slice(&msg_len.to_be_bytes());
    out.extend_from_slice(msg);
    Ok(out)
}

pub fn decode_relay_reply(buf: &[u8]) -> Result<(u8, String), String> {
    if buf.len() < 6 {
        return Err(format!("RR packet too short: {}", buf.len()));
    }
    if buf[0..2] != RR_MAGIC {
        return Err("invalid RR magic".to_string());
    }
    if buf[2] != PROTO_VERSION {
        return Err(format!("invalid RR version: {}", buf[2]));
    }
    let status = buf[3];
    let msg_len = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    if buf.len() != 6 + msg_len {
        return Err(format!("RR msg len mismatch: {} != {}", buf.len() - 6, msg_len));
    }
    let reason = std::str::from_utf8(&buf[6..])
        .map_err(|e| format!("RR utf8 decode: {e}"))?
        .to_string();
    Ok((status, reason))
}

pub fn make_nonce96(nonce_u64: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..12].copy_from_slice(&nonce_u64.to_be_bytes());
    nonce
}

pub fn make_aad(channel: u8, direction: u8) -> [u8; 3] {
    [ENVELOPE_AEAD, channel, direction]
}

pub fn seal_mode_b(
    key_bytes: &[u8; 32],
    nonce_u64: u64,
    channel: u8,
    direction: u8,
    header: &InnerHeader,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    if header.payload_length as usize != payload.len() {
        return Err("header payload_length mismatch".to_string());
    }
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key_bytes));
    let nonce_bytes = make_nonce96(nonce_u64);
    let aad = make_aad(channel, direction);
    let mut plaintext = Vec::with_capacity(20 + payload.len());
    plaintext.extend_from_slice(&header.encode());
    plaintext.extend_from_slice(payload);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| "AEAD encrypt failed".to_string())?;
    let mut out = Vec::with_capacity(9 + ciphertext.len());
    out.push(ENVELOPE_AEAD);
    out.extend_from_slice(&nonce_u64.to_be_bytes());
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

pub fn open_mode_b(
    key_bytes: &[u8; 32],
    channel: u8,
    direction: u8,
    wire: &[u8],
) -> Result<(u64, InnerHeader, Vec<u8>), String> {
    if wire.len() < 1 + 8 + 20 + 16 {
        return Err(format!("Mode B wire record too short: {}", wire.len()));
    }
    if wire[0] != ENVELOPE_AEAD {
        return Err(format!("expected Mode B (0x01), got {:#x}", wire[0]));
    }
    let nonce_u64 = u64::from_be_bytes(wire[1..9].try_into().unwrap());
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key_bytes));
    let nonce_bytes = make_nonce96(nonce_u64);
    let aad = make_aad(channel, direction);
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &wire[9..],
                aad: &aad,
            },
        )
        .map_err(|_| "AEAD authentication failed".to_string())?;
    let header = InnerHeader::decode(&plaintext[..20])?;
    let body = plaintext[20..].to_vec();
    if header.payload_length as usize != body.len() {
        return Err(format!(
            "decrypted payload length mismatch: {} != {}",
            header.payload_length,
            body.len()
        ));
    }
    Ok((nonce_u64, header, body))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DerivedSessionKeys {
    pub master_hex: String,
    pub k_h2c_ctrl_hex: String,
    pub k_c2h_ctrl_hex: String,
    pub k_h2c_media_hex: String,
    pub k_c2h_media_hex: String,
}

pub fn derive_keys_from_ikm(
    shared: &[u8; 32],
    trust_secret: &[u8; 32],
    nonce_c: &[u8; 32],
    nonce_h: &[u8; 32],
) -> Result<DerivedSessionKeys, String> {
    let mut ikm = Vec::with_capacity(64);
    ikm.extend_from_slice(shared);
    ikm.extend_from_slice(trust_secret);
    let mut salt = Vec::with_capacity(64);
    salt.extend_from_slice(nonce_c);
    salt.extend_from_slice(nonce_h);

    let hk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut okm = [0u8; 160];
    hk.expand(HKDF_INFO, &mut okm)
        .map_err(|e| format!("hkdf 160B: {e}"))?;

    Ok(DerivedSessionKeys {
        master_hex: hex::encode(&okm[0..32]),
        k_h2c_ctrl_hex: hex::encode(&okm[32..64]),
        k_c2h_ctrl_hex: hex::encode(&okm[64..96]),
        k_h2c_media_hex: hex::encode(&okm[96..128]),
        k_c2h_media_hex: hex::encode(&okm[128..160]),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn compute_auth_transcript(
    room_id: &str,
    client_device_id: &str,
    client_id_pub: &[u8; 32],
    host_id_pub: &[u8; 32],
    e_c_pub: &[u8; 32],
    nonce_c: &[u8; 32],
    e_h_pub: &[u8; 32],
    nonce_h: &[u8; 32],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"RP_AUTH_V1");
    hasher.update((room_id.len() as u32).to_be_bytes());
    hasher.update(room_id.as_bytes());
    hasher.update((client_device_id.len() as u32).to_be_bytes());
    hasher.update(client_device_id.as_bytes());
    hasher.update(client_id_pub);
    hasher.update(host_id_pub);
    hasher.update(e_c_pub);
    hasher.update(nonce_c);
    hasher.update(e_h_pub);
    hasher.update(nonce_h);
    hasher.finalize().into()
}

mod serde_sig64 {
    use serde::de::{SeqAccess, Visitor};
    use serde::ser::SerializeTuple;
    use serde::{Deserializer, Serializer};
    use std::fmt;

    pub fn serialize<S: Serializer>(val: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
        let mut tup = s.serialize_tuple(64)?;
        for b in val {
            tup.serialize_element(b)?;
        }
        tup.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
        struct SigVisitor;
        impl<'de> Visitor<'de> for SigVisitor {
            type Value = [u8; 64];
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("64-byte tuple")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<[u8; 64], A::Error> {
                let mut out = [0u8; 64];
                for (i, slot) in out.iter_mut().enumerate() {
                    *slot = seq
                        .next_element()?
                        .ok_or_else(|| serde::de::Error::invalid_length(i, &self))?;
                }
                Ok(out)
            }
        }
        d.deserialize_tuple(64, SigVisitor)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum WireVideoCodec {
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum WireAudioCodec {
    Opus,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum WireIdrReason {
    NewSession,
    PacketLoss,
    ClientRequest,
    ModeSwitch,
    Periodic,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum WireMouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum WireTouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum WireAuthRejectCode {
    UnknownDevice,
    InvalidSignature,
    DeviceRevoked,
    InvalidMac,
    RoomMismatch,
    ProtocolError,
    RateLimited,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CanonicalPayload {
    VideoConfig {
        codec: WireVideoCodec,
        width: u16,
        height: u16,
        fps: u8,
        extradata: Vec<u8>,
    },
    AudioConfig {
        codec: WireAudioCodec,
        sample_rate: u32,
        channels: u8,
    },
    ClientCapabilities {
        supported_codecs: Vec<WireVideoCodec>,
        screen_width: u16,
        screen_height: u16,
        refresh_hz: u8,
        dpi: u16,
    },
    AuthHello {
        client_device_id: String,
        client_id_pub: [u8; 32],
        e_c_pub: [u8; 32],
        nonce_c: [u8; 32],
        capabilities: WireClientCapabilities,
        #[serde(with = "serde_sig64")]
        sig_c: [u8; 64],
    },
    AuthChallenge {
        e_h_pub: [u8; 32],
        nonce_h: [u8; 32],
        host_id_pub: [u8; 32],
        mac_h: [u8; 32],
    },
    AuthConfirm {
        mac_c: [u8; 32],
    },
    AuthReject {
        code: WireAuthRejectCode,
        reason: String,
    },
    PairRequest {
        client_device_id: String,
        client_id_pub: [u8; 32],
        device_name: String,
        e_c_pub: [u8; 32],
        nonce_c: [u8; 32],
        proof_c: [u8; 32],
    },
    PairResponse {
        accepted: bool,
        host_id_pub: [u8; 32],
        e_h_pub: [u8; 32],
        nonce_h: [u8; 32],
        proof_h: [u8; 32],
        reject_reason: Option<String>,
    },
    PingPong {
        timestamp_us: u64,
    },
    MediaAck {
        last_decoded_seq: u32,
        decode_ms: u16,
        recv_queue_depth: u16,
    },
    RequestIdr {
        reason: WireIdrReason,
    },
    LanCandidates {
        addrs: Vec<String>,
        probe_token: [u8; 16],
    },
    LanProbe {
        probe_nonce: u64,
        probe_token: [u8; 16],
    },
    LanProbeAck {
        probe_nonce: u64,
        probe_token: [u8; 16],
    },
    MouseMoveRel {
        dx: i32,
        dy: i32,
    },
    MouseMoveAbs {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: WireMouseButton,
        pressed: bool,
    },
    MouseWheel {
        dx: i16,
        dy: i16,
    },
    TouchEvent {
        points: Vec<WireTouchPoint>,
    },
    KeyEvent {
        scancode: u16,
        vk: u16,
        pressed: bool,
        modifiers: u8,
    },
    UnicodeText {
        text: String,
    },
    CursorState {
        visible: bool,
        x: u16,
        y: u16,
        cursor_hash: u64,
    },
    CursorImage {
        cursor_hash: u64,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: Vec<u8>,
    },
    ClipboardSync {
        seq_hash: u64,
        text: String,
    },
    DisplayConfig {
        target_width: u16,
        target_height: u16,
        fps: u8,
        privacy_screen: bool,
        virtual_display: bool,
    },
    QualityConfig {
        max_bitrate_kbps: u32,
        min_bitrate_kbps: u32,
        prefer_codec: WireVideoCodec,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireClientCapabilities {
    pub supported_codecs: Vec<WireVideoCodec>,
    pub screen_width: u16,
    pub screen_height: u16,
    pub refresh_hz: u8,
    pub dpi: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WireTouchPoint {
    pub id: u32,
    pub phase: WireTouchPhase,
    pub x: u16,
    pub y: u16,
}

fn decode_strict<'de, T: Deserialize<'de>>(bytes: &'de [u8], label: &str) -> Result<T, String> {
    let (val, rest) =
        postcard::take_from_bytes::<T>(bytes).map_err(|e| format!("{label} decode: {e}"))?;
    if !rest.is_empty() {
        return Err(format!("{label} trailing {} bytes", rest.len()));
    }
    Ok(val)
}

fn encode_decode_canonical_payload(kind: &str, json_str: &str, decode_hex: Option<&str>) -> Result<serde_json::Value, String> {
    if let Some(hex_in) = decode_hex {
        let raw = hex::decode(hex_in.trim()).map_err(|e| format!("payload hex: {e}"))?;
        let val: serde_json::Value = match kind {
            "video_config" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { codec: WireVideoCodec, width: u16, height: u16, fps: u8, extradata: Vec<u8> }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "audio_config" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { codec: WireAudioCodec, sample_rate: u32, channels: u8 }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "client_capabilities" => serde_json::to_value(decode_strict::<WireClientCapabilities>(&raw, kind)?).map_err(|e| e.to_string())?,
            "auth_hello" => {
                #[derive(Deserialize, Serialize)]
                struct Inner {
                    client_device_id: String,
                    client_id_pub: [u8; 32],
                    e_c_pub: [u8; 32],
                    nonce_c: [u8; 32],
                    capabilities: WireClientCapabilities,
                    #[serde(with = "serde_sig64")]
                    sig_c: [u8; 64],
                }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "auth_challenge" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { e_h_pub: [u8; 32], nonce_h: [u8; 32], host_id_pub: [u8; 32], mac_h: [u8; 32] }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "auth_confirm" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { mac_c: [u8; 32] }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "auth_reject" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { code: WireAuthRejectCode, reason: String }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "pair_request" => {
                #[derive(Deserialize, Serialize)]
                struct Inner {
                    client_device_id: String,
                    client_id_pub: [u8; 32],
                    device_name: String,
                    e_c_pub: [u8; 32],
                    nonce_c: [u8; 32],
                    proof_c: [u8; 32],
                }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "pair_response" => {
                #[derive(Deserialize, Serialize)]
                struct Inner {
                    accepted: bool,
                    host_id_pub: [u8; 32],
                    e_h_pub: [u8; 32],
                    nonce_h: [u8; 32],
                    proof_h: [u8; 32],
                    reject_reason: Option<String>,
                }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "ping_pong" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { timestamp_us: u64 }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "media_ack" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { last_decoded_seq: u32, decode_ms: u16, recv_queue_depth: u16 }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "request_idr" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { reason: WireIdrReason }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "lan_candidates" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { addrs: Vec<String>, probe_token: [u8; 16] }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "lan_probe" | "lan_probe_ack" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { probe_nonce: u64, probe_token: [u8; 16] }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "mouse_move_rel" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { dx: i32, dy: i32 }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "mouse_move_abs" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { x: u16, y: u16 }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "mouse_button" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { button: WireMouseButton, pressed: bool }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "mouse_wheel" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { dx: i16, dy: i16 }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "touch_event" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { points: Vec<WireTouchPoint> }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "key_event" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { scancode: u16, vk: u16, pressed: bool, modifiers: u8 }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "unicode_text" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { text: String }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "cursor_state" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { visible: bool, x: u16, y: u16, cursor_hash: u64 }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "cursor_image" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { cursor_hash: u64, width: u16, height: u16, hotspot_x: u16, hotspot_y: u16, rgba: Vec<u8> }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "clipboard_sync" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { seq_hash: u64, text: String }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "display_config" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { target_width: u16, target_height: u16, fps: u8, privacy_screen: bool, virtual_display: bool }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            "quality_config" => {
                #[derive(Deserialize, Serialize)]
                struct Inner { max_bitrate_kbps: u32, min_bitrate_kbps: u32, prefer_codec: WireVideoCodec }
                serde_json::to_value(decode_strict::<Inner>(&raw, kind)?).map_err(|e| e.to_string())?
            }
            other => return Err(format!("unknown payload kind: {other}")),
        };
        return Ok(serde_json::json!({ "ok": true, "kind": kind, "value": val }));
    }

    let mut obj: serde_json::Map<String, serde_json::Value> = serde_json::from_str(json_str)
        .map_err(|e| format!("json parse: {e}"))?;
    obj.insert("kind".to_string(), serde_json::Value::String(kind.to_string()));
    let payload: CanonicalPayload = serde_json::from_value(serde_json::Value::Object(obj))
        .map_err(|e| format!("payload deserialize from json: {e}"))?;
    let bytes = match &payload {
        CanonicalPayload::VideoConfig { codec, width, height, fps, extradata } => {
            #[derive(Serialize)] struct S<'a> { codec: WireVideoCodec, width: u16, height: u16, fps: u8, extradata: &'a [u8] }
            postcard::to_allocvec(&S { codec: *codec, width: *width, height: *height, fps: *fps, extradata })
        }
        CanonicalPayload::AudioConfig { codec, sample_rate, channels } => {
            #[derive(Serialize)] struct S { codec: WireAudioCodec, sample_rate: u32, channels: u8 }
            postcard::to_allocvec(&S { codec: *codec, sample_rate: *sample_rate, channels: *channels })
        }
        CanonicalPayload::ClientCapabilities { supported_codecs, screen_width, screen_height, refresh_hz, dpi } => {
            postcard::to_allocvec(&WireClientCapabilities {
                supported_codecs: supported_codecs.clone(),
                screen_width: *screen_width,
                screen_height: *screen_height,
                refresh_hz: *refresh_hz,
                dpi: *dpi,
            })
        }
        CanonicalPayload::AuthHello { client_device_id, client_id_pub, e_c_pub, nonce_c, capabilities, sig_c } => {
            #[derive(Serialize)]
            struct S<'a> {
                client_device_id: &'a str,
                client_id_pub: &'a [u8; 32],
                e_c_pub: &'a [u8; 32],
                nonce_c: &'a [u8; 32],
                capabilities: &'a WireClientCapabilities,
                #[serde(with = "serde_sig64")]
                sig_c: [u8; 64],
            }
            postcard::to_allocvec(&S {
                client_device_id,
                client_id_pub,
                e_c_pub,
                nonce_c,
                capabilities,
                sig_c: *sig_c,
            })
        }
        CanonicalPayload::AuthChallenge { e_h_pub, nonce_h, host_id_pub, mac_h } => {
            #[derive(Serialize)] struct S<'a> { e_h_pub: &'a [u8; 32], nonce_h: &'a [u8; 32], host_id_pub: &'a [u8; 32], mac_h: &'a [u8; 32] }
            postcard::to_allocvec(&S { e_h_pub, nonce_h, host_id_pub, mac_h })
        }
        CanonicalPayload::AuthConfirm { mac_c } => {
            #[derive(Serialize)] struct S<'a> { mac_c: &'a [u8; 32] }
            postcard::to_allocvec(&S { mac_c })
        }
        CanonicalPayload::AuthReject { code, reason } => {
            #[derive(Serialize)] struct S<'a> { code: WireAuthRejectCode, reason: &'a str }
            postcard::to_allocvec(&S { code: *code, reason })
        }
        CanonicalPayload::PairRequest { client_device_id, client_id_pub, device_name, e_c_pub, nonce_c, proof_c } => {
            #[derive(Serialize)] struct S<'a> { client_device_id: &'a str, client_id_pub: &'a [u8; 32], device_name: &'a str, e_c_pub: &'a [u8; 32], nonce_c: &'a [u8; 32], proof_c: &'a [u8; 32] }
            postcard::to_allocvec(&S { client_device_id, client_id_pub, device_name, e_c_pub, nonce_c, proof_c })
        }
        CanonicalPayload::PairResponse { accepted, host_id_pub, e_h_pub, nonce_h, proof_h, reject_reason } => {
            #[derive(Serialize)] struct S<'a> { accepted: bool, host_id_pub: &'a [u8; 32], e_h_pub: &'a [u8; 32], nonce_h: &'a [u8; 32], proof_h: &'a [u8; 32], reject_reason: &'a Option<String> }
            postcard::to_allocvec(&S { accepted: *accepted, host_id_pub, e_h_pub, nonce_h, proof_h, reject_reason })
        }
        CanonicalPayload::PingPong { timestamp_us } => {
            #[derive(Serialize)] struct S { timestamp_us: u64 }
            postcard::to_allocvec(&S { timestamp_us: *timestamp_us })
        }
        CanonicalPayload::MediaAck { last_decoded_seq, decode_ms, recv_queue_depth } => {
            #[derive(Serialize)] struct S { last_decoded_seq: u32, decode_ms: u16, recv_queue_depth: u16 }
            postcard::to_allocvec(&S { last_decoded_seq: *last_decoded_seq, decode_ms: *decode_ms, recv_queue_depth: *recv_queue_depth })
        }
        CanonicalPayload::RequestIdr { reason } => {
            #[derive(Serialize)] struct S { reason: WireIdrReason }
            postcard::to_allocvec(&S { reason: *reason })
        }
        CanonicalPayload::LanCandidates { addrs, probe_token } => {
            #[derive(Serialize)] struct S<'a> { addrs: &'a [String], probe_token: &'a [u8; 16] }
            postcard::to_allocvec(&S { addrs, probe_token })
        }
        CanonicalPayload::LanProbe { probe_nonce, probe_token }
        | CanonicalPayload::LanProbeAck { probe_nonce, probe_token } => {
            #[derive(Serialize)] struct S<'a> { probe_nonce: u64, probe_token: &'a [u8; 16] }
            postcard::to_allocvec(&S { probe_nonce: *probe_nonce, probe_token })
        }
        CanonicalPayload::MouseMoveRel { dx, dy } => {
            #[derive(Serialize)] struct S { dx: i32, dy: i32 }
            postcard::to_allocvec(&S { dx: *dx, dy: *dy })
        }
        CanonicalPayload::MouseMoveAbs { x, y } => {
            #[derive(Serialize)] struct S { x: u16, y: u16 }
            postcard::to_allocvec(&S { x: *x, y: *y })
        }
        CanonicalPayload::MouseButton { button, pressed } => {
            #[derive(Serialize)] struct S { button: WireMouseButton, pressed: bool }
            postcard::to_allocvec(&S { button: *button, pressed: *pressed })
        }
        CanonicalPayload::MouseWheel { dx, dy } => {
            #[derive(Serialize)] struct S { dx: i16, dy: i16 }
            postcard::to_allocvec(&S { dx: *dx, dy: *dy })
        }
        CanonicalPayload::TouchEvent { points } => {
            #[derive(Serialize)] struct S<'a> { points: &'a [WireTouchPoint] }
            postcard::to_allocvec(&S { points })
        }
        CanonicalPayload::KeyEvent { scancode, vk, pressed, modifiers } => {
            #[derive(Serialize)] struct S { scancode: u16, vk: u16, pressed: bool, modifiers: u8 }
            postcard::to_allocvec(&S { scancode: *scancode, vk: *vk, pressed: *pressed, modifiers: *modifiers })
        }
        CanonicalPayload::UnicodeText { text } => {
            #[derive(Serialize)] struct S<'a> { text: &'a str }
            postcard::to_allocvec(&S { text })
        }
        CanonicalPayload::CursorState { visible, x, y, cursor_hash } => {
            #[derive(Serialize)] struct S { visible: bool, x: u16, y: u16, cursor_hash: u64 }
            postcard::to_allocvec(&S { visible: *visible, x: *x, y: *y, cursor_hash: *cursor_hash })
        }
        CanonicalPayload::CursorImage { cursor_hash, width, height, hotspot_x, hotspot_y, rgba } => {
            #[derive(Serialize)] struct S<'a> { cursor_hash: u64, width: u16, height: u16, hotspot_x: u16, hotspot_y: u16, rgba: &'a [u8] }
            postcard::to_allocvec(&S { cursor_hash: *cursor_hash, width: *width, height: *height, hotspot_x: *hotspot_x, hotspot_y: *hotspot_y, rgba })
        }
        CanonicalPayload::ClipboardSync { seq_hash, text } => {
            #[derive(Serialize)] struct S<'a> { seq_hash: u64, text: &'a str }
            postcard::to_allocvec(&S { seq_hash: *seq_hash, text })
        }
        CanonicalPayload::DisplayConfig { target_width, target_height, fps, privacy_screen, virtual_display } => {
            #[derive(Serialize)] struct S { target_width: u16, target_height: u16, fps: u8, privacy_screen: bool, virtual_display: bool }
            postcard::to_allocvec(&S { target_width: *target_width, target_height: *target_height, fps: *fps, privacy_screen: *privacy_screen, virtual_display: *virtual_display })
        }
        CanonicalPayload::QualityConfig { max_bitrate_kbps, min_bitrate_kbps, prefer_codec } => {
            #[derive(Serialize)] struct S { max_bitrate_kbps: u32, min_bitrate_kbps: u32, prefer_codec: WireVideoCodec }
            postcard::to_allocvec(&S { max_bitrate_kbps: *max_bitrate_kbps, min_bitrate_kbps: *min_bitrate_kbps, prefer_codec: *prefer_codec })
        }
    }
    .map_err(|e| format!("postcard encode {kind}: {e}"))?;
    Ok(serde_json::json!({ "ok": true, "kind": kind, "hex": hex::encode(&bytes) }))
}

#[derive(Debug)]
struct PinnedOrInsecureVerifier {
    expected_sha256: Option<[u8; 32]>,
    allow_insecure_local: bool,
}

impl ServerCertVerifier for PinnedOrInsecureVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let digest: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if let Some(expected) = self.expected_sha256 {
            if digest == expected {
                return Ok(ServerCertVerified::assertion());
            }
            return Err(RustlsError::General(format!(
                "tls_sha256 mismatch: got {}, expected {}",
                hex::encode(digest),
                hex::encode(expected)
            )));
        }
        if self.allow_insecure_local {
            return Ok(ServerCertVerified::assertion());
        }
        Err(RustlsError::General(
            "tls_sha256 required unless --insecure-local is set".to_string(),
        ))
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
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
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
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn build_rustls_client_config(
    expected_sha256: Option<[u8; 32]>,
    allow_insecure_local: bool,
    alpn: Option<&[u8]>,
) -> Arc<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinnedOrInsecureVerifier {
        expected_sha256,
        allow_insecure_local,
    });
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("valid TLS versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    if let Some(proto) = alpn {
        cfg.alpn_protocols = vec![proto.to_vec()];
    }
    Arc::new(cfg)
}

#[derive(Parser)]
#[command(name = "probe-rs", about = "Opaque-box E2E wire/QUIC/WSS/crypto probe")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    PostcardRoundtrip {
        #[arg(long, default_value = "0123456789abcdef")]
        room_id: String,
        #[arg(long, default_value = "test-relay-token")]
        relay_token: String,
        #[arg(long, default_value_t = 1)]
        conn_id: u64,
        #[arg(long, default_value_t = 1)]
        role: u8,
        #[arg(long, default_value_t = 0)]
        channel: u8,
        #[arg(long, default_value = "wss://127.0.0.1:9443/v1/connect")]
        wss_url: String,
        #[arg(long)]
        quic_addr: Option<String>,
        #[arg(long)]
        decode_rp_hex: Option<String>,
        #[arg(long)]
        decode_rr_hex: Option<String>,
        #[arg(long)]
        decode_cfg_uri: Option<String>,
        #[arg(long)]
        decode_pair_uri: Option<String>,
    },
    PayloadRoundtrip {
        #[arg(long)]
        kind: String,
        #[arg(long, default_value = "{}")]
        json: String,
        #[arg(long)]
        decode_hex: Option<String>,
    },
    AeadRoundtrip {
        #[arg(long)]
        key_hex: String,
        #[arg(long, default_value_t = 1)]
        nonce: u64,
        #[arg(long, default_value_t = 0)]
        channel: u8,
        #[arg(long, default_value_t = 0)]
        direction: u8,
        #[arg(long, default_value_t = 0x10)]
        frame_type: u8,
        #[arg(long, default_value_t = 0)]
        flags: u8,
        #[arg(long, default_value_t = 1)]
        seq_id: u32,
        #[arg(long, default_value_t = 123456)]
        timestamp: u64,
        #[arg(long, default_value = "")]
        payload_hex: String,
        #[arg(long)]
        open_wire_hex: Option<String>,
    },
    CryptoRoundtrip {
        #[arg(long)]
        client_x25519_priv_hex: String,
        #[arg(long)]
        host_x25519_priv_hex: String,
        #[arg(long)]
        trust_secret_hex: String,
        #[arg(long)]
        nonce_c_hex: String,
        #[arg(long)]
        nonce_h_hex: String,
        #[arg(long)]
        ed25519_seed_hex: String,
        #[arg(long)]
        host_id_pub_hex: Option<String>,
        #[arg(long, default_value = "0123456789abcdef")]
        room_id: String,
    },
    WssProbe {
        #[arg(long)]
        url: String,
        #[arg(long)]
        room_id: String,
        #[arg(long)]
        relay_token: String,
        #[arg(long, default_value_t = 1)]
        conn_id: u64,
        #[arg(long, default_value_t = 1)]
        role: u8,
        #[arg(long, default_value_t = 0)]
        channel: u8,
        #[arg(long)]
        tls_sha256_hex: Option<String>,
        #[arg(long, default_value_t = false)]
        insecure_local: bool,
        #[arg(long, default_value_t = false)]
        wait_paired: bool,
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
    },
    QuicProbe {
        #[arg(long)]
        addr: String,
        #[arg(long, default_value = "localhost")]
        server_name: String,
        #[arg(long)]
        room_id: String,
        #[arg(long)]
        relay_token: String,
        #[arg(long, default_value_t = 1)]
        conn_id: u64,
        #[arg(long, default_value_t = 1)]
        role: u8,
        #[arg(long)]
        tls_sha256_hex: Option<String>,
        #[arg(long, default_value_t = false)]
        insecure_local: bool,
        #[arg(long, default_value_t = false)]
        open_media: bool,
        #[arg(long, default_value_t = 500)]
        timeout_ms: u64,
    },
}

fn parse_32(hex_str: &str, name: &str) -> Result<[u8; 32], String> {
    let raw = hex::decode(hex_str.trim()).map_err(|e| format!("{name} hex: {e}"))?;
    if raw.len() != 32 {
        return Err(format!("{name} must be 32 bytes, got {}", raw.len()));
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&raw);
    Ok(arr)
}

async fn run_cli() -> Result<(), String> {
    let cli = Cli::parse();
    match cli.command {
        Commands::PostcardRoundtrip {
            room_id,
            relay_token,
            conn_id,
            role,
            channel,
            wss_url,
            quic_addr,
            decode_rp_hex,
            decode_rr_hex,
            decode_cfg_uri: cfg_uri_arg,
            decode_pair_uri: pair_uri_arg,
        } => {
            if let Some(rp_hex) = decode_rp_hex {
                let raw = hex::decode(rp_hex.trim()).map_err(|e| format!("rp hex: {e}"))?;
                let (d_role, d_ch, d_payload) = decode_relay_register(&raw)?;
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "role": d_role,
                        "channel": d_ch,
                        "payload": d_payload,
                    })
                );
                return Ok(());
            }
            if let Some(rr_hex) = decode_rr_hex {
                let raw = hex::decode(rr_hex.trim()).map_err(|e| format!("rr hex: {e}"))?;
                let (status, reason) = decode_relay_reply(&raw)?;
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "status": status,
                        "reason": reason,
                    })
                );
                return Ok(());
            }
            if let Some(uri) = cfg_uri_arg {
                let cfg = decode_cfg_uri(&uri)?;
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "config": cfg,
                    })
                );
                return Ok(());
            }
            if let Some(uri) = pair_uri_arg {
                let pair = decode_pair_uri(&uri)?;
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "pair": pair,
                    })
                );
                return Ok(());
            }

            let payload = RelayRegisterPayload {
                room_id,
                relay_token: relay_token.clone(),
                conn_id,
            };
            let rp_bytes = encode_relay_register(role, channel, &payload)?;
            let cfg = RelayEndpointConfig {
                wss_url,
                quic_addr,
                relay_token,
                tls_sha256: Some([0xAB; 32]),
                allow_insecure_local: false,
            };
            let cfg_bytes = postcard::to_allocvec(&cfg).map_err(|e| format!("cfg encode: {e}"))?;
            let cfg_uri = format!("rp-cfg://v1/{}", URL_SAFE_NO_PAD.encode(&cfg_bytes));
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "rp_hex": hex::encode(&rp_bytes),
                    "cfg_postcard_hex": hex::encode(&cfg_bytes),
                    "cfg_uri": cfg_uri,
                })
            );
        }
        Commands::PayloadRoundtrip {
            kind,
            json,
            decode_hex,
        } => {
            let out = encode_decode_canonical_payload(&kind, &json, decode_hex.as_deref())?;
            println!("{out}");
        }
        Commands::AeadRoundtrip {
            key_hex,
            nonce,
            channel,
            direction,
            frame_type,
            flags,
            seq_id,
            timestamp,
            payload_hex,
            open_wire_hex,
        } => {
            let key = parse_32(&key_hex, "key_hex")?;
            if let Some(wire_hex) = open_wire_hex {
                let raw = hex::decode(wire_hex.trim()).map_err(|e| format!("wire hex: {e}"))?;
                let (dec_nonce, hdr, body) = open_mode_b(&key, channel, direction, &raw)?;
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "nonce": dec_nonce,
                        "header": hdr,
                        "payload_hex": hex::encode(body),
                    })
                );
                return Ok(());
            }
            let payload = hex::decode(payload_hex.trim()).map_err(|e| format!("payload hex: {e}"))?;
            let hdr = InnerHeader {
                frame_type,
                flags,
                reserved: 0,
                seq_id,
                timestamp,
                payload_length: payload.len() as u32,
            };
            let wire = seal_mode_b(&key, nonce, channel, direction, &hdr, &payload)?;
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "wire_hex": hex::encode(&wire),
                    "header_hex": hex::encode(hdr.encode()),
                })
            );
        }
        Commands::CryptoRoundtrip {
            client_x25519_priv_hex,
            host_x25519_priv_hex,
            trust_secret_hex,
            nonce_c_hex,
            nonce_h_hex,
            ed25519_seed_hex,
            host_id_pub_hex,
            room_id,
        } => {
            let c_priv = X25519StaticSecret::from(parse_32(&client_x25519_priv_hex, "client_x25519")?);
            let h_priv = X25519StaticSecret::from(parse_32(&host_x25519_priv_hex, "host_x25519")?);
            let c_pub = X25519PublicKey::from(&c_priv);
            let h_pub = X25519PublicKey::from(&h_priv);
            let shared_ch = c_priv.diffie_hellman(&h_pub);
            let shared_hc = h_priv.diffie_hellman(&c_pub);
            if shared_ch.as_bytes() != shared_hc.as_bytes() {
                return Err("X25519 shared secret mismatch".to_string());
            }
            let trust = parse_32(&trust_secret_hex, "trust_secret")?;
            let nc = parse_32(&nonce_c_hex, "nonce_c")?;
            let nh = parse_32(&nonce_h_hex, "nonce_h")?;
            let keys = derive_keys_from_ikm(shared_hc.as_bytes(), &trust, &nc, &nh)?;

            let seed = parse_32(&ed25519_seed_hex, "ed25519_seed")?;
            let signing_key = SigningKey::from_bytes(&seed);
            let verifying_key: VerifyingKey = signing_key.verifying_key();
            let mut msg = Vec::new();
            msg.extend_from_slice(b"AUTH_HELLO");
            msg.extend_from_slice(c_pub.as_bytes());
            msg.extend_from_slice(&nc);
            msg.extend_from_slice(room_id.as_bytes());
            let sig: Signature = signing_key.sign(&msg);
            verifying_key
                .verify(&msg, &sig)
                .map_err(|e| format!("ed25519 self-verify: {e}"))?;
            let dev_hash: [u8; 32] = Sha256::digest(verifying_key.as_bytes()).into();
            let device_id = hex::encode(&dev_hash[0..8]);
            let host_id_pub = match host_id_pub_hex {
                Some(h) => parse_32(&h, "host_id_pub_hex")?,
                None => [0u8; 32],
            };

            let transcript = compute_auth_transcript(
                &room_id,
                &device_id,
                verifying_key.as_bytes(),
                &host_id_pub,
                c_pub.as_bytes(),
                &nc,
                h_pub.as_bytes(),
                &nh,
            );

            let master_bytes = hex::decode(&keys.master_hex).unwrap();
            let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&master_bytes)
                .map_err(|e| format!("hmac: {e}"))?;
            mac.update(&transcript);
            let mac_h = mac.finalize().into_bytes();

            let mut mac_confirm = <Hmac<Sha256> as Mac>::new_from_slice(&master_bytes)
                .map_err(|e| format!("hmac: {e}"))?;
            mac_confirm.update(&transcript);
            mac_confirm.update(b"CONFIRM");
            let mac_c = mac_confirm.finalize().into_bytes();

            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "c_pub_hex": hex::encode(c_pub.as_bytes()),
                    "h_pub_hex": hex::encode(h_pub.as_bytes()),
                    "shared_hex": hex::encode(shared_hc.as_bytes()),
                    "ed25519_pub_hex": hex::encode(verifying_key.as_bytes()),
                    "host_id_pub_hex": hex::encode(host_id_pub),
                    "device_id": device_id,
                    "transcript_hex": hex::encode(transcript),
                    "sig_c_hex": hex::encode(sig.to_bytes()),
                    "mac_h_hex": hex::encode(mac_h),
                    "mac_c_hex": hex::encode(mac_c),
                    "keys": keys,
                })
            );
        }
        Commands::WssProbe {
            url,
            room_id,
            relay_token,
            conn_id,
            role,
            channel,
            tls_sha256_hex,
            insecure_local,
            wait_paired,
            timeout_ms,
        } => {
            let expected_sha = match tls_sha256_hex {
                Some(h) => Some(parse_32(&h, "tls_sha256_hex")?),
                None => None,
            };
            let rest = url
                .strip_prefix("wss://")
                .ok_or_else(|| "url must start with wss://".to_string())?;
            let (host_port, _path) = match rest.find('/') {
                Some(idx) => (&rest[..idx], &rest[idx..]),
                None => (rest, "/v1/connect"),
            };
            let host = host_port
                .split(':')
                .next()
                .ok_or_else(|| "invalid host:port".to_string())?
                .to_string();

            let tls_cfg = build_rustls_client_config(expected_sha, insecure_local, None);
            let connector = TlsConnector::from(tls_cfg);

            let fut = async {
                let tcp = TcpStream::connect(host_port)
                    .await
                    .map_err(|e| format!("tcp connect: {e}"))?;
                let server_name =
                    ServerName::try_from(host).map_err(|e| format!("server name: {e}"))?;
                let tls_stream = connector
                    .connect(server_name, tcp)
                    .await
                    .map_err(|e| format!("tls handshake: {e}"))?;
                let (mut ws, _resp) = tokio_tungstenite::client_async(&url, tls_stream)
                    .await
                    .map_err(|e| format!("ws handshake: {e}"))?;
                let rp = encode_relay_register(
                    role,
                    channel,
                    &RelayRegisterPayload {
                        room_id,
                        relay_token,
                        conn_id,
                    },
                )?;
                ws.send(Message::Binary(rp.into()))
                    .await
                    .map_err(|e| format!("ws send: {e}"))?;
                let msg = ws
                    .next()
                    .await
                    .ok_or_else(|| "ws closed before RR".to_string())?
                    .map_err(|e| format!("ws recv: {e}"))?;
                let rr_bytes = match msg {
                    Message::Binary(b) => b.to_vec(),
                    other => return Err(format!("unexpected ws frame: {other:?}")),
                };
                let (mut status, mut reason) = decode_relay_reply(&rr_bytes)?;
                if wait_paired && status == 0 {
                    loop {
                        let next_msg = ws
                            .next()
                            .await
                            .ok_or_else(|| "ws closed while waiting for PeerPaired".to_string())?
                            .map_err(|e| format!("ws recv while waiting for PeerPaired: {e}"))?;
                        let next_bytes = match next_msg {
                            Message::Binary(b) => b.to_vec(),
                            Message::Ping(_) | Message::Pong(_) => continue,
                            other => {
                                return Err(format!(
                                    "unexpected ws frame while waiting for PeerPaired: {other:?}"
                                ))
                            }
                        };
                        let (next_st, next_reason) = decode_relay_reply(&next_bytes)?;
                        status = next_st;
                        reason = next_reason;
                        if status == 1 {
                            break;
                        }
                        if status == 0 || status == 3 {
                            continue;
                        }
                        return Err(format!(
                            "relay failed while waiting for PeerPaired: status={status} reason={reason}"
                        ));
                    }
                }
                let _ = ws.close(None).await;
                Ok::<_, String>((status, reason))
            };

            let (status, reason) = tokio::time::timeout(Duration::from_millis(timeout_ms), fut)
                .await
                .map_err(|_| format!("wss probe timeout after {timeout_ms}ms"))??;

            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "status": status,
                    "reason": reason,
                })
            );
        }
        Commands::QuicProbe {
            addr,
            server_name,
            room_id,
            relay_token,
            conn_id,
            role,
            tls_sha256_hex,
            insecure_local,
            open_media,
            timeout_ms,
        } => {
            let expected_sha = match tls_sha256_hex {
                Some(h) => Some(parse_32(&h, "tls_sha256_hex")?),
                None => None,
            };
            let remote: SocketAddr = addr.parse().map_err(|e| format!("parse addr: {e}"))?;
            let tls_cfg = build_rustls_client_config(expected_sha, insecure_local, Some(b"rp-quic-v1"));
            let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls_cfg)
                .map_err(|e| format!("quic crypto config: {e}"))?;
            let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
            let mut transport_cfg = quinn::TransportConfig::default();
            transport_cfg.max_idle_timeout(Some(
                Duration::from_millis(timeout_ms.max(1000))
                    .try_into()
                    .map_err(|e| format!("idle timeout: {e}"))?,
            ));
            client_cfg.transport_config(Arc::new(transport_cfg));

            let bind_addr: SocketAddr = if remote.is_ipv6() {
                "[::]:0".parse().unwrap()
            } else {
                "0.0.0.0:0".parse().unwrap()
            };
            let mut endpoint =
                quinn::Endpoint::client(bind_addr).map_err(|e| format!("quic bind: {e}"))?;
            endpoint.set_default_client_config(client_cfg);

            let fut = async {
                let conn = endpoint
                    .connect(remote, &server_name)
                    .map_err(|e| format!("quic connect start: {e}"))?
                    .await
                    .map_err(|e| format!("quic handshake: {e}"))?;

                let (mut ctrl_send, mut ctrl_recv) = conn
                    .open_bi()
                    .await
                    .map_err(|e| format!("open ctrl bi: {e}"))?;
                let rp_ctrl = encode_relay_register(
                    role,
                    0,
                    &RelayRegisterPayload {
                        room_id: room_id.clone(),
                        relay_token: relay_token.clone(),
                        conn_id,
                    },
                )?;
                ctrl_send
                    .write_all(&rp_ctrl)
                    .await
                    .map_err(|e| format!("write ctrl rp: {e}"))?;
                let mut hdr_buf = [0u8; 6];
                ctrl_recv
                    .read_exact(&mut hdr_buf)
                    .await
                    .map_err(|e| format!("read ctrl rr hdr: {e}"))?;
                let msg_len = u16::from_be_bytes([hdr_buf[4], hdr_buf[5]]) as usize;
                let mut full_rr = Vec::with_capacity(6 + msg_len);
                full_rr.extend_from_slice(&hdr_buf);
                if msg_len > 0 {
                    let mut tail = vec![0u8; msg_len];
                    ctrl_recv
                        .read_exact(&mut tail)
                        .await
                        .map_err(|e| format!("read ctrl rr msg: {e}"))?;
                    full_rr.extend_from_slice(&tail);
                }
                let (ctrl_status, ctrl_reason) = decode_relay_reply(&full_rr)?;

                let mut media_res = None;
                if open_media {
                    let (mut media_send, mut media_recv) = conn
                        .open_bi()
                        .await
                        .map_err(|e| format!("open media bi: {e}"))?;
                    let rp_media = encode_relay_register(
                        role,
                        1,
                        &RelayRegisterPayload {
                            room_id,
                            relay_token,
                            conn_id,
                        },
                    )?;
                    media_send
                        .write_all(&rp_media)
                        .await
                        .map_err(|e| format!("write media rp: {e}"))?;
                    let mut m_hdr = [0u8; 6];
                    media_recv
                        .read_exact(&mut m_hdr)
                        .await
                        .map_err(|e| format!("read media rr hdr: {e}"))?;
                    let m_len = u16::from_be_bytes([m_hdr[4], m_hdr[5]]) as usize;
                    let mut m_full = Vec::with_capacity(6 + m_len);
                    m_full.extend_from_slice(&m_hdr);
                    if m_len > 0 {
                        let mut tail = vec![0u8; m_len];
                        media_recv
                            .read_exact(&mut tail)
                            .await
                            .map_err(|e| format!("read media rr msg: {e}"))?;
                        m_full.extend_from_slice(&tail);
                    }
                    media_res = Some(decode_relay_reply(&m_full)?);
                }

                conn.close(0u32.into(), b"probe_done");
                Ok::<_, String>((ctrl_status, ctrl_reason, media_res))
            };

            let (ctrl_status, ctrl_reason, media_res) =
                tokio::time::timeout(Duration::from_millis(timeout_ms), fut)
                    .await
                    .map_err(|_| format!("quic probe timeout after {timeout_ms}ms"))??;

            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "control_status": ctrl_status,
                    "control_reason": ctrl_reason,
                    "media": media_res.map(|(s, r)| serde_json::json!({"status": s, "reason": r})),
                })
            );
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run_cli().await {
        eprintln!("{}", serde_json::json!({"ok": false, "error": err}));
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_relay_register_and_reply_roundtrip() {
        let payload = RelayRegisterPayload {
            room_id: "0123456789abcdef".to_string(),
            relay_token: "tok_secret_256bit".to_string(),
            conn_id: 42,
        };
        let encoded = encode_relay_register(1, 0, &payload).unwrap();
        assert_eq!(&encoded[0..3], b"RP\x01");
        assert_eq!(encoded[3], 1);
        assert_eq!(encoded[4], 0);
        let (role, ch, dec) = decode_relay_register(&encoded).unwrap();
        assert_eq!(role, 1);
        assert_eq!(ch, 0);
        assert_eq!(dec, payload);

        let rr = encode_relay_reply(0x01, "PeerPaired").unwrap();
        let (status, reason) = decode_relay_reply(&rr).unwrap();
        assert_eq!(status, 0x01);
        assert_eq!(reason, "PeerPaired");
    }

    #[test]
    fn test_relay_register_negative_validation() {
        assert!(decode_relay_register(b"XX\x01\x00\x00\x00\x00").is_err());
        assert!(decode_relay_register(b"RP\x02\x00\x00\x00\x00").is_err());
        assert!(encode_relay_register(2, 0, &RelayRegisterPayload {
            room_id: "a".into(),
            relay_token: "b".into(),
            conn_id: 1,
        }).is_err());
    }

    #[test]
    fn test_mode_b_aead_roundtrip_and_tamper_rejection() {
        let key = [0x42u8; 32];
        let payload = b"\x00\x00\x00\x10\xff\xff\xff\xf0";
        let hdr = InnerHeader {
            frame_type: 0x20,
            flags: 0x00,
            reserved: 0,
            seq_id: 77,
            timestamp: 999_999,
            payload_length: payload.len() as u32,
        };
        let wire = seal_mode_b(&key, 5, 0, 1, &hdr, payload).unwrap();
        let (nonce, dec_hdr, dec_body) = open_mode_b(&key, 0, 1, &wire).unwrap();
        assert_eq!(nonce, 5);
        assert_eq!(dec_hdr, hdr);
        assert_eq!(dec_body, payload);

        // Wrong AAD direction must fail
        assert!(open_mode_b(&key, 0, 0, &wire).is_err());
        // Wrong channel must fail
        assert!(open_mode_b(&key, 1, 1, &wire).is_err());
        // Tampered ciphertext byte must fail
        let mut tampered = wire.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(open_mode_b(&key, 0, 1, &tampered).is_err());
    }

    #[test]
    fn test_x25519_hkdf_four_distinct_keys() {
        let keys = derive_keys_from_ikm(&[0x11; 32], &[0x22; 32], &[0x33; 32], &[0x44; 32]).unwrap();
        let set = [
            &keys.k_h2c_ctrl_hex,
            &keys.k_c2h_ctrl_hex,
            &keys.k_h2c_media_hex,
            &keys.k_c2h_media_hex,
        ];
        for i in 0..set.len() {
            for j in (i + 1)..set.len() {
                assert_ne!(set[i], set[j]);
            }
        }
    }

    #[test]
    fn test_mode_a_and_b_wire_prefixes() {
        assert_eq!(ENVELOPE_CLEARTEXT, 0x00);
        assert_eq!(ENVELOPE_AEAD, 0x01);
    }

    #[test]
    fn test_tls_sha256_verifier_rejects_mismatch() {
        let verifier = PinnedOrInsecureVerifier {
            expected_sha256: Some([0xAA; 32]),
            allow_insecure_local: false,
        };
        let cert = CertificateDer::from(vec![1u8, 2, 3, 4]);
        let name = ServerName::try_from("localhost").unwrap();
        let res = verifier.verify_server_cert(&cert, &[], &name, &[], UnixTime::now());
        assert!(res.is_err());

        let expected: [u8; 32] = Sha256::digest(cert.as_ref()).into();
        let ok_verifier = PinnedOrInsecureVerifier {
            expected_sha256: Some(expected),
            allow_insecure_local: false,
        };
        assert!(ok_verifier
            .verify_server_cert(&cert, &[], &name, &[], UnixTime::now())
            .is_ok());
    }

    #[test]
    fn test_strict_postcard_rejects_trailing_bytes() {
        let payload = RelayRegisterPayload {
            room_id: "0123456789abcdef".to_string(),
            relay_token: "tok_strict".to_string(),
            conn_id: 7,
        };
        let mut body = postcard::to_allocvec(&payload).unwrap();
        body.extend_from_slice(&[0xDE, 0xAD]);
        let mut rp_trailing = Vec::new();
        rp_trailing.extend_from_slice(&RP_MAGIC);
        rp_trailing.push(PROTO_VERSION);
        rp_trailing.push(1);
        rp_trailing.push(0);
        rp_trailing.extend_from_slice(&(body.len() as u16).to_be_bytes());
        rp_trailing.extend_from_slice(&body);
        assert!(decode_relay_register(&rp_trailing).is_err());

        let cfg = RelayEndpointConfig {
            wss_url: "wss://127.0.0.1:9443/v1/connect".to_string(),
            quic_addr: None,
            relay_token: "tok".to_string(),
            tls_sha256: None,
            allow_insecure_local: false,
        };
        let mut cfg_bytes = postcard::to_allocvec(&cfg).unwrap();
        cfg_bytes.push(0x99);
        let bad_cfg_uri = format!("rp-cfg://v1/{}", URL_SAFE_NO_PAD.encode(&cfg_bytes));
        assert!(decode_cfg_uri(&bad_cfg_uri).is_err());

        let pair = RelayPairingUri {
            room_id: "0123456789abcdef".to_string(),
            pairing_code: "ABCD1234".to_string(),
            host_id_pub: [0x11; 32],
            relay_config: cfg,
        };
        let mut pair_bytes = postcard::to_allocvec(&pair).unwrap();
        pair_bytes.push(0x42);
        let bad_pair_uri = format!("rp-pair://v1/{}", URL_SAFE_NO_PAD.encode(&pair_bytes));
        assert!(decode_pair_uri(&bad_pair_uri).is_err());
    }
}
