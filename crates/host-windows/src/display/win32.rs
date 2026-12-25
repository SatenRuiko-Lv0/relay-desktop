use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use core_proto::DisplayConfig;

use crate::display::{DisplayManager, DisplayState, PrivacyScreen};
use crate::error::HostError;

/// Returns `true` iff `apply_config` should invoke a physical Win32 display mode change (`WIN-06`).
///
/// Stream resolution tiers (`1080p`, `720p`, `跟随被控端`), streaming-FPS changes, privacy-screen
/// toggles, and virtual-display requests are all handled cleanly in the GPU encoder scaler
/// (`GpuBgraToNv12`) without mutating the physical Windows desktop resolution via
/// `ChangeDisplaySettingsExW` (which scrambles desktop icons, stretches 16:9 onto 16:10 panels,
/// disrupts multi-monitor geometry, and blocks DWM/DXGI for 1.5-3s).
pub fn should_change_physical_mode(
    _virtual_display: bool,
    _target_width: u16,
    _target_height: u16,
    _current_phys_width: u16,
    _current_phys_height: u16,
) -> bool {
    false
}

pub(crate) fn resolve_target_dimensions(
    current: (u16, u16),
    baseline: (u16, u16),
    live_monitor: Option<(u16, u16)>,
    requested: (u16, u16),
) -> (u16, u16) {
    match requested {
        (w, h) if w > 0 && h > 0 => (w, h),
        (0, 0) => live_monitor.unwrap_or(baseline),
        _ => current,
    }
}

pub struct Win32DisplayManager {
    mock_mode: bool,
    baseline: DisplayState,
    op_lock: Mutex<()>,
    #[cfg(windows)]
    changed_devmodes: Mutex<Vec<(Option<String>, windows::Win32::Graphics::Gdi::DEVMODEW)>>,
    active_device_name: Mutex<Option<String>>,
    state: Mutex<DisplayState>,
    mode_changed: AtomicBool,
    restore_calls: AtomicU64,
    privacy: PrivacyScreen,
}

