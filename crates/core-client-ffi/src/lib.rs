//! UniFFI bindings and synchronous/callback bridge over `core-client`.

uniffi::setup_scaffolding!();

pub mod bridge;
pub mod controller;
pub mod direct_pull;
pub mod error;
pub mod host_controller;
pub mod pairing;
pub mod types;

pub use bridge::{DirectoryWatcherListener, SessionListener};
pub use controller::SessionController;
pub use error::{FfiAuthRejectCode, FfiError};
pub use host_controller::{AndroidHostController, HostEventListener};
pub use pairing::{parse_pairing_bundle, parse_relay_config, parse_transport_mode};
pub use types::{
    FfiAudioCodec, FfiAudioConfig, FfiAudioFrame, FfiClientCapabilities, FfiCursorImage,
    FfiCursorState, FfiDirectPathKind, FfiDisplayConfig, FfiFecMode, FfiGeoPolicyMode,
    FfiHostLockState, FfiHostPreview, FfiHostScreenState, FfiIdrReason, FfiMonitorInfo,
    FfiMonitorList, FfiMouseButton, FfiOnlineHost, FfiPairedHost, FfiPairingBundle,
    FfiQualityConfig, FfiRelayConfig, FfiRelayGeoPolicyStatus, FfiSavedRelayConfig,
    FfiSessionState, FfiSessionStats, FfiSystemAction, FfiTouchPhase, FfiTouchPoint,
    FfiTransportKind, FfiTransportMode, FfiVideoCodec, FfiVideoConfig, FfiVideoFrame,
    FfiVpsRegion,
};
