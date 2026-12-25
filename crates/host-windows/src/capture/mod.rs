pub mod dxgi;
pub mod mock;
pub mod wgc;

use std::sync::Arc;

use core_proto::frame::{MAX_MONITORS, MAX_MONITOR_NAME_LEN, MAX_VIDEO_DIM};
use core_proto::MonitorInfo;

use crate::config::CaptureMode;
use crate::error::HostError;
use crate::pipeline::hash_frame_bytes;

pub use dxgi::DxgiCapturer;
pub use mock::MockCapturer;
pub use wgc::WgcCapturer;

/// Virtual-desktop pixel rectangle of the actively captured display (in physical pixels,
/// matching `IDXGIOutput::GetDesc().DesktopCoordinates` / `MONITORINFO::rcMonitor`).
///
/// Storing the exact captured display bounds prevents multi-monitor coordinate offset when
/// secondary displays exist to the left, right, above, or below the captured screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureBounds {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl CaptureBounds {
    pub fn from_rect(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            width: (right - left).max(2),
            height: (bottom - top).max(2),
        }
    }

    pub fn from_dimensions(width: u16, height: u16) -> Self {
        Self {
            left: 0,
            top: 0,
            width: (width as i32).max(2),
            height: (height as i32).max(2),
        }
    }

    /// Queries the primary monitor's physical dimensions `(0, 0, SM_CXSCREEN, SM_CYSCREEN)` on
    /// Windows (always starts at `(0, 0)`), or `(0, 0, 1920, 1080)` on non-Windows.
    pub fn primary_default() -> Self {
        #[cfg(windows)]
        {
            use windows::Win32::UI::WindowsAndMessaging::{
                GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
            };
            unsafe {
                let w = GetSystemMetrics(SM_CXSCREEN).max(2);
                let h = GetSystemMetrics(SM_CYSCREEN).max(2);
                Self {
                    left: 0,
                    top: 0,
                    width: w,
                    height: h,
                }
            }
        }
        #[cfg(not(windows))]
        {
            Self {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
            }
        }
    }

    /// Maps client normalized `[0..=65535]` coordinates into exact physical pixel coordinates
    /// inside this captured monitor.
    pub fn normalized_to_pixel(self, x: u16, y: u16) -> (i32, i32) {
        let w = self.width.max(2) as i64;
        let h = self.height.max(2) as i64;
        let px = self.left + ((x as i64 * (w - 1) + 32767) / 65535) as i32;
        let py = self.top + ((y as i64 * (h - 1) + 32767) / 65535) as i32;
        (px, py)
    }

    /// Maps a physical virtual-desktop pixel `(px, py)` back into `[0..=65535]` coordinates
    /// relative to this captured monitor (clamped to `[0, 65535]`).
    pub fn pixel_to_normalized(self, px: i32, py: i32) -> (u16, u16) {
        let w = self.width.max(2) as i64;
        let h = self.height.max(2) as i64;
        let nx = (((px - self.left) as i64 * 65535 + (w - 1) / 2) / (w - 1)).clamp(0, 65535) as u16;
        let ny = (((py - self.top) as i64 * 65535 + (h - 1) / 2) / (h - 1)).clamp(0, 65535) as u16;
        (nx, ny)
    }

    /// Converts a physical virtual-desktop pixel `(px, py)` into Windows `SendInput`
    /// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` coordinates `(0..=65535)` with exact
    /// pixel-center rounding (`+0.5`), matching Sunshine & RustDesk's Win32 mouse mapping.
    pub fn pixel_to_virtual_desktop_abs(
        px: i32,
        py: i32,
        vx: i32,
        vy: i32,
        vw: i32,
        vh: i32,
    ) -> (i32, i32) {
        let safe_w = vw.max(1) as f64;
        let safe_h = vh.max(1) as f64;
        let dx = ((((px - vx) as f64 + 0.5) * 65536.0) / safe_w).floor() as i32;
        let dy = ((((py - vy) as f64 + 0.5) * 65536.0) / safe_h).floor() as i32;
        (dx.clamp(0, 65535), dy.clamp(0, 65535))
    }

    /// End-to-end mapping from client normalized `(x, y)` on the captured monitor into Windows
    /// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` coordinates across virtual screen
    /// `(vx, vy, vw, vh)`.
    pub fn normalized_to_virtual_desktop_abs(
        self,
        x: u16,
        y: u16,
        vx: i32,
        vy: i32,
        vw: i32,
        vh: i32,
    ) -> (i32, i32) {
        let (px, py) = self.normalized_to_pixel(x, y);
        Self::pixel_to_virtual_desktop_abs(px, py, vx, vy, vw, vh)
    }

    /// Converts a signed virtual-desktop pixel `(px, py)` into Windows 10/11
    /// `InjectSyntheticPointerInput` 0-based virtual-screen coordinates `(px - vx, py - vy)`,
    /// matching Apollo's `display_base.cpp` (`offset_x -= GetSystemMetrics(SM_XVIRTUALSCREEN)`).
    ///
    /// Windows internally offsets `InjectSyntheticPointerInput` coordinates by
    /// `(SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN)`, so any dual-monitor layout with a secondary
    /// monitor to the left (`vx < 0`) or above (`vy < 0`) shifts touches unless `(vx, vy)` is
    /// subtracted here.
    pub fn pixel_to_synthetic_pointer(px: i32, py: i32, vx: i32, vy: i32) -> (i32, i32) {
        (px.saturating_sub(vx), py.saturating_sub(vy))
    }
}