impl Win32DisplayManager {
    pub fn new(default_width: u16, default_height: u16, default_fps: u8, mock_mode: bool) -> Self {
        #[cfg(windows)]
        let (baseline, _baseline_devmode) = if mock_mode {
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
            op_lock: Mutex::new(()),
            #[cfg(windows)]
            changed_devmodes: Mutex::new(Vec::new()),
            active_device_name: Mutex::new(None),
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
        let mut st = *self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.privacy_screen = self.privacy.is_active();
        st
    }

    fn set_active_monitor_device(&self, device_name: Option<String>) {
        *self
            .active_device_name
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = device_name;
    }

    fn active_monitor_refresh_hz(&self) -> Option<u8> {
        if self.mock_mode {
            return None;
        }
        #[cfg(windows)]
        {
            let active_dev = self
                .active_device_name
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let dm = query_device_devmode(active_dev.as_deref()).ok()?;
            if (2..=240).contains(&dm.dmDisplayFrequency) {
                Some(dm.dmDisplayFrequency as u8)
            } else {
                None
            }
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    fn apply_config(&self, cfg: DisplayConfig) -> Result<DisplayState, HostError> {
        cfg.validate()?;
        // Serialize apply_config vs restore so self.state cannot be overwritten out of order
        // across privacy.set_active() / display mode calls.
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());

        #[cfg(windows)]
        let (active_dev, cur_dm) = if !self.mock_mode {
            let dev = self
                .active_device_name
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let dm = query_device_devmode(dev.as_deref()).ok();
            (dev, dm)
        } else {
            (None, None)
        };
        #[cfg(windows)]
        let live_dims = cur_dm.as_ref().map(|dm| {
            let phys_w = ((dm.dmPelsWidth.min(u16::MAX as u32) as u16) & !1).max(2);
            let phys_h = ((dm.dmPelsHeight.min(u16::MAX as u32) as u16) & !1).max(2);
            (phys_w, phys_h)
        });
        #[cfg(not(windows))]
        let live_dims: Option<(u16, u16)> = None;

        let mut next = *self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (tw, th) = resolve_target_dimensions(
            (next.target_width, next.target_height),
            (self.baseline.target_width, self.baseline.target_height),
            live_dims,
            (cfg.target_width, cfg.target_height),
        );
        next.target_width = tw;
        next.target_height = th;
        if cfg.fps > 0 {
            next.fps = cfg.fps;
        }
        next.virtual_display = cfg.virtual_display;
        next.privacy_screen = cfg.privacy_screen;

        // WIN-06 & WIN-08: Apply any needed physical display resolution change FIRST (without
        // overwriting dmDisplayFrequency on high-Hz panels) before creating/updating the privacy
        // overlay so the blackout window covers the updated virtual desktop bounds.
        let mut physical_mode_updated = false;
        #[cfg(windows)]
        if !self.mock_mode {
            if let (Some(cur_dm), Some((phys_w, phys_h))) = (cur_dm, live_dims) {
                if should_change_physical_mode(
                    cfg.virtual_display,
                    cfg.target_width,
                    cfg.target_height,
                    phys_w,
                    phys_h,
                ) {
                    match apply_win32_display_mode(
                        active_dev.as_deref(),
                        cfg.target_width,
                        cfg.target_height,
                    ) {
                        Ok(()) => {
                            let mut saved = self
                                .changed_devmodes
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if !saved.iter().any(|(d, _)| d == &active_dev) {
                                saved.push((active_dev, cur_dm));
                            }
                            self.mode_changed.store(true, Ordering::Release);
                            physical_mode_updated = true;
                        }
                        Err(err) => {
                            tracing::debug!(%err, "ChangeDisplaySettingsExW mode not applied physically; using scaled capture/virtual mode");
                        }
                    }
                }
            }
        }
        if self.mock_mode
            && should_change_physical_mode(
                cfg.virtual_display,
                cfg.target_width,
                cfg.target_height,
                self.baseline.target_width,
                self.baseline.target_height,
            )
        {
            self.mode_changed.store(true, Ordering::Release);
            physical_mode_updated = true;
        }

        let was_privacy = self.privacy.is_active();
        self.privacy.set_active(cfg.privacy_screen)?;
        if was_privacy && cfg.privacy_screen && physical_mode_updated {
            self.privacy.refresh_bounds();
        }

        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = next;
        Ok(next)
    }

    fn restore(&self) -> Result<(), HostError> {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.privacy.hide()?;
        if self.mode_changed.swap(false, Ordering::AcqRel) {
            self.restore_calls.fetch_add(1, Ordering::AcqRel);
            #[cfg(windows)]
            if !self.mock_mode {
                let saved: Vec<_> = {
                    let mut guard = self
                        .changed_devmodes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    guard.drain(..).collect()
                };
                for (dev, dm) in saved {
                    let _ = restore_win32_display_mode(dev.as_deref(), &dm);
                }
            }
        }
        let mut cur = self.state.lock().unwrap_or_else(|e| e.into_inner());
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
fn device_name_wide(device_name: Option<&str>) -> Option<Vec<u16>> {
    device_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.encode_utf16().chain(std::iter::once(0)).collect())
}

#[cfg(windows)]
fn query_device_devmode(
    device_name: Option<&str>,
) -> Result<windows::Win32::Graphics::Gdi::DEVMODEW, HostError> {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS,
    };

    let wide = device_name_wide(device_name);
    let dev_ptr = wide
        .as_ref()
        .map(|w| PCWSTR(w.as_ptr()))
        .unwrap_or(PCWSTR::null());

    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let ok = unsafe { EnumDisplaySettingsW(dev_ptr, ENUM_CURRENT_SETTINGS, &mut dm).as_bool() };
    if ok {
        Ok(dm)
    } else {
        Err(HostError::Display("EnumDisplaySettingsW failed".into()))
    }
}

#[cfg(windows)]
fn apply_win32_display_mode(
    device_name: Option<&str>,
    width: u16,
    height: u16,
) -> Result<(), HostError> {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, CDS_TEST, DISP_CHANGE_SUCCESSFUL, DM_PELSHEIGHT, DM_PELSWIDTH,
    };

    let mut dm = query_device_devmode(device_name)?;
    let wide = device_name_wide(device_name);
    let dev_ptr = wide
        .as_ref()
        .map(|w| PCWSTR(w.as_ptr()))
        .unwrap_or(PCWSTR::null());

    // WIN-06: Only change resolution dimensions; NEVER overwrite dmDisplayFrequency with
    // streaming FPS so 144Hz/240Hz physical panels keep their native refresh rate.
    dm.dmPelsWidth = width as u32;
    dm.dmPelsHeight = height as u32;
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;

    unsafe {
        let test_res = ChangeDisplaySettingsExW(dev_ptr, Some(&dm), None, CDS_TEST, None);
        if test_res != DISP_CHANGE_SUCCESSFUL {
            return Err(HostError::Display(format!(
                "CDS_TEST rejected {width}x{height} (code={})",
                test_res.0
            )));
        }
        let apply_res =
            ChangeDisplaySettingsExW(dev_ptr, Some(&dm), None, Default::default(), None);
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
    device_name: Option<&str>,
    dm: &windows::Win32::Graphics::Gdi::DEVMODEW,
) -> Result<(), HostError> {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{ChangeDisplaySettingsExW, DISP_CHANGE_SUCCESSFUL};
    let wide = device_name_wide(device_name);
    let dev_ptr = wide
        .as_ref()
        .map(|w| PCWSTR(w.as_ptr()))
        .unwrap_or(PCWSTR::null());
    unsafe {
        let res = ChangeDisplaySettingsExW(dev_ptr, Some(dm), None, Default::default(), None);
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

        // Stream resolution changes (e.g. 1920x1080 -> 1280x720) scale purely in GPU encoder
        // without mutating the physical desktop mode, and `0x0` restores native baseline target.
        let scaled = mgr
            .apply_config(DisplayConfig {
                target_width: 1280,
                target_height: 720,
                fps: 60,
                privacy_screen: false,
                virtual_display: false,
            })
            .unwrap();
        assert_eq!((scaled.target_width, scaled.target_height), (1280, 720));
        assert!(!mgr.mode_changed());

        let follow_native = mgr
            .apply_config(DisplayConfig {
                target_width: 0,
                target_height: 0,
                fps: 60,
                privacy_screen: false,
                virtual_display: false,
            })
            .unwrap();
        assert_eq!(
            (follow_native.target_width, follow_native.target_height),
            (1920, 1080)
        );
        mgr.restore().unwrap();
        assert!(!mgr.mode_changed());
        assert_eq!(mgr.restore_applied_count(), 0);
    }

    #[test]
    fn resolve_target_dimensions_prefers_live_monitor_for_zero_zero() {
        assert_eq!(
            resolve_target_dimensions((1280, 720), (1920, 1080), Some((2560, 1440)), (0, 0)),
            (2560, 1440)
        );
        assert_eq!(
            resolve_target_dimensions((1280, 720), (1920, 1080), None, (0, 0)),
            (1920, 1080)
        );
        assert_eq!(
            resolve_target_dimensions((1280, 720), (1920, 1080), Some((2560, 1440)), (1600, 900)),
            (1600, 900)
        );
    }

    #[test]
    fn apply_config_and_restore_keep_state_consistent_under_concurrency() {
        use std::sync::Arc;

        let mgr = Arc::new(Win32DisplayManager::new(1920, 1080, 60, true));
        let mut handles = Vec::new();
        for i in 0..4 {
            let m = Arc::clone(&mgr);
            handles.push(std::thread::spawn(move || {
                for j in 0..50 {
                    if (i + j) % 2 == 0 {
                        let _ = m.apply_config(DisplayConfig {
                            target_width: 1280,
                            target_height: 720,
                            fps: 30,
                            privacy_screen: true,
                            virtual_display: false,
                        });
                    } else {
                        let _ = m.restore();
                    }
                    let snap = m.current();
                    assert!(
                        (snap.target_width, snap.target_height) == (1920, 1080)
                            || (snap.target_width, snap.target_height) == (1280, 720)
                    );
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        mgr.restore().unwrap();
        assert_eq!(mgr.current(), mgr.baseline());
        assert!(!mgr.current().privacy_screen);
    }
}
