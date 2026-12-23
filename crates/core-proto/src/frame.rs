use serde::de::{SeqAccess, Visitor};
use serde::ser::SerializeTuple;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroize;

pub use crate::error::AuthRejectCode;
use crate::error::ProtoError;
use crate::relay::Channel;

/// Canonical fixed inner header length in bytes.
pub const FRAME_HEADER_LEN: usize = 20;

/// Maximum permitted inner frame payload length (16 MiB).
pub const MAX_FRAME_PAYLOAD_LEN: usize = 16 * 1024 * 1024;

/// Maximum permitted `VIDEO_CONFIG.extradata` length (64 KiB).
pub const MAX_EXTRADATA_LEN: usize = 65_536;

/// Maximum permitted `AUDIO_FRAME` payload length (64 KiB).
pub const MAX_AUDIO_FRAME_LEN: usize = 65_536;

/// Maximum permitted video/display width or height.
pub const MAX_VIDEO_DIM: u16 = 16_384;

/// Maximum permitted video/display frame rate.
pub const MAX_VIDEO_FPS: u8 = 240;

/// Maximum permitted `CURSOR_IMAGE` width or height.
pub const MAX_CURSOR_DIM: u16 = 512;

/// Maximum permitted `UNICODE_TEXT` length in bytes.
pub const MAX_UNICODE_TEXT_LEN: usize = 4_096;

/// Maximum permitted `CLIPBOARD_SYNC` length in bytes (1 MiB).
pub const MAX_CLIPBOARD_LEN: usize = 1_048_576;

/// Maximum permitted `TOUCH_EVENT` points per frame.
pub const MAX_TOUCH_POINTS: usize = 10;

/// Maximum permitted `LAN_CANDIDATES` socket address count.
pub const MAX_LAN_ADDRS: usize = 16;

/// Maximum permitted `LAN_CANDIDATES` address string length.
pub const MAX_LAN_ADDR_LEN: usize = 64;

/// Maximum permitted `AUTH_HELLO` / `PAIR_REQUEST` `client_device_id` length.
pub const MAX_DEVICE_ID_LEN: usize = 64;

/// Maximum permitted `PAIR_REQUEST.device_name` length.
pub const MAX_DEVICE_NAME_LEN: usize = 128;

/// Maximum permitted `AUTH_REJECT.reason` / `PAIR_RESPONSE.reject_reason` length.
pub const MAX_REASON_LEN: usize = 512;

/// Maximum permitted `ClientCapabilities.supported_codecs` count.
pub const MAX_SUPPORTED_CODECS: usize = 8;

/// Maximum permitted `MONITOR_LIST` entries.
pub const MAX_MONITORS: usize = 16;

/// Maximum permitted `MonitorInfo.name` length in bytes.
pub const MAX_MONITOR_NAME_LEN: usize = 128;

/// Maximum permitted `SystemAction::UnlockScreen.credential` length in bytes.
pub const MAX_UNLOCK_CREDENTIAL_LEN: usize = 128;

/// Maximum permitted `HostLockState.status_hint` length in bytes.
pub const MAX_HOST_STATUS_MSG_LEN: usize = 192;

/// Minimum permitted bitrate in `QUALITY_CONFIG` (kbps).
pub const MIN_BITRATE_KBPS: u32 = 100;

/// Maximum permitted bitrate in `QUALITY_CONFIG` (kbps).
pub const MAX_BITRATE_KBPS: u32 = 200_000;

/// `FrameHeader::flags` bit0 for `VIDEO_FRAME`: indicates an IDR keyframe.
pub const FLAG_VIDEO_IDR: u8 = 0x01;

/// `FrameHeader::flags` bit0 for `VIDEO_CONFIG`: indicates a vertical dual-monitor preview atlas (`832x1024`).
pub const FLAG_VIDEO_CONFIG_DUAL_ATLAS: u8 = 0x01;

/// `FrameHeader::flags` bit0 for `AUTH_HELLO`: indicates a read-only non-preempting live preview session.
pub const FLAG_AUTH_HELLO_PREVIEW: u8 = 0x01;
/// `FrameHeader::flags` bit1 for `AUTH_HELLO`: client supports hardware `AES-256-GCM`.
pub const FLAG_AUTH_HELLO_AES256GCM: u8 = 0x02;
/// `FrameHeader::flags` bit0 for `AUTH_CHALLENGE`: host selected `AES-256-GCM`.
pub const FLAG_AUTH_CHALLENGE_AES256GCM: u8 = 0x01;

/// `FrameHeader::flags` bit0 for `PING_PONG`: `0 = Ping`, `1 = Pong`.
pub const FLAG_PING_PONG_IS_PONG: u8 = 0x01;

/// Custom serde module for `[u8; 64]` Ed25519 signatures.
pub mod serde_sig64 {
    use super::*;

    pub fn serialize<S>(bytes: &[u8; 64], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut tup = serializer.serialize_tuple(64)?;
        for b in bytes {
            tup.serialize_element(b)?;
        }
        tup.end()
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<[u8; 64], D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Sig64Visitor;

        impl<'de> Visitor<'de> for Sig64Visitor {
            type Value = [u8; 64];

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a 64-byte signature")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut out = [0u8; 64];
                for (idx, slot) in out.iter_mut().enumerate() {
                    *slot = seq
                        .next_element()?
                        .ok_or_else(|| serde::de::Error::invalid_length(idx, &self))?;
                }
                Ok(out)
            }
        }

        deserializer.deserialize_tuple(64, Sig64Visitor)
    }
}

/// Bounded custom serde deserializers preventing pre-validation heap amplification attacks
/// (e.g. millions of 1-byte empty Postcard strings expanding 24x-36x in Rust `Vec<String>`).
mod serde_bounded {
    use std::marker::PhantomData;

    use serde::de::{SeqAccess, Visitor};
    use serde::{Deserialize, Deserializer};

    struct BoundedStringVisitor<const MAX: usize>;

    impl<'de, const MAX: usize> Visitor<'de> for BoundedStringVisitor<MAX> {
        type Value = String;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "a UTF-8 string of at most {MAX} bytes")
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            if v.len() > MAX {
                return Err(E::custom(format!(
                    "string length {} exceeds maximum {MAX}",
                    v.len()
                )));
            }
            Ok(v.to_owned())
        }

        fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            if v.len() > MAX {
                return Err(E::custom(format!(
                    "string length {} exceeds maximum {MAX}",
                    v.len()
                )));
            }
            Ok(v)
        }
    }

    struct BoundedString<const MAX: usize>(String);

    impl<'de, const MAX: usize> Deserialize<'de> for BoundedString<MAX> {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer
                .deserialize_str(BoundedStringVisitor::<MAX>)
                .map(BoundedString)
        }
    }

    pub fn deserialize_string<'de, const MAX: usize, D>(deserializer: D) -> Result<String, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(BoundedStringVisitor::<MAX>)
    }

    pub fn deserialize_opt_string<'de, const MAX: usize, D>(
        deserializer: D,
    ) -> Result<Option<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<BoundedString<MAX>>::deserialize(deserializer).map(|o| o.map(|b| b.0))
    }

    pub fn deserialize_vec<'de, T, const MAX: usize, D>(deserializer: D) -> Result<Vec<T>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        struct BoundedVecVisitor<T, const MAX: usize>(PhantomData<T>);

        impl<'de, T, const MAX: usize> Visitor<'de> for BoundedVecVisitor<T, MAX>
        where
            T: Deserialize<'de>,
        {
            type Value = Vec<T>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(formatter, "a sequence of at most {MAX} elements")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                if let Some(hint) = seq.size_hint() {
                    if hint > MAX {
                        return Err(serde::de::Error::custom(format!(
                            "sequence length {hint} exceeds maximum {MAX}"
                        )));
                    }
                }
                let init_cap = seq.size_hint().unwrap_or(0).min(MAX).min(4096);
                let mut out = Vec::with_capacity(init_cap);
                while let Some(elem) = seq.next_element()? {
                    if out.len() >= MAX {
                        return Err(serde::de::Error::custom(format!(
                            "sequence length exceeds maximum {MAX}"
                        )));
                    }
                    out.push(elem);
                }
                Ok(out)
            }
        }

        deserializer.deserialize_seq(BoundedVecVisitor::<T, MAX>(PhantomData))
    }

    pub fn deserialize_string_vec<'de, const MAX_ITEMS: usize, const MAX_STR: usize, D>(
        deserializer: D,
    ) -> Result<Vec<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let items = deserialize_vec::<BoundedString<MAX_STR>, MAX_ITEMS, D>(deserializer)?;
        Ok(items.into_iter().map(|b| b.0).collect())
    }
}

const MAX_CURSOR_RGBA_LEN: usize = (MAX_CURSOR_DIM as usize) * (MAX_CURSOR_DIM as usize) * 4;

