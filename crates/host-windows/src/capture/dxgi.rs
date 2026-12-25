use crate::capture::{CaptureBounds, CapturedFrame, ScreenCapturer};
use crate::error::HostError;

/// Use per-dirty-rect GPU→staging copies when total dirty area stays below 30% of the frame.
const PARTIAL_DIRTY_AREA_PCT: u64 = 30;

/// Computes clamped partial dirty-rect boxes when `has_last_bgra` is true and total dirty area
/// stays strictly below [`PARTIAL_DIRTY_AREA_PCT`] of the frame. Returning `None` when
/// `has_last_bgra` is false prevents copying small rects into stale/uninitialized staging memory.
pub(crate) fn compute_partial_dirty_boxes(
    has_last_bgra: bool,
    rects: Option<&[(i32, i32, i32, i32)]>,
    max_w: u32,
    max_h: u32,
) -> Option<Vec<(u32, u32, u32, u32)>> {
    if !has_last_bgra {
        return None;
    }
    let rects = rects?;
    let total_pixels = (max_w as u64).saturating_mul(max_h as u64).max(1);
    let mut boxes = Vec::with_capacity(rects.len());
    let mut area: u64 = 0;
    for &(l, t, r, b) in rects {
        let cl = l.max(0) as u32;
        let ct = t.max(0) as u32;
        let cr = (r.max(0) as u32).min(max_w);
        let cb = (b.max(0) as u32).min(max_h);
        if cr > cl && cb > ct {
            area = area.saturating_add((cr - cl) as u64 * (cb - ct) as u64);
            boxes.push((cl, ct, cr, cb));
        }
    }
    if !boxes.is_empty()
        && area.saturating_mul(100) < total_pixels.saturating_mul(PARTIAL_DIRTY_AREA_PCT)
    {
        Some(boxes)
    } else {
        None
    }
}

