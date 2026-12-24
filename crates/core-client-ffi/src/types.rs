use core_client::{
    ClientCredential, GeoPolicyMode, HostPreviewFrame, HostScreenState, OnlineHostEntry,
    RelayGeoPolicyStatus, SessionState, SessionStats, VpsRegion,
};
use core_proto::{
    AudioCodec, AudioConfig, ClientCapabilities, CursorImage, CursorState, DisplayConfig, FecMode,
    HostLockState, IdrReason, MonitorInfo, MonitorList, MouseButton, PairingBundle, QualityConfig,
    RelayEndpointConfig, SessionMode, SessionModeConfig, SystemAction, TouchPhase, TouchPoint,
    VideoCodec, VideoConfig,
};
use core_transport::{DirectPathKind, TransportKind, TransportMode};

use crate::error::{FfiAuthRejectCode, FfiError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, uniffi::Enum)]
pub enum FfiFecMode {
    #[default]
    Auto,
    Always,
    Off,
}

impl From<FecMode> for FfiFecMode {
    fn from(value: FecMode) -> Self {
        match value {
            FecMode::Auto => Self::Auto,
            FecMode::Always => Self::Always,
            FecMode::Off => Self::Off,
        }
    }
}

impl From<FfiFecMode> for FecMode {
    fn from(value: FfiFecMode) -> Self {
        match value {
            FfiFecMode::Auto => Self::Auto,
            FfiFecMode::Always => Self::Always,
            FfiFecMode::Off => Self::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, uniffi::Enum)]
pub enum FfiTransportMode {
    #[default]
    Auto,
    ForceWss,
    ForceQuic,
    TcpRelay,
    NoiseUdp,
}

impl From<TransportMode> for FfiTransportMode {
    fn from(value: TransportMode) -> Self {
        match value {
            TransportMode::Auto => Self::Auto,
            TransportMode::ForceWss => Self::ForceWss,
            TransportMode::ForceQuic => Self::ForceQuic,
            TransportMode::TcpRelay => Self::TcpRelay,
            TransportMode::NoiseUdp => Self::NoiseUdp,
        }
    }
}

impl From<FfiTransportMode> for TransportMode {
    fn from(value: FfiTransportMode) -> Self {
        match value {
            FfiTransportMode::Auto => Self::Auto,
            FfiTransportMode::ForceWss => Self::ForceWss,
            FfiTransportMode::ForceQuic => Self::ForceQuic,
            FfiTransportMode::TcpRelay => Self::TcpRelay,
            FfiTransportMode::NoiseUdp => Self::NoiseUdp,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, uniffi::Enum)]
pub enum FfiDirectPathKind {
    #[default]
    None,
    LanDirect,
    P2pIpv6,
    P2pIpv4,
}

impl From<DirectPathKind> for FfiDirectPathKind {
    fn from(value: DirectPathKind) -> Self {
        match value {
            DirectPathKind::None => Self::None,
            DirectPathKind::LanDirect => Self::LanDirect,
            DirectPathKind::P2pIpv6 => Self::P2pIpv6,
            DirectPathKind::P2pIpv4 => Self::P2pIpv4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiTransportKind {
    Wss,
    Quic,
    TcpRelay,
    NoiseUdp,
    WssLanDirect,
    QuicLanDirect,
    TcpLanDirect,
    NoiseUdpLanDirect,
    Mock,
}

impl From<TransportKind> for FfiTransportKind {
    fn from(value: TransportKind) -> Self {
        match value {
            TransportKind::Wss => Self::Wss,
            TransportKind::Quic => Self::Quic,
            TransportKind::TcpRelay => Self::TcpRelay,
            TransportKind::NoiseUdp => Self::NoiseUdp,
            TransportKind::WssLanDirect => Self::WssLanDirect,
            TransportKind::QuicLanDirect => Self::QuicLanDirect,
            TransportKind::TcpLanDirect => Self::TcpLanDirect,
            TransportKind::NoiseUdpLanDirect => Self::NoiseUdpLanDirect,
            TransportKind::Mock => Self::Mock,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiVideoCodec {
    H264,
    Hevc,
    Av1,
}

impl From<VideoCodec> for FfiVideoCodec {
    fn from(value: VideoCodec) -> Self {
        match value {
            VideoCodec::H264 => Self::H264,
            VideoCodec::Hevc => Self::Hevc,
            VideoCodec::Av1 => Self::Av1,
        }
    }
}

impl From<FfiVideoCodec> for VideoCodec {
    fn from(value: FfiVideoCodec) -> Self {
        match value {
            FfiVideoCodec::H264 => Self::H264,
            FfiVideoCodec::Hevc => Self::Hevc,
            FfiVideoCodec::Av1 => Self::Av1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAudioCodec {
    Opus,
}

impl From<AudioCodec> for FfiAudioCodec {
    fn from(value: AudioCodec) -> Self {
        match value {
            AudioCodec::Opus => Self::Opus,
        }
    }
}

impl From<FfiAudioCodec> for AudioCodec {
    fn from(value: FfiAudioCodec) -> Self {
        match value {
            FfiAudioCodec::Opus => Self::Opus,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiIdrReason {
    Initial,
    DecodeError,
    PacketLoss,
    SurfaceRecreated,
    Recovery,
}

impl From<IdrReason> for FfiIdrReason {
    fn from(value: IdrReason) -> Self {
        match value {
            IdrReason::Initial => Self::Initial,
            IdrReason::DecodeError => Self::DecodeError,
            IdrReason::PacketLoss => Self::PacketLoss,
            IdrReason::SurfaceRecreated => Self::SurfaceRecreated,
            IdrReason::Recovery => Self::Recovery,
        }
    }
}

impl From<FfiIdrReason> for IdrReason {
    fn from(value: FfiIdrReason) -> Self {
        match value {
            FfiIdrReason::Initial => Self::Initial,
            FfiIdrReason::DecodeError => Self::DecodeError,
            FfiIdrReason::PacketLoss => Self::PacketLoss,
            FfiIdrReason::SurfaceRecreated => Self::SurfaceRecreated,
            FfiIdrReason::Recovery => Self::Recovery,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiMouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl From<FfiMouseButton> for MouseButton {
    fn from(value: FfiMouseButton) -> Self {
        match value {
            FfiMouseButton::Left => Self::Left,
            FfiMouseButton::Right => Self::Right,
            FfiMouseButton::Middle => Self::Middle,
            FfiMouseButton::X1 => Self::X1,
            FfiMouseButton::X2 => Self::X2,
        }
    }
}

impl From<MouseButton> for FfiMouseButton {
    fn from(value: MouseButton) -> Self {
        match value {
            MouseButton::Left => Self::Left,
            MouseButton::Right => Self::Right,
            MouseButton::Middle => Self::Middle,
            MouseButton::X1 => Self::X1,
            MouseButton::X2 => Self::X2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiTouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

impl From<FfiTouchPhase> for TouchPhase {
    fn from(value: FfiTouchPhase) -> Self {
        match value {
            FfiTouchPhase::Down => Self::Down,
            FfiTouchPhase::Move => Self::Move,
            FfiTouchPhase::Up => Self::Up,
            FfiTouchPhase::Cancel => Self::Cancel,
        }
    }
}

impl From<TouchPhase> for FfiTouchPhase {
    fn from(value: TouchPhase) -> Self {
        match value {
            TouchPhase::Down => Self::Down,
            TouchPhase::Move => Self::Move,
            TouchPhase::Up => Self::Up,
            TouchPhase::Cancel => Self::Cancel,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSessionState {
    Disconnected,
    Connecting,
    WaitingForPeer,
    Authenticating,
    Pairing,
    Connected { transport: FfiTransportKind },
    Reconnecting { attempt: u32, next_retry_ms: u64 },
    AuthRejected { code: FfiAuthRejectCode, reason: String },
    Replaced,
    Failed { reason: String },
}

impl From<SessionState> for FfiSessionState {
    fn from(value: SessionState) -> Self {
        match value {
            SessionState::Disconnected => Self::Disconnected,
            SessionState::Connecting => Self::Connecting,
            SessionState::WaitingForPeer => Self::WaitingForPeer,
            SessionState::Authenticating => Self::Authenticating,
            SessionState::Pairing => Self::Pairing,
            SessionState::Connected { transport } => Self::Connected {
                transport: transport.into(),
            },
            SessionState::Reconnecting {
                attempt,
                next_retry_ms,
            } => Self::Reconnecting {
                attempt,
                next_retry_ms,
            },
            SessionState::AuthRejected { code, reason } => Self::AuthRejected {
                code: code.into(),
                reason,
            },
            SessionState::Replaced => Self::Replaced,
            SessionState::Failed { reason } => Self::Failed { reason },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiRelayConfig {
    pub wss_url: String,
    pub quic_addr: Option<String>,
    pub relay_token: String,
    pub tls_sha256: Option<Vec<u8>>,
    pub allow_insecure_local: bool,
    pub noise_pub: Option<Vec<u8>>,
}

impl From<RelayEndpointConfig> for FfiRelayConfig {
    fn from(value: RelayEndpointConfig) -> Self {
        Self {
            wss_url: value.wss_url,
            quic_addr: value.quic_addr,
            relay_token: value.relay_token,
            tls_sha256: value.tls_sha256.map(|sha| sha.to_vec()),
            allow_insecure_local: value.allow_insecure_local,
            noise_pub: value.noise_pub.map(|pk| pk.to_vec()),
        }
    }
}

impl TryFrom<FfiRelayConfig> for RelayEndpointConfig {
    type Error = FfiError;

    fn try_from(value: FfiRelayConfig) -> Result<Self, Self::Error> {
        let tls_sha256 = match value.tls_sha256 {
            Some(bytes) => {
                if bytes.len() != 32 {
                    return Err(FfiError::InvalidInput {
                        reason: format!("tls_sha256 must be 32 bytes, got {}", bytes.len()),
                    });
                }
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&bytes);
                Some(arr)
            }
            None => None,
        };
        let noise_pub = match value.noise_pub {
            Some(bytes) => {
                if bytes.len() != 32 {
                    return Err(FfiError::InvalidInput {
                        reason: format!("noise_pub must be 32 bytes, got {}", bytes.len()),
                    });
                }
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&bytes);
                Some(arr)
            }
            None => None,
        };
        let cfg = RelayEndpointConfig {
            wss_url: value.wss_url,
            quic_addr: value.quic_addr,
            relay_token: value.relay_token,
            tls_sha256,
            allow_insecure_local: value.allow_insecure_local,
            noise_pub,
        };
        cfg.validate()?;
        Ok(cfg)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPairingBundle {
    pub room_id: String,
    pub pairing_code: String,
    pub host_id_pub: Vec<u8>,
    pub relay_config: FfiRelayConfig,
}

impl From<PairingBundle> for FfiPairingBundle {
    fn from(value: PairingBundle) -> Self {
        Self {
            room_id: value.room_id,
            pairing_code: value.pairing_code,
            host_id_pub: value.host_id_pub.to_vec(),
            relay_config: value.relay_config.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiPairedHost {
    pub room_id: String,
    pub host_id_pub: Vec<u8>,
    pub relay_config: FfiRelayConfig,
    pub paired_at_sec: u64,
}

impl From<ClientCredential> for FfiPairedHost {
    fn from(value: ClientCredential) -> Self {
        Self {
            room_id: value.room_id.clone(),
            host_id_pub: value.host_id_pub.to_vec(),
            relay_config: value.relay_config.clone().into(),
            paired_at_sec: value.paired_at_sec,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, uniffi::Enum)]
pub enum FfiHostScreenState {
    #[default]
    Unknown,
    Active,
    Locked,
    ScreenOff,
    PrivacyBlackout,
}

impl From<HostScreenState> for FfiHostScreenState {
    fn from(value: HostScreenState) -> Self {
        match value {
            HostScreenState::Unknown => Self::Unknown,
            HostScreenState::Active => Self::Active,
            HostScreenState::Locked => Self::Locked,
            HostScreenState::ScreenOff => Self::ScreenOff,
            HostScreenState::PrivacyBlackout => Self::PrivacyBlackout,
        }
    }
}

impl From<FfiHostScreenState> for HostScreenState {
    fn from(value: FfiHostScreenState) -> Self {
        match value {
            FfiHostScreenState::Unknown => Self::Unknown,
            FfiHostScreenState::Active => Self::Active,
            FfiHostScreenState::Locked => Self::Locked,
            FfiHostScreenState::ScreenOff => Self::ScreenOff,
            FfiHostScreenState::PrivacyBlackout => Self::PrivacyBlackout,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiHostPreview {
    pub room_id: String,
    pub screen_state: FfiHostScreenState,
    pub locked: bool,
    pub width: u16,
    pub height: u16,
    pub captured_at_ms: u64,
    pub jpeg_bytes: Vec<u8>,
}

impl From<HostPreviewFrame> for FfiHostPreview {
    fn from(value: HostPreviewFrame) -> Self {
        Self {
            room_id: value.room_id,
            screen_state: value.screen_state.into(),
            locked: value.locked,
            width: value.width,
            height: value.height,
            captured_at_ms: value.captured_at_ms,
            jpeg_bytes: value.jpeg_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiOnlineHost {
    pub room_id: String,
    pub host_name: String,
    pub host_id_pub_hex: String,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub in_session: bool,
    pub active_client_name: Option<String>,
    pub online_since_ms: u64,
    pub locked: bool,
    pub screen_state: FfiHostScreenState,
    pub platform: String,
}

impl From<OnlineHostEntry> for FfiOnlineHost {
    fn from(value: OnlineHostEntry) -> Self {
        Self {
            room_id: value.room_id,
            host_name: value.host_name,
            host_id_pub_hex: value.host_id_pub_hex,
            width: value.width,
            height: value.height,
            fps: value.fps,
            in_session: value.in_session,
            active_client_name: value.active_client_name,
            online_since_ms: value.online_since_ms,
            locked: value.locked,
            screen_state: value.screen_state.into(),
            platform: value.platform.as_str().to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiSavedRelayConfig {
    pub uri: String,
    pub addr: String,
    pub key_uri: Option<String>,
    pub config: FfiRelayConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiClientCapabilities {
    pub supported_codecs: Vec<FfiVideoCodec>,
    pub screen_width: u16,
    pub screen_height: u16,
    pub refresh_hz: u8,
    pub dpi: u16,
}

impl TryFrom<FfiClientCapabilities> for ClientCapabilities {
    type Error = FfiError;

    fn try_from(value: FfiClientCapabilities) -> Result<Self, Self::Error> {
        let caps = Self {
            supported_codecs: value.supported_codecs.into_iter().map(Into::into).collect(),
            screen_width: value.screen_width,
            screen_height: value.screen_height,
            refresh_hz: value.refresh_hz,
            dpi: value.dpi,
        };
        caps.validate()?;
        Ok(caps)
    }
}

impl From<ClientCapabilities> for FfiClientCapabilities {
    fn from(value: ClientCapabilities) -> Self {
        Self {
            supported_codecs: value.supported_codecs.into_iter().map(Into::into).collect(),
            screen_width: value.screen_width,
            screen_height: value.screen_height,
            refresh_hz: value.refresh_hz,
            dpi: value.dpi,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiVideoConfig {
    pub codec: FfiVideoCodec,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub extradata: Vec<u8>,
}

impl From<VideoConfig> for FfiVideoConfig {
    fn from(value: VideoConfig) -> Self {
        Self {
            codec: value.codec.into(),
            width: value.width,
            height: value.height,
            fps: value.fps,
            extradata: value.extradata,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiVideoFrame {
    pub seq_id: u32,
    pub timestamp_us: u64,
    pub is_idr: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAudioConfig {
    pub codec: FfiAudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
}

impl From<AudioConfig> for FfiAudioConfig {
    fn from(value: AudioConfig) -> Self {
        Self {
            codec: value.codec.into(),
            sample_rate: value.sample_rate,
            channels: value.channels,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAudioFrame {
    pub seq_id: u32,
    pub timestamp_us: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiCursorState {
    pub visible: bool,
    pub x: u16,
    pub y: u16,
    pub cursor_hash: u64,
}

impl From<CursorState> for FfiCursorState {
    fn from(value: CursorState) -> Self {
        Self {
            visible: value.visible,
            x: value.x,
            y: value.y,
            cursor_hash: value.cursor_hash,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiCursorImage {
    pub cursor_hash: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

impl From<CursorImage> for FfiCursorImage {
    fn from(value: CursorImage) -> Self {
        Self {
            cursor_hash: value.cursor_hash,
            width: value.width,
            height: value.height,
            hotspot_x: value.hotspot_x,
            hotspot_y: value.hotspot_y,
            rgba: value.rgba,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiTouchPoint {
    pub id: u32,
    pub phase: FfiTouchPhase,
    pub x: u16,
    pub y: u16,
}

impl From<FfiTouchPoint> for TouchPoint {
    fn from(value: FfiTouchPoint) -> Self {
        Self {
            id: value.id,
            phase: value.phase.into(),
            x: value.x,
            y: value.y,
        }
    }
}

impl From<TouchPoint> for FfiTouchPoint {
    fn from(value: TouchPoint) -> Self {
        Self {
            id: value.id,
            phase: value.phase.into(),
            x: value.x,
            y: value.y,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiDisplayConfig {
    pub target_width: u16,
    pub target_height: u16,
    pub fps: u8,
    pub privacy_screen: bool,
    pub virtual_display: bool,
}

impl TryFrom<FfiDisplayConfig> for DisplayConfig {
    type Error = FfiError;

    fn try_from(value: FfiDisplayConfig) -> Result<Self, Self::Error> {
        let cfg = Self {
            target_width: value.target_width,
            target_height: value.target_height,
            fps: value.fps,
            privacy_screen: value.privacy_screen,
            virtual_display: value.virtual_display,
        };
        cfg.validate()?;
        Ok(cfg)
    }
}

impl From<DisplayConfig> for FfiDisplayConfig {
    fn from(value: DisplayConfig) -> Self {
        Self {
            target_width: value.target_width,
            target_height: value.target_height,
            fps: value.fps,
            privacy_screen: value.privacy_screen,
            virtual_display: value.virtual_display,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiMonitorInfo {
    pub index: u32,
    pub name: String,
    pub left: i32,
    pub top: i32,
    pub width: u16,
    pub height: u16,
    pub is_primary: bool,
}

impl From<MonitorInfo> for FfiMonitorInfo {
    fn from(value: MonitorInfo) -> Self {
        Self {
            index: value.index,
            name: value.name,
            left: value.left,
            top: value.top,
            width: value.width,
            height: value.height,
            is_primary: value.is_primary,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, uniffi::Record)]
pub struct FfiMonitorList {
    pub monitors: Vec<FfiMonitorInfo>,
    pub active_index: u32,
}

impl From<MonitorList> for FfiMonitorList {
    fn from(value: MonitorList) -> Self {
        Self {
            monitors: value.monitors.into_iter().map(Into::into).collect(),
            active_index: value.active_index,
        }
    }
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSystemAction {
    LockScreen,
    Restart,
    Shutdown,
    QueryLockState,
    UnlockScreen { credential: String },
}

impl std::fmt::Debug for FfiSystemAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LockScreen => f.write_str("FfiSystemAction::LockScreen"),
            Self::Restart => f.write_str("FfiSystemAction::Restart"),
            Self::Shutdown => f.write_str("FfiSystemAction::Shutdown"),
            Self::QueryLockState => f.write_str("FfiSystemAction::QueryLockState"),
            Self::UnlockScreen { .. } => f.write_str("FfiSystemAction::UnlockScreen([REDACTED])"),
        }
    }
}

impl TryFrom<FfiSystemAction> for SystemAction {
    type Error = FfiError;

    fn try_from(value: FfiSystemAction) -> Result<Self, Self::Error> {
        let action = match value {
            FfiSystemAction::LockScreen => Self::LockScreen,
            FfiSystemAction::Restart => Self::Restart,
            FfiSystemAction::Shutdown => Self::Shutdown,
            FfiSystemAction::QueryLockState => Self::QueryLockState,
            FfiSystemAction::UnlockScreen { credential } => Self::UnlockScreen { credential },
        };
        action.validate()?;
        Ok(action)
    }
}

impl From<SystemAction> for FfiSystemAction {
    fn from(value: SystemAction) -> Self {
        match value {
            SystemAction::LockScreen => Self::LockScreen,
            SystemAction::Restart => Self::Restart,
            SystemAction::Shutdown => Self::Shutdown,
            SystemAction::QueryLockState => Self::QueryLockState,
            SystemAction::UnlockScreen { credential } => Self::UnlockScreen { credential },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, uniffi::Record)]
pub struct FfiHostLockState {
    pub locked: bool,
    pub service_ready: bool,
    pub status_hint: Option<String>,
    pub uipi_blocked_seq: u32,
}

impl From<HostLockState> for FfiHostLockState {
    fn from(value: HostLockState) -> Self {
        Self {
            locked: value.locked,
            service_ready: value.service_ready,
            status_hint: value.status_hint,
            uipi_blocked_seq: value.uipi_blocked_seq,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiQualityConfig {
    pub max_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub prefer_codec: FfiVideoCodec,
}

impl TryFrom<FfiQualityConfig> for QualityConfig {
    type Error = FfiError;

    fn try_from(value: FfiQualityConfig) -> Result<Self, Self::Error> {
        let cfg = Self {
            max_bitrate_kbps: value.max_bitrate_kbps,
            min_bitrate_kbps: value.min_bitrate_kbps,
            prefer_codec: value.prefer_codec.into(),
        };
        cfg.validate()?;
        Ok(cfg)
    }
}

impl From<QualityConfig> for FfiQualityConfig {
    fn from(value: QualityConfig) -> Self {
        Self {
            max_bitrate_kbps: value.max_bitrate_kbps,
            min_bitrate_kbps: value.min_bitrate_kbps,
            prefer_codec: value.prefer_codec.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, uniffi::Enum)]
pub enum FfiGeoPolicyMode {
    #[default]
    Auto,
    BlockCn,
    BlockNonCn,
    AllowAll,
}

impl From<GeoPolicyMode> for FfiGeoPolicyMode {
    fn from(value: GeoPolicyMode) -> Self {
        match value {
            GeoPolicyMode::Auto => Self::Auto,
            GeoPolicyMode::BlockCn => Self::BlockCn,
            GeoPolicyMode::BlockNonCn => Self::BlockNonCn,
            GeoPolicyMode::AllowAll => Self::AllowAll,
        }
    }
}

impl From<FfiGeoPolicyMode> for GeoPolicyMode {
    fn from(value: FfiGeoPolicyMode) -> Self {
        match value {
            FfiGeoPolicyMode::Auto => Self::Auto,
            FfiGeoPolicyMode::BlockCn => Self::BlockCn,
            FfiGeoPolicyMode::BlockNonCn => Self::BlockNonCn,
            FfiGeoPolicyMode::AllowAll => Self::AllowAll,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiVpsRegion {
    Cn,
    Overseas,
    Local,
}

impl From<VpsRegion> for FfiVpsRegion {
    fn from(value: VpsRegion) -> Self {
        match value {
            VpsRegion::Cn => Self::Cn,
            VpsRegion::Overseas => Self::Overseas,
            VpsRegion::Local => Self::Local,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiRelayGeoPolicyStatus {
    pub configured: FfiGeoPolicyMode,
    pub effective: FfiGeoPolicyMode,
    pub vps_region: FfiVpsRegion,
    pub blocked_count: u64,
    pub cn_v4_ranges: u64,
    pub cn_v6_ranges: u64,
}

impl From<RelayGeoPolicyStatus> for FfiRelayGeoPolicyStatus {
    fn from(value: RelayGeoPolicyStatus) -> Self {
        Self {
            configured: value.configured.into(),
            effective: value.effective.into(),
            vps_region: value.vps_region.into(),
            blocked_count: value.blocked_count,
            cn_v4_ranges: value.cn_v4_ranges,
            cn_v6_ranges: value.cn_v6_ranges,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, uniffi::Record)]
pub struct FfiSessionStats {
    pub ewma_rtt_ms: f64,
    pub last_rtt_ms: u64,
    pub min_rtt_ms: u64,
    pub active_transport: Option<FfiTransportKind>,
    pub direct_path: FfiDirectPathKind,
    pub direct_control_active: bool,
    pub rx_bitrate_kbps: u32,
    pub rx_fps: f64,
    pub rx_video_frames: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub reconnect_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, uniffi::Enum)]
pub enum FfiSessionMode {
    #[default]
    Interactive,
    Preview,
}

impl From<SessionMode> for FfiSessionMode {
    fn from(value: SessionMode) -> Self {
        match value {
            SessionMode::Interactive => Self::Interactive,
            SessionMode::Preview => Self::Preview,
        }
    }
}

impl From<FfiSessionMode> for SessionMode {
    fn from(value: FfiSessionMode) -> Self {
        match value {
            FfiSessionMode::Interactive => Self::Interactive,
            FfiSessionMode::Preview => Self::Preview,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FfiSessionModeConfig {
    pub mode: FfiSessionMode,
    pub max_bitrate_kbps: u32,
    pub target_fps: u8,
    pub composite_dual_monitor: bool,
    pub target_monitor_index: u32,
}

impl From<SessionModeConfig> for FfiSessionModeConfig {
    fn from(value: SessionModeConfig) -> Self {
        Self {
            mode: value.mode.into(),
            max_bitrate_kbps: value.max_bitrate_kbps,
            target_fps: value.target_fps,
            composite_dual_monitor: value.composite_dual_monitor,
            target_monitor_index: value.target_monitor_index,
        }
    }
}

impl From<FfiSessionModeConfig> for SessionModeConfig {
    fn from(value: FfiSessionModeConfig) -> Self {
        Self {
            mode: value.mode.into(),
            max_bitrate_kbps: value.max_bitrate_kbps,
            target_fps: value.target_fps,
            composite_dual_monitor: value.composite_dual_monitor,
            target_monitor_index: value.target_monitor_index,
        }
    }
}

impl FfiSessionStats {
    pub fn from_raw(raw: &SessionStats, rx_bitrate_kbps: u32, rx_fps: f64) -> Self {
        Self {
            ewma_rtt_ms: raw.ewma_rtt_ms,
            last_rtt_ms: raw.last_rtt_ms,
            min_rtt_ms: raw.min_rtt_ms,
            active_transport: raw.active_transport.map(Into::into),
            direct_path: raw.direct_path.into(),
            direct_control_active: raw.direct_control_active,
            rx_bitrate_kbps,
            rx_fps,
            rx_video_frames: raw.rx_video_frames,
            rx_bytes: raw.rx_bytes,
            tx_bytes: raw.tx_bytes,
            reconnect_count: raw.reconnect_count,
        }
    }
}
