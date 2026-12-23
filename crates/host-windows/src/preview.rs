//! Out-of-session host preview thumbnail encoding (Windows Imaging Component JPEG) and
//! display-power (`GUID_CONSOLE_DISPLAY_STATE`) screen-off detection.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use crate::capture::CapturedFrame;
use crate::error::HostError;

pub const MAX_PREVIEW_WIDTH: u32 = 640;
pub const MAX_PREVIEW_HEIGHT: u32 = 360;
pub const PREVIEW_JPEG_QUALITY: f32 = 0.62;
pub const PREVIEW_JPEG_FALLBACK_QUALITY: f32 = 0.45;
pub const PREVIEW_JPEG_SOFT_CAP: usize = 58 * 1024;
pub const PREVIEW_JPEG_HARD_CAP: usize = 64 * 1024;

/// Computes aspect-preserving, even thumbnail dimensions strictly `<= 640x360` (`>= 2x2`).
pub fn compute_preview_dims(src_w: u32, src_h: u32) -> (u32, u32) {
    let sw = src_w.max(2);
    let sh = src_h.max(2);
    let (mut dw, mut dh) = if sw <= MAX_PREVIEW_WIDTH && sh <= MAX_PREVIEW_HEIGHT {
        (sw, sh)
    } else {
        let scale_w = MAX_PREVIEW_WIDTH as f64 / sw as f64;
        let scale_h = MAX_PREVIEW_HEIGHT as f64 / sh as f64;
        let scale = scale_w.min(scale_h);
        (
            ((sw as f64 * scale).round() as u32).clamp(2, MAX_PREVIEW_WIDTH),
            ((sh as f64 * scale).round() as u32).clamp(2, MAX_PREVIEW_HEIGHT),
        )
    };
    dw = (dw & !1).clamp(2, MAX_PREVIEW_WIDTH);
    dh = (dh & !1).clamp(2, MAX_PREVIEW_HEIGHT);
    (dw, dh)
}

/// Fast strided-safe area/box BGRA downscaler producing tightly packed `dst_w * 4` stride output.
pub fn downscale_bgra_to_preview(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let sw = src_w.max(1) as usize;
    let sh = src_h.max(1) as usize;
    let dw = dst_w.max(1) as usize;
    let dh = dst_h.max(1) as usize;
    let row_bytes = dw * 4;
    let mut dst = vec![0u8; row_bytes * dh];
    if src_stride < sw * 4 || src.len() < src_stride * (sh - 1) + sw * 4 {
        return dst;
    }

    if sw == dw && sh == dh {
        for y in 0..sh {
            let s_off = y * src_stride;
            let d_off = y * row_bytes;
            dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
        }
        return dst;
    }

    for dy in 0..dh {
        let sy0 = dy * sh / dh;
        let sy1 = ((dy + 1) * sh / dh).max(sy0 + 1).min(sh);
        for dx in 0..dw {
            let sx0 = dx * sw / dw;
            let sx1 = ((dx + 1) * sw / dw).max(sx0 + 1).min(sw);
            let mut sum_b = 0u32;
            let mut sum_g = 0u32;
            let mut sum_r = 0u32;
            let mut count = 0u32;
            let step_y = ((sy1 - sy0) / 4).max(1);
            let step_x = ((sx1 - sx0) / 4).max(1);
            let mut sy = sy0;
            while sy < sy1 {
                let row = sy * src_stride;
                let mut sx = sx0;
                while sx < sx1 {
                    let off = row + sx * 4;
                    sum_b += src[off] as u32;
                    sum_g += src[off + 1] as u32;
                    sum_r += src[off + 2] as u32;
                    count += 1;
                    sx += step_x;
                }
                sy += step_y;
            }
            let d_off = dy * row_bytes + dx * 4;
            if let (Some(b), Some(g), Some(r)) = (
                sum_b.checked_div(count),
                sum_g.checked_div(count),
                sum_r.checked_div(count),
            ) {
                dst[d_off] = b as u8;
                dst[d_off + 1] = g as u8;
                dst[d_off + 2] = r as u8;
                dst[d_off + 3] = 255;
            }
        }
    }
    dst
}