#[cfg(windows)]
mod win_impl {
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use windows::core::Interface;
    use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE};
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        ID3D11VideoDevice, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
        D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
        D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIDevice1, IDXGIFactory1, IDXGIOutput1,
        IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
    };
    use windows::Win32::Foundation::RECT;

    use super::*;
    use crate::capture::{enumerate_win32_monitors, GpuCapturedSurface};
    use crate::pipeline::{dirty_rects_unchanged, hash_frame_bytes};

    const MAX_INITIAL_EMPTY_PRESENT_SKIPS: u8 = 5;
    const BGRA_POOL_LEN: usize = 4;
    const GPU_RING_LEN: usize = 6;

    pub struct DxgiCapturer {
        monitor_index: u32,
        factory: Option<IDXGIFactory1>,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        adapter_luid: i64,
        duplication: IDXGIOutputDuplication,
        staging: ID3D11Texture2D,
        bounds: CaptureBounds,
        width: u16,
        height: u16,
        fps: u8,
        seq: u64,
        content_gen: u64,
        last_hash: Option<u64>,
        last_bgra: Option<std::sync::Arc<Vec<u8>>>,
        bgra_pool: Vec<std::sync::Arc<Vec<u8>>>,
        gpu_ring: Vec<Arc<GpuCapturedSurface>>,
        gpu_bind_flags: Option<u32>,
        gpu_ring_unsupported: bool,
        last_dim_mismatch: Option<(u32, u32)>,
        zero_copy_gpu: bool,
        meta_buf: Vec<u8>,
        has_desktop_image: bool,
        empty_present_skips: u8,
    }

    impl DxgiCapturer {
        pub fn new(fps: u8) -> Result<Self, HostError> {
            Self::new_for_monitor(0, fps)
        }

        pub fn new_for_monitor(monitor_index: u32, fps: u8) -> Result<Self, HostError> {
            if fps == 0 {
                return Err(HostError::Capture("DxgiCapturer fps must be > 0".into()));
            }
            unsafe {
                let (factory, device, context, adapter_luid, duplication, bounds, width, height) =
                    create_device_and_duplication(monitor_index)?;
                let staging = create_staging_texture(&device, width as u32, height as u32)?;

                Ok(Self {
                    monitor_index,
                    factory,
                    device,
                    context,
                    adapter_luid,
                    duplication,
                    staging,
                    bounds,
                    width,
                    height,
                    fps,
                    seq: 0,
                    content_gen: 0,
                    last_hash: None,
                    last_bgra: None,
                    bgra_pool: Vec::with_capacity(BGRA_POOL_LEN),
                    gpu_ring: Vec::with_capacity(GPU_RING_LEN),
                    gpu_bind_flags: None,
                    gpu_ring_unsupported: false,
                    last_dim_mismatch: None,
                    zero_copy_gpu: false,
                    meta_buf: Vec::new(),
                    has_desktop_image: false,
                    empty_present_skips: 0,
                })
            }
        }

        unsafe fn acquire_gpu_ring_slot(&mut self) -> Option<Arc<GpuCapturedSurface>> {
            if self.gpu_ring_unsupported {
                return None;
            }
            if let Some(slot) = self
                .gpu_ring
                .iter()
                .find(|s| Arc::strong_count(s) == 1)
                .cloned()
            {
                return Some(slot);
            }
            if self.gpu_ring.len() >= GPU_RING_LEN {
                return None;
            }
            let bind_list: Vec<u32> = match self.gpu_bind_flags {
                Some(cached) => vec![cached],
                None => vec![
                    0u32,
                    D3D11_BIND_RENDER_TARGET.0 as u32,
                    (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ],
            };
            for bind_flags in bind_list {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: self.width as u32,
                    Height: self.height as u32,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: bind_flags,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                if self.device.CreateTexture2D(&desc, None, Some(&mut tex)).is_ok() {
                    if let Some(texture) = tex {
                        if self.gpu_bind_flags.is_none() {
                            let vpiv_ok = self.device.cast::<ID3D11VideoDevice>().ok().is_some_and(
                                |vd| {
                                    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                                        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                                        InputFrameRate: DXGI_RATIONAL {
                                            Numerator: 60,
                                            Denominator: 1,
                                        },
                                        InputWidth: self.width as u32,
                                        InputHeight: self.height as u32,
                                        OutputFrameRate: DXGI_RATIONAL {
                                            Numerator: 60,
                                            Denominator: 1,
                                        },
                                        OutputWidth: self.width as u32,
                                        OutputHeight: self.height as u32,
                                        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                                    };
                                    let Ok(enumerator) =
                                        vd.CreateVideoProcessorEnumerator(&content_desc)
                                    else {
                                        return false;
                                    };
                                    let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                                        FourCC: 0,
                                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                                            Texture2D: D3D11_TEX2D_VPIV {
                                                MipSlice: 0,
                                                ArraySlice: 0,
                                            },
                                        },
                                    };
                                    let mut view_opt = None;
                                    vd.CreateVideoProcessorInputView(
                                        &texture,
                                        &enumerator,
                                        &vpiv_desc,
                                        Some(&mut view_opt),
                                    )
                                    .is_ok()
                                        && view_opt.is_some()
                                },
                            );
                            if !vpiv_ok {
                                continue;
                            }
                            self.gpu_bind_flags = Some(bind_flags);
                        }
                        let surf = Arc::new(GpuCapturedSurface {
                            device: self.device.clone(),
                            texture,
                            adapter_luid: self.adapter_luid,
                            width: self.width,
                            height: self.height,
                        });
                        self.gpu_ring.push(Arc::clone(&surf));
                        return Some(surf);
                    }
                }
            }
            if self.gpu_bind_flags.is_none() {
                tracing::debug!(
                    "DXGI GPU ring unavailable (ID3D11VideoDevice/VPIV unsupported); caching fallback to staging"
                );
                self.gpu_ring_unsupported = true;
            }
            None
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

        fn recreate(&mut self) -> Result<(), HostError> {
            unsafe {
                let created = create_device_and_duplication(self.monitor_index).or_else(|err| {
                    if self.monitor_index != 0 {
                        tracing::warn!(
                            monitor_index = self.monitor_index,
                            %err,
                            "DXGI recreate failed for secondary monitor; falling back to primary (0)"
                        );
                        self.monitor_index = 0;
                        create_device_and_duplication(0)
                    } else {
                        Err(err)
                    }
                })?;
                let (factory, device, context, adapter_luid, dupl, bounds, w, h) = created;
                self.staging = create_staging_texture(&device, w as u32, h as u32)?;
                self.factory = factory;
                self.device = device;
                self.context = context;
                self.adapter_luid = adapter_luid;
                self.width = w;
                self.height = h;
                self.bounds = bounds;
                self.duplication = dupl;
                self.last_hash = None;
                self.last_bgra = None;
                self.bgra_pool.clear();
                self.gpu_ring.clear();
                self.gpu_bind_flags = None;
                self.gpu_ring_unsupported = false;
                self.has_desktop_image = false;
                self.empty_present_skips = 0;
                Ok(())
            }
        }
    }

    unsafe fn create_d3d11_on_adapter(
        adapter: Option<&IDXGIAdapter>,
    ) -> Result<(ID3D11Device, ID3D11DeviceContext, i64), HostError> {
        let mut device = None;
        let mut context = None;
        let driver_type = if adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        let create_res = D3D11CreateDevice(
            adapter,
            driver_type,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        );
        if create_res.is_err() {
            device = None;
            context = None;
            D3D11CreateDevice(
                adapter,
                driver_type,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| HostError::Capture(format!("D3D11CreateDevice failed: {e}")))?;
        }

        let device =
            device.ok_or_else(|| HostError::Capture("D3D11CreateDevice returned None".into()))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let mut adapter_luid = 0i64;
        if let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() {
            if let Ok(ad) = dxgi_dev.GetAdapter() {
                if let Ok(desc) = ad.GetDesc() {
                    adapter_luid = ((desc.AdapterLuid.HighPart as i64) << 32)
                        | (desc.AdapterLuid.LowPart as i64);
                }
            }
        }
        if let Ok(dxgi1) = device.cast::<IDXGIDevice1>() {
            let _ = dxgi1.SetMaximumFrameLatency(1);
        }
        let context =
            context.ok_or_else(|| HostError::Capture("D3D11CreateDevice context None".into()))?;
        Ok((device, context, adapter_luid))
    }

    /// Locates the DXGI output matching `monitor_index` across **all** DXGI adapters (supporting
    /// hybrid-GPU iGPU+dGPU laptops where secondary displays attach to a different adapter),
    /// creates the `ID3D11Device` directly on that owning adapter, and calls `DuplicateOutput`.
    #[allow(clippy::type_complexity)]
    unsafe fn create_device_and_duplication(
        monitor_index: u32,
    ) -> Result<
        (
            Option<IDXGIFactory1>,
            ID3D11Device,
            ID3D11DeviceContext,
            i64,
            IDXGIOutputDuplication,
            CaptureBounds,
            u16,
            u16,
        ),
        HostError,
    > {
        let win_monitors = enumerate_win32_monitors();
        let target_monitor = win_monitors
            .iter()
            .find(|m| m.info.index == monitor_index)
            .cloned();
        if target_monitor.is_none() && monitor_index != 0 {
            return Err(HostError::Capture(format!(
                "monitor index {monitor_index} out of range (found {} monitors)",
                win_monitors.len()
            )));
        }

        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut matched: Option<(
                IDXGIAdapter,
                windows::Win32::Graphics::Dxgi::IDXGIOutput,
                windows::Win32::Graphics::Dxgi::DXGI_OUTPUT_DESC,
            )> = None;
            let mut rect_matched = None;
            let mut primary_fallback = None;
            let mut first_attached = None;

            let mut a_idx = 0u32;
            while let Ok(adapter1) = factory.EnumAdapters1(a_idx) {
                if let Ok(adapter) = adapter1.cast::<IDXGIAdapter>() {
                    let mut o_idx = 0u32;
                    while let Ok(out) = adapter.EnumOutputs(o_idx) {
                        if let Ok(desc) = out.GetDesc() {
                            if desc.AttachedToDesktop.as_bool() {
                                let rc = desc.DesktopCoordinates;
                                if let Some(ref target) = target_monitor {
                                    if desc.Monitor == target.hmonitor {
                                        matched = Some((adapter.clone(), out, desc));
                                        break;
                                    }
                                    if rect_matched.is_none()
                                        && rc.left == target.info.left
                                        && rc.top == target.info.top
                                    {
                                        rect_matched = Some((adapter.clone(), out.clone(), desc));
                                    }
                                } else if rc.left == 0 && rc.top == 0 && primary_fallback.is_none()
                                {
                                    primary_fallback = Some((adapter.clone(), out.clone(), desc));
                                }
                                if first_attached.is_none() {
                                    first_attached = Some((adapter.clone(), out, desc));
                                }
                            }
                        }
                        o_idx += 1;
                    }
                }
                if matched.is_some() {
                    break;
                }
                a_idx += 1;
            }

            let chosen = if target_monitor.is_some() {
                matched.or(rect_matched)
            } else {
                primary_fallback.or(first_attached)
            };

            if let Some((adapter, output, desc)) = chosen {
                let (device, context, adapter_luid) = create_d3d11_on_adapter(Some(&adapter))?;
                let rc = desc.DesktopCoordinates;
                let bounds = CaptureBounds::from_rect(rc.left, rc.top, rc.right, rc.bottom);
                let width = ((bounds.width.max(2) as u16) & !1).max(2);
                let height = ((bounds.height.max(2) as u16) & !1).max(2);
                let output1: IDXGIOutput1 = output
                    .cast()
                    .map_err(|e| HostError::Capture(format!("IDXGIOutput1 cast failed: {e}")))?;
                let dupl = output1.DuplicateOutput(&device).map_err(|e| {
                    if e.code() == E_ACCESSDENIED {
                        HostError::AccessDenied(format!("IDXGIOutput1::DuplicateOutput denied: {e}"))
                    } else if e.code() == DXGI_ERROR_ACCESS_LOST {
                        HostError::AccessLost(format!(
                            "IDXGIOutput1::DuplicateOutput access lost: {e}"
                        ))
                    } else {
                        HostError::Capture(format!("IDXGIOutput1::DuplicateOutput failed: {e}"))
                    }
                })?;
                return Ok((
                    Some(factory),
                    device,
                    context,
                    adapter_luid,
                    dupl,
                    bounds,
                    width,
                    height,
                ));
            }
            if monitor_index != 0 {
                return Err(HostError::Capture(format!(
                    "no attached DXGI output matched monitor index {monitor_index}"
                )));
            }
        }

        // Fallback: default hardware adapter EnumOutputs(0) for primary display.
        let (device, context, adapter_luid) = create_d3d11_on_adapter(None)?;
        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| HostError::Capture(format!("IDXGIDevice cast failed: {e}")))?;
        let adapter = dxgi_device
            .GetAdapter()
            .map_err(|e| HostError::Capture(format!("GetAdapter failed: {e}")))?;
        let out = adapter
            .EnumOutputs(0)
            .map_err(|e| HostError::Capture(format!("EnumOutputs(0) failed: {e}")))?;
        let desc = out
            .GetDesc()
            .map_err(|e| HostError::Capture(format!("IDXGIOutput::GetDesc failed: {e}")))?;
        let rc = desc.DesktopCoordinates;
        let bounds = CaptureBounds::from_rect(rc.left, rc.top, rc.right, rc.bottom);
        let width = ((bounds.width.max(2) as u16) & !1).max(2);
        let height = ((bounds.height.max(2) as u16) & !1).max(2);
        let output1: IDXGIOutput1 = out
            .cast()
            .map_err(|e| HostError::Capture(format!("IDXGIOutput1 cast failed: {e}")))?;
        let dupl = output1.DuplicateOutput(&device).map_err(|e| {
            if e.code() == E_ACCESSDENIED {
                HostError::AccessDenied(format!("IDXGIOutput1::DuplicateOutput denied: {e}"))
            } else if e.code() == DXGI_ERROR_ACCESS_LOST {
                HostError::AccessLost(format!("IDXGIOutput1::DuplicateOutput access lost: {e}"))
            } else {
                HostError::Capture(format!("IDXGIOutput1::DuplicateOutput failed: {e}"))
            }
        })?;
        Ok((CreateDXGIFactory1::<IDXGIFactory1>().ok(), device, context, adapter_luid, dupl, bounds, width, height))
    }

    unsafe fn create_staging_texture(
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
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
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
            .map_err(|e| HostError::Capture(format!("CreateTexture2D staging failed: {e}")))?;
        tex.ok_or_else(|| HostError::Capture("CreateTexture2D returned None".into()))
    }

    impl ScreenCapturer for DxgiCapturer {
        fn name(&self) -> &'static str {
            "DxgiCapturer"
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

        fn set_zero_copy_gpu(&mut self, enabled: bool) {
            self.zero_copy_gpu = enabled;
        }

        fn capture_next(&mut self) -> Result<Option<CapturedFrame>, HostError> {
            unsafe {
                if let Some(ref factory) = self.factory {
                    if !factory.IsCurrent().as_bool() {
                        self.recreate()?;
                    }
                }
                let total_timeout_ms = (1000 / self.fps.max(1) as u32).clamp(2, 33);
                let deadline = Instant::now() + Duration::from_millis(total_timeout_ms as u64);

                for _retry in 0..16 {
                    let remaining_ms = deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(total_timeout_ms as u128) as u32;
                    let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                    let mut resource = None;
                    if let Err(err) =
                        self.duplication
                            .AcquireNextFrame(remaining_ms, &mut frame_info, &mut resource)
                    {
                        let code = err.code();
                        if code == DXGI_ERROR_WAIT_TIMEOUT {
                            return Ok(None);
                        }
                        if code == DXGI_ERROR_ACCESS_LOST {
                            self.recreate()?;
                            return Ok(None);
                        }
                        if code == E_ACCESSDENIED {
                            return Err(HostError::AccessDenied(format!(
                                "AcquireNextFrame denied: {err}"
                            )));
                        }
                        return Err(HostError::Capture(format!("AcquireNextFrame failed: {err}")));
                    }

                    // Outcome distinguishes real frames (`Some(frame)`), early non-image skips
                    // (`Ok(None)` with `early_skip = true`, retry within the same frame slot),
                    // terminal skips (`early_skip = false`), and mode/dimension mismatches that
                    // require `recreate()` strictly after `ReleaseFrame()`.
                    let mut early_skip = false;
                    let mut need_recreate = false;
                    let res = (|| -> Result<Option<CapturedFrame>, HostError> {
                        // Skip pure pointer/metadata updates (`LastPresentTime == 0 && AccumulatedFrames == 0`):
                        // - Before the first desktop present, the DXGI surface can be uninitialized all-black.
                        // - After the first desktop present, retry within the same frame slot instead of
                        //   returning early and sleeping away an entire 16.67ms frame period.
                        if frame_info.LastPresentTime == 0 && frame_info.AccumulatedFrames == 0 {
                            if self.has_desktop_image {
                                early_skip = true;
                                return Ok(None);
                            }
                            if self.empty_present_skips < MAX_INITIAL_EMPTY_PRESENT_SKIPS {
                                self.empty_present_skips += 1;
                                return Ok(None);
                            }
                        } else {
                            self.has_desktop_image = true;
                        }
                        // Query DXGI dirty-rect / moved-rect metadata when we already have a cached frame
                        // so unchanged frames skip GPU->CPU copies and 16MB FNV-1a hashing completely.
                        let mut dirty_rects_only: Option<Vec<(i32, i32, i32, i32)>> = None;
                        let mut dxgi_confirmed_move = false;
                        if self.has_desktop_image && (self.last_bgra.is_some() || self.zero_copy_gpu) {
                            let meta_bytes = frame_info.TotalMetadataBufferSize as usize;
                            if meta_bytes == 0 && frame_info.AccumulatedFrames == 0 {
                                early_skip = true;
                                return Ok(None);
                            }
                            if meta_bytes > 0 {
                                if self.meta_buf.len() < meta_bytes {
                                    self.meta_buf.resize(meta_bytes, 0);
                                }
                                let mut move_bytes_req = 0u32;
                                let move_cap =
                                    meta_bytes / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                                let move_res = if move_cap > 0 {
                                    self.duplication.GetFrameMoveRects(
                                        meta_bytes as u32,
                                        self.meta_buf.as_mut_ptr() as *mut DXGI_OUTDUPL_MOVE_RECT,
                                        &mut move_bytes_req,
                                    )
                                } else {
                                    Ok(())
                                };
                                let move_count = (move_bytes_req as usize)
                                    / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>().max(1);
                                if move_res.is_ok() && move_count > 0 {
                                    dxgi_confirmed_move = true;
                                } else if move_res.is_ok() && move_count == 0 {
                                    let dirty_cap = meta_bytes / std::mem::size_of::<RECT>();
                                    let mut dirty_bytes_req = 0u32;
                                    if dirty_cap > 0
                                        && self
                                            .duplication
                                            .GetFrameDirtyRects(
                                                meta_bytes as u32,
                                                self.meta_buf.as_mut_ptr() as *mut RECT,
                                                &mut dirty_bytes_req,
                                            )
                                            .is_ok()
                                    {
                                        let dirty_count = (dirty_bytes_req as usize)
                                            / std::mem::size_of::<RECT>().max(1);
                                        if dirty_count == 0 {
                                            early_skip = true;
                                            return Ok(None);
                                        }
                                        let rect_slice = std::slice::from_raw_parts(
                                            self.meta_buf.as_ptr() as *const RECT,
                                            dirty_count,
                                        );
                                        let rects: Vec<(i32, i32, i32, i32)> = rect_slice
                                            .iter()
                                            .map(|r| (r.left, r.top, r.right, r.bottom))
                                            .collect();
                                        dirty_rects_only = Some(rects);
                                    }
                                }
                            }
                        }

                        let Some(res) = resource else {
                            return Ok(None);
                        };
                        let gpu_tex: ID3D11Texture2D = res
                            .cast()
                            .map_err(|e| HostError::Capture(format!("resource cast to Texture2D: {e}")))?;
                        let mut gpu_desc = D3D11_TEXTURE2D_DESC::default();
                        gpu_tex.GetDesc(&mut gpu_desc);
                        if gpu_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                            return Err(HostError::Capture(format!(
                                "unsupported DXGI desktop format {:?} (expected B8G8R8A8_UNORM)",
                                gpu_desc.Format
                            )));
                        }
                        if gpu_desc.Width < 2
                            || gpu_desc.Height < 2
                            || (gpu_desc.Width & !1) != self.width as u32
                            || (gpu_desc.Height & !1) != self.height as u32
                        {
                            let dims = (gpu_desc.Width, gpu_desc.Height);
                            if self.last_dim_mismatch != Some(dims) {
                                tracing::info!(
                                    expected_w = self.width,
                                    expected_h = self.height,
                                    got_w = gpu_desc.Width,
                                    got_h = gpu_desc.Height,
                                    "DXGI output dimensions changed; recreating duplication"
                                );
                                self.last_dim_mismatch = Some(dims);
                                need_recreate = true;
                                return Ok(None);
                            }
                            return Err(HostError::Capture(format!(
                                "DXGI output dimensions {}x{} persistently mismatch {}x{}",
                                gpu_desc.Width, gpu_desc.Height, self.width, self.height
                            )));
                        }
                        self.last_dim_mismatch = None;
                        let max_w = self.width as u32;
                        let max_h = self.height as u32;
                        if self.zero_copy_gpu {
                            if let Some(gpu_slot) = self.acquire_gpu_ring_slot() {
                                let src_box = D3D11_BOX {
                                    left: 0,
                                    top: 0,
                                    front: 0,
                                    right: max_w,
                                    bottom: max_h,
                                    back: 1,
                                };
                                self.context.CopySubresourceRegion(
                                    &gpu_slot.texture,
                                    0,
                                    0,
                                    0,
                                    0,
                                    &gpu_tex,
                                    0,
                                    Some(&src_box),
                                );
                                self.seq += 1;
                                self.content_gen = self.content_gen.wrapping_add(1);
                                let ts = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_micros() as u64;
                                let frame_hash = self
                                    .content_gen
                                    .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                                    ^ ((self.width as u64) << 32)
                                    ^ (self.height as u64);
                                self.last_hash = Some(frame_hash);
                                self.last_bgra = None;
                                let frame = CapturedFrame {
                                    seq: self.seq,
                                    timestamp_us: ts,
                                    width: self.width,
                                    height: self.height,
                                    stride: (self.width as usize) * 4,
                                    bgra: Arc::new(Vec::new()),
                                    gpu_surface: Some(gpu_slot),
                                    dirty: true,
                                    frame_hash,
                                    is_dual_atlas: false,
                                };
                                frame.validate()?;
                                return Ok(Some(frame));
                            }
                        }
                        let partial_boxes = compute_partial_dirty_boxes(
                            self.last_bgra.is_some(),
                            dirty_rects_only.as_deref(),
                            max_w,
                            max_h,
                        );

                        if let Some(ref boxes) = partial_boxes {
                            for &(l, t, r, b) in boxes {
                                let src_box = D3D11_BOX {
                                    left: l,
                                    top: t,
                                    front: 0,
                                    right: r,
                                    bottom: b,
                                    back: 1,
                                };
                                self.context.CopySubresourceRegion(
                                    &self.staging,
                                    0,
                                    l,
                                    t,
                                    0,
                                    &gpu_tex,
                                    0,
                                    Some(&src_box),
                                );
                            }
                        } else {
                            let src_box = D3D11_BOX {
                                left: 0,
                                top: 0,
                                front: 0,
                                right: max_w,
                                bottom: max_h,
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
                        }

                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                        self.context
                            .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                            .map_err(|e| HostError::Capture(format!("staging Map failed: {e}")))?;

                        let w = self.width as usize;
                        let h = self.height as usize;
                        let dst_stride = w * 4;
                        let byte_len = dst_stride * h;
                        let src_stride = mapped.RowPitch as usize;
                        let src_ptr = mapped.pData as *const u8;

                        let verified_dirty = if let (Some(ref rects), Some(ref prev)) =
                            (&dirty_rects_only, &self.last_bgra)
                        {
                            if dirty_rects_unchanged(prev, dst_stride, w, h, rects, |y| {
                                std::slice::from_raw_parts(src_ptr.add(y * src_stride), dst_stride)
                            }) {
                                self.context.Unmap(&self.staging, 0);
                                early_skip = true;
                                return Ok(None);
                            }
                            true
                        } else {
                            false
                        };

                        let prev_arc = self.last_bgra.clone();
                        let mut bgra = self.acquire_pooled_bgra(byte_len);
                        if let (Some(ref boxes), Some(ref prev)) = (&partial_boxes, &prev_arc) {
                            bgra.copy_from_slice(prev);
                            for &(l, t, r, b) in boxes {
                                let x_off = (l as usize) * 4;
                                let span = ((r - l) as usize) * 4;
                                for y in (t as usize)..(b as usize) {
                                    let src_row = std::slice::from_raw_parts(
                                        src_ptr.add(y * src_stride + x_off),
                                        span,
                                    );
                                    let dst_off = y * dst_stride + x_off;
                                    bgra[dst_off..dst_off + span].copy_from_slice(src_row);
                                }
                            }
                        } else {
                            for y in 0..h {
                                let src_row = std::slice::from_raw_parts(
                                    src_ptr.add(y * src_stride),
                                    dst_stride,
                                );
                                bgra[y * dst_stride..(y + 1) * dst_stride].copy_from_slice(src_row);
                            }
                        }
                        self.context.Unmap(&self.staging, 0);

                        self.seq += 1;
                        let ts = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_micros() as u64;
                        let (frame_hash, dirty) =
                            if verified_dirty || (dxgi_confirmed_move && frame_info.AccumulatedFrames > 0) {
                                // `dirty_rects_unchanged` or DXGI move-rect metadata already confirmed
                                // changed pixels; skip the 16.4 MiB full-frame FNV-1a pass on scroll frames.
                                self.content_gen = self.content_gen.wrapping_add(1);
                                let token = self
                                    .content_gen
                                    .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                                    ^ ((self.width as u64) << 16)
                                    ^ (self.height as u64);
                                (token, true)
                            } else {
                                let hval = hash_frame_bytes(&bgra);
                                let is_dirty = self.last_hash != Some(hval);
                                (hval, is_dirty)
                            };
                        if !dirty && self.last_bgra.is_some() {
                            early_skip = true;
                            return Ok(None);
                        }
                        self.last_hash = Some(frame_hash);
                        let bgra_arc = std::sync::Arc::new(bgra);
                        self.last_bgra = Some(std::sync::Arc::clone(&bgra_arc));
                        self.store_pooled_bgra(&bgra_arc);

                        let frame = CapturedFrame {
                            seq: self.seq,
                            timestamp_us: ts,
                            width: self.width,
                            height: self.height,
                            stride: dst_stride,
                            bgra: bgra_arc,
                            gpu_surface: None,
                            dirty,
                            frame_hash,
                            is_dual_atlas: false,
                        };
                        frame.validate()?;
                        Ok(Some(frame))
                    })();

                    let _ = self.duplication.ReleaseFrame();
                    if need_recreate {
                        self.recreate()?;
                        return Ok(None);
                    }
                    match res {
                        Ok(None) if early_skip && Instant::now() < deadline => continue,
                        other => return other,
                    }
                }
                Ok(None)
            }
        }
    }
}

