use crate::capture::{CaptureBounds, CapturedFrame, ScreenCapturer};
use crate::error::HostError;

#[cfg(windows)]
mod win_impl {
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows::core::Interface;
    use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Dxgi::{
        IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST,
        DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    };

    use super::*;
    use crate::pipeline::hash_frame_bytes;

    pub struct DxgiCapturer {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        duplication: IDXGIOutputDuplication,
        staging: ID3D11Texture2D,
        bounds: CaptureBounds,
        width: u16,
        height: u16,
        fps: u8,
        seq: u64,
        last_hash: Option<u64>,
    }

    impl DxgiCapturer {
        pub fn new(fps: u8) -> Result<Self, HostError> {
            if fps == 0 {
                return Err(HostError::Capture("DxgiCapturer fps must be > 0".into()));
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
                .map_err(|e| HostError::Capture(format!("D3D11CreateDevice failed: {e}")))?;

                let device =
                    device.ok_or_else(|| HostError::Capture("D3D11CreateDevice returned None".into()))?;
                let context = context
                    .ok_or_else(|| HostError::Capture("D3D11CreateDevice context None".into()))?;

                let (duplication, bounds, width, height) = create_duplication(&device)?;
                let staging = create_staging_texture(&device, width as u32, height as u32)?;

                Ok(Self {
                    device,
                    context,
                    duplication,
                    staging,
                    bounds,
                    width,
                    height,
                    fps,
                    seq: 0,
                    last_hash: None,
                })
            }
        }

        fn recreate(&mut self) -> Result<(), HostError> {
            unsafe {
                let (dupl, bounds, w, h) = create_duplication(&self.device)?;
                if w != self.width || h != self.height {
                    self.staging = create_staging_texture(&self.device, w as u32, h as u32)?;
                    self.width = w;
                    self.height = h;
                }
                self.bounds = bounds;
                self.duplication = dupl;
                self.last_hash = None;
                Ok(())
            }
        }
    }

    unsafe fn create_duplication(
        device: &ID3D11Device,
    ) -> Result<(IDXGIOutputDuplication, CaptureBounds, u16, u16), HostError> {
        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| HostError::Capture(format!("IDXGIDevice cast failed: {e}")))?;
        let adapter = dxgi_device
            .GetAdapter()
            .map_err(|e| HostError::Capture(format!("GetAdapter failed: {e}")))?;

        // Prefer the Windows primary display (DesktopCoordinates top-left == (0, 0)),
        // falling back cleanly to EnumOutputs(0) if no output starts at origin.
        let mut chosen_output = None;
        let mut fallback_output = None;
        let mut idx = 0u32;
        while let Ok(out) = adapter.EnumOutputs(idx) {
            if let Ok(desc) = out.GetDesc() {
                if desc.AttachedToDesktop.as_bool() {
                    let rc = desc.DesktopCoordinates;
                    if rc.left == 0 && rc.top == 0 {
                        chosen_output = Some((out, desc));
                        break;
                    }
                    if fallback_output.is_none() {
                        fallback_output = Some((out, desc));
                    }
                }
            }
            idx += 1;
        }
        let (output, desc) = match chosen_output.or(fallback_output) {
            Some(pair) => pair,
            None => {
                let out = adapter
                    .EnumOutputs(0)
                    .map_err(|e| HostError::Capture(format!("EnumOutputs(0) failed: {e}")))?;
                let desc = out
                    .GetDesc()
                    .map_err(|e| HostError::Capture(format!("IDXGIOutput::GetDesc failed: {e}")))?;
                (out, desc)
            }
        };

        let rc = desc.DesktopCoordinates;
        let bounds = CaptureBounds::from_rect(rc.left, rc.top, rc.right, rc.bottom);
        let raw_w = bounds.width.max(2) as u16;
        let raw_h = bounds.height.max(2) as u16;
        let width = raw_w & !1;
        let height = raw_h & !1;

        let output1: IDXGIOutput1 = output
            .cast()
            .map_err(|e| HostError::Capture(format!("IDXGIOutput1 cast failed: {e}")))?;
        let dupl = output1.DuplicateOutput(device).map_err(|e| {
            if e.code() == E_ACCESSDENIED {
                HostError::AccessDenied(format!("IDXGIOutput1::DuplicateOutput denied: {e}"))
            } else if e.code() == DXGI_ERROR_ACCESS_LOST {
                HostError::AccessLost(format!("IDXGIOutput1::DuplicateOutput access lost: {e}"))
            } else {
                HostError::Capture(format!("IDXGIOutput1::DuplicateOutput failed: {e}"))
            }
        })?;
        Ok((dupl, bounds, width, height))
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

        fn capture_next(&mut self) -> Result<Option<CapturedFrame>, HostError> {
            unsafe {
                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource = None;
                let timeout_ms = (1000 / self.fps as u32).clamp(4, 33);
                if let Err(err) =
                    self.duplication
                        .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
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

                let res = (|| -> Result<Option<CapturedFrame>, HostError> {
                    let Some(res) = resource else {
                        return Ok(None);
                    };
                    let gpu_tex: ID3D11Texture2D = res
                        .cast()
                        .map_err(|e| HostError::Capture(format!("resource cast to Texture2D: {e}")))?;
                    let mut gpu_desc = D3D11_TEXTURE2D_DESC::default();
                    gpu_tex.GetDesc(&mut gpu_desc);
                    let src_box = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: (self.width as u32).min(gpu_desc.Width),
                        bottom: (self.height as u32).min(gpu_desc.Height),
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

                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context
                        .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(|e| HostError::Capture(format!("staging Map failed: {e}")))?;

                    let w = self.width as usize;
                    let h = self.height as usize;
                    let dst_stride = w * 4;
                    let src_stride = mapped.RowPitch as usize;
                    let mut bgra = vec![0u8; dst_stride * h];
                    let src_ptr = mapped.pData as *const u8;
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

                    let frame = CapturedFrame {
                        seq: self.seq,
                        timestamp_us: ts,
                        width: self.width,
                        height: self.height,
                        stride: dst_stride,
                        bgra,
                        dirty,
                        frame_hash,
                    };
                    frame.validate()?;
                    Ok(Some(frame))
                })();

                let _ = self.duplication.ReleaseFrame();
                res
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
