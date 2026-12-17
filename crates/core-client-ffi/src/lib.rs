//! UniFFI bindings and synchronous/callback bridge over `core-client`.

uniffi::setup_scaffolding!();

pub mod bridge;
pub mod controller;
pub mod error;
pub mod pairing;
pub mod types;

pub use bridge::SessionListener;
pub use controller::SessionController;
pub use error::{FfiAuthRejectCode, FfiError};
pub use pairing::{parse_pairing_bundle, parse_relay_config, parse_transport_mode};
pub use types::{
    FfiAudioCodec, FfiAudioConfig, FfiAudioFrame, FfiClientCapabilities, FfiCursorImage,
    FfiCursorState, FfiDisplayConfig, FfiHostLockState, FfiIdrReason, FfiMonitorInfo,
    FfiMonitorList, FfiMouseButton, FfiOnlineHost, FfiPairedHost, FfiPairingBundle,
    FfiQualityConfig, FfiRelayConfig, FfiSavedRelayConfig, FfiSessionState, FfiSessionStats,
    FfiSystemAction, FfiTouchPhase, FfiTouchPoint, FfiTransportKind, FfiTransportMode,
    FfiVideoCodec, FfiVideoConfig, FfiVideoFrame,
};
