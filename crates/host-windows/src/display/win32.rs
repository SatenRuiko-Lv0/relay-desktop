use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use core_proto::DisplayConfig;

use crate::display::{DisplayManager, DisplayState, PrivacyScreen};
use crate::error::HostError;

pub struct Win32DisplayManager {
    mock_mode: bool,
    baseline: DisplayState,
    #[cfg(windows)]
    baseline_devmode: Option<windows::Win32::Graphics::Gdi::DEVMODEW>,
    state: Mutex<DisplayState>,
    mode_changed: AtomicBool,
    restore_calls: AtomicU64,
    privacy: PrivacyScreen,
}

impl Win32DisplayManager {
    pub fn new(default_width: u16, default_height: u16, default_fps: u8, mock_mode: bool) -> Self {
        #[cfg(windows)]
        let (baseline, baseline_devmode) = if mock_mode {
            (
                DisplayState {
                    target_width: default_width.max(2),
                    target_height: default_height.max(2),
                    fps: default_fps.max(1),
                    privacy_screen: false,
                    virtual_display: false,
                },
                None,
            )
        } else {
            query_primary_display_or_default(default_width, default_height, default_fps, true)
        };

        #[cfg(not(windows))]
        let baseline = DisplayState {
            target_width: default_width.max(2),
            target_height: default_height.max(2),
            fps: default_fps.max(1),
            privacy_screen: false,
            virtual_display: false,
        };

        Self {
            mock_mode,
            baseline,
            #[cfg(windows)]
            baseline_devmode,
            state: Mutex::new(baseline),
            mode_changed: AtomicBool::new(false),
            restore_calls: AtomicU64::new(0),
            privacy: PrivacyScreen::new(mock_mode),
        }
    }

    /// Returns `true` if a physical Win32 display mode change is currently active and needs restore.
    pub fn mode_changed(&self) -> bool {
        self.mode_changed.load(Ordering::Acquire)
    }

    /// Returns how many times `restore()` actually invoked physical display mode restoration.
    pub fn restore_applied_count(&self) -> u64 {
        self.restore_calls.load(Ordering::Acquire)
    }

    /// Queries the current primary desktop resolution & refresh rate using Win32 `EnumDisplaySettingsW`.
    pub fn query_system_display() -> (u16, u16, u8) {
        #[cfg(windows)]
        {
            let (st, _) = query_primary_display_or_default(1920, 1080, 60, false);
            (st.target_width, st.target_height, st.fps)
        }
        #[cfg(not(windows))]
        {
            (1920, 1080, 60)
        }
    }

    pub fn baseline(&self) -> DisplayState {
        self.baseline
    }
}

impl DisplayManager for Win32DisplayManager {
    fn current(&self) -> DisplayState {
        let mut st = *self.state.lock().unwrap();
        st.privacy_screen = self.privacy.is_active();
        st
    }

    fn apply_config(&self, cfg: DisplayConfig) -> Result<DisplayState, HostError> {
        cfg.validate()?;

        let mut next = *self.state.lock().unwrap();
        if cfg.target_width > 0 && cfg.target_height > 0 {
            next.target_width = cfg.target_width;
            next.target_height = cfg.target_height;
        }
        if cfg.fps > 0 {
            next.fps = cfg.fps;
        }
        next.virtual_display = cfg.virtual_display;
        next.privacy_screen = cfg.privacy_screen;

        self.privacy.set_active(cfg.privacy_screen)?;

        #[cfg(windows)]
        if !self.mock_mode && !cfg.virtual_display && cfg.target_width > 0 && cfg.target_height > 0 {
            match apply_win32_display_mode(
                cfg.target_width,
                cfg.target_height,
                if cfg.fps > 0 { cfg.fps } else { next.fps },
            ) {
                Ok(()) => {
                    self.mode_changed.store(true, Ordering::Release);
                }
                Err(err) => {
                    tracing::debug!(%err, "ChangeDisplaySettingsExW mode not applied physically; using scaled capture/virtual mode");
                }
            }
        }
        #[cfg(windows)]
        if self.mock_mode
            && !cfg.virtual_display
            && cfg.target_width > 0
            && cfg.target_height > 0
            && (cfg.target_width != self.baseline.target_width
                || cfg.target_height != self.baseline.target_height)
        {
            self.mode_changed.store(true, Ordering::Release);
        }
        #[cfg(not(windows))]
        {
            if self.mock_mode
                && !cfg.virtual_display
                && cfg.target_width > 0
                && cfg.target_height > 0
                && (cfg.target_width != self.baseline.target_width
                    || cfg.target_height != self.baseline.target_height)
            {
                self.mode_changed.store(true, Ordering::Release);
            }
        }

        *self.state.lock().unwrap() = next;
        Ok(next)
    }