/// GPU-resident D3D11 BGRA8 texture produced by `DxgiCapturer` when zero-copy capture is active.
#[cfg(windows)]
#[derive(Clone)]
pub struct GpuCapturedSurface {
    pub device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    pub texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pub adapter_luid: i64,
    pub width: u16,
    pub height: u16,
}

#[cfg(windows)]
impl std::fmt::Debug for GpuCapturedSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuCapturedSurface")
            .field("adapter_luid", &self.adapter_luid)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

// SAFETY: `device` is created with `ID3D11Multithread::SetMultithreadProtected(true)` and
// ring slots are only recycled when `Arc::strong_count == 1`.
#[cfg(windows)]
unsafe impl Send for GpuCapturedSurface {}
#[cfg(windows)]
unsafe impl Sync for GpuCapturedSurface {}

/// Captured raw BGRA8 desktop frame backed by reference-counted `Arc<Vec<u8>>` so static-frame
/// cache cloning is O(1) zero-copy instead of copying 16+ MB per frame, or by a GPU-resident
/// [`GpuCapturedSurface`] when pure D3D11 zero-copy capture is active.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub seq: u64,
    pub timestamp_us: u64,
    pub width: u16,
    pub height: u16,
    pub stride: usize,
    pub bgra: Arc<Vec<u8>>,
    #[cfg(windows)]
    pub gpu_surface: Option<Arc<GpuCapturedSurface>>,
    pub dirty: bool,
    pub frame_hash: u64,
    pub is_dual_atlas: bool,
}

impl CapturedFrame {
    /// Validates frame dimensions (even, non-zero) and buffer bounds (skipped for GPU-only frames).
    pub fn validate(&self) -> Result<(), HostError> {
        if self.width == 0 || self.height == 0 {
            return Err(HostError::Capture(format!(
                "invalid frame dimensions {}x{} (must be > 0)",
                self.width, self.height
            )));
        }
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            return Err(HostError::Capture(format!(
                "frame dimensions {}x{} must be even for NV12 encoding",
                self.width, self.height
            )));
        }
        #[cfg(windows)]
        if self.gpu_surface.is_some() && self.bgra.is_empty() {
            return Ok(());
        }
        let min_stride = (self.width as usize) * 4;
        if self.stride < min_stride {
            return Err(HostError::Capture(format!(
                "frame stride {} < width*4 ({min_stride})",
                self.stride
            )));
        }
        let required = self
            .stride
            .checked_mul(self.height as usize)
            .ok_or_else(|| HostError::Capture("frame buffer size overflow".into()))?;
        if self.bgra.len() < required {
            return Err(HostError::Capture(format!(
                "frame buffer size {} < required {required}",
                self.bgra.len()
            )));
        }
        Ok(())
    }

    /// Returns CPU-accessible BGRA bytes, performing an on-demand staging readback only when
    /// a frame is GPU-resident and a consumer requires system memory (e.g. SW MFT fallback).
    pub fn ensure_cpu_bgra(&self) -> Result<Arc<Vec<u8>>, HostError> {
        if !self.bgra.is_empty() {
            return Ok(Arc::clone(&self.bgra));
        }
        #[cfg(windows)]
        if let Some(ref gpu) = self.gpu_surface {
            use windows::Win32::Graphics::Direct3D11::{
                D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
            };
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
            };
            unsafe {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: gpu.width as u32,
                    Height: gpu.height as u32,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging = None;
                gpu.device
                    .CreateTexture2D(&desc, None, Some(&mut staging))
                    .map_err(|e| {
                        HostError::Capture(format!("ensure_cpu_bgra staging failed: {e}"))
                    })?;
                let staging = staging.ok_or_else(|| {
                    HostError::Capture("ensure_cpu_bgra staging returned None".into())
                })?;
                let ctx = gpu.device.GetImmediateContext().map_err(|e| {
                    HostError::Capture(format!("ensure_cpu_bgra GetImmediateContext: {e}"))
                })?;
                let src_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: gpu.width as u32,
                    bottom: gpu.height as u32,
                    back: 1,
                };
                ctx.CopySubresourceRegion(&staging, 0, 0, 0, 0, &gpu.texture, 0, Some(&src_box));
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| HostError::Capture(format!("ensure_cpu_bgra Map failed: {e}")))?;
                let w = gpu.width as usize;
                let h = gpu.height as usize;
                let dst_stride = w * 4;
                let src_stride = mapped.RowPitch as usize;
                let src_ptr = mapped.pData as *const u8;
                let mut out = vec![0u8; dst_stride * h];
                for y in 0..h {
                    let row = std::slice::from_raw_parts(src_ptr.add(y * src_stride), dst_stride);
                    out[y * dst_stride..(y + 1) * dst_stride].copy_from_slice(row);
                }
                ctx.Unmap(&staging, 0);
                return Ok(Arc::new(out));
            }
        }
        Err(HostError::Capture(
            "CapturedFrame has neither CPU BGRA buffer nor GPU surface".into(),
        ))
    }

    pub fn compute_hash(bgra: &[u8]) -> u64 {
        hash_frame_bytes(bgra)
    }
}

