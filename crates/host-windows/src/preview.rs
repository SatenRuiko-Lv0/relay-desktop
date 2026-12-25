//! Out-of-session host preview thumbnail encoding (Windows Imaging Component JPEG) and
//! display-power (`GUID_CONSOLE_DISPLAY_STATE`) screen-off detection.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use core_client::{PreviewQualityPreset, LEGACY_PREVIEW_JPEG_BYTES, MAX_PREVIEW_JPEG_BYTES};

use crate::capture::CapturedFrame;
use crate::error::HostError;

pub const MAX_PREVIEW_WIDTH: u32 = 640;
pub const MAX_PREVIEW_HEIGHT: u32 = 360;
pub const PREVIEW_JPEG_QUALITY: f32 = 0.62;
pub const PREVIEW_JPEG_FALLBACK_QUALITY: f32 = 0.45;
pub const PREVIEW_JPEG_SOFT_CAP: usize = 58 * 1024;
pub const PREVIEW_JPEG_HARD_CAP: usize = LEGACY_PREVIEW_JPEG_BYTES;
pub const MAX_PREVIEW_HARD_CAP: usize = MAX_PREVIEW_JPEG_BYTES;

pub const MULTI_PREVIEW_MAGIC: [u8; 4] = *b"RDMP";
pub const MULTI_PREVIEW_VERSION: u8 = 1;
pub const MAX_MULTI_PREVIEW_MONITORS: usize = 4;

/// Negotiated preview encoding budget & clarity preset applied by the preview encoder thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewEncodePolicy {
    pub max_bytes: usize,
    pub quality: PreviewQualityPreset,
}

impl Default for PreviewEncodePolicy {
    fn default() -> Self {
        Self {
            max_bytes: PREVIEW_JPEG_HARD_CAP,
            quality: PreviewQualityPreset::Hd,
        }
    }
}

impl PreviewEncodePolicy {
    pub fn effective_hard_cap(self) -> usize {
        if self.quality == PreviewQualityPreset::Standard {
            PREVIEW_JPEG_HARD_CAP
        } else {
            self.max_bytes.clamp(PREVIEW_JPEG_HARD_CAP, MAX_PREVIEW_HARD_CAP)
        }
    }
}