/// Returns `true` when `>= 99.5%` of stride-4 sampled BGRA pixels are near-black (`<= 3`),
/// indicating a powered-off, sleeping, or blanked panel.
pub fn is_preview_frame_black(bgra: &[u8], w: u32, h: u32) -> bool {
    let width = w as usize;
    let height = h as usize;
    let row_bytes = width * 4;
    if width == 0 || height == 0 || bgra.len() < row_bytes * height {
        return true;
    }
    let step_x = if width >= 32 { 4 } else { 1 };
    let step_y = if height >= 32 { 4 } else { 1 };
    let mut total = 0u64;
    let mut black = 0u64;
    let mut y = 0usize;
    while y < height {
        let row = y * row_bytes;
        let mut x = 0usize;
        while x < width {
            let off = row + x * 4;
            total += 1;
            if bgra[off] <= 3 && bgra[off + 1] <= 3 && bgra[off + 2] <= 3 {
                black += 1;
            }
            x += step_x;
        }
        y += step_y;
    }
    total == 0 || black * 1000 >= total * 995
}

/// Encodes tightly packed `32bpp BGRA` pixels into a bounded JFIF JPEG using Windows Imaging
/// Component (WIC) with zero external image crate bloat.
pub fn encode_bgra_to_jpeg(
    bgra: &[u8],
    w: u32,
    h: u32,
    quality: f32,
) -> Result<Vec<u8>, HostError> {
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| HostError::Capture("preview dimensions overflow".into()))?;
    if w < 2 || h < 2 || bgra.len() < expected {
        return Err(HostError::Capture("invalid preview BGRA buffer".into()));
    }

    #[cfg(windows)]
    {
        use windows::core::{PCWSTR, PWSTR};
        use windows::Win32::Foundation::{HGLOBAL, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
        use windows::Win32::Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
            IWICImagingFactory, WICBitmapEncoderNoCache,
        };
        use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PROPBAG2};
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED, STREAM_SEEK_END, STREAM_SEEK_SET,
        };
        use windows::Win32::System::Variant::VARIANT;

        struct ComGuard {
            should_uninit: bool,
        }
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.should_uninit {
                    unsafe { CoUninitialize() };
                }
            }
        }

        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let should_uninit = hr == S_OK || hr == S_FALSE;
            if !should_uninit && hr != RPC_E_CHANGED_MODE {
                return Err(HostError::Capture(format!(
                    "CoInitializeEx failed: 0x{:08X}",
                    hr.0 as u32
                )));
            }
            let _com = ComGuard { should_uninit };

            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| HostError::Capture(format!("WIC factory init failed: {e}")))?;
            let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)
                .map_err(|e| HostError::Capture(format!("CreateStreamOnHGlobal failed: {e}")))?;
            let encoder = factory
                .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
                .map_err(|e| HostError::Capture(format!("WIC CreateEncoder failed: {e}")))?;
            encoder
                .Initialize(&stream, WICBitmapEncoderNoCache)
                .map_err(|e| HostError::Capture(format!("WIC encoder init failed: {e}")))?;

            let mut frame = None;
            let mut prop_bag = None;
            encoder
                .CreateNewFrame(&mut frame, &mut prop_bag)
                .map_err(|e| HostError::Capture(format!("WIC CreateNewFrame failed: {e}")))?;
            let frame = frame
                .ok_or_else(|| HostError::Capture("WIC CreateNewFrame returned None".into()))?;
            let prop_bag = prop_bag
                .ok_or_else(|| HostError::Capture("WIC CreateNewFrame returned no props".into()))?;

            let mut prop_name: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
            let prop = PROPBAG2 {
                pstrName: PWSTR(prop_name.as_mut_ptr()),
                ..Default::default()
            };
            let q_val = VARIANT::from(quality.clamp(0.2, 0.95));
            let _ = prop_bag.Write(1, &prop, &q_val);

            frame
                .Initialize(&prop_bag)
                .map_err(|e| HostError::Capture(format!("WIC frame init failed: {e}")))?;
            frame
                .SetSize(w, h)
                .map_err(|e| HostError::Capture(format!("WIC SetSize failed: {e}")))?;
            // WIC JPEG encoder does NOT support 32bppBGRA directly; passing BGRA while
            // SetPixelFormat silently negotiates 24bppBGR causes phase-shifted grayscale
            // vertical stripes. Explicitly pack into tight 24bppBGR and verify format!
            let pixel_count = (w as usize) * (h as usize);
            let mut bgr24 = Vec::with_capacity(pixel_count * 3);
            for px in bgra[..expected].chunks_exact(4) {
                bgr24.push(px[0]); // B
                bgr24.push(px[1]); // G
                bgr24.push(px[2]); // R
            }
            let mut fmt = GUID_WICPixelFormat24bppBGR;
            frame
                .SetPixelFormat(&mut fmt)
                .map_err(|e| HostError::Capture(format!("WIC SetPixelFormat failed: {e}")))?;
            if fmt != GUID_WICPixelFormat24bppBGR {
                return Err(HostError::Capture(
                    "WIC JPEG encoder rejected 24bppBGR pixel format".into(),
                ));
            }
            let stride = w * 3;
            frame
                .WritePixels(h, stride, &bgr24)
                .map_err(|e| HostError::Capture(format!("WIC WritePixels failed: {e}")))?;
            frame
                .Commit()
                .map_err(|e| HostError::Capture(format!("WIC frame commit failed: {e}")))?;
            encoder
                .Commit()
                .map_err(|e| HostError::Capture(format!("WIC encoder commit failed: {e}")))?;
            let _ = PCWSTR::null();

            let mut end_pos = 0u64;
            stream
                .Seek(0, STREAM_SEEK_END, Some(&mut end_pos))
                .map_err(|e| HostError::Capture(format!("IStream seek end failed: {e}")))?;
            if !(4..=(2 * 1024 * 1024)).contains(&end_pos) {
                return Err(HostError::Capture(format!(
                    "unexpected WIC jpeg size: {end_pos}"
                )));
            }
            stream
                .Seek(0, STREAM_SEEK_SET, None)
                .map_err(|e| HostError::Capture(format!("IStream seek start failed: {e}")))?;

            let total_len = end_pos as usize;
            let mut out = vec![0u8; total_len];
            let mut offset = 0usize;
            while offset < total_len {
                let mut read = 0u32;
                let hr = stream.Read(
                    out[offset..].as_mut_ptr() as *mut core::ffi::c_void,
                    (total_len - offset) as u32,
                    Some(&mut read),
                );
                if hr.is_err() || read == 0 {
                    return Err(HostError::Capture(format!(
                        "IStream read failed at {offset}/{total_len}: 0x{:08X}",
                        hr.0 as u32
                    )));
                }
                offset += read as usize;
            }
            if out.len() < 2 || out[0] != 0xFF || out[1] != 0xD8 {
                return Err(HostError::Capture(
                    "WIC output missing JPEG SOI marker".into(),
                ));
            }
            Ok(out)
        }
    }

    #[cfg(not(windows))]
    {
        let _ = quality;
        Err(HostError::Capture(
            "WIC preview JPEG encoding is only available on Windows".into(),
        ))
    }
}