/// Abstract screen capturer producing BGRA8 frames.
pub trait ScreenCapturer: Send {
    fn name(&self) -> &'static str;
    fn dimensions(&self) -> (u16, u16);
    fn fps(&self) -> u8;
    fn capture_bounds(&self) -> CaptureBounds {
        let (w, h) = self.dimensions();
        CaptureBounds::from_dimensions(w, h)
    }
    fn capture_next(&mut self) -> Result<Option<CapturedFrame>, HostError>;
    fn set_target_mode(&mut self, _width: u16, _height: u16, _fps: u8) -> Result<(), HostError> {
        Ok(())
    }
    fn set_static_mode(&mut self, _static_mode: bool) {}
    fn set_zero_copy_gpu(&mut self, _enabled: bool) {}
}

/// Normalizes and sorts raw monitor descriptors deterministically:
/// primary monitor is ALWAYS assigned `index = 0`, followed by remaining monitors sorted by
/// `(left, top, name)`, clamped to `MAX_MONITORS`.
pub fn normalize_and_sort_monitors(
    mut entries: Vec<(String, i32, i32, i32, i32, bool)>,
) -> Vec<MonitorInfo> {
    entries.sort_by(|a, b| {
        b.5.cmp(&a.5)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    entries
        .into_iter()
        .take(MAX_MONITORS)
        .enumerate()
        .map(|(idx, (raw_name, left, top, right, bottom, is_primary))| {
            let w = ((right - left).clamp(2, MAX_VIDEO_DIM as i32) as u16) & !1;
            let h = ((bottom - top).clamp(2, MAX_VIDEO_DIM as i32) as u16) & !1;
            let trimmed = raw_name.trim();
            let is_generic = trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("generic pnp monitor")
                || trimmed.eq_ignore_ascii_case("generic non-pnp monitor")
                || trimmed.eq_ignore_ascii_case("generic monitor")
                || trimmed == "通用即插即用监视器"
                || trimmed == "通用非即插即用监视器";
            let mut name = if is_generic {
                format!("显示器 {}", idx + 1)
            } else {
                trimmed.to_owned()
            };
            while name.len() > MAX_MONITOR_NAME_LEN {
                name.pop();
            }
            if name.is_empty() {
                name = format!("显示器 {}", idx + 1);
            }
            MonitorInfo {
                index: idx as u32,
                name,
                left,
                top,
                width: w.max(2),
                height: h.max(2),
                is_primary,
            }
        })
        .collect()
}

#[cfg(windows)]
#[derive(Debug, Clone)]
pub(crate) struct Win32MonitorEntry {
    pub info: MonitorInfo,
    pub hmonitor: windows::Win32::Graphics::Gdi::HMONITOR,
    pub device_name: String,
}

#[cfg(windows)]
pub(crate) fn enumerate_win32_monitors() -> Vec<Win32MonitorEntry> {
    use windows::core::{BOOL, PCWSTR};
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, DISPLAY_DEVICEW, HDC, HMONITOR,
        MONITORINFO, MONITORINFOEXW,
    };

    const MONITORINFOF_PRIMARY_FLAG: u32 = 1;

    struct RawMonitor {
        hmonitor: HMONITOR,
        device_name: String,
        friendly_name: String,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        is_primary: bool,
    }

    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _lprect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let out = &mut *(lparam.0 as *mut Vec<RawMonitor>);
        let mut mi = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            szDevice: [0u16; 32],
        };
        if GetMonitorInfoW(hmonitor, (&mut mi as *mut MONITORINFOEXW).cast::<MONITORINFO>())
            .as_bool()
        {
            let dev_end = mi
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(mi.szDevice.len());
            let device_name = String::from_utf16_lossy(&mi.szDevice[..dev_end]);

            let mut dd = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            let friendly_name =
                if EnumDisplayDevicesW(PCWSTR(mi.szDevice.as_ptr()), 0, &mut dd, 0).as_bool() {
                    let end = dd
                        .DeviceString
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(dd.DeviceString.len());
                    String::from_utf16_lossy(&dd.DeviceString[..end])
                } else {
                    String::new()
                };

            let rc = mi.monitorInfo.rcMonitor;
            let is_primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY_FLAG) != 0;
            out.push(RawMonitor {
                hmonitor,
                device_name,
                friendly_name,
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
                is_primary,
            });
        }
        BOOL(1)
    }

    let mut raw: Vec<RawMonitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM(&mut raw as *mut Vec<RawMonitor> as isize),
        );
    }

    let sorted = normalize_and_sort_monitors(
        raw.iter()
            .map(|r| {
                (
                    r.friendly_name.clone(),
                    r.left,
                    r.top,
                    r.right,
                    r.bottom,
                    r.is_primary,
                )
            })
            .collect(),
    );
    let mut used = vec![false; raw.len()];
    sorted
        .into_iter()
        .filter_map(|info| {
            let pos = raw.iter().enumerate().position(|(i, r)| {
                !used[i]
                    && r.left == info.left
                    && r.top == info.top
                    && r.is_primary == info.is_primary
            })?;
            used[pos] = true;
            Some(Win32MonitorEntry {
                info,
                hmonitor: raw[pos].hmonitor,
                device_name: raw[pos].device_name.clone(),
            })
        })
        .collect()
}