#[cfg(windows)]
pub use win_impl::DxgiCapturer;

#[cfg(not(windows))]
pub struct DxgiCapturer;

#[cfg(not(windows))]
impl DxgiCapturer {
    pub fn new(_fps: u8) -> Result<Self, HostError> {
        Err(HostError::Capture("DxgiCapturer requires Windows".into()))
    }

    pub fn new_for_monitor(_monitor_index: u32, _fps: u8) -> Result<Self, HostError> {
        Err(HostError::Capture("DxgiCapturer requires Windows".into()))
    }
}

#[cfg(not(windows))]
impl ScreenCapturer for DxgiCapturer {
    fn name(&self) -> &'static str {
        "DxgiCapturer"
    }

    fn dimensions(&self) -> (u16, u16) {
        (0, 0)
    }

    fn fps(&self) -> u8 {
        60
    }

    fn capture_next(&mut self) -> Result<Option<CapturedFrame>, HostError> {
        Err(HostError::Capture("DxgiCapturer requires Windows".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_dirty_boxes_gated_on_last_bgra_and_area_threshold() {
        let small = [(10, 10, 60, 60)];
        // Without cached `last_bgra` (e.g. zero-copy fallback), partial copy MUST be disabled!
        assert_eq!(compute_partial_dirty_boxes(false, Some(&small), 1920, 1080), None);
        // With cached `last_bgra` and small dirty area (<30%), partial boxes are returned.
        assert_eq!(
            compute_partial_dirty_boxes(true, Some(&small), 1920, 1080),
            Some(vec![(10, 10, 60, 60)])
        );
        // Large dirty area (>=30%) falls back to full-frame copy.
        let large = [(0, 0, 1200, 1000)];
        assert_eq!(compute_partial_dirty_boxes(true, Some(&large), 1920, 1080), None);
    }
}