/// Downscales a captured BGRA frame, filters out pure-black/screen-off frames (`Ok(None)`), and
/// encodes a bounded `<= 64 KiB` JPEG thumbnail.
pub fn encode_captured_frame_to_preview(
    frame: &CapturedFrame,
) -> Result<Option<(u16, u16, Vec<u8>)>, HostError> {
    let sw = frame.width as u32;
    let sh = frame.height as u32;
    let (dw, dh) = compute_preview_dims(sw, sh);
    let scaled = downscale_bgra_to_preview(&frame.bgra, sw, sh, frame.stride, dw, dh);
    if is_preview_frame_black(&scaled, dw, dh) {
        return Ok(None);
    }
    let mut jpeg = encode_bgra_to_jpeg(&scaled, dw, dh, PREVIEW_JPEG_QUALITY)?;
    if jpeg.len() > PREVIEW_JPEG_SOFT_CAP {
        jpeg = encode_bgra_to_jpeg(&scaled, dw, dh, PREVIEW_JPEG_FALLBACK_QUALITY)?;
    }
    if jpeg.len() > PREVIEW_JPEG_HARD_CAP {
        return Ok(None);
    }
    Ok(Some((dw as u16, dh as u16, jpeg)))
}

/// Tracks Windows console display power state (`0 = Off`, `1 = On`, `2 = Dimmed`) using
/// `PowerSettingRegisterNotification(GUID_CONSOLE_DISPLAY_STATE)`.
pub struct DisplayPowerWatcher {
    state: Arc<AtomicU8>,
    #[cfg(windows)]
    reg_handle: isize,
    #[cfg(windows)]
    ctx_ptr: *mut AtomicU8,
}