/// Resolves the Win32 GDI device name (e.g. `\\.\DISPLAY2`) for `monitor_index`, if available.
pub fn monitor_device_name(monitor_index: u32) -> Option<String> {
    #[cfg(windows)]
    {
        enumerate_win32_monitors()
            .into_iter()
            .find(|e| e.info.index == monitor_index)
            .map(|e| e.device_name)
    }
    #[cfg(not(windows))]
    {
        let _ = monitor_index;
        None
    }
}

/// Enumerates attached OS displays ordered with the primary display at `index = 0`, followed by
/// secondary displays sorted by virtual-desktop position `(left, top)`.
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    #[cfg(windows)]
    {
        let list: Vec<MonitorInfo> = enumerate_win32_monitors()
            .into_iter()
            .map(|e| e.info)
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    let b = CaptureBounds::primary_default();
    vec![MonitorInfo {
        index: 0,
        name: "显示器 1".to_owned(),
        left: b.left,
        top: b.top,
        width: ((b.width.clamp(2, MAX_VIDEO_DIM as i32) as u16) & !1).max(2),
        height: ((b.height.clamp(2, MAX_VIDEO_DIM as i32) as u16) & !1).max(2),
        is_primary: true,
    }]
}

/// Auto-selecting capturer that prefers DXGI Desktop Duplication, falls back cleanly
/// to Windows.Graphics.Capture on `AccessDenied` / unsupported desktop states, and
/// periodically probes DXGI recovery when running in `CaptureMode::Auto` (`WIN-03`).
pub struct AutoCapturer {
    inner: Box<dyn ScreenCapturer>,
    mode: CaptureMode,
    monitor_index: u32,
    allow_mock_fallback: bool,
    last_dxgi_probe: Option<std::time::Instant>,
    dxgi_fast_probe_until: Option<std::time::Instant>,
}

const WGC_TO_DXGI_RECOVERY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const WGC_TO_DXGI_FAST_RECOVERY_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(200);
const WGC_TO_DXGI_FAST_RECOVERY_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

fn dxgi_probe_interval_for(
    fast_until: Option<std::time::Instant>,
    now: std::time::Instant,
) -> std::time::Duration {
    if fast_until.is_some_and(|until| now < until) {
        WGC_TO_DXGI_FAST_RECOVERY_INTERVAL
    } else {
        WGC_TO_DXGI_RECOVERY_INTERVAL
    }
}