/// Canonical wire `FrameType` registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameType {
    VideoConfig = 0x01,
    VideoFrame = 0x02,
    AudioConfig = 0x03,
    AudioFrame = 0x04,

    AuthHello = 0x08,
    AuthChallenge = 0x09,
    AuthConfirm = 0x0A,
    AuthReject = 0x0B,
    PairRequest = 0x0C,
    PairResponse = 0x0D,

    PingPong = 0x10,
    MediaAck = 0x11,
    RequestIdr = 0x12,
    LanCandidates = 0x13,
    LanProbe = 0x14,
    LanProbeAck = 0x15,

    MouseMoveRel = 0x20,
    MouseMoveAbs = 0x21,
    MouseButton = 0x22,
    MouseWheel = 0x23,
    TouchEvent = 0x24,
    KeyEvent = 0x25,
    UnicodeText = 0x26,

    CursorState = 0x30,
    CursorImage = 0x31,
    ClipboardSync = 0x32,

    DisplayConfig = 0x40,
    QualityConfig = 0x41,
    MonitorList = 0x42,
    SwitchMonitor = 0x43,
    RequestMonitors = 0x44,
    SystemAction = 0x45,
    HostLockState = 0x46,
    SessionModeConfig = 0x47,
}

impl FrameType {
    /// Returns `true` if this frame type may ever appear in cleartext Mode A.
    pub const fn is_cleartext_allowed(self) -> bool {
        matches!(
            self,
            Self::AuthHello
                | Self::AuthChallenge
                | Self::AuthConfirm
                | Self::AuthReject
                | Self::PairRequest
                | Self::PairResponse
                | Self::LanProbe
                | Self::LanProbeAck
        )
    }

    /// Returns `true` if this frame type is allowed in Mode A on pre-auth `Channel::Control`.
    pub const fn is_control_cleartext_allowed(self) -> bool {
        matches!(
            self,
            Self::AuthHello
                | Self::AuthChallenge
                | Self::AuthConfirm
                | Self::AuthReject
                | Self::PairRequest
                | Self::PairResponse
        )
    }

    /// Returns `true` if this frame type is a LAN UDP probe (`0x14` / `0x15`).
    pub const fn is_lan_udp_probe(self) -> bool {
        matches!(self, Self::LanProbe | Self::LanProbeAck)
    }

    /// Returns the expected logical channel (`Control` or `Media`) for relay/session frames.
    pub const fn expected_channel(self) -> Option<Channel> {
        match self {
            Self::VideoConfig | Self::VideoFrame | Self::AudioConfig | Self::AudioFrame => {
                Some(Channel::Media)
            }
            Self::LanProbe | Self::LanProbeAck => None,
            _ => Some(Channel::Control),
        }
    }

    /// Returns the strict maximum wire payload byte length permitted for this `FrameType`
    /// BEFORE allocating or invoking Postcard deserialization.
    pub const fn max_payload_len(self) -> usize {
        match self {
            Self::VideoFrame => MAX_FRAME_PAYLOAD_LEN,
            Self::VideoConfig => MAX_EXTRADATA_LEN + 64,
            Self::AudioConfig => 64,
            Self::AudioFrame => MAX_AUDIO_FRAME_LEN,
            Self::AuthHello => 1024,
            Self::AuthChallenge => 512,
            Self::AuthConfirm => 128,
            Self::AuthReject => MAX_REASON_LEN + 64,
            Self::PairRequest => 1024,
            Self::PairResponse => MAX_REASON_LEN + 512,
            Self::PingPong | Self::MediaAck | Self::RequestIdr => 64,
            Self::LanCandidates => 2048,
            Self::LanProbe | Self::LanProbeAck => 64,
            Self::MouseMoveRel
            | Self::MouseMoveAbs
            | Self::MouseButton
            | Self::MouseWheel
            | Self::KeyEvent
            | Self::CursorState => 64,
            Self::TouchEvent => 256,
            Self::UnicodeText => MAX_UNICODE_TEXT_LEN + 64,
            Self::CursorImage => MAX_CURSOR_RGBA_LEN + 64,
            Self::ClipboardSync => MAX_CLIPBOARD_LEN + 64,
            Self::DisplayConfig
            | Self::QualityConfig
            | Self::SwitchMonitor
            | Self::RequestMonitors
            | Self::SessionModeConfig => 64,
            Self::MonitorList => 4096,
            Self::SystemAction => 256,
            Self::HostLockState => 320,
        }
    }
}

impl TryFrom<u8> for FrameType {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x01 => Ok(Self::VideoConfig),
            0x02 => Ok(Self::VideoFrame),
            0x03 => Ok(Self::AudioConfig),
            0x04 => Ok(Self::AudioFrame),
            0x08 => Ok(Self::AuthHello),
            0x09 => Ok(Self::AuthChallenge),
            0x0A => Ok(Self::AuthConfirm),
            0x0B => Ok(Self::AuthReject),
            0x0C => Ok(Self::PairRequest),
            0x0D => Ok(Self::PairResponse),
            0x10 => Ok(Self::PingPong),
            0x11 => Ok(Self::MediaAck),
            0x12 => Ok(Self::RequestIdr),
            0x13 => Ok(Self::LanCandidates),
            0x14 => Ok(Self::LanProbe),
            0x15 => Ok(Self::LanProbeAck),
            0x20 => Ok(Self::MouseMoveRel),
            0x21 => Ok(Self::MouseMoveAbs),
            0x22 => Ok(Self::MouseButton),
            0x23 => Ok(Self::MouseWheel),
            0x24 => Ok(Self::TouchEvent),
            0x25 => Ok(Self::KeyEvent),
            0x26 => Ok(Self::UnicodeText),
            0x30 => Ok(Self::CursorState),
            0x31 => Ok(Self::CursorImage),
            0x32 => Ok(Self::ClipboardSync),
            0x40 => Ok(Self::DisplayConfig),
            0x41 => Ok(Self::QualityConfig),
            0x42 => Ok(Self::MonitorList),
            0x43 => Ok(Self::SwitchMonitor),
            0x44 => Ok(Self::RequestMonitors),
            0x45 => Ok(Self::SystemAction),
            0x46 => Ok(Self::HostLockState),
            0x47 => Ok(Self::SessionModeConfig),
            other => Err(ProtoError::InvalidFrameType(other)),
        }
    }
}

/// Canonical 20-byte Big-Endian inner frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub frame_type: FrameType,
    pub flags: u8,
    pub reserved: u16,
    pub seq_id: u32,
    pub timestamp_us: u64,
    pub payload_length: u32,
}

impl FrameHeader {
    /// Serializes this header into a fixed 20-byte Big-Endian array.
    pub fn to_bytes(&self) -> [u8; FRAME_HEADER_LEN] {
        let mut out = [0u8; FRAME_HEADER_LEN];
        out[0] = self.frame_type as u8;
        out[1] = self.flags;
        out[2..4].copy_from_slice(&self.reserved.to_be_bytes());
        out[4..8].copy_from_slice(&self.seq_id.to_be_bytes());
        out[8..16].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[16..20].copy_from_slice(&self.payload_length.to_be_bytes());
        out
    }

    /// Decodes a 20-byte Big-Endian header from the prefix of `buf`.
    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < FRAME_HEADER_LEN {
            return Err(ProtoError::Truncated {
                expected: FRAME_HEADER_LEN,
                actual: buf.len(),
            });
        }
        let frame_type = FrameType::try_from(buf[0])?;
        let flags = buf[1];
        let reserved = u16::from_be_bytes([buf[2], buf[3]]);
        let seq_id = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let timestamp_us = u64::from_be_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]);
        let payload_length = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let max_len = frame_type.max_payload_len();
        if payload_length as usize > max_len {
            return Err(ProtoError::OversizedPayload {
                len: payload_length as usize,
                max: max_len,
            });
        }
        Ok(Self {
            frame_type,
            flags,
            reserved,
            seq_id,
            timestamp_us,
            payload_length,
        })
    }
}

/// Supported video codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum VideoCodec {
    H264 = 0,
    Hevc = 1,
    Av1 = 2,
}

impl TryFrom<u8> for VideoCodec {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::H264),
            1 => Ok(Self::Hevc),
            2 => Ok(Self::Av1),
            other => Err(ProtoError::InvalidCodec(other)),
        }
    }
}

/// Supported audio codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum AudioCodec {
    Opus = 0,
}

impl TryFrom<u8> for AudioCodec {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Opus),
            other => Err(ProtoError::InvalidAudioCodec(other)),
        }
    }
}