#[cfg(windows)]
unsafe impl Send for DisplayPowerWatcher {}
#[cfg(windows)]
unsafe impl Sync for DisplayPowerWatcher {}

#[cfg(windows)]
unsafe extern "system" fn power_setting_cb(
    context: *const core::ffi::c_void,
    r#type: u32,
    setting: *const core::ffi::c_void,
) -> u32 {
    use windows::Win32::System::Power::POWERBROADCAST_SETTING;
    use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
    use windows::Win32::UI::WindowsAndMessaging::PBT_POWERSETTINGCHANGE;

    if r#type == PBT_POWERSETTINGCHANGE && !context.is_null() && !setting.is_null() {
        let pbs = &*(setting as *const POWERBROADCAST_SETTING);
        if pbs.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && pbs.DataLength >= 4 {
            let mut val_bytes = [0u8; 4];
            std::ptr::copy_nonoverlapping(pbs.Data.as_ptr(), val_bytes.as_mut_ptr(), 4);
            let display_state = u32::from_le_bytes(val_bytes).min(2) as u8;
            let state_atom = &*(context as *const AtomicU8);
            state_atom.store(display_state, Ordering::Release);
        }
    }
    0
}

impl DisplayPowerWatcher {
    pub fn new(mock_mode: bool) -> Self {
        let state = Arc::new(AtomicU8::new(1));
        #[cfg(windows)]
        {
            if mock_mode {
                return Self {
                    state,
                    reg_handle: 0,
                    ctx_ptr: std::ptr::null_mut(),
                };
            }
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::System::Power::{
                PowerSettingRegisterNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS,
            };
            use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
            use windows::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;

            let raw_ctx = Arc::into_raw(Arc::clone(&state)) as *mut AtomicU8;
            let params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(power_setting_cb),
                Context: raw_ctx as *mut core::ffi::c_void,
            };
            let mut reg: *mut core::ffi::c_void = std::ptr::null_mut();
            let err = unsafe {
                PowerSettingRegisterNotification(
                    &GUID_CONSOLE_DISPLAY_STATE,
                    DEVICE_NOTIFY_CALLBACK,
                    HANDLE(&params as *const _ as *mut core::ffi::c_void),
                    &mut reg,
                )
            };
            if err.0 == 0 && !reg.is_null() {
                Self {
                    state,
                    reg_handle: reg as isize,
                    ctx_ptr: raw_ctx,
                }
            } else {
                unsafe {
                    drop(Arc::from_raw(raw_ctx));
                }
                tracing::debug!(code = err.0, "GUID_CONSOLE_DISPLAY_STATE registration skipped");
                Self {
                    state,
                    reg_handle: 0,
                    ctx_ptr: std::ptr::null_mut(),
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = mock_mode;
            Self { state }
        }
    }

    pub fn is_display_off(&self) -> bool {
        self.state.load(Ordering::Acquire) == 0
    }

    pub fn state_atomic(&self) -> Arc<AtomicU8> {
        Arc::clone(&self.state)
    }
}

#[cfg(windows)]
impl Drop for DisplayPowerWatcher {
    fn drop(&mut self) {
        use windows::Win32::System::Power::{PowerSettingUnregisterNotification, HPOWERNOTIFY};
        if self.reg_handle != 0 {
            unsafe {
                let _ = PowerSettingUnregisterNotification(HPOWERNOTIFY(self.reg_handle));
            }
            self.reg_handle = 0;
        }
        if !self.ctx_ptr.is_null() {
            unsafe {
                drop(Arc::from_raw(self.ctx_ptr));
            }
            self.ctx_ptr = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_preview_dims_preserves_aspect_and_even_bounds() {
        assert_eq!(compute_preview_dims(2560, 1600), (576, 360));
        assert_eq!(compute_preview_dims(1920, 1080), (640, 360));
        assert_eq!(compute_preview_dims(1080, 1920), (202, 360));
        assert_eq!(compute_preview_dims(400, 300), (400, 300));
    }

    #[test]
    fn is_preview_frame_black_distinguishes_off_from_ui_content() {
        let w = 64u32;
        let h = 36u32;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for px in buf.chunks_exact_mut(4) {
            px[3] = 255;
        }
        assert!(is_preview_frame_black(&buf, w, h));

        // Paint a visible UI patch
        for y in 4..20 {
            for x in 4..24 {
                let off = ((y * w + x) * 4) as usize;
                buf[off] = 200;
                buf[off + 1] = 140;
                buf[off + 2] = 60;
            }
        }
        assert!(!is_preview_frame_black(&buf, w, h));
    }

    #[cfg(windows)]
    #[test]
    fn encode_bgra_to_jpeg_produces_bounded_valid_jfif() {
        let w = 640u32;
        let h = 360u32;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                bgra[off] = (x % 256) as u8;
                bgra[off + 1] = (y % 256) as u8;
                bgra[off + 2] = ((x + y) % 256) as u8;
                bgra[off + 3] = 255;
            }
        }
        let jpeg = encode_bgra_to_jpeg(&bgra, w, h, PREVIEW_JPEG_QUALITY).expect("WIC jpeg");
        assert!(jpeg.len() > 256 && jpeg.len() <= PREVIEW_JPEG_HARD_CAP);
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
    }