impl AutoCapturer {
    pub fn new(width: u16, height: u16, fps: u8, mode: CaptureMode) -> Result<Self, HostError> {
        Self::new_for_monitor(width, height, fps, mode, 0)
    }

    pub fn new_mock_with_options(
        width: u16,
        height: u16,
        fps: u8,
        bounds: CaptureBounds,
        monitor_index: u32,
        timeout_after_first: bool,
    ) -> Result<Self, HostError> {
        let mut mock = MockCapturer::new(width, height, fps)?;
        mock.set_capture_bounds(bounds);
        mock.set_monitor_tag(monitor_index);
        mock.set_timeout_after_first(timeout_after_first);
        Ok(Self {
            inner: Box::new(mock),
            mode: CaptureMode::Mock,
            monitor_index,
            allow_mock_fallback: true,
            last_dxgi_probe: None,
            dxgi_fast_probe_until: None,
        })
    }

    pub fn new_for_monitor(
        width: u16,
        height: u16,
        fps: u8,
        mode: CaptureMode,
        monitor_index: u32,
    ) -> Result<Self, HostError> {
        match mode {
            CaptureMode::Mock => {
                let mut mock = MockCapturer::new(width, height, fps)?;
                mock.set_monitor_tag(monitor_index);
                Ok(Self {
                    inner: Box::new(mock),
                    mode,
                    monitor_index,
                    allow_mock_fallback: true,
                    last_dxgi_probe: None,
                    dxgi_fast_probe_until: None,
                })
            }
            CaptureMode::Dxgi => Ok(Self {
                inner: Box::new(DxgiCapturer::new_for_monitor(monitor_index, fps)?),
                mode,
                monitor_index,
                allow_mock_fallback: false,
                last_dxgi_probe: None,
                dxgi_fast_probe_until: None,
            }),
            CaptureMode::Wgc => Ok(Self {
                inner: Box::new(WgcCapturer::new_for_monitor(monitor_index, fps)?),
                mode,
                monitor_index,
                allow_mock_fallback: false,
                last_dxgi_probe: None,
                dxgi_fast_probe_until: None,
            }),
            CaptureMode::Auto => match DxgiCapturer::new_for_monitor(monitor_index, fps) {
                Ok(dxgi) => Ok(Self {
                    inner: Box::new(dxgi),
                    mode,
                    monitor_index,
                    allow_mock_fallback: false,
                    last_dxgi_probe: None,
                    dxgi_fast_probe_until: None,
                }),
                Err(err) => {
                    tracing::warn!(
                        monitor_index,
                        error = %err,
                        "DXGI capture init failed, falling back to WGC"
                    );
                    match WgcCapturer::new_for_monitor(monitor_index, fps) {
                        Ok(wgc) => Ok(Self {
                            inner: Box::new(wgc),
                            mode,
                            monitor_index,
                            allow_mock_fallback: false,
                            last_dxgi_probe: Some(std::time::Instant::now()),
                            dxgi_fast_probe_until: None,
                        }),
                        Err(wgc_err) => Err(HostError::Capture(format!(
                            "both DXGI ({err}) and WGC ({wgc_err}) capture failed for monitor {monitor_index}"
                        ))),
                    }
                }
            },
        }
    }

    pub fn monitor_index(&self) -> u32 {
        self.monitor_index
    }

    /// Clears the WGC-to-DXGI recovery backoff timer and activates a brief fast-probe window
    /// (`200ms` cadence for `2s`) so post-unlock desktop transitions immediately recover from
    /// WGC fallback back to `DxgiCapturer` instead of waiting up to `5s`.
    pub fn request_dxgi_recovery(&mut self) -> bool {
        if self.mode == CaptureMode::Auto && self.inner.name() == "WgcCapturer" {
            self.last_dxgi_probe = None;
            self.dxgi_fast_probe_until =
                Some(std::time::Instant::now() + WGC_TO_DXGI_FAST_RECOVERY_WINDOW);
            true
        } else {
            false
        }
    }
}

impl ScreenCapturer for AutoCapturer {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn dimensions(&self) -> (u16, u16) {
        self.inner.dimensions()
    }

    fn fps(&self) -> u8 {
        self.inner.fps()
    }

    fn capture_bounds(&self) -> CaptureBounds {
        self.inner.capture_bounds()
    }