/// `VIDEO_CONFIG` (`0x01`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoConfig {
    pub codec: VideoCodec,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    #[serde(deserialize_with = "serde_bounded::deserialize_vec::<u8, MAX_EXTRADATA_LEN, _>")]
    pub extradata: Vec<u8>,
    /// Carried out-of-band in `FrameHeader::flags` (`FLAG_VIDEO_CONFIG_DUAL_ATLAS`) so Postcard
    /// payload bytes stay 100% wire-compatible with older clients.
    #[serde(skip)]
    pub is_dual_atlas: bool,
}

impl VideoConfig {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if !(1..=MAX_VIDEO_DIM).contains(&self.width) || !(1..=MAX_VIDEO_DIM).contains(&self.height) {
            return Err(ProtoError::InvalidPayload(format!(
                "video dimensions {}x{} out of range 1..={MAX_VIDEO_DIM}",
                self.width, self.height
            )));
        }
        if !(1..=MAX_VIDEO_FPS).contains(&self.fps) {
            return Err(ProtoError::InvalidPayload(format!(
                "video fps {} out of range 1..={MAX_VIDEO_FPS}",
                self.fps
            )));
        }
        if self.extradata.len() > MAX_EXTRADATA_LEN {
            return Err(ProtoError::OversizedPayload {
                len: self.extradata.len(),
                max: MAX_EXTRADATA_LEN,
            });
        }
        Ok(())
    }
}

/// `VIDEO_FRAME` (`0x02`) payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub is_idr: bool,
    pub data: Vec<u8>,
}

impl VideoFrame {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.data.is_empty() {
            return Err(ProtoError::InvalidPayload(
                "VIDEO_FRAME data must not be empty".into(),
            ));
        }
        if self.data.len() > MAX_FRAME_PAYLOAD_LEN {
            return Err(ProtoError::OversizedPayload {
                len: self.data.len(),
                max: MAX_FRAME_PAYLOAD_LEN,
            });
        }
        Ok(())
    }
}

/// `AUDIO_CONFIG` (`0x03`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfig {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
}

impl AudioConfig {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if !(8_000..=192_000).contains(&self.sample_rate) {
            return Err(ProtoError::InvalidPayload(format!(
                "audio sample_rate {} out of range 8000..=192000",
                self.sample_rate
            )));
        }
        if !(1..=8).contains(&self.channels) {
            return Err(ProtoError::InvalidPayload(format!(
                "audio channels {} out of range 1..=8",
                self.channels
            )));
        }
        Ok(())
    }
}

/// `AUDIO_FRAME` (`0x04`) payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFrame {
    pub data: Vec<u8>,
}

impl AudioFrame {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.data.is_empty() {
            return Err(ProtoError::InvalidPayload(
                "AUDIO_FRAME data must not be empty".into(),
            ));
        }
        if self.data.len() > MAX_AUDIO_FRAME_LEN {
            return Err(ProtoError::OversizedPayload {
                len: self.data.len(),
                max: MAX_AUDIO_FRAME_LEN,
            });
        }
        Ok(())
    }
}

/// Client display & decoder capabilities advertised in `AUTH_HELLO`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCapabilities {
    #[serde(
        deserialize_with = "serde_bounded::deserialize_vec::<VideoCodec, MAX_SUPPORTED_CODECS, _>"
    )]
    pub supported_codecs: Vec<VideoCodec>,
    pub screen_width: u16,
    pub screen_height: u16,
    pub refresh_hz: u8,
    pub dpi: u16,
}

impl ClientCapabilities {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.supported_codecs.len() > MAX_SUPPORTED_CODECS {
            return Err(ProtoError::InvalidPayload(format!(
                "supported_codecs len {} exceeds {MAX_SUPPORTED_CODECS}",
                self.supported_codecs.len()
            )));
        }
        Ok(())
    }
}

/// `AUTH_HELLO` (`0x08`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthHello {
    #[serde(deserialize_with = "serde_bounded::deserialize_string::<MAX_DEVICE_ID_LEN, _>")]
    pub client_device_id: String,
    pub client_id_pub: [u8; 32],
    pub e_c_pub: [u8; 32],
    pub nonce_c: [u8; 32],
    pub capabilities: ClientCapabilities,
    #[serde(with = "serde_sig64")]
    pub sig_c: [u8; 64],
    /// Carried out-of-band in `FrameHeader::flags` (`FLAG_AUTH_HELLO_PREVIEW`) so Postcard
    /// payload bytes and Ed25519 signature transcript stay 100% wire-compatible.
    #[serde(skip)]
    pub is_preview: bool,
    /// Carried out-of-band in `FrameHeader::flags` (`FLAG_AUTH_HELLO_AES256GCM`) so Postcard
    /// payload bytes and Ed25519 signature transcript stay 100% wire-compatible.
    #[serde(skip)]
    pub supports_aes256gcm: bool,
}

impl AuthHello {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.client_device_id.is_empty() || self.client_device_id.len() > MAX_DEVICE_ID_LEN {
            return Err(ProtoError::InvalidPayload(format!(
                "client_device_id len {} must be in 1..={MAX_DEVICE_ID_LEN}",
                self.client_device_id.len()
            )));
        }
        self.capabilities.validate()
    }
}

/// `AUTH_CHALLENGE` (`0x09`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthChallenge {
    pub e_h_pub: [u8; 32],
    pub nonce_h: [u8; 32],
    pub host_id_pub: [u8; 32],
    pub mac_h: [u8; 32],
    #[serde(with = "serde_sig64")]
    pub sig_h: [u8; 64],
    /// Carried out-of-band in `FrameHeader::flags` (`FLAG_AUTH_CHALLENGE_AES256GCM`) so Postcard
    /// payload bytes and Ed25519 signature transcript stay 100% wire-compatible.
    #[serde(skip)]
    pub use_aes256gcm: bool,
}

/// `AUTH_CONFIRM` (`0x0A`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthConfirm {
    pub mac_c: [u8; 32],
}

/// `AUTH_REJECT` (`0x0B`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthReject {
    pub code: AuthRejectCode,
    #[serde(deserialize_with = "serde_bounded::deserialize_string::<MAX_REASON_LEN, _>")]
    pub reason: String,
}

impl AuthReject {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.reason.len() > MAX_REASON_LEN {
            return Err(ProtoError::OversizedPayload {
                len: self.reason.len(),
                max: MAX_REASON_LEN,
            });
        }
        Ok(())
    }
}

/// `PAIR_REQUEST` (`0x0C`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairRequest {
    #[serde(deserialize_with = "serde_bounded::deserialize_string::<MAX_DEVICE_ID_LEN, _>")]
    pub client_device_id: String,
    pub client_id_pub: [u8; 32],
    #[serde(deserialize_with = "serde_bounded::deserialize_string::<MAX_DEVICE_NAME_LEN, _>")]
    pub device_name: String,
    pub e_c_pub: [u8; 32],
    pub nonce_c: [u8; 32],
    pub proof_c: [u8; 32],
    #[serde(with = "serde_sig64")]
    pub sig_c: [u8; 64],
}

impl PairRequest {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.client_device_id.is_empty() || self.client_device_id.len() > MAX_DEVICE_ID_LEN {
            return Err(ProtoError::InvalidPayload(format!(
                "client_device_id len {} must be in 1..={MAX_DEVICE_ID_LEN}",
                self.client_device_id.len()
            )));
        }
        if self.device_name.is_empty() || self.device_name.len() > MAX_DEVICE_NAME_LEN {
            return Err(ProtoError::InvalidPayload(format!(
                "device_name len {} must be in 1..={MAX_DEVICE_NAME_LEN}",
                self.device_name.len()
            )));
        }
        Ok(())
    }
}

/// `PAIR_RESPONSE` (`0x0D`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairResponse {
    pub accepted: bool,
    pub host_id_pub: [u8; 32],
    pub e_h_pub: [u8; 32],
    pub nonce_h: [u8; 32],
    pub proof_h: [u8; 32],
    #[serde(with = "serde_sig64")]
    pub sig_h: [u8; 64],
    #[serde(deserialize_with = "serde_bounded::deserialize_opt_string::<MAX_REASON_LEN, _>")]
    pub reject_reason: Option<String>,
}

impl PairResponse {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if let Some(reason) = &self.reject_reason {
            if reason.len() > MAX_REASON_LEN {
                return Err(ProtoError::OversizedPayload {
                    len: reason.len(),
                    max: MAX_REASON_LEN,
                });
            }
        }
        Ok(())
    }
}

/// `PING_PONG` (`0x10`) logical payload (`is_pong` maps to `FrameHeader::flags bit0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingPong {
    pub is_pong: bool,
    pub timestamp_us: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct PingPongWire {
    timestamp_us: u64,
}

/// `MEDIA_ACK` (`0x11`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaAck {
    pub last_decoded_seq: u32,
    pub decode_ms: u16,
    pub recv_queue_depth: u16,
}

/// Reason codes for `REQUEST_IDR` (`0x12`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum IdrReason {
    Initial = 0,
    DecodeError = 1,
    PacketLoss = 2,
    SurfaceRecreated = 3,
    Recovery = 4,
}