    #[cfg(windows)]
    #[test]
    fn encode_bgra_to_jpeg_preserves_rgb_color_bars_without_stripes() {
        use windows::Win32::Foundation::{HGLOBAL, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
        use windows::Win32::Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_WICPixelFormat24bppBGR, IWICImagingFactory,
            WICDecodeMetadataCacheOnDemand,
        };
        use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED, STREAM_SEEK_SET,
        };

        let w = 120u32;
        let h = 60u32;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                let (b, g, r) = if x < 40 {
                    (0u8, 0u8, 255u8) // Red
                } else if x < 80 {
                    (0u8, 255u8, 0u8) // Green
                } else {
                    (255u8, 0u8, 0u8) // Blue
                };
                bgra[off] = b;
                bgra[off + 1] = g;
                bgra[off + 2] = r;
                bgra[off + 3] = 255;
            }
        }
        let jpeg = encode_bgra_to_jpeg(&bgra, w, h, 0.85).expect("encode rgb bars");

        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let should_uninit = hr == S_OK || hr == S_FALSE;
            assert!(should_uninit || hr == RPC_E_CHANGED_MODE);

            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();
            let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true).unwrap();
            let mut written = 0u32;
            let whr = stream.Write(
                jpeg.as_ptr() as *const core::ffi::c_void,
                jpeg.len() as u32,
                Some(&mut written),
            );
            assert!(whr.is_ok() && written as usize == jpeg.len());
            stream.Seek(0, STREAM_SEEK_SET, None).unwrap();

            let decoder = factory
                .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
                .unwrap();
            let frame = decoder.GetFrame(0).unwrap();
            let mut dw = 0u32;
            let mut dh = 0u32;
            frame.GetSize(&mut dw, &mut dh).unwrap();
            assert_eq!((dw, dh), (w, h));
            let fmt = frame.GetPixelFormat().unwrap();
            assert_eq!(fmt, GUID_WICPixelFormat24bppBGR);

            let stride = w * 3;
            let mut decoded = vec![0u8; (stride * h) as usize];
            frame.CopyPixels(std::ptr::null(), stride, &mut decoded).unwrap();

            let sample = |x: u32, y: u32| -> (u8, u8, u8) {
                let off = ((y * stride) + x * 3) as usize;
                (decoded[off + 2], decoded[off + 1], decoded[off]) // (R, G, B)
            };
            let (rr, rg, rb) = sample(20, 30);
            let (gr, gg, gb) = sample(60, 30);
            let (br, bg, bb) = sample(100, 30);
            assert!(rr > 200 && rg < 50 && rb < 50, "Red bar corrupted: ({rr},{rg},{rb})");
            assert!(gg > 200 && gr < 50 && gb < 50, "Green bar corrupted: ({gr},{gg},{gb})");
            assert!(bb > 200 && br < 50 && bg < 50, "Blue bar corrupted: ({br},{bg},{bb})");

            if should_uninit {
                CoUninitialize();
            }
        }
    }
}