    fn capture_next(&mut self) -> Result<Option<CapturedFrame>, HostError> {
        if self.mode == CaptureMode::Auto && self.inner.name() == "WgcCapturer" {
            let now = std::time::Instant::now();
            let probe_interval = dxgi_probe_interval_for(self.dxgi_fast_probe_until, now);
            if probe_interval == WGC_TO_DXGI_RECOVERY_INTERVAL {
                self.dxgi_fast_probe_until = None;
            }
            if self
                .last_dxgi_probe
                .is_none_or(|t| t.elapsed() >= probe_interval)
            {
                self.last_dxgi_probe = Some(now);
                if let Ok(dxgi) =
                    DxgiCapturer::new_for_monitor(self.monitor_index, self.inner.fps())
                {
                    tracing::info!(
                        monitor_index = self.monitor_index,
                        "recovered from WGC fallback back to DxgiCapturer"
                    );
                    self.inner = Box::new(dxgi);
                    self.dxgi_fast_probe_until = None;
                }
            }
        }

        match self.inner.capture_next() {
            Ok(v) => Ok(v),
            Err(HostError::AccessDenied(reason))
                if self.mode == CaptureMode::Auto && self.inner.name() == "DxgiCapturer" =>
            {
                tracing::warn!(%reason, "DXGI hit E_ACCESSDENIED mid-capture, switching to WGC");
                let fps = self.inner.fps();
                let (w, h) = self.inner.dimensions();
                self.last_dxgi_probe = Some(std::time::Instant::now());
                self.dxgi_fast_probe_until = None;
                match WgcCapturer::new_for_monitor(self.monitor_index, fps) {
                    Ok(mut wgc) => {
                        let res = wgc.capture_next();
                        self.inner = Box::new(wgc);
                        res
                    }
                    Err(wgc_err) if self.allow_mock_fallback => {
                        tracing::warn!(%wgc_err, "WGC fallback failed, using MockCapturer");
                        let mut mock = MockCapturer::new(w, h, fps)?;
                        let res = mock.capture_next();
                        self.inner = Box::new(mock);
                        res
                    }
                    Err(wgc_err) => Err(HostError::AccessDenied(format!(
                        "DXGI access denied ({reason}); WGC fallback failed ({wgc_err})"
                    ))),
                }
            }
            Err(e) => Err(e),
        }
    }

    fn set_target_mode(&mut self, width: u16, height: u16, fps: u8) -> Result<(), HostError> {
        self.inner.set_target_mode(width, height, fps)
    }

    fn set_static_mode(&mut self, static_mode: bool) {
        self.inner.set_static_mode(static_mode);
    }