impl TryFrom<u8> for IdrReason {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Initial),
            1 => Ok(Self::DecodeError),
            2 => Ok(Self::PacketLoss),
            3 => Ok(Self::SurfaceRecreated),
            4 => Ok(Self::Recovery),
            other => Err(ProtoError::InvalidIdrReason(other)),
        }
    }
}

/// `REQUEST_IDR` (`0x12`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestIdr {
    pub reason: IdrReason,
}

/// `LAN_CANDIDATES` (`0x13`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanCandidates {
    #[serde(
        deserialize_with = "serde_bounded::deserialize_string_vec::<MAX_LAN_ADDRS, MAX_LAN_ADDR_LEN, _>"
    )]
    pub addrs: Vec<String>,
    pub probe_token: [u8; 16],
}

impl LanCandidates {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.addrs.len() > MAX_LAN_ADDRS {
            return Err(ProtoError::InvalidPayload(format!(
                "LAN candidates count {} exceeds {MAX_LAN_ADDRS}",
                self.addrs.len()
            )));
        }
        for addr in &self.addrs {
            if addr.is_empty() || addr.len() > MAX_LAN_ADDR_LEN {
                return Err(ProtoError::InvalidPayload(format!(
                    "LAN candidate addr len {} must be in 1..={MAX_LAN_ADDR_LEN}",
                    addr.len()
                )));
            }
        }
        Ok(())
    }
}

/// `LAN_PROBE` (`0x14`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanProbe {
    pub probe_nonce: u64,
    pub probe_token: [u8; 16],
}

/// `LAN_PROBE_ACK` (`0x15`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanProbeAck {
    pub probe_nonce: u64,
    pub probe_token: [u8; 16],
}

/// `MOUSE_MOVE_REL` (`0x20`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MouseMoveRel {
    pub dx: i32,
    pub dy: i32,
}

/// `MOUSE_MOVE_ABS` (`0x21`) payload (normalized `0..=65535`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MouseMoveAbs {
    pub x: u16,
    pub y: u16,
}

/// Mouse button identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum MouseButton {
    Left = 0,
    Right = 1,
    Middle = 2,
    X1 = 3,
    X2 = 4,
}

impl TryFrom<u8> for MouseButton {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Left),
            1 => Ok(Self::Right),
            2 => Ok(Self::Middle),
            3 => Ok(Self::X1),
            4 => Ok(Self::X2),
            other => Err(ProtoError::InvalidMouseButton(other)),
        }
    }
}

/// `MOUSE_BUTTON` (`0x22`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MouseButtonEvent {
    pub button: MouseButton,
    pub pressed: bool,
}

/// `MOUSE_WHEEL` (`0x23`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MouseWheel {
    pub dx: i16,
    pub dy: i16,
}

/// Multi-touch phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum TouchPhase {
    Down = 0,
    Move = 1,
    Up = 2,
    Cancel = 3,
}

impl TryFrom<u8> for TouchPhase {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Down),
            1 => Ok(Self::Move),
            2 => Ok(Self::Up),
            3 => Ok(Self::Cancel),
            other => Err(ProtoError::InvalidTouchPhase(other)),
        }
    }
}

/// Single pointer contact inside `TOUCH_EVENT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchPoint {
    pub id: u32,
    pub phase: TouchPhase,
    pub x: u16,
    pub y: u16,
}

/// `TOUCH_EVENT` (`0x24`) payload (`1..=10` points).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchEvent {
    #[serde(
        deserialize_with = "serde_bounded::deserialize_vec::<TouchPoint, MAX_TOUCH_POINTS, _>"
    )]
    pub points: Vec<TouchPoint>,
}

impl TouchEvent {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.points.is_empty() || self.points.len() > MAX_TOUCH_POINTS {
            return Err(ProtoError::InvalidPayload(format!(
                "TOUCH_EVENT points count {} must be in 1..={MAX_TOUCH_POINTS}",
                self.points.len()
            )));
        }
        Ok(())
    }
}

/// `KEY_EVENT` (`0x25`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyEvent {
    pub scancode: u16,
    pub vk: u16,
    pub pressed: bool,
    pub modifiers: u8,
}

/// `UNICODE_TEXT` (`0x26`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnicodeText {
    #[serde(deserialize_with = "serde_bounded::deserialize_string::<MAX_UNICODE_TEXT_LEN, _>")]
    pub text: String,
}

impl UnicodeText {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.text.is_empty() || self.text.len() > MAX_UNICODE_TEXT_LEN {
            return Err(ProtoError::InvalidPayload(format!(
                "UNICODE_TEXT len {} must be in 1..={MAX_UNICODE_TEXT_LEN}",
                self.text.len()
            )));
        }
        Ok(())
    }
}

/// `CURSOR_STATE` (`0x30`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorState {
    pub visible: bool,
    pub x: u16,
    pub y: u16,
    pub cursor_hash: u64,
}

/// `CURSOR_IMAGE` (`0x31`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorImage {
    pub cursor_hash: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    #[serde(deserialize_with = "serde_bounded::deserialize_vec::<u8, MAX_CURSOR_RGBA_LEN, _>")]
    pub rgba: Vec<u8>,
}

impl CursorImage {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if !(1..=MAX_CURSOR_DIM).contains(&self.width)
            || !(1..=MAX_CURSOR_DIM).contains(&self.height)
        {
            return Err(ProtoError::InvalidPayload(format!(
                "CURSOR_IMAGE dimensions {}x{} out of range 1..={MAX_CURSOR_DIM}",
                self.width, self.height
            )));
        }
        if self.hotspot_x >= self.width || self.hotspot_y >= self.height {
            return Err(ProtoError::InvalidPayload(format!(
                "CURSOR_IMAGE hotspot ({}, {}) out of bounds for {}x{}",
                self.hotspot_x, self.hotspot_y, self.width, self.height
            )));
        }
        let expected_len = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| ProtoError::InvalidPayload("CURSOR_IMAGE size overflow".into()))?;
        if self.rgba.len() != expected_len {
            return Err(ProtoError::InvalidPayload(format!(
                "CURSOR_IMAGE rgba len {} != expected {expected_len}",
                self.rgba.len()
            )));
        }
        Ok(())
    }
}

/// `CLIPBOARD_SYNC` (`0x32`) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardSync {
    pub seq_hash: u64,
    #[serde(deserialize_with = "serde_bounded::deserialize_string::<MAX_CLIPBOARD_LEN, _>")]
    pub text: String,
}

impl ClipboardSync {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.text.len() > MAX_CLIPBOARD_LEN {
            return Err(ProtoError::OversizedPayload {
                len: self.text.len(),
                max: MAX_CLIPBOARD_LEN,
            });
        }
        Ok(())
    }
}

/// `DISPLAY_CONFIG` (`0x40`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayConfig {
    pub target_width: u16,
    pub target_height: u16,
    pub fps: u8,
    pub privacy_screen: bool,
    pub virtual_display: bool,
}

impl DisplayConfig {
    pub fn validate(&self) -> Result<(), ProtoError> {
        let both_zero = self.target_width == 0 && self.target_height == 0;
        let both_valid = (1..=MAX_VIDEO_DIM).contains(&self.target_width)
            && (1..=MAX_VIDEO_DIM).contains(&self.target_height);
        if !both_zero && !both_valid {
            return Err(ProtoError::InvalidPayload(format!(
                "DISPLAY_CONFIG dimensions {}x{} must both be 0 or in 1..={MAX_VIDEO_DIM}",
                self.target_width, self.target_height
            )));
        }
        if self.fps > MAX_VIDEO_FPS {
            return Err(ProtoError::InvalidPayload(format!(
                "DISPLAY_CONFIG fps {} exceeds {MAX_VIDEO_FPS}",
                self.fps
            )));
        }
        Ok(())
    }
}

/// `QUALITY_CONFIG` (`0x41`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityConfig {
    pub max_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub prefer_codec: VideoCodec,
}

impl QualityConfig {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.min_bitrate_kbps < MIN_BITRATE_KBPS
            || self.min_bitrate_kbps > self.max_bitrate_kbps
            || self.max_bitrate_kbps > MAX_BITRATE_KBPS
        {
            return Err(ProtoError::InvalidPayload(format!(
                "QUALITY_CONFIG bitrate range [{}..={}] must lie inside [{MIN_BITRATE_KBPS}..={MAX_BITRATE_KBPS}]",
                self.min_bitrate_kbps, self.max_bitrate_kbps
            )));
        }
        Ok(())
    }
}

/// Descriptor for a single host display advertised inside `MONITOR_LIST` (`0x42`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: u32,
    #[serde(deserialize_with = "serde_bounded::deserialize_string::<MAX_MONITOR_NAME_LEN, _>")]
    pub name: String,
    pub left: i32,
    pub top: i32,
    pub width: u16,
    pub height: u16,
    pub is_primary: bool,
}