    fn restore(&self) -> Result<(), HostError> {
        self.privacy.hide()?;
        if self.mode_changed.swap(false, Ordering::AcqRel) {
            self.restore_calls.fetch_add(1, Ordering::AcqRel);
            #[cfg(windows)]
            if !self.mock_mode {
                if let Some(ref dm) = self.baseline_devmode {
                    let _ = restore_win32_display_mode(dm);
                }
            }
        }
        let mut cur = self.state.lock().unwrap();
        *cur = self.baseline;
        Ok(())
    }
}

impl Drop for Win32DisplayManager {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Resolves initial streaming FPS from the user/daemon requested FPS and monitor refresh rate.
///
/// Always honors an explicit non-zero `requested_fps` instead of blindly inheriting high-refresh
/// panel rates (such as 144Hz/240Hz gaming laptop panels) that exceed H.264 encoder limits.
pub(crate) fn resolve_initial_stream_fps(monitor_hz: u32, requested_fps: u8) -> u8 {
    if requested_fps > 0 {
        requested_fps
    } else if (2..=120).contains(&monitor_hz) {
        monitor_hz as u8
    } else if monitor_hz > 120 {
        120
    } else {
        60
    }
}

#[cfg(windows)]
fn query_primary_display_or_default(
    fallback_w: u16,
    fallback_h: u16,
    fallback_fps: u8,
    respect_requested_fps: bool,
) -> (DisplayState, Option<windows::Win32::Graphics::Gdi::DEVMODEW>) {
    use windows::Win32::Graphics::Gdi::{
        EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS,
    };

    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let ok = unsafe { EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &mut dm).as_bool() };
    if ok && dm.dmPelsWidth > 0 && dm.dmPelsHeight > 0 {
        let w = ((dm.dmPelsWidth.min(u16::MAX as u32) as u16) & !1).max(2);
        let h = ((dm.dmPelsHeight.min(u16::MAX as u32) as u16) & !1).max(2);
        let fps = if respect_requested_fps {
            resolve_initial_stream_fps(dm.dmDisplayFrequency, fallback_fps)
        } else if (2..=240).contains(&dm.dmDisplayFrequency) {
            dm.dmDisplayFrequency as u8
        } else {
            fallback_fps.max(1)
        };
        (
            DisplayState {
                target_width: w,
                target_height: h,
                fps,
                privacy_screen: false,
                virtual_display: false,
            },
            Some(dm),
        )
    } else {
        (
            DisplayState {
                target_width: (fallback_w.max(2) & !1).max(2),
                target_height: (fallback_h.max(2) & !1).max(2),
                fps: fallback_fps.max(1),
                privacy_screen: false,
                virtual_display: false,
            },
            None,
        )
    }
}