    fn set_zero_copy_gpu(&mut self, enabled: bool) {
        self.inner.set_zero_copy_gpu(enabled);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_monitor_left_secondary_maps_captured_primary_without_offset() {
        // Reproduces real dual-monitor desktop:
        // Secondary display on the left: (-1920, 0) .. (0, 1080)
        // Captured primary display:      (0, 0)     .. (2560, 1600)
        // Virtual desktop metrics:       vx = -1920, vy = 0, vw = 4480, vh = 1600
        let cap = CaptureBounds::from_rect(0, 0, 2560, 1600);
        let (vx, vy, vw, vh) = (-1920, 0, 4480, 1600);

        // Helper modeling Windows' own reverse conversion of MOUSEEVENTF_VIRTUALDESK -> pixel
        let win_reverse_px = |dx: i32, dy: i32| -> (i32, i32) {
            let px = vx + ((dx as i64 * vw as i64) / 65536) as i32;
            let py = vy + ((dy as i64 * vh as i64) / 65536) as i32;
            (px, py)
        };

        // Top-left of captured monitor -> exact pixel (0, 0), NOT (-1920, 0)!
        let (px0, py0) = cap.normalized_to_pixel(0, 0);
        assert_eq!((px0, py0), (0, 0));
        let (vdx0, vdy0) = cap.normalized_to_virtual_desktop_abs(0, 0, vx, vy, vw, vh);
        assert_eq!(win_reverse_px(vdx0, vdy0), (0, 0));

        // Center of captured monitor -> exact pixel (1280, 800)
        let (pxc, pyc) = cap.normalized_to_pixel(32768, 32768);
        assert_eq!((pxc, pyc), (1280, 800));
        let (vdxc, vdyc) = cap.normalized_to_virtual_desktop_abs(32768, 32768, vx, vy, vw, vh);
        assert_eq!(win_reverse_px(vdxc, vdyc), (1280, 800));

        // Bottom-right of captured monitor -> exact pixel (2559, 1599)
        let (px1, py1) = cap.normalized_to_pixel(65535, 65535);
        assert_eq!((px1, py1), (2559, 1599));
        let (vdx1, vdy1) = cap.normalized_to_virtual_desktop_abs(65535, 65535, vx, vy, vw, vh);
        assert_eq!(win_reverse_px(vdx1, vdy1), (2559, 1599));

        // Cursor readback round-trip stays strictly within primary display
        assert_eq!(cap.pixel_to_normalized(0, 0), (0, 0));
        assert_eq!(cap.pixel_to_normalized(1280, 800), (32780, 32788));
        assert_eq!(cap.pixel_to_normalized(2559, 1599), (65535, 65535));
        // Cursor parked on left secondary monitor clamps cleanly to left edge (0)
        assert_eq!(cap.pixel_to_normalized(-500, 400).0, 0);

        // Windows 10/11 InjectSyntheticPointerInput expects 0-based virtual-screen coordinates:
        // Windows adds (SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN) internally, so subtracting (vx, vy)
        // guarantees exact landing on DISPLAY1 without a -1920px leftward shift!
        assert_eq!(CaptureBounds::pixel_to_synthetic_pointer(0, 0, vx, vy), (1920, 0));
        assert_eq!(CaptureBounds::pixel_to_synthetic_pointer(500, 500, vx, vy), (2420, 500));
        assert_eq!(CaptureBounds::pixel_to_synthetic_pointer(1280, 800, vx, vy), (3200, 800));
        assert_eq!(CaptureBounds::pixel_to_synthetic_pointer(2559, 1599, vx, vy), (4479, 1599));
        // Single monitor (vx = 0, vy = 0) stays identity
        assert_eq!(CaptureBounds::pixel_to_synthetic_pointer(500, 500, 0, 0), (500, 500));
    }

    #[test]
    fn single_monitor_and_right_secondary_map_pixel_perfect() {
        let cap = CaptureBounds::from_rect(0, 0, 1920, 1080);
        // Single monitor: vx=0, vy=0, vw=1920, vh=1080
        for &(nx, ny) in &[(0u16, 0u16), (16384, 49152), (32768, 32768), (65535, 65535)] {
            let (px, py) = cap.normalized_to_pixel(nx, ny);
            let (vdx, vdy) = cap.normalized_to_virtual_desktop_abs(nx, ny, 0, 0, 1920, 1080);
            let rx = ((vdx as i64 * 1920) / 65536) as i32;
            let ry = ((vdy as i64 * 1080) / 65536) as i32;
            assert_eq!((rx, ry), (px, py));
        }

        // Secondary monitor captured at positive offset (1920, 0) .. (3840, 1080)
        let sec = CaptureBounds::from_rect(1920, 0, 3840, 1080);
        let (px, py) = sec.normalized_to_pixel(0, 0);
        assert_eq!((px, py), (1920, 0));
        let (vdx, vdy) = sec.normalized_to_virtual_desktop_abs(0, 0, 0, 0, 3840, 1080);
        let rx = ((vdx as i64 * 3840) / 65536) as i32;
        let ry = ((vdy as i64 * 1080) / 65536) as i32;
        assert_eq!((rx, ry), (1920, 0));
    }

    #[test]
    fn negative_offset_secondary_monitors_map_without_offset() {
        // Case A: secondary monitor to the left (-1920, 0) .. (0, 1080)
        // Primary is (0, 0) .. (2560, 1600) => virtual desktop (-1920, 0, 4480, 1600).
        let left_sec = CaptureBounds::from_rect(-1920, 0, 0, 1080);
        let (vx, vy, vw, vh) = (-1920, 0, 4480, 1600);
        let win_reverse = |dx: i32, dy: i32| -> (i32, i32) {
            (
                vx + ((dx as i64 * vw as i64) / 65536) as i32,
                vy + ((dy as i64 * vh as i64) / 65536) as i32,
            )
        };
        for &(nx, ny, exp_px, exp_py, exp_syn_x, exp_syn_y) in &[
            (0u16, 0u16, -1920, 0, 0, 0),
            (32768, 32768, -960, 540, 960, 540),
            (65535, 65535, -1, 1079, 1919, 1079),
        ] {
            let (px, py) = left_sec.normalized_to_pixel(nx, ny);
            assert_eq!((px, py), (exp_px, exp_py));
            let (vdx, vdy) = left_sec.normalized_to_virtual_desktop_abs(nx, ny, vx, vy, vw, vh);
            assert_eq!(win_reverse(vdx, vdy), (exp_px, exp_py));
            assert_eq!(
                CaptureBounds::pixel_to_synthetic_pointer(px, py, vx, vy),
                (exp_syn_x, exp_syn_y)
            );
        }
        assert_eq!(left_sec.pixel_to_normalized(-1920, 0), (0, 0));
        assert_eq!(left_sec.pixel_to_normalized(-1, 1079), (65535, 65535));
        // Cursor parked on primary monitor clamps cleanly to right edge (65535).
        assert_eq!(left_sec.pixel_to_normalized(500, 500).0, 65535);

        // Case B: secondary monitor above-left (-1920, -1080) .. (0, 0)
        // Primary is (0, 0) .. (1920, 1080) => virtual desktop (-1920, -1080, 3840, 2160).
        let top_left_sec = CaptureBounds::from_rect(-1920, -1080, 0, 0);
        let (vx2, vy2, vw2, vh2) = (-1920, -1080, 3840, 2160);
        for &(nx, ny, exp_px, exp_py, exp_syn_x, exp_syn_y) in &[
            (0u16, 0u16, -1920, -1080, 0, 0),
            (32768, 32768, -960, -540, 960, 540),
            (65535, 65535, -1, -1, 1919, 1079),
        ] {
            let (px, py) = top_left_sec.normalized_to_pixel(nx, ny);
            assert_eq!((px, py), (exp_px, exp_py));
            let (vdx, vdy) =
                top_left_sec.normalized_to_virtual_desktop_abs(nx, ny, vx2, vy2, vw2, vh2);
            let rx = vx2 + ((vdx as i64 * vw2 as i64) / 65536) as i32;
            let ry = vy2 + ((vdy as i64 * vh2 as i64) / 65536) as i32;
            assert_eq!((rx, ry), (exp_px, exp_py));
            assert_eq!(
                CaptureBounds::pixel_to_synthetic_pointer(px, py, vx2, vy2),
                (exp_syn_x, exp_syn_y)
            );
        }
        assert_eq!(top_left_sec.pixel_to_normalized(-1920, -1080), (0, 0));
        assert_eq!(top_left_sec.pixel_to_normalized(-1, -1), (65535, 65535));
    }

    #[test]
    fn normalize_and_sort_monitors_orders_primary_first_and_localizes_generic_names() {
        let long_cjk = "超宽屏显示器".repeat(40);
        let sorted = normalize_and_sort_monitors(vec![
            ("Right Monitor".into(), 2560, 0, 4480, 1080, false),
            ("Generic PnP Monitor".into(), -1920, 0, 0, 1080, false),
            ("通用即插即用监视器".into(), 0, 0, 2560, 1600, true),
            (long_cjk, -1920, -1080, 0, 0, false),
        ]);
        assert_eq!(sorted.len(), 4);
        assert_eq!(sorted[0].index, 0);
        assert!(sorted[0].is_primary);
        assert_eq!(sorted[0].name, "显示器 1");
        assert_eq!((sorted[0].left, sorted[0].top, sorted[0].width, sorted[0].height), (0, 0, 2560, 1600));

        // Secondaries sorted by (left, top): (-1920, -1080), (-1920, 0), (2560, 0)
        assert_eq!(sorted[1].index, 1);
        assert_eq!((sorted[1].left, sorted[1].top), (-1920, -1080));
        assert!(sorted[1].name.len() <= MAX_MONITOR_NAME_LEN);
        assert!(!sorted[1].name.is_empty());

        assert_eq!(sorted[2].index, 2);
        assert_eq!(sorted[2].name, "显示器 3");
        assert_eq!((sorted[2].left, sorted[2].top), (-1920, 0));

        assert_eq!(sorted[3].index, 3);
        assert_eq!(sorted[3].name, "Right Monitor");
        assert_eq!((sorted[3].left, sorted[3].top), (2560, 0));
    }

    #[test]
    fn dxgi_recovery_probe_uses_fast_window_after_unlock() {
        let now = std::time::Instant::now();
        assert_eq!(dxgi_probe_interval_for(None, now), WGC_TO_DXGI_RECOVERY_INTERVAL);
        assert_eq!(
            dxgi_probe_interval_for(Some(now + std::time::Duration::from_millis(500)), now),
            WGC_TO_DXGI_FAST_RECOVERY_INTERVAL
        );
        assert_eq!(
            dxgi_probe_interval_for(Some(now), now),
            WGC_TO_DXGI_RECOVERY_INTERVAL
        );

        let mut mock = AutoCapturer::new(1280, 720, 30, CaptureMode::Mock).unwrap();
        assert!(!mock.request_dxgi_recovery());
    }
}