impl MonitorInfo {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.name.is_empty() || self.name.len() > MAX_MONITOR_NAME_LEN {
            return Err(ProtoError::InvalidPayload(format!(
                "MonitorInfo name len {} must be in 1..={MAX_MONITOR_NAME_LEN}",
                self.name.len()
            )));
        }
        if !(1..=MAX_VIDEO_DIM).contains(&self.width)
            || !(1..=MAX_VIDEO_DIM).contains(&self.height)
        {
            return Err(ProtoError::InvalidPayload(format!(
                "MonitorInfo dimensions {}x{} out of range 1..={MAX_VIDEO_DIM}",
                self.width, self.height
            )));
        }
        Ok(())
    }
}

/// `MONITOR_LIST` (`0x42`) payload (Host -> Client).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MonitorList {
    #[serde(deserialize_with = "serde_bounded::deserialize_vec::<MonitorInfo, MAX_MONITORS, _>")]
    pub monitors: Vec<MonitorInfo>,
    pub active_index: u32,
}

impl MonitorList {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.monitors.len() > MAX_MONITORS {
            return Err(ProtoError::InvalidPayload(format!(
                "MONITOR_LIST count {} exceeds {MAX_MONITORS}",
                self.monitors.len()
            )));
        }
        for m in &self.monitors {
            m.validate()?;
        }
        if self.monitors.is_empty() {
            if self.active_index != 0 {
                return Err(ProtoError::InvalidPayload(format!(
                    "MONITOR_LIST active_index {} must be 0 when monitors is empty",
                    self.active_index
                )));
            }
        } else if !self.monitors.iter().any(|m| m.index == self.active_index) {
            return Err(ProtoError::InvalidPayload(format!(
                "MONITOR_LIST active_index {} not present in monitors",
                self.active_index
            )));
        }
        Ok(())
    }
}

/// `SWITCH_MONITOR` (`0x43`) payload (Client -> Host).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchMonitor {
    pub monitor_index: u32,
}

/// `REQUEST_MONITORS` (`0x44`) payload (Client -> Host).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RequestMonitors {}

/// `SYSTEM_ACTION` (`0x45`) payload (Client -> Host, authenticated E2EE Control channel only).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemAction {
    LockScreen,
    Restart,
    Shutdown,
    QueryLockState,
    UnlockScreen {
        #[serde(
            deserialize_with = "serde_bounded::deserialize_string::<MAX_UNLOCK_CREDENTIAL_LEN, _>"
        )]
        credential: String,
    },
}

impl std::fmt::Debug for SystemAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LockScreen => f.write_str("SystemAction::LockScreen"),
            Self::Restart => f.write_str("SystemAction::Restart"),
            Self::Shutdown => f.write_str("SystemAction::Shutdown"),
            Self::QueryLockState => f.write_str("SystemAction::QueryLockState"),
            Self::UnlockScreen { .. } => f.write_str("SystemAction::UnlockScreen([REDACTED])"),
        }
    }
}

impl SystemAction {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if let Self::UnlockScreen { credential } = self {
            if credential.is_empty() || credential.len() > MAX_UNLOCK_CREDENTIAL_LEN {
                return Err(ProtoError::InvalidPayload(format!(
                    "unlock credential len {} must be in 1..={MAX_UNLOCK_CREDENTIAL_LEN}",
                    credential.len()
                )));
            }
            if credential.chars().any(|c| c == '\0' || c == '\r' || c == '\n') {
                return Err(ProtoError::InvalidPayload(
                    "unlock credential must not contain control line breaks or NUL".into(),
                ));
            }
        }
        Ok(())
    }
}

impl Zeroize for SystemAction {
    fn zeroize(&mut self) {
        if let Self::UnlockScreen { credential } = self {
            credential.zeroize();
        }
    }
}

/// `HOST_LOCK_STATE` (`0x46`) payload (Host -> Client, authenticated E2EE Control channel only).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HostLockState {
    pub locked: bool,
    pub service_ready: bool,
    #[serde(
        deserialize_with = "serde_bounded::deserialize_opt_string::<MAX_HOST_STATUS_MSG_LEN, _>"
    )]
    pub status_hint: Option<String>,
    pub uipi_blocked_seq: u32,
}

impl HostLockState {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if let Some(ref hint) = self.status_hint {
            if hint.len() > MAX_HOST_STATUS_MSG_LEN {
                return Err(ProtoError::InvalidPayload(format!(
                    "host status_hint len {} exceeds {MAX_HOST_STATUS_MSG_LEN}",
                    hint.len()
                )));
            }
        }
        Ok(())
    }
}

/// Operating mode for an authenticated E2EE session (`SESSION_MODE_CONFIG`, `0x47`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum SessionMode {
    #[default]
    Interactive = 0,
    Preview = 1,
}

/// `SESSION_MODE_CONFIG` (`0x47`) payload (Client -> Host, Mode B Control).
/// Enables read-only low-bitrate home live preview and 1-RTT in-place upgrade to `Interactive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionModeConfig {
    pub mode: SessionMode,
    pub max_bitrate_kbps: u32,
    pub target_fps: u8,
    pub composite_dual_monitor: bool,
    pub target_monitor_index: u32,
}

impl SessionModeConfig {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.max_bitrate_kbps > MAX_BITRATE_KBPS {
            return Err(ProtoError::InvalidPayload(format!(
                "SESSION_MODE_CONFIG max_bitrate_kbps {} exceeds {MAX_BITRATE_KBPS}",
                self.max_bitrate_kbps
            )));
        }
        if self.target_fps > MAX_VIDEO_FPS {
            return Err(ProtoError::InvalidPayload(format!(
                "SESSION_MODE_CONFIG target_fps {} exceeds {MAX_VIDEO_FPS}",
                self.target_fps
            )));
        }
        Ok(())
    }
}

/// Typed enumeration of all canonical protocol payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FramePayload {
    VideoConfig(VideoConfig),
    VideoFrame(VideoFrame),
    AudioConfig(AudioConfig),
    AudioFrame(AudioFrame),
    AuthHello(AuthHello),
    AuthChallenge(AuthChallenge),
    AuthConfirm(AuthConfirm),
    AuthReject(AuthReject),
    PairRequest(PairRequest),
    PairResponse(PairResponse),
    PingPong(PingPong),
    MediaAck(MediaAck),
    RequestIdr(RequestIdr),
    LanCandidates(LanCandidates),
    LanProbe(LanProbe),
    LanProbeAck(LanProbeAck),
    MouseMoveRel(MouseMoveRel),
    MouseMoveAbs(MouseMoveAbs),
    MouseButton(MouseButtonEvent),
    MouseWheel(MouseWheel),
    TouchEvent(TouchEvent),
    KeyEvent(KeyEvent),
    UnicodeText(UnicodeText),
    CursorState(CursorState),
    CursorImage(CursorImage),
    ClipboardSync(ClipboardSync),
    DisplayConfig(DisplayConfig),
    QualityConfig(QualityConfig),
    MonitorList(MonitorList),
    SwitchMonitor(SwitchMonitor),
    RequestMonitors(RequestMonitors),
    SystemAction(SystemAction),
    HostLockState(HostLockState),
    SessionModeConfig(SessionModeConfig),
}

impl FramePayload {
    /// Returns the canonical `FrameType` for this payload.
    pub const fn frame_type(&self) -> FrameType {
        match self {
            Self::VideoConfig(_) => FrameType::VideoConfig,
            Self::VideoFrame(_) => FrameType::VideoFrame,
            Self::AudioConfig(_) => FrameType::AudioConfig,
            Self::AudioFrame(_) => FrameType::AudioFrame,
            Self::AuthHello(_) => FrameType::AuthHello,
            Self::AuthChallenge(_) => FrameType::AuthChallenge,
            Self::AuthConfirm(_) => FrameType::AuthConfirm,
            Self::AuthReject(_) => FrameType::AuthReject,
            Self::PairRequest(_) => FrameType::PairRequest,
            Self::PairResponse(_) => FrameType::PairResponse,
            Self::PingPong(_) => FrameType::PingPong,
            Self::MediaAck(_) => FrameType::MediaAck,
            Self::RequestIdr(_) => FrameType::RequestIdr,
            Self::LanCandidates(_) => FrameType::LanCandidates,
            Self::LanProbe(_) => FrameType::LanProbe,
            Self::LanProbeAck(_) => FrameType::LanProbeAck,
            Self::MouseMoveRel(_) => FrameType::MouseMoveRel,
            Self::MouseMoveAbs(_) => FrameType::MouseMoveAbs,
            Self::MouseButton(_) => FrameType::MouseButton,
            Self::MouseWheel(_) => FrameType::MouseWheel,
            Self::TouchEvent(_) => FrameType::TouchEvent,
            Self::KeyEvent(_) => FrameType::KeyEvent,
            Self::UnicodeText(_) => FrameType::UnicodeText,
            Self::CursorState(_) => FrameType::CursorState,
            Self::CursorImage(_) => FrameType::CursorImage,
            Self::ClipboardSync(_) => FrameType::ClipboardSync,
            Self::DisplayConfig(_) => FrameType::DisplayConfig,
            Self::QualityConfig(_) => FrameType::QualityConfig,
            Self::MonitorList(_) => FrameType::MonitorList,
            Self::SwitchMonitor(_) => FrameType::SwitchMonitor,
            Self::RequestMonitors(_) => FrameType::RequestMonitors,
            Self::SystemAction(_) => FrameType::SystemAction,
            Self::HostLockState(_) => FrameType::HostLockState,
            Self::SessionModeConfig(_) => FrameType::SessionModeConfig,
        }
    }

