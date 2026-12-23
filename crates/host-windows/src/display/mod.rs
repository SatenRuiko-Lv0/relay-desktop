pub mod privacy;
pub mod win32;

use core_proto::DisplayConfig;
use serde::{Deserialize, Serialize};

use crate::error::HostError;

pub use privacy::PrivacyScreen;
pub use win32::Win32DisplayManager;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayState {
    pub target_width: u16,
    pub target_height: u16,
    pub fps: u8,
    pub privacy_screen: bool,
    pub virtual_display: bool,
}

impl DisplayState {
    pub fn from_config(cfg: DisplayConfig) -> Self {
        Self {
            target_width: cfg.target_width,
            target_height: cfg.target_height,
            fps: cfg.fps,
            privacy_screen: cfg.privacy_screen,
            virtual_display: cfg.virtual_display,
        }
    }
}

/// Manages host display resolution/refresh rate, virtual display fallback, and capture-safe privacy blackout.
pub trait DisplayManager: Send + Sync {
    fn current(&self) -> DisplayState;
    fn apply_config(&self, cfg: DisplayConfig) -> Result<DisplayState, HostError>;
    fn restore(&self) -> Result<(), HostError>;
    fn set_active_monitor_device(&self, _device_name: Option<String>) {}
    /// Returns the active physical monitor's native refresh rate in Hz when known.
    /// Mock/headless managers return `None` so callers fall back to configured host FPS.
    fn active_monitor_refresh_hz(&self) -> Option<u8> {
        None
    }
}