#[cfg(windows)]
fn apply_win32_display_mode(width: u16, height: u16, fps: u8) -> Result<(), HostError> {
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_TEST, DEVMODEW,
        DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH,
        ENUM_CURRENT_SETTINGS,
    };

    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe {
        if !EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &mut dm).as_bool() {
            return Err(HostError::Display("EnumDisplaySettingsW failed".into()));
        }
        dm.dmPelsWidth = width as u32;
        dm.dmPelsHeight = height as u32;
        dm.dmDisplayFrequency = fps as u32;
        dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;

        let test_res = ChangeDisplaySettingsExW(None, Some(&dm), None, CDS_TEST, None);
        if test_res != DISP_CHANGE_SUCCESSFUL {
            return Err(HostError::Display(format!(
                "CDS_TEST rejected {width}x{height}@{fps}Hz (code={})",
                test_res.0
            )));
        }
        let apply_res = ChangeDisplaySettingsExW(None, Some(&dm), None, Default::default(), None);
        if apply_res != DISP_CHANGE_SUCCESSFUL {
            return Err(HostError::Display(format!(
                "ChangeDisplaySettingsExW failed (code={})",
                apply_res.0
            )));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn restore_win32_display_mode(
    dm: &windows::Win32::Graphics::Gdi::DEVMODEW,
) -> Result<(), HostError> {
    use windows::Win32::Graphics::Gdi::{ChangeDisplaySettingsExW, DISP_CHANGE_SUCCESSFUL};
    unsafe {
        let res = ChangeDisplaySettingsExW(None, Some(dm), None, Default::default(), None);
        if res != DISP_CHANGE_SUCCESSFUL {
            return Err(HostError::Display(format!(
                "restore ChangeDisplaySettingsExW failed (code={})",
                res.0
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_manager_validates_applies_and_restores_on_disconnect() {
        let mgr = Win32DisplayManager::new(1920, 1080, 60, true);
        let orig = mgr.current();
        assert_eq!(orig.target_width, 1920);
        assert!(!orig.privacy_screen);

        let updated = mgr
            .apply_config(DisplayConfig {
                target_width: 1440,
                target_height: 3120,
                fps: 120,
                privacy_screen: true,
                virtual_display: true,
            })
            .unwrap();
        assert!(updated.privacy_screen);
        assert!(updated.virtual_display);
        assert_eq!(updated.target_width, 1440);

        mgr.restore().unwrap();
        assert_eq!(mgr.current(), orig);

        // Invalid dimensions (1x0) rejected
        assert!(mgr
            .apply_config(DisplayConfig {
                target_width: 1280,
                target_height: 0,
                fps: 60,
                privacy_screen: false,
                virtual_display: false,
            })
            .is_err());
    }

    #[test]
    fn resolve_initial_stream_fps_honors_configured_fps_on_240hz_panels() {
        assert_eq!(resolve_initial_stream_fps(240, 30), 30);
        assert_eq!(resolve_initial_stream_fps(240, 60), 60);
        assert_eq!(resolve_initial_stream_fps(144, 120), 120);
        assert_eq!(resolve_initial_stream_fps(240, 0), 120);
        assert_eq!(resolve_initial_stream_fps(60, 0), 60);
        assert_eq!(resolve_initial_stream_fps(1, 0), 60);
    }

    #[test]
    fn restore_skips_physical_mode_reset_when_mode_unchanged() {
        let mgr = Win32DisplayManager::new(1920, 1080, 60, true);
        assert!(!mgr.mode_changed());
        assert_eq!(mgr.restore_applied_count(), 0);

        // Disconnect without ever changing display mode -> no-op restore.
        mgr.restore().unwrap();
        assert_eq!(mgr.restore_applied_count(), 0);

        // Virtual display or identical baseline resolution -> still no physical mode change.
        mgr.apply_config(DisplayConfig {
            target_width: 1280,
            target_height: 720,
            fps: 60,
            privacy_screen: true,
            virtual_display: true,
        })
        .unwrap();
        assert!(!mgr.mode_changed());
        mgr.restore().unwrap();
        assert_eq!(mgr.restore_applied_count(), 0);
        assert!(!mgr.current().privacy_screen);

        mgr.apply_config(DisplayConfig {
            target_width: 1920,
            target_height: 1080,
            fps: 60,
            privacy_screen: false,
            virtual_display: false,
        })
        .unwrap();
        assert!(!mgr.mode_changed());
        mgr.restore().unwrap();
        assert_eq!(mgr.restore_applied_count(), 0);

        // Non-virtual resolution change marks mode_changed and restores exactly once.
        mgr.apply_config(DisplayConfig {
            target_width: 1280,
            target_height: 720,
            fps: 60,
            privacy_screen: false,
            virtual_display: false,
        })
        .unwrap();
        assert!(mgr.mode_changed());
        mgr.restore().unwrap();
        assert!(!mgr.mode_changed());
        assert_eq!(mgr.restore_applied_count(), 1);
        mgr.restore().unwrap();
        assert_eq!(mgr.restore_applied_count(), 1);
    }
}