    /// Returns the canonical `flags` byte derived from this payload.
    pub const fn default_flags(&self) -> u8 {
        match self {
            Self::VideoConfig(v) if v.is_dual_atlas => FLAG_VIDEO_CONFIG_DUAL_ATLAS,
            Self::VideoFrame(v) if v.is_idr => FLAG_VIDEO_IDR,
            Self::AuthHello(h) => {
                (if h.is_preview {
                    FLAG_AUTH_HELLO_PREVIEW
                } else {
                    0
                }) | (if h.supports_aes256gcm {
                    FLAG_AUTH_HELLO_AES256GCM
                } else {
                    0
                })
            }
            Self::AuthChallenge(c) if c.use_aes256gcm => FLAG_AUTH_CHALLENGE_AES256GCM,
            Self::PingPong(p) if p.is_pong => FLAG_PING_PONG_IS_PONG,
            _ => 0,
        }
    }

    /// Validates all domain/bounds constraints for this payload.
    pub fn validate(&self) -> Result<(), ProtoError> {
        match self {
            Self::VideoConfig(v) => v.validate(),
            Self::VideoFrame(v) => v.validate(),
            Self::AudioConfig(v) => v.validate(),
            Self::AudioFrame(v) => v.validate(),
            Self::AuthHello(v) => v.validate(),
            Self::AuthChallenge(_) | Self::AuthConfirm(_) => Ok(()),
            Self::AuthReject(v) => v.validate(),
            Self::PairRequest(v) => v.validate(),
            Self::PairResponse(v) => v.validate(),
            Self::PingPong(_)
            | Self::MediaAck(_)
            | Self::RequestIdr(_)
            | Self::LanProbe(_)
            | Self::LanProbeAck(_)
            | Self::MouseMoveRel(_)
            | Self::MouseMoveAbs(_)
            | Self::MouseButton(_)
            | Self::MouseWheel(_)
            | Self::KeyEvent(_)
            | Self::CursorState(_) => Ok(()),
            Self::LanCandidates(v) => v.validate(),
            Self::TouchEvent(v) => v.validate(),
            Self::UnicodeText(v) => v.validate(),
            Self::CursorImage(v) => v.validate(),
            Self::ClipboardSync(v) => v.validate(),
            Self::DisplayConfig(v) => v.validate(),
            Self::QualityConfig(v) => v.validate(),
            Self::MonitorList(v) => v.validate(),
            Self::SwitchMonitor(_) | Self::RequestMonitors(_) => Ok(()),
            Self::SystemAction(v) => v.validate(),
            Self::HostLockState(v) => v.validate(),
            Self::SessionModeConfig(v) => v.validate(),
        }
    }

    /// Encodes this payload to raw wire bytes (without the 20-byte `FrameHeader`).
    pub fn encode_bytes(&self) -> Result<Vec<u8>, ProtoError> {
        let len = self.encoded_len()?;
        let mut bytes = Vec::with_capacity(len);
        self.encode_into(&mut bytes)?;
        let max_len = self.frame_type().max_payload_len();
        if bytes.len() > max_len {
            return Err(ProtoError::OversizedPayload {
                len: bytes.len(),
                max: max_len,
            });
        }
        Ok(bytes)
    }

    /// Computes the exact serialized byte length of this payload without allocating or cloning
    /// large media/cursor/clipboard buffers.
    pub fn encoded_len(&self) -> Result<usize, ProtoError> {
        self.validate()?;
        let len = match self {
            Self::VideoFrame(v) => v.data.len(),
            Self::AudioFrame(v) => v.data.len(),
            Self::VideoConfig(v) => {
                1 + postcard_varint_u64_len(v.width as u64)
                    + postcard_varint_u64_len(v.height as u64)
                    + 1
                    + postcard_varint_u64_len(v.extradata.len() as u64)
                    + v.extradata.len()
            }
            Self::CursorImage(v) => {
                postcard_varint_u64_len(v.cursor_hash)
                    + postcard_varint_u64_len(v.width as u64)
                    + postcard_varint_u64_len(v.height as u64)
                    + postcard_varint_u64_len(v.hotspot_x as u64)
                    + postcard_varint_u64_len(v.hotspot_y as u64)
                    + postcard_varint_u64_len(v.rgba.len() as u64)
                    + v.rgba.len()
            }
            Self::ClipboardSync(v) => {
                postcard_varint_u64_len(v.seq_hash)
                    + postcard_varint_u64_len(v.text.len() as u64)
                    + v.text.len()
            }
            Self::UnicodeText(v) => postcard_varint_u64_len(v.text.len() as u64) + v.text.len(),
            Self::AudioConfig(v) => postcard::experimental::serialized_size(v)?,
            Self::AuthHello(v) => postcard::experimental::serialized_size(v)?,
            Self::AuthChallenge(v) => postcard::experimental::serialized_size(v)?,
            Self::AuthConfirm(v) => postcard::experimental::serialized_size(v)?,
            Self::AuthReject(v) => postcard::experimental::serialized_size(v)?,
            Self::PairRequest(v) => postcard::experimental::serialized_size(v)?,
            Self::PairResponse(v) => postcard::experimental::serialized_size(v)?,
            Self::PingPong(v) => postcard_varint_u64_len(v.timestamp_us),
            Self::MediaAck(v) => postcard::experimental::serialized_size(v)?,
            Self::RequestIdr(v) => postcard::experimental::serialized_size(v)?,
            Self::LanCandidates(v) => postcard::experimental::serialized_size(v)?,
            Self::LanProbe(v) => postcard::experimental::serialized_size(v)?,
            Self::LanProbeAck(v) => postcard::experimental::serialized_size(v)?,
            Self::MouseMoveRel(v) => postcard::experimental::serialized_size(v)?,
            Self::MouseMoveAbs(v) => postcard::experimental::serialized_size(v)?,
            Self::MouseButton(v) => postcard::experimental::serialized_size(v)?,
            Self::MouseWheel(v) => postcard::experimental::serialized_size(v)?,
            Self::TouchEvent(v) => postcard::experimental::serialized_size(v)?,
            Self::KeyEvent(v) => postcard::experimental::serialized_size(v)?,
            Self::CursorState(v) => postcard::experimental::serialized_size(v)?,
            Self::DisplayConfig(v) => postcard::experimental::serialized_size(v)?,
            Self::QualityConfig(v) => postcard::experimental::serialized_size(v)?,
            Self::MonitorList(v) => postcard::experimental::serialized_size(v)?,
            Self::SwitchMonitor(v) => postcard::experimental::serialized_size(v)?,
            Self::RequestMonitors(v) => postcard::experimental::serialized_size(v)?,
            Self::SystemAction(v) => postcard::experimental::serialized_size(v)?,
            Self::HostLockState(v) => postcard::experimental::serialized_size(v)?,
            Self::SessionModeConfig(v) => postcard::experimental::serialized_size(v)?,
        };
        let max_len = self.frame_type().max_payload_len();
        if len > max_len {
            return Err(ProtoError::OversizedPayload { len, max: max_len });
        }
        Ok(len)
    }