#[derive(Debug, Clone)]
pub struct MonitorPreviewInput {
    pub monitor_index: u32,
    pub is_primary: bool,
    pub orig_width: u16,
    pub orig_height: u16,
    pub frame: CapturedFrame,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedMultiPreviewEntry {
    pub monitor_index: u8,
    pub is_primary: bool,
    pub orig_width: u16,
    pub orig_height: u16,
    pub jpeg: Vec<u8>,
}

/// Computes aspect-preserving, even thumbnail dimensions strictly `<= (max_w, max_h)` (`>= 2x2`).
pub fn compute_preview_dims_capped(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let cap_w = (max_w & !1).max(2);
    let cap_h = (max_h & !1).max(2);
    let sw = src_w.max(2);
    let sh = src_h.max(2);
    let (mut dw, mut dh) = if sw <= cap_w && sh <= cap_h {
        (sw, sh)
    } else {
        let scale_w = cap_w as f64 / sw as f64;
        let scale_h = cap_h as f64 / sh as f64;
        let scale = scale_w.min(scale_h);
        (
            ((sw as f64 * scale).round() as u32).clamp(2, cap_w),
            ((sh as f64 * scale).round() as u32).clamp(2, cap_h),
        )
    };
    dw = (dw & !1).clamp(2, cap_w);
    dh = (dh & !1).clamp(2, cap_h);
    (dw, dh)
}

/// Computes aspect-preserving, even thumbnail dimensions strictly `<= 640x360` (`>= 2x2`).
pub fn compute_preview_dims(src_w: u32, src_h: u32) -> (u32, u32) {
    compute_preview_dims_capped(src_w, src_h, MAX_PREVIEW_WIDTH, MAX_PREVIEW_HEIGHT)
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
/// indicating a powered-off, sleeping, or blanked panel (works on any strided source buffer).
pub fn is_captured_frame_black(bgra: &[u8], w: u32, h: u32, stride: usize) -> bool {
    let width = w as usize;
    let height = h as usize;
    let row_bytes = width * 4;
    if width == 0 || height == 0 || stride < row_bytes || bgra.len() < stride * (height - 1) + row_bytes {
        return true;
    }
    let step_x = (width / 64).max(1);
    let step_y = (height / 36).max(1);
    let mut total = 0u64;
    let mut black = 0u64;
    let mut y = 0usize;
    while y < height {
        let row = y * stride;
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

fn bgra_to_bgr24(bgra: &[u8], w: u32, h: u32) -> Vec<u8> {
    let expected = (w as usize) * (h as usize) * 4;
    let mut bgr24 = Vec::with_capacity((w as usize) * (h as usize) * 3);
    for px in bgra[..expected].chunks_exact(4) {
        bgr24.push(px[0]);
        bgr24.push(px[1]);
        bgr24.push(px[2]);
    }
    bgr24
}

/// Scales a strided `32bpp BGRA` frame directly to tight `24bpp BGR` using Windows Imaging
/// Component `IWICBitmapScaler` (`Fant`, falling back to `HighQualityCubic` then software box
/// downscale) so small text in home preview cards stays crisp.
pub fn scale_bgra_to_bgr24_hq(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    #[cfg(windows)]
    {
        if let Ok(buf) = scale_bgra_to_bgr24_wic(src, src_w, src_h, src_stride, dst_w, dst_h) {
            return buf;
        }
    }
    let scaled_bgra = downscale_bgra_to_preview(src, src_w, src_h, src_stride, dst_w, dst_h);
    bgra_to_bgr24(&scaled_bgra, dst_w, dst_h)
}

#[cfg(windows)]
mod wic_ctx {
    use std::cell::RefCell;

    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::Graphics::Imaging::{CLSID_WICImagingFactory, IWICImagingFactory};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };

    use crate::error::HostError;

    thread_local! {
        static WIC_STATE: RefCell<Option<WicSlot>> = const { RefCell::new(None) };
    }

    struct WicSlot {
        factory: Option<IWICImagingFactory>,
        should_uninit: bool,
    }

    impl Drop for WicSlot {
        fn drop(&mut self) {
            self.factory.take();
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    pub(super) fn with_wic_factory<R>(
        f: impl FnOnce(&IWICImagingFactory) -> Result<R, HostError>,
    ) -> Result<R, HostError> {
        WIC_STATE.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                unsafe {
                    let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                    let should_uninit = hr == S_OK || hr == S_FALSE;
                    if !should_uninit && hr != RPC_E_CHANGED_MODE {
                        return Err(HostError::Capture(format!(
                            "CoInitializeEx failed: 0x{:08X}",
                            hr.0 as u32
                        )));
                    }
                    let factory: IWICImagingFactory = match CoCreateInstance(
                        &CLSID_WICImagingFactory,
                        None,
                        CLSCTX_INPROC_SERVER,
                    ) {
                        Ok(fac) => fac,
                        Err(e) => {
                            if should_uninit {
                                CoUninitialize();
                            }
                            return Err(HostError::Capture(format!(
                                "WIC factory init failed: {e}"
                            )));
                        }
                    };
                    *slot = Some(WicSlot {
                        factory: Some(factory),
                        should_uninit,
                    });
                }
            }
            let factory = slot
                .as_ref()
                .and_then(|s| s.factory.as_ref())
                .ok_or_else(|| HostError::Capture("WIC factory unavailable".into()))?;
            f(factory)
        })
    }
}

#[cfg(windows)]
fn scale_wic_bitmap_to_bgr24(
    factory: &windows::Win32::Graphics::Imaging::IWICImagingFactory,
    src_bmp: &windows::Win32::Graphics::Imaging::IWICBitmap,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, HostError> {
    use windows::Win32::Graphics::Imaging::{
        GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
        WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeCustom,
    };
    let dw = dst_w.max(2);
    let dh = dst_h.max(2);
    let dst_stride = dw
        .checked_mul(3)
        .ok_or_else(|| HostError::Capture("preview dst stride overflow".into()))?;
    let dst_len = (dst_stride as usize)
        .checked_mul(dh as usize)
        .ok_or_else(|| HostError::Capture("preview dst size overflow".into()))?;
    unsafe {
        let scaler = factory
            .CreateBitmapScaler()
            .map_err(|e| HostError::Capture(format!("WIC CreateBitmapScaler failed: {e}")))?;
        if scaler
            .Initialize(src_bmp, dw, dh, WICBitmapInterpolationModeFant)
            .is_err()
        {
            scaler
                .Initialize(src_bmp, dw, dh, WICBitmapInterpolationModeHighQualityCubic)
                .map_err(|e| HostError::Capture(format!("WIC scaler Initialize failed: {e}")))?;
        }
        let converter = factory
            .CreateFormatConverter()
            .map_err(|e| HostError::Capture(format!("WIC CreateFormatConverter failed: {e}")))?;
        converter
            .Initialize(
                &scaler,
                &GUID_WICPixelFormat24bppBGR,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|e| HostError::Capture(format!("WIC converter Initialize failed: {e}")))?;

        let mut bgr24 = vec![0u8; dst_len];
        converter
            .CopyPixels(std::ptr::null(), dst_stride, &mut bgr24)
            .map_err(|e| HostError::Capture(format!("WIC CopyPixels failed: {e}")))?;
        Ok(bgr24)
    }
}

/// Caches materialized CPU BGRA pixels (and on Windows, a single `IWICBitmap` upload) across
/// every quality/resolution ladder step so `CreateBitmapFromMemory` runs at most once per frame.
struct PreparedPreviewSource {
    bgra: Arc<Vec<u8>>,
    sw: u32,
    sh: u32,
    stride: usize,
    #[cfg(windows)]
    wic_bmp: Option<windows::Win32::Graphics::Imaging::IWICBitmap>,
}

impl PreparedPreviewSource {
    fn from_frame(frame: &CapturedFrame) -> Result<Option<Self>, HostError> {
        let bgra = frame.ensure_cpu_bgra()?;
        let sw = frame.width as u32;
        let sh = frame.height as u32;
        let stride = if frame.bgra.is_empty() {
            (sw as usize) * 4
        } else {
            frame.stride
        };
        if is_captured_frame_black(&bgra, sw, sh, stride) {
            return Ok(None);
        }
        #[cfg(windows)]
        let wic_bmp = {
            use windows::Win32::Graphics::Imaging::GUID_WICPixelFormat32bppBGRA;
            let sw_u = sw.max(1) as usize;
            let sh_u = sh.max(1) as usize;
            let min_row = sw_u.saturating_mul(4);
            let needed = stride
                .checked_mul(sh_u - 1)
                .and_then(|v| v.checked_add(min_row));
            if stride >= min_row
                && stride <= u32::MAX as usize
                && needed.is_some_and(|n| bgra.len() >= n)
            {
                let need = needed.unwrap();
                wic_ctx::with_wic_factory(|factory| unsafe {
                    factory
                        .CreateBitmapFromMemory(
                            sw,
                            sh,
                            &GUID_WICPixelFormat32bppBGRA,
                            stride as u32,
                            &bgra[..need],
                        )
                        .map_err(|e| {
                            HostError::Capture(format!("WIC CreateBitmapFromMemory failed: {e}"))
                        })
                })
                .ok()
            } else {
                None
            }
        };
        Ok(Some(Self {
            bgra,
            sw,
            sh,
            stride,
            #[cfg(windows)]
            wic_bmp,
        }))
    }

    fn scale_to_bgr24(&self, dst_w: u32, dst_h: u32) -> Vec<u8> {
        #[cfg(windows)]
        if let Some(ref bmp) = self.wic_bmp {
            if let Ok(buf) =
                wic_ctx::with_wic_factory(|factory| scale_wic_bitmap_to_bgr24(factory, bmp, dst_w, dst_h))
            {
                return buf;
            }
        }
        let scaled_bgra =
            downscale_bgra_to_preview(&self.bgra, self.sw, self.sh, self.stride, dst_w, dst_h);
        bgra_to_bgr24(&scaled_bgra, dst_w, dst_h)
    }
}

#[cfg(windows)]
fn scale_bgra_to_bgr24_wic(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, HostError> {
    use windows::Win32::Graphics::Imaging::GUID_WICPixelFormat32bppBGRA;

    let sw = src_w.max(1) as usize;
    let sh = src_h.max(1) as usize;
    let min_row = sw
        .checked_mul(4)
        .ok_or_else(|| HostError::Capture("preview source row overflow".into()))?;
    let needed = src_stride
        .checked_mul(sh - 1)
        .and_then(|v| v.checked_add(min_row))
        .ok_or_else(|| HostError::Capture("preview source size overflow".into()))?;
    if src_stride < min_row || src.len() < needed || src_stride > u32::MAX as usize {
        return Err(HostError::Capture("invalid preview source buffer".into()));
    }
    wic_ctx::with_wic_factory(|factory| unsafe {
        let src_bmp = factory
            .CreateBitmapFromMemory(
                src_w,
                src_h,
                &GUID_WICPixelFormat32bppBGRA,
                src_stride as u32,
                &src[..needed],
            )
            .map_err(|e| HostError::Capture(format!("WIC CreateBitmapFromMemory failed: {e}")))?;
        scale_wic_bitmap_to_bgr24(factory, &src_bmp, dst_w, dst_h)
    })
}

/// Encodes tightly packed `24bpp BGR` pixels into a bounded JFIF JPEG using Windows Imaging
/// Component (WIC) with zero external image crate bloat.
pub fn encode_bgr24_to_jpeg(
    bgr24: &[u8],
    w: u32,
    h: u32,
    quality: f32,
) -> Result<Vec<u8>, HostError> {
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| HostError::Capture("preview dimensions overflow".into()))?;
    if w < 2 || h < 2 || bgr24.len() < expected {
        return Err(HostError::Capture("invalid preview BGR24 buffer".into()));
    }

    #[cfg(windows)]
    {
        use windows::core::{PCWSTR, PWSTR};
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::Graphics::Imaging::{
            GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR, WICBitmapEncoderNoCache,
        };
        use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PROPBAG2};
        use windows::Win32::System::Com::{STREAM_SEEK_END, STREAM_SEEK_SET};
        use windows::Win32::System::Variant::VARIANT;

        wic_ctx::with_wic_factory(|factory| unsafe {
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
                .WritePixels(h, stride, &bgr24[..expected])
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
        })
    }

    #[cfg(not(windows))]
    {
        let _ = quality;
        Err(HostError::Capture(
            "WIC preview JPEG encoding is only available on Windows".into(),
        ))
    }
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
    // WIC JPEG encoder does NOT support 32bppBGRA directly; passing BGRA while
    // SetPixelFormat silently negotiates 24bppBGR causes phase-shifted grayscale
    // vertical stripes. Explicitly pack into tight 24bppBGR and verify format!
    let bgr24 = bgra_to_bgr24(bgra, w, h);
    encode_bgr24_to_jpeg(&bgr24, w, h, quality)
}

fn encode_prepared_with_ladder(
    src: &PreparedPreviewSource,
    ladder: &[(u32, u32, f32)],
    budget: usize,
) -> Result<Option<(u16, u16, Vec<u8>)>, HostError> {
    let mut cached_dims: Option<(u32, u32, Vec<u8>)> = None;
    let mut last_attempt: Option<(u16, u16, Vec<u8>)> = None;
    for &(max_w, max_h, q) in ladder {
        let (dw, dh) = compute_preview_dims_capped(src.sw, src.sh, max_w, max_h);
        let bgr = match cached_dims.as_ref() {
            Some((cw, ch, buf)) if *cw == dw && *ch == dh => buf,
            _ => {
                let scaled = src.scale_to_bgr24(dw, dh);
                cached_dims = Some((dw, dh, scaled));
                &cached_dims.as_ref().unwrap().2
            }
        };
        let jpeg = encode_bgr24_to_jpeg(bgr, dw, dh, q)?;
        let fit = jpeg.len() <= budget;
        last_attempt = Some((dw as u16, dh as u16, jpeg));
        if fit {
            return Ok(last_attempt);
        }
    }
    Ok(last_attempt)
}

fn encode_frame_with_ladder(
    frame: &CapturedFrame,
    ladder: &[(u32, u32, f32)],
    budget: usize,
) -> Result<Option<(u16, u16, Vec<u8>)>, HostError> {
    let Some(src) = PreparedPreviewSource::from_frame(frame)? else {
        return Ok(None);
    };
    encode_prepared_with_ladder(&src, ladder, budget)
}

/// Downscales a captured BGRA frame with WIC Fant interpolation, filters out pure-black/screen-off
/// frames (`Ok(None)`), and encodes a JPEG thumbnail bounded by `policy`.
pub fn encode_captured_frame_to_preview_with_policy(
    frame: &CapturedFrame,
    policy: PreviewEncodePolicy,
) -> Result<Option<(u16, u16, Vec<u8>)>, HostError> {
    let hard_cap = policy.effective_hard_cap();
    let soft_cap = hard_cap.saturating_sub(if hard_cap >= 200 * 1024 {
        8 * 1024
    } else {
        6 * 1024
    });
    let ladder: &[(u32, u32, f32)] = if hard_cap >= 200 * 1024 {
        match policy.quality {
            PreviewQualityPreset::Ultra => &[
                (1120, 700, 0.86),
                (960, 600, 0.80),
                (800, 500, 0.72),
                (640, 400, 0.58),
            ],
            _ => &[
                (960, 600, 0.80),
                (960, 600, 0.68),
                (800, 500, 0.60),
                (640, 400, 0.48),
            ],
        }
    } else {
        &[(640, 360, 0.66), (640, 360, 0.50), (512, 320, 0.40)]
    };
    let Some((dw, dh, jpeg)) = encode_frame_with_ladder(frame, ladder, soft_cap)? else {
        return Ok(None);
    };
    if jpeg.len() > hard_cap {
        return Ok(None);
    }
    Ok(Some((dw, dh, jpeg)))
}

/// Downscales a captured BGRA frame, filters out pure-black/screen-off frames (`Ok(None)`), and
/// encodes a bounded `<= 64 KiB` JPEG thumbnail.
pub fn encode_captured_frame_to_preview(
    frame: &CapturedFrame,
) -> Result<Option<(u16, u16, Vec<u8>)>, HostError> {
    encode_captured_frame_to_preview_with_policy(frame, PreviewEncodePolicy::default())
}

fn pack_multi_preview_container(entries: &[DecodedMultiPreviewEntry]) -> Vec<u8> {
    let total_payload: usize = entries.iter().map(|e| 11 + e.jpeg.len()).sum();
    let mut out = Vec::with_capacity(6 + total_payload);
    out.extend_from_slice(&MULTI_PREVIEW_MAGIC);
    out.push(MULTI_PREVIEW_VERSION);
    out.push(entries.len() as u8);
    for e in entries {
        out.push(e.monitor_index);
        out.push(if e.is_primary { 1 } else { 0 });
        out.extend_from_slice(&e.orig_width.to_be_bytes());
        out.extend_from_slice(&e.orig_height.to_be_bytes());
        out.push(0);
        out.extend_from_slice(&(e.jpeg.len() as u32).to_be_bytes());
        out.extend_from_slice(&e.jpeg);
    }
    out
}

/// Parses a big-endian `RDMP` v1 multi-monitor preview container produced by
/// [`encode_captured_frames_to_multi_preview`]. Returns `None` for raw JPEG or invalid buffers.
pub fn parse_multi_preview_container(bytes: &[u8]) -> Option<Vec<DecodedMultiPreviewEntry>> {
    if bytes.len() < 6
        || bytes[0..4] != MULTI_PREVIEW_MAGIC
        || bytes[4] != MULTI_PREVIEW_VERSION
    {
        return None;
    }
    let count = bytes[5] as usize;
    if !(1..=MAX_MULTI_PREVIEW_MONITORS).contains(&count) {
        return None;
    }
    let mut cursor = 6usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if cursor + 11 > bytes.len() {
            return None;
        }
        let monitor_index = bytes[cursor];
        let is_primary = bytes[cursor + 1] != 0;
        let orig_width = u16::from_be_bytes([bytes[cursor + 2], bytes[cursor + 3]]);
        let orig_height = u16::from_be_bytes([bytes[cursor + 4], bytes[cursor + 5]]);
        let jpeg_len = u32::from_be_bytes([
            bytes[cursor + 7],
            bytes[cursor + 8],
            bytes[cursor + 9],
            bytes[cursor + 10],
        ]) as usize;
        cursor += 11;
        if !(2..=MAX_PREVIEW_HARD_CAP).contains(&jpeg_len) || cursor + jpeg_len > bytes.len() {
            return None;
        }
        out.push(DecodedMultiPreviewEntry {
            monitor_index,
            is_primary,
            orig_width,
            orig_height,
            jpeg: bytes[cursor..cursor + jpeg_len].to_vec(),
        });
        cursor += jpeg_len;
    }
    if cursor != bytes.len() {
        return None;
    }
    Some(out)
}

/// Encodes 1..=4 monitor frames for out-of-session home previews with policy-negotiated budget.
///
/// - When only 1 monitor (or 1 non-black monitor) is present, emits a standard raw JFIF JPEG
///   (`0xFF 0xD8`) for 100% backwards compatibility with older clients.
/// - When `>= 2` non-black monitors are present, progressively steps down resolution & quality to
///   fit **all** monitors inside `policy.effective_hard_cap()` (`RDMP` v1) without ever evicting
///   a secondary display (eliminating dual->single->dual preview flicker).
pub fn encode_captured_frames_to_multi_preview_with_policy(
    inputs: &[MonitorPreviewInput],
    policy: PreviewEncodePolicy,
) -> Result<Option<(u16, u16, Vec<u8>)>, HostError> {
    if inputs.is_empty() {
        return Ok(None);
    }
    let mut sorted: Vec<&MonitorPreviewInput> = inputs.iter().collect();
    sorted.sort_by_key(|m| m.monitor_index);
    sorted.truncate(MAX_MULTI_PREVIEW_MONITORS);

    if sorted.len() == 1 {
        return encode_captured_frame_to_preview_with_policy(&sorted[0].frame, policy);
    }

    let hard_cap = policy.effective_hard_cap();
    let count = sorted.len();
    let header_reserve = 128 + count * 12;
    let per_budget = hard_cap.saturating_sub(header_reserve) / count;
    let ladder: &[(u32, u32, f32)] = if hard_cap >= 200 * 1024 {
        if count == 2 {
            match policy.quality {
                PreviewQualityPreset::Ultra => &[
                    (960, 600, 0.82),
                    (800, 500, 0.74),
                    (640, 400, 0.62),
                    (512, 320, 0.50),
                    (384, 240, 0.36),
                    (288, 180, 0.26),
                ],
                _ => &[
                    (800, 500, 0.76),
                    (800, 500, 0.64),
                    (640, 400, 0.56),
                    (512, 320, 0.46),
                    (416, 260, 0.38),
                    (288, 180, 0.26),
                ],
            }
        } else {
            &[
                (640, 400, 0.68),
                (512, 320, 0.56),
                (416, 260, 0.44),
                (352, 220, 0.34),
                (256, 160, 0.24),
            ]
        }
    } else if count == 2 {
        &[
            (512, 320, 0.60),
            (512, 320, 0.46),
            (416, 260, 0.40),
            (352, 220, 0.32),
            (288, 180, 0.24),
        ]
    } else {
        &[
            (448, 280, 0.54),
            (352, 220, 0.40),
            (288, 180, 0.30),
            (256, 160, 0.24),
        ]
    };

    let mut entries: Vec<DecodedMultiPreviewEntry> = Vec::with_capacity(count);
    let mut surviving_sources: Vec<PreparedPreviewSource> = Vec::with_capacity(count);
    for input in &sorted {
        let Some(src) = PreparedPreviewSource::from_frame(&input.frame)? else {
            continue;
        };
        let Some((_dw, _dh, jpeg)) = encode_prepared_with_ladder(&src, ladder, per_budget)? else {
            continue;
        };
        let orig_w = if input.orig_width > 0 {
            input.orig_width
        } else {
            input.frame.width
        };
        let orig_h = if input.orig_height > 0 {
            input.orig_height
        } else {
            input.frame.height
        };
        entries.push(DecodedMultiPreviewEntry {
            monitor_index: input.monitor_index.min(u8::MAX as u32) as u8,
            is_primary: input.is_primary,
            orig_width: orig_w,
            orig_height: orig_h,
            jpeg,
        });
        surviving_sources.push(src);
    }

    if entries.is_empty() {
        return Ok(None);
    }
    if entries.len() == 1 {
        let hard_cap = policy.effective_hard_cap();
        let soft_cap = hard_cap.saturating_sub(if hard_cap >= 200 * 1024 {
            8 * 1024
        } else {
            6 * 1024
        });
        let single_ladder: &[(u32, u32, f32)] = if hard_cap >= 200 * 1024 {
            match policy.quality {
                PreviewQualityPreset::Ultra => &[
                    (1120, 700, 0.86),
                    (960, 600, 0.80),
                    (800, 500, 0.72),
                    (640, 400, 0.58),
                ],
                _ => &[
                    (960, 600, 0.80),
                    (960, 600, 0.68),
                    (800, 500, 0.60),
                    (640, 400, 0.48),
                ],
            }
        } else {
            &[(640, 360, 0.66), (640, 360, 0.50), (512, 320, 0.40)]
        };
        let Some((dw, dh, jpeg)) =
            encode_prepared_with_ladder(&surviving_sources[0], single_ladder, soft_cap)?
        else {
            return Ok(None);
        };
        if jpeg.len() > hard_cap {
            return Ok(None);
        }
        return Ok(Some((dw, dh, jpeg)));
    }

    let mut packed = pack_multi_preview_container(&entries);
    if packed.len() > hard_cap {
        // NEVER evict secondary monitors! Re-encode ALL surviving monitors together at tighter
        // emergency tiers so every active display stays visible in the RDMP container.
        let emergency_tiers: &[(u32, u32, f32)] = &[
            (384, 240, 0.32),
            (320, 200, 0.26),
            (256, 160, 0.22),
            (208, 130, 0.20),
        ];
        for &(ew, eh, eq) in emergency_tiers {
            let mut shrunk = Vec::with_capacity(surviving_sources.len());
            for (idx, src) in surviving_sources.iter().enumerate() {
                let (dw, dh) = compute_preview_dims_capped(src.sw, src.sh, ew, eh);
                let bgr = src.scale_to_bgr24(dw, dh);
                let jpeg = encode_bgr24_to_jpeg(&bgr, dw, dh, eq)?;
                shrunk.push(DecodedMultiPreviewEntry {
                    monitor_index: entries[idx].monitor_index,
                    is_primary: entries[idx].is_primary,
                    orig_width: entries[idx].orig_width,
                    orig_height: entries[idx].orig_height,
                    jpeg,
                });
            }
            let candidate = pack_multi_preview_container(&shrunk);
            entries = shrunk;
            packed = candidate;
            if packed.len() <= hard_cap {
                break;
            }
        }
    }
    if packed.len() > hard_cap {
        return Ok(None);
    }

    let primary = entries
        .iter()
        .find(|e| e.is_primary)
        .unwrap_or(&entries[0]);
    Ok(Some((primary.orig_width, primary.orig_height, packed)))
}

/// Encodes 1..=4 monitor frames for out-of-session home previews using the legacy 64 KiB cap.
pub fn encode_captured_frames_to_multi_preview(
    inputs: &[MonitorPreviewInput],
) -> Result<Option<(u16, u16, Vec<u8>)>, HostError> {
    encode_captured_frames_to_multi_preview_with_policy(inputs, PreviewEncodePolicy::default())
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

    #[cfg(windows)]
    #[test]
    fn encode_multi_preview_roundtrips_two_monitors_and_single_falls_back_to_jfif() {
        let make_frame = |seq: u64, w: u16, h: u16, seed: u8| -> CapturedFrame {
            let stride = (w as usize) * 4;
            let mut bgra = vec![0u8; stride * (h as usize)];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let off = y * stride + x * 4;
                    bgra[off] = ((x as u32 + seed as u32) % 256) as u8;
                    bgra[off + 1] = ((y as u32 + seed as u32 * 2) % 256) as u8;
                    bgra[off + 2] = (((x + y) as u32 + seed as u32 * 3) % 256) as u8;
                    bgra[off + 3] = 255;
                }
            }
            let hash = CapturedFrame::compute_hash(&bgra);
            CapturedFrame {
                seq,
                timestamp_us: seq * 16_000,
                width: w,
                height: h,
                stride,
                bgra: Arc::new(bgra),
                #[cfg(windows)]
                gpu_surface: None,
                dirty: true,
                frame_hash: hash,
                is_dual_atlas: false,
            }
        };

