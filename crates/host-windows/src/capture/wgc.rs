use crate::capture::{CaptureBounds, CapturedFrame, ScreenCapturer};
use crate::error::HostError;

/// Returns `true` iff `Direct3D11CaptureFramePool::TryGetNextFrame` returned the benign
/// null-frame HRESULT (`S_OK` / `0`) indicating no new frame is currently queued (`WIN-03`).
/// Any non-zero HRESULT (`RO_E_CLOSED`, `DXGI_ERROR_DEVICE_REMOVED`, etc.) is a real failure.
pub fn is_wgc_no_frame_hresult(code: i32) -> bool {
    code == 0
}

#[cfg(windows)]
mod win_impl {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use windows::core::{factory, IInspectable, Interface};
    use windows::Foundation::TypedEventHandler;
    use windows::Graphics::Capture::{
        Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
        GraphicsCaptureSession,
    };
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Graphics::SizeInt32;
    use windows::Win32::Foundation::{HMODULE, POINT};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, HMONITOR, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    };
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

    use super::*;
    use crate::capture::enumerate_win32_monitors;
    use crate::pipeline::{check_strided_then_full_rows, hash_frame_bytes};

    const BGRA_POOL_LEN: usize = 2;

    /// Balances `RoInitialize(RO_INIT_MULTITHREADED)` with `RoUninitialize()` on drop (including
    /// early init errors). Kept as the last field of `WgcCapturer` so all WinRT objects release
    /// before WinRT uninitializes.
    struct RoInitGuard(bool);

    impl RoInitGuard {
        fn init_mta() -> Self {
            // In `windows` 0.61, both S_OK (0) and S_FALSE (1) map to `Ok(())` and require a
            // matching `RoUninitialize()`; RPC_E_CHANGED_MODE maps to `Err(_)` and must not.
            Self(unsafe { RoInitialize(RO_INIT_MULTITHREADED).is_ok() })
        }
    }

    impl Drop for RoInitGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    RoUninitialize();
                }
            }
        }
    }

    /// Ensures `Direct3D11CaptureFrame::Close()` executes on every early return or `?` error path.
    struct FrameCloseGuard<'a>(Option<&'a Direct3D11CaptureFrame>);

    impl<'a> FrameCloseGuard<'a> {
        fn new(frame: &'a Direct3D11CaptureFrame) -> Self {
            Self(Some(frame))
        }

        fn close_now(&mut self) {
            if let Some(frame) = self.0.take() {
                let _ = frame.Close();
            }
        }
    }

    impl Drop for FrameCloseGuard<'_> {
        fn drop(&mut self) {
            self.close_now();
        }
    }

    pub struct WgcCapturer {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        winrt_device: IDirect3DDevice,
        item: GraphicsCaptureItem,
        hmonitor: HMONITOR,
        closed: Arc<AtomicBool>,
        closed_token: i64,
        content_size: SizeInt32,
        pool: Direct3D11CaptureFramePool,
        session: GraphicsCaptureSession,
        staging: ID3D11Texture2D,
        bounds: CaptureBounds,
        width: u16,
        height: u16,
        fps: u8,
        seq: u64,
        last_hash: Option<u64>,
        last_bgra: Option<std::sync::Arc<Vec<u8>>>,
        bgra_pool: Vec<std::sync::Arc<Vec<u8>>>,
        _ro_guard: RoInitGuard,
    }

    // SAFETY: `WgcCapturer` is only ever moved across thread boundaries while exclusively owned
    // (`&mut self` on the capture thread) and all COM/WinRT objects are initialized in MTA
    // (`RO_INIT_MULTITHREADED`).
    unsafe impl Send for WgcCapturer {}

    impl Drop for WgcCapturer {
        fn drop(&mut self) {
            let _ = self.item.RemoveClosed(self.closed_token);
            let _ = self.session.Close();
            let _ = self.pool.Close();
        }
    }

    impl WgcCapturer {
        pub fn new(fps: u8) -> Result<Self, HostError> {
            Self::new_for_monitor(0, fps)
        }

        pub fn new_for_monitor(monitor_index: u32, fps: u8) -> Result<Self, HostError> {
            if fps == 0 {
                return Err(HostError::Capture("WgcCapturer fps must be > 0".into()));
            }
            let ro_guard = RoInitGuard::init_mta();
            let supported = GraphicsCaptureSession::IsSupported()
                .map_err(|e| HostError::Capture(format!("GraphicsCaptureSession::IsSupported failed: {e}")))?;
            if !supported {
                return Err(HostError::Capture(
                    "Windows.Graphics.Capture is not supported on this host".into(),
                ));
            }

            unsafe {
                let mut device = None;
                let mut context = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| HostError::Capture(format!("D3D11CreateDevice for WGC failed: {e}")))?;
                let device =
                    device.ok_or_else(|| HostError::Capture("D3D11 device None".into()))?;
                let context =
                    context.ok_or_else(|| HostError::Capture("D3D11 context None".into()))?;

                let dxgi_device: IDXGIDevice = device
                    .cast()
                    .map_err(|e| HostError::Capture(format!("IDXGIDevice cast failed: {e}")))?;
                let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                    .map_err(|e| HostError::Capture(format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}")))?;
                let winrt_device: IDirect3DDevice = inspectable
                    .cast()
                    .map_err(|e| HostError::Capture(format!("IDirect3DDevice cast failed: {e}")))?;

                let win_monitors = enumerate_win32_monitors();
                let hmonitor = if let Some(entry) =
                    win_monitors.iter().find(|m| m.info.index == monitor_index)
                {
                    entry.hmonitor
                } else if monitor_index == 0 {
                    MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
                } else {
                    return Err(HostError::Capture(format!(
                        "WgcCapturer monitor index {monitor_index} out of range (found {} monitors)",
                        win_monitors.len()
                    )));
                };
                let mut monitor_info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(|e| HostError::Capture(format!("IGraphicsCaptureItemInterop factory failed: {e}")))?;
                let item: GraphicsCaptureItem = interop
                    .CreateForMonitor(hmonitor)
                    .map_err(|e| HostError::Capture(format!("CreateForMonitor failed: {e}")))?;

                let size = item
                    .Size()
                    .map_err(|e| HostError::Capture(format!("GraphicsCaptureItem::Size failed: {e}")))?;
                let width = ((size.Width.max(2) as u16) & !1).max(2);
                let height = ((size.Height.max(2) as u16) & !1).max(2);
                let bounds = if GetMonitorInfoW(hmonitor, &mut monitor_info).as_bool() {
                    let rc = monitor_info.rcMonitor;
                    CaptureBounds::from_rect(rc.left, rc.top, rc.right, rc.bottom)
                } else {
                    CaptureBounds::from_dimensions(width, height)
                };

                let closed = Arc::new(AtomicBool::new(false));
                let closed_cb = Arc::clone(&closed);
                let closed_token = item
                    .Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
                        move |_, _| {
                            closed_cb.store(true, Ordering::Release);
                            Ok(())
                        },
                    ))
                    .map_err(|e| {
                        HostError::Capture(format!(
                            "GraphicsCaptureItem::Closed subscribe failed: {e}"
                        ))
                    })?;

                let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                    &winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    size,
                )
                .map_err(|e| HostError::Capture(format!("CreateFreeThreaded failed: {e}")))?;

                let session = pool
                    .CreateCaptureSession(&item)
                    .map_err(|e| HostError::Capture(format!("CreateCaptureSession failed: {e}")))?;
                session
                    .StartCapture()
                    .map_err(|e| HostError::Capture(format!("StartCapture failed: {e}")))?;

                let staging = create_staging(&device, width as u32, height as u32)?;

                Ok(Self {
                    device,
                    context,
                    winrt_device,
                    item,
                    hmonitor,
                    closed,
                    closed_token,
                    content_size: size,
                    pool,
                    session,
                    staging,
                    bounds,
                    width,
                    height,
                    fps,
                    seq: 0,
                    last_hash: None,
                    last_bgra: None,
                    bgra_pool: Vec::with_capacity(BGRA_POOL_LEN),
                    _ro_guard: ro_guard,
                })
            }
        }

        fn acquire_pooled_bgra(&mut self, byte_len: usize) -> Vec<u8> {
            for i in 0..self.bgra_pool.len() {
                if std::sync::Arc::strong_count(&self.bgra_pool[i]) == 1 {
                    let arc = self.bgra_pool.swap_remove(i);
                    if let Ok(mut buf) = std::sync::Arc::try_unwrap(arc) {
                        if buf.len() != byte_len {
                            buf.resize(byte_len, 0);
                        }
                        return buf;
                    }
                }
            }
            vec![0u8; byte_len]
        }

        fn store_pooled_bgra(&mut self, arc: &std::sync::Arc<Vec<u8>>) {
            if self.bgra_pool.len() < BGRA_POOL_LEN {
                self.bgra_pool.push(std::sync::Arc::clone(arc));
            }
        }
    }

    unsafe fn create_staging(
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, HostError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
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
        let mut tex = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .map_err(|e| HostError::Capture(format!("WGC CreateTexture2D staging failed: {e}")))?;
        tex.ok_or_else(|| HostError::Capture("WGC staging None".into()))
    }

    impl ScreenCapturer for WgcCapturer {
        fn name(&self) -> &'static str {
            "WgcCapturer"
        }

        fn dimensions(&self) -> (u16, u16) {
            (self.width, self.height)
        }

        fn fps(&self) -> u8 {
            self.fps
        }

        fn capture_bounds(&self) -> CaptureBounds {
            self.bounds
        }

        fn set_target_mode(&mut self, _width: u16, _height: u16, fps: u8) -> Result<(), HostError> {
            self.fps = fps.max(1);
            Ok(())
        }

        fn capture_next(&mut self) -> Result<Option<CapturedFrame>, HostError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(HostError::Capture(
                    "WGC GraphicsCaptureItem closed (monitor disconnected or mode invalidated)"
                        .into(),
                ));
            }
            if let Err(reason) = unsafe { self.device.GetDeviceRemovedReason() } {
                return Err(HostError::Capture(format!(
                    "WGC D3D11 device removed (TDR/reset): {reason}"
                )));
            }

            let poll_sleep = if self.fps > 60 {
                Duration::from_millis(1)
            } else {
                Duration::from_millis(4)
            };
            let mut maybe_frame = None;
            for _ in 0..4 {
                match self.pool.TryGetNextFrame() {
                    Ok(f) => {
                        maybe_frame = Some(f);
                        break;
                    }
                    Err(e) if is_wgc_no_frame_hresult(e.code().0) => {
                        std::thread::sleep(poll_sleep);
                    }
                    Err(e) => {
                        return Err(HostError::Capture(format!(
                            "WGC TryGetNextFrame failed (hr=0x{:08x}): {e}",
                            e.code().0 as u32
                        )));
                    }
                }
            }
            let Some(frame) = maybe_frame else {
                if self.closed.load(Ordering::Acquire) {
                    return Err(HostError::Capture(
                        "WGC GraphicsCaptureItem closed while polling frame".into(),
                    ));
                }
                if let Err(reason) = unsafe { self.device.GetDeviceRemovedReason() } {
                    return Err(HostError::Capture(format!(
                        "WGC D3D11 device removed while polling frame: {reason}"
                    )));
                }
                return Ok(None);
            };

            let mut frame_guard = FrameCloseGuard::new(&frame);
            let content_size = frame
                .ContentSize()
                .map_err(|e| HostError::Capture(format!("WGC frame.ContentSize failed: {e}")))?;
            if content_size.Width <= 0 || content_size.Height <= 0 {
                frame_guard.close_now();
                return Ok(None);
            }
            if content_size.Width != self.content_size.Width
                || content_size.Height != self.content_size.Height
            {
                frame_guard.close_now();
                self.pool
                    .Recreate(
                        &self.winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        2,
                        content_size,
                    )
                    .map_err(|e| HostError::Capture(format!("WGC pool.Recreate failed: {e}")))?;
                self.content_size = content_size;
                let w_even = ((content_size.Width.max(2) as u16) & !1).max(2);
                let h_even = ((content_size.Height.max(2) as u16) & !1).max(2);
                self.width = w_even;
                self.height = h_even;
                let mut monitor_info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                self.bounds = unsafe {
                    if GetMonitorInfoW(self.hmonitor, &mut monitor_info).as_bool() {
                        let rc = monitor_info.rcMonitor;
                        CaptureBounds::from_rect(rc.left, rc.top, rc.right, rc.bottom)
                    } else {
                        CaptureBounds::from_dimensions(w_even, h_even)
                    }
                };
                self.staging =
                    unsafe { create_staging(&self.device, self.width as u32, self.height as u32)? };
                self.last_hash = None;
                self.last_bgra = None;
                self.bgra_pool.clear();
                return Ok(None);
            }

            let surface = frame
                .Surface()
                .map_err(|e| HostError::Capture(format!("WGC frame.Surface failed: {e}")))?;
            let access: IDirect3DDxgiInterfaceAccess = surface
                .cast()
                .map_err(|e| HostError::Capture(format!("IDirect3DDxgiInterfaceAccess cast failed: {e}")))?;
            let gpu_tex: ID3D11Texture2D = unsafe {
                access
                    .GetInterface()
                    .map_err(|e| HostError::Capture(format!("WGC GetInterface<ID3D11Texture2D> failed: {e}")))?
            };

            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe {
                gpu_tex.GetDesc(&mut desc);
            }
            let target_w = (content_size.Width as u32).min(desc.Width);
            let target_h = (content_size.Height as u32).min(desc.Height);
            let w_even = ((target_w.max(2) as u16) & !1).max(2);
            let h_even = ((target_h.max(2) as u16) & !1).max(2);
            if w_even != self.width || h_even != self.height {
                self.width = w_even;
                self.height = h_even;
                let mut monitor_info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                self.bounds = unsafe {
                    if GetMonitorInfoW(self.hmonitor, &mut monitor_info).as_bool() {
                        let rc = monitor_info.rcMonitor;
                        CaptureBounds::from_rect(rc.left, rc.top, rc.right, rc.bottom)
                    } else {
                        CaptureBounds::from_dimensions(w_even, h_even)
                    }
                };
                self.staging =
                    unsafe { create_staging(&self.device, self.width as u32, self.height as u32)? };
                self.last_hash = None;
                self.last_bgra = None;
                self.bgra_pool.clear();
            }

            unsafe {
                let src_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: (self.width as u32).min(desc.Width),
                    bottom: (self.height as u32).min(desc.Height),
                    back: 1,
                };
                self.context.CopySubresourceRegion(
                    &self.staging,
                    0,
                    0,
                    0,
                    0,
                    &gpu_tex,
                    0,
                    Some(&src_box),
                );
                frame_guard.close_now();
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| HostError::Capture(format!("WGC Map failed: {e}")))?;

                let w = self.width as usize;
                let h = self.height as usize;
                let dst_stride = w * 4;
                let src_stride = mapped.RowPitch as usize;
                let src_ptr = mapped.pData as *const u8;

                if let Some(ref prev) = self.last_bgra {
                    if check_strided_then_full_rows(prev, dst_stride, h, |y| {
                        std::slice::from_raw_parts(src_ptr.add(y * src_stride), dst_stride)
                    }) {
                        self.context.Unmap(&self.staging, 0);
                        return Ok(None);
                    }
                }

                let mut bgra = self.acquire_pooled_bgra(dst_stride * h);
                for y in 0..h {
                    let src_row = std::slice::from_raw_parts(src_ptr.add(y * src_stride), dst_stride);
                    bgra[y * dst_stride..(y + 1) * dst_stride].copy_from_slice(src_row);
                }
                self.context.Unmap(&self.staging, 0);

                self.seq += 1;
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_micros() as u64;
                let frame_hash = hash_frame_bytes(&bgra);
                let dirty = self.last_hash != Some(frame_hash);
                self.last_hash = Some(frame_hash);
                let bgra_arc = std::sync::Arc::new(bgra);
                self.last_bgra = Some(std::sync::Arc::clone(&bgra_arc));
                self.store_pooled_bgra(&bgra_arc);

                let cap = CapturedFrame {
                    seq: self.seq,
                    timestamp_us: ts,
                    width: self.width,
                    height: self.height,
                    stride: dst_stride,
                    bgra: bgra_arc,
                    #[cfg(windows)]
                    gpu_surface: None,
                    dirty,
                    frame_hash,
                    is_dual_atlas: false,
                };
                cap.validate()?;
                Ok(Some(cap))
            }
        }
    }
}

#[cfg(windows)]
pub use win_impl::WgcCapturer;

#[cfg(not(windows))]
pub struct WgcCapturer;

#[cfg(not(windows))]
impl WgcCapturer {
    pub fn new(_fps: u8) -> Result<Self, HostError> {
        Err(HostError::Capture("WgcCapturer requires Windows".into()))
    }

    pub fn new_for_monitor(_monitor_index: u32, _fps: u8) -> Result<Self, HostError> {
        Err(HostError::Capture("WgcCapturer requires Windows".into()))
    }
}

#[cfg(not(windows))]
impl ScreenCapturer for WgcCapturer {
    fn name(&self) -> &'static str {
        "WgcCapturer"
    }

    fn dimensions(&self) -> (u16, u16) {
        (0, 0)
    }

    fn fps(&self) -> u8 {
        60
    }

    fn capture_next(&mut self) -> Result<Option<CapturedFrame>, HostError> {
        Err(HostError::Capture("WgcCapturer requires Windows".into()))
    }
}