    pub(crate) fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ProtoError> {
        match self {
            Self::VideoConfig(v) => {
                postcard::to_io(v, out)?;
            }
            Self::VideoFrame(v) => out.extend_from_slice(&v.data),
            Self::AudioConfig(v) => {
                postcard::to_io(v, out)?;
            }
            Self::AudioFrame(v) => out.extend_from_slice(&v.data),
            Self::AuthHello(v) => {
                postcard::to_io(v, out)?;
            }
            Self::AuthChallenge(v) => {
                postcard::to_io(v, out)?;
            }
            Self::AuthConfirm(v) => {
                postcard::to_io(v, out)?;
            }
            Self::AuthReject(v) => {
                postcard::to_io(v, out)?;
            }
            Self::PairRequest(v) => {
                postcard::to_io(v, out)?;
            }
            Self::PairResponse(v) => {
                postcard::to_io(v, out)?;
            }
            Self::PingPong(v) => {
                postcard::to_io(
                    &PingPongWire {
                        timestamp_us: v.timestamp_us,
                    },
                    out,
                )?;
            }
            Self::MediaAck(v) => {
                postcard::to_io(v, out)?;
            }
            Self::RequestIdr(v) => {
                postcard::to_io(v, out)?;
            }
            Self::LanCandidates(v) => {
                postcard::to_io(v, out)?;
            }
            Self::LanProbe(v) => {
                postcard::to_io(v, out)?;
            }
            Self::LanProbeAck(v) => {
                postcard::to_io(v, out)?;
            }
            Self::MouseMoveRel(v) => {
                postcard::to_io(v, out)?;
            }
            Self::MouseMoveAbs(v) => {
                postcard::to_io(v, out)?;
            }
            Self::MouseButton(v) => {
                postcard::to_io(v, out)?;
            }
            Self::MouseWheel(v) => {
                postcard::to_io(v, out)?;
            }
            Self::TouchEvent(v) => {
                postcard::to_io(v, out)?;
            }
            Self::KeyEvent(v) => {
                postcard::to_io(v, out)?;
            }
            Self::UnicodeText(v) => {
                postcard::to_io(v, out)?;
            }
            Self::CursorState(v) => {
                postcard::to_io(v, out)?;
            }
            Self::CursorImage(v) => {
                postcard::to_io(v, out)?;
            }
            Self::ClipboardSync(v) => {
                postcard::to_io(v, out)?;
            }
            Self::DisplayConfig(v) => {
                postcard::to_io(v, out)?;
            }
            Self::QualityConfig(v) => {
                postcard::to_io(v, out)?;
            }
            Self::MonitorList(v) => {
                postcard::to_io(v, out)?;
            }
            Self::SwitchMonitor(v) => {
                postcard::to_io(v, out)?;
            }
            Self::RequestMonitors(v) => {
                postcard::to_io(v, out)?;
            }
            Self::SystemAction(v) => {
                postcard::to_io(v, out)?;
            }
            Self::HostLockState(v) => {
                postcard::to_io(v, out)?;
            }
            Self::SessionModeConfig(v) => {
                postcard::to_io(v, out)?;
            }
        }
        Ok(())
    }

    /// Decodes a payload given a parsed `FrameHeader` and exact payload slice.
    pub fn decode_bytes(header: &FrameHeader, payload: &[u8]) -> Result<Self, ProtoError> {
        let max_len = header.frame_type.max_payload_len();
        if payload.len() > max_len {
            return Err(ProtoError::OversizedPayload {
                len: payload.len(),
                max: max_len,
            });
        }
        let decoded = match header.frame_type {
            FrameType::VideoConfig => {
                let mut cfg: VideoConfig = decode_exact_postcard(payload)?;
                cfg.is_dual_atlas = (header.flags & FLAG_VIDEO_CONFIG_DUAL_ATLAS) != 0;
                Self::VideoConfig(cfg)
            }
            FrameType::VideoFrame => Self::VideoFrame(VideoFrame {
                is_idr: (header.flags & FLAG_VIDEO_IDR) != 0,
                data: payload.to_vec(),
            }),
            FrameType::AudioConfig => Self::AudioConfig(decode_exact_postcard(payload)?),
            FrameType::AudioFrame => Self::AudioFrame(AudioFrame {
                data: payload.to_vec(),
            }),
            FrameType::AuthHello => {
                let mut hello: AuthHello = decode_exact_postcard(payload)?;
                hello.is_preview = (header.flags & FLAG_AUTH_HELLO_PREVIEW) != 0;
                hello.supports_aes256gcm = (header.flags & FLAG_AUTH_HELLO_AES256GCM) != 0;
                Self::AuthHello(hello)
            }
            FrameType::AuthChallenge => {
                let mut challenge: AuthChallenge = decode_exact_postcard(payload)?;
                challenge.use_aes256gcm = (header.flags & FLAG_AUTH_CHALLENGE_AES256GCM) != 0;
                Self::AuthChallenge(challenge)
            }
            FrameType::AuthConfirm => Self::AuthConfirm(decode_exact_postcard(payload)?),
            FrameType::AuthReject => Self::AuthReject(decode_exact_postcard(payload)?),
            FrameType::PairRequest => Self::PairRequest(decode_exact_postcard(payload)?),
            FrameType::PairResponse => Self::PairResponse(decode_exact_postcard(payload)?),
            FrameType::PingPong => {
                let wire: PingPongWire = decode_exact_postcard(payload)?;
                Self::PingPong(PingPong {
                    is_pong: (header.flags & FLAG_PING_PONG_IS_PONG) != 0,
                    timestamp_us: wire.timestamp_us,
                })
            }
            FrameType::MediaAck => Self::MediaAck(decode_exact_postcard(payload)?),
            FrameType::RequestIdr => Self::RequestIdr(decode_exact_postcard(payload)?),
            FrameType::LanCandidates => Self::LanCandidates(decode_exact_postcard(payload)?),
            FrameType::LanProbe => Self::LanProbe(decode_exact_postcard(payload)?),
            FrameType::LanProbeAck => Self::LanProbeAck(decode_exact_postcard(payload)?),
            FrameType::MouseMoveRel => Self::MouseMoveRel(decode_exact_postcard(payload)?),
            FrameType::MouseMoveAbs => Self::MouseMoveAbs(decode_exact_postcard(payload)?),
            FrameType::MouseButton => Self::MouseButton(decode_exact_postcard(payload)?),
            FrameType::MouseWheel => Self::MouseWheel(decode_exact_postcard(payload)?),
            FrameType::TouchEvent => Self::TouchEvent(decode_exact_postcard(payload)?),
            FrameType::KeyEvent => Self::KeyEvent(decode_exact_postcard(payload)?),
            FrameType::UnicodeText => Self::UnicodeText(decode_exact_postcard(payload)?),
            FrameType::CursorState => Self::CursorState(decode_exact_postcard(payload)?),
            FrameType::CursorImage => Self::CursorImage(decode_exact_postcard(payload)?),
            FrameType::ClipboardSync => Self::ClipboardSync(decode_exact_postcard(payload)?),
            FrameType::DisplayConfig => Self::DisplayConfig(decode_exact_postcard(payload)?),
            FrameType::QualityConfig => Self::QualityConfig(decode_exact_postcard(payload)?),
            FrameType::MonitorList => Self::MonitorList(decode_exact_postcard(payload)?),
            FrameType::SwitchMonitor => Self::SwitchMonitor(decode_exact_postcard(payload)?),
            FrameType::RequestMonitors => Self::RequestMonitors(decode_exact_postcard(payload)?),
            FrameType::SystemAction => Self::SystemAction(decode_exact_postcard(payload)?),
            FrameType::HostLockState => Self::HostLockState(decode_exact_postcard(payload)?),
            FrameType::SessionModeConfig => {
                Self::SessionModeConfig(decode_exact_postcard(payload)?)
            }
        };
        decoded.validate()?;
        Ok(decoded)
    }
}

impl Zeroize for FramePayload {
    fn zeroize(&mut self) {
        if let Self::SystemAction(action) = self {
            action.zeroize();
        }
    }
}

#[inline]
const fn postcard_varint_u64_len(mut n: u64) -> usize {
    let mut len = 1;
    while n >= 0x80 {
        n >>= 7;
        len += 1;
    }
    len
}

fn decode_exact_postcard<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, ProtoError> {
    let (val, rest) = postcard::take_from_bytes::<T>(bytes)?;
    if !rest.is_empty() {
        return Err(ProtoError::InvalidPayload(format!(
            "{} trailing bytes inside Postcard frame payload",
            rest.len()
        )));
    }
    Ok(val)
}

/// Complete decoded inner protocol frame (`20B FrameHeader || Payload`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: FrameHeader,
    pub payload: FramePayload,
}

impl Frame {
    /// Constructs a `Frame` with canonical `frame_type`, `flags`, `reserved = 0`, and `payload_length`.
    pub fn new(seq_id: u32, timestamp_us: u64, payload: FramePayload) -> Result<Self, ProtoError> {
        let len = payload.encoded_len()?;
        let payload_length =
            u32::try_from(len).map_err(|_| ProtoError::OversizedPayload {
                len,
                max: MAX_FRAME_PAYLOAD_LEN,
            })?;
        let header = FrameHeader {
            frame_type: payload.frame_type(),
            flags: payload.default_flags(),
            reserved: 0,
            seq_id,
            timestamp_us,
            payload_length,
        };
        Ok(Self { header, payload })
    }