        // Single monitor falls back to plain JFIF JPEG (0xFF 0xD8).
        let single = vec![MonitorPreviewInput {
            monitor_index: 0,
            is_primary: true,
            orig_width: 2560,
            orig_height: 1600,
            frame: make_frame(1, 640, 400, 12),
        }];
        let (_, _, single_bytes) = encode_captured_frames_to_multi_preview(&single)
            .expect("single encode ok")
            .expect("single non-black");
        assert_eq!(&single_bytes[..2], &[0xFF, 0xD8]);
        assert!(parse_multi_preview_container(&single_bytes).is_none());

        // Dual monitor packs into RDMP v1 container <= 64 KiB and parses cleanly.
        let dual = vec![
            MonitorPreviewInput {
                monitor_index: 1,
                is_primary: false,
                orig_width: 1920,
                orig_height: 1080,
                frame: make_frame(2, 640, 360, 77),
            },
            MonitorPreviewInput {
                monitor_index: 0,
                is_primary: true,
                orig_width: 2560,
                orig_height: 1600,
                frame: make_frame(3, 640, 400, 23),
            },
        ];
        let (pw, ph, packed) = encode_captured_frames_to_multi_preview(&dual)
            .expect("dual encode ok")
            .expect("dual non-black");
        assert_eq!((pw, ph), (2560, 1600));
        assert!(packed.len() <= PREVIEW_JPEG_HARD_CAP);
        assert_eq!(&packed[..4], &MULTI_PREVIEW_MAGIC);