    pub(crate) fn validated_plaintext_len(&self) -> Result<usize, ProtoError> {
        if self.header.frame_type != self.payload.frame_type() {
            return Err(ProtoError::InvalidPayload(
                "header frame_type does not match payload variant".into(),
            ));
        }
        let payload_len = self.payload.encoded_len()?;
        let _ = u32::try_from(payload_len).map_err(|_| ProtoError::OversizedPayload {
            len: payload_len,
            max: MAX_FRAME_PAYLOAD_LEN,
        })?;
        Ok(FRAME_HEADER_LEN + payload_len)
    }

    pub(crate) fn encode_plaintext_into(&self, out: &mut Vec<u8>) -> Result<(), ProtoError> {
        if self.header.frame_type != self.payload.frame_type() {
            return Err(ProtoError::InvalidPayload(
                "header frame_type does not match payload variant".into(),
            ));
        }
        let payload_len = self.payload.encoded_len()?;
        let mut header = self.header;
        header.flags = self.payload.default_flags();
        header.payload_length =
            u32::try_from(payload_len).map_err(|_| ProtoError::OversizedPayload {
                len: payload_len,
                max: MAX_FRAME_PAYLOAD_LEN,
            })?;

        out.reserve(FRAME_HEADER_LEN + payload_len);
        out.extend_from_slice(&header.to_bytes());
        self.payload.encode_into(out)
    }

    /// Encodes `[20B FrameHeader || Payload Bytes]`.
    pub fn encode_plaintext(&self) -> Result<Vec<u8>, ProtoError> {
        let total = self.validated_plaintext_len()?;
        let mut out = Vec::with_capacity(total);
        self.encode_plaintext_into(&mut out)?;
        Ok(out)
    }

    /// Decodes `[20B FrameHeader || Payload Bytes]` with strict length & bounds checks.
    pub fn decode_plaintext(buf: &[u8]) -> Result<Self, ProtoError> {
        let header = FrameHeader::decode(buf)?;
        let actual = buf.len() - FRAME_HEADER_LEN;
        if actual != header.payload_length as usize {
            return Err(ProtoError::PayloadLengthMismatch {
                header: header.payload_length,
                actual,
            });
        }
        let payload = FramePayload::decode_bytes(&header, &buf[FRAME_HEADER_LEN..])?;
        Ok(Self { header, payload })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::FramePayload::*;

    #[test]
    fn frame_payload_encoded_len_matches_encode_bytes_across_all_variants() {
        let samples: Vec<FramePayload> = vec![
            VideoConfig(super::VideoConfig {
                codec: VideoCodec::Hevc,
                width: 3840,
                height: 2160,
                fps: 120,
                extradata: vec![0xAA; 200],
                is_dual_atlas: true,
            }),
            VideoFrame(super::VideoFrame {
                is_idr: true,
                data: vec![0x55; 1024],
            }),
            AudioConfig(super::AudioConfig {
                codec: AudioCodec::Opus,
                sample_rate: 48_000,
                channels: 2,
            }),
            AudioFrame(super::AudioFrame {
                data: vec![0x77; 320],
            }),
            AuthHello(super::AuthHello {
                client_device_id: "dev-1".into(),
                client_id_pub: [1u8; 32],
                e_c_pub: [2u8; 32],
                nonce_c: [3u8; 32],
                capabilities: ClientCapabilities {
                    supported_codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
                    screen_width: 1920,
                    screen_height: 1080,
                    refresh_hz: 60,
                    dpi: 320,
                },
                sig_c: [4u8; 64],
                is_preview: true,
                supports_aes256gcm: false,
            }),
            AuthChallenge(super::AuthChallenge {
                e_h_pub: [5u8; 32],
                nonce_h: [6u8; 32],
                host_id_pub: [7u8; 32],
                mac_h: [8u8; 32],
                sig_h: [9u8; 64],
                use_aes256gcm: false,
            }),
            AuthConfirm(super::AuthConfirm { mac_c: [10u8; 32] }),
            AuthReject(super::AuthReject {
                code: AuthRejectCode::ProtocolError,
                reason: "bad".into(),
            }),
            PairRequest(super::PairRequest {
                client_device_id: "dev-2".into(),
                client_id_pub: [11u8; 32],
                device_name: "Pixel".into(),
                e_c_pub: [12u8; 32],
                nonce_c: [13u8; 32],
                proof_c: [14u8; 32],
                sig_c: [15u8; 64],
            }),
            PairResponse(super::PairResponse {
                accepted: true,
                host_id_pub: [16u8; 32],
                e_h_pub: [17u8; 32],
                nonce_h: [18u8; 32],
                proof_h: [19u8; 32],
                sig_h: [20u8; 64],
                reject_reason: Some("none".into()),
            }),
            PingPong(super::PingPong {
                is_pong: true,
                timestamp_us: 123_456_789_012,
            }),
            MediaAck(super::MediaAck {
                last_decoded_seq: 42,
                decode_ms: 8,
                recv_queue_depth: 2,
            }),
            RequestIdr(super::RequestIdr {
                reason: IdrReason::Recovery,
            }),
            LanCandidates(super::LanCandidates {
                addrs: vec!["192.168.1.10:5000".into()],
                probe_token: [21u8; 16],
            }),
            LanProbe(super::LanProbe {
                probe_nonce: 99,
                probe_token: [22u8; 16],
            }),
            LanProbeAck(super::LanProbeAck {
                probe_nonce: 99,
                probe_token: [23u8; 16],
            }),
            MouseMoveRel(super::MouseMoveRel { dx: -15, dy: 25 }),
            MouseMoveAbs(super::MouseMoveAbs { x: 32768, y: 1234 }),
            MouseButton(super::MouseButtonEvent {
                button: super::MouseButton::Left,
                pressed: true,
            }),
            MouseWheel(super::MouseWheel { dx: 0, dy: -120 }),
            TouchEvent(super::TouchEvent {
                points: vec![TouchPoint {
                    id: 1,
                    phase: TouchPhase::Move,
                    x: 1000,
                    y: 2000,
                }],
            }),
            KeyEvent(super::KeyEvent {
                scancode: 30,
                vk: 65,
                pressed: true,
                modifiers: 1,
            }),
            UnicodeText(super::UnicodeText {
                text: "hello 世界".into(),
            }),
            CursorState(super::CursorState {
                visible: true,
                x: 500,
                y: 600,
                cursor_hash: u64::MAX,
            }),
            CursorImage(super::CursorImage {
                cursor_hash: 0xDEADBEEF_CAFECAFE,
                width: 16,
                height: 16,
                hotspot_x: 4,
                hotspot_y: 8,
                rgba: vec![0xFF; 16 * 16 * 4],
            }),
            ClipboardSync(super::ClipboardSync {
                seq_hash: 0x1234_5678_9ABC_DEF0,
                text: "x".repeat(300),
            }),
            DisplayConfig(super::DisplayConfig {
                target_width: 2560,
                target_height: 1440,
                fps: 60,
                privacy_screen: true,
                virtual_display: false,
            }),
            QualityConfig(super::QualityConfig {
                max_bitrate_kbps: 30_000,
                min_bitrate_kbps: 1_500,
                prefer_codec: VideoCodec::Hevc,
            }),
            MonitorList(super::MonitorList {
                monitors: vec![MonitorInfo {
                    index: 0,
                    name: "Primary".into(),
                    left: 0,
                    top: 0,
                    width: 1920,
                    height: 1080,
                    is_primary: true,
                }],
                active_index: 0,
            }),
            SwitchMonitor(super::SwitchMonitor { monitor_index: 1 }),
            RequestMonitors(super::RequestMonitors {}),
            SystemAction(super::SystemAction::UnlockScreen {
                credential: "s3cr3t-pin".into(),
            }),
            HostLockState(super::HostLockState {
                locked: true,
                service_ready: true,
                status_hint: Some("ok".into()),
                uipi_blocked_seq: 3,
            }),
        ];

        assert_eq!(samples.len(), 33);
        for (idx, payload) in samples.into_iter().enumerate() {
            let expected = payload.encode_bytes().unwrap();
            let computed_len = payload.encoded_len().unwrap();
            assert_eq!(computed_len, expected.len(), "mismatch at variant {idx}");
            let frame = Frame::new(idx as u32 + 1, 999, payload).unwrap();
            assert_eq!(frame.header.payload_length as usize, expected.len());
            let pt = frame.encode_plaintext().unwrap();
            assert_eq!(pt.len(), FRAME_HEADER_LEN + expected.len());
            let decoded = Frame::decode_plaintext(&pt).unwrap();
            assert_eq!(decoded, frame);
        }
    }

    #[test]
    fn system_action_zeroize_clears_unlock_credential() {
        let mut action = crate::frame::SystemAction::UnlockScreen {
            credential: "TopSecret123!".to_string(),
        };
        action.zeroize();
        match action {
            crate::frame::SystemAction::UnlockScreen { credential } => {
                assert!(credential.is_empty());
            }
            _ => unreachable!(),
        }
    }
}