        let parsed = parse_multi_preview_container(&packed).expect("parse RDMP");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].monitor_index, 0);
        assert!(parsed[0].is_primary);
        assert_eq!((parsed[0].orig_width, parsed[0].orig_height), (2560, 1600));
        assert_eq!(&parsed[0].jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&parsed[0].jpeg[parsed[0].jpeg.len() - 2..], &[0xFF, 0xD9]);

        assert_eq!(parsed[1].monitor_index, 1);
        assert!(!parsed[1].is_primary);
        assert_eq!((parsed[1].orig_width, parsed[1].orig_height), (1920, 1080));
        assert_eq!(&parsed[1].jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&parsed[1].jpeg[parsed[1].jpeg.len() - 2..], &[0xFF, 0xD9]);
    }

    #[cfg(windows)]
    #[test]
    fn high_entropy_dual_monitor_never_evicts_secondary_and_256k_hd_scales_higher() {
        let make_noisy_frame = |seq: u64, w: u16, h: u16, mut seed: u32| -> CapturedFrame {
            let stride = (w as usize) * 4;
            let mut bgra = vec![0u8; stride * (h as usize)];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    let r = (seed >> 24) as u8;
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    let g = (seed >> 24) as u8;
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    let b = (seed >> 24) as u8;
                    let off = y * stride + x * 4;
                    bgra[off] = b;
                    bgra[off + 1] = g;
                    bgra[off + 2] = r;
                    bgra[off + 3] = 255;
                }
            }
            let hash = CapturedFrame::compute_hash(&bgra);
            CapturedFrame {
                seq,
                timestamp_us: seq * 16_000,
                width: w,
                height: h,
                stride,
                bgra: Arc::new(bgra),
                #[cfg(windows)]
                gpu_surface: None,
                dirty: true,
                frame_hash: hash,
                is_dual_atlas: false,
            }
        };

        let dual = vec![
            MonitorPreviewInput {
                monitor_index: 0,
                is_primary: true,
                orig_width: 2560,
                orig_height: 1600,
                frame: make_noisy_frame(1, 960, 600, 0x1234_5678),
            },
            MonitorPreviewInput {
                monitor_index: 1,
                is_primary: false,
                orig_width: 1920,
                orig_height: 1080,
                frame: make_noisy_frame(2, 960, 600, 0x9E37_79B9),
            },
        ];

        // Even under strict 64 KiB cap with high-entropy noise, BOTH monitors must stay intact!
        let (_, _, packed_64k) = encode_captured_frames_to_multi_preview_with_policy(
            &dual,
            PreviewEncodePolicy {
                max_bytes: PREVIEW_JPEG_HARD_CAP,
                quality: PreviewQualityPreset::Standard,
            },
        )
        .expect("64k encode ok")
        .expect("64k non-black");
        assert!(packed_64k.len() <= PREVIEW_JPEG_HARD_CAP);
        let parsed_64k = parse_multi_preview_container(&packed_64k).expect("parse 64k RDMP");
        assert_eq!(parsed_64k.len(), 2, "must NEVER evict monitor 2 under overflow");

        // Under 256 KiB HD policy, output uses larger crisp budget (> 64 KiB, <= 256 KiB).
        let (_, _, packed_256k) = encode_captured_frames_to_multi_preview_with_policy(
            &dual,
            PreviewEncodePolicy {
                max_bytes: MAX_PREVIEW_HARD_CAP,
                quality: PreviewQualityPreset::Hd,
            },
        )
        .expect("256k encode ok")
        .expect("256k non-black");
        assert!(packed_256k.len() <= MAX_PREVIEW_HARD_CAP);
        assert!(packed_256k.len() > PREVIEW_JPEG_HARD_CAP);
        let parsed_256k = parse_multi_preview_container(&packed_256k).expect("parse 256k RDMP");
        assert_eq!(parsed_256k.len(), 2);
    }
}
