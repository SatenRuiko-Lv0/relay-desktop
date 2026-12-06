use core_proto::frame::MAX_CURSOR_DIM;
use core_proto::{CursorImage, CursorState};

use crate::pipeline::hash_frame_bytes;

#[derive(Debug, Clone)]
pub struct CapturedCursor {
    pub state: CursorState,
    pub image: CursorImage,
}

/// Queries the real OS cursor position normalized into `0..=65535` virtual screen coordinates.
pub fn query_os_cursor_normalized() -> Option<(u16, u16)> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
            SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        };
        unsafe {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_err() {
                return None;
            }
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2);
            let nx = (((pt.x - vx) as i64 * 65535) / (vw as i64 - 1)).clamp(0, 65535) as u16;
            let ny = (((pt.y - vy) as i64 * 65535) / (vh as i64 - 1)).clamp(0, 65535) as u16;
            Some((nx, ny))
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Watches the Windows cursor shape (`GetCursorInfo` + `GetIconInfo` + `GetDIBits`)
/// and emits `CursorImage` only when `cursor_hash` changes.
pub struct CursorShapeWatcher {
    dry_run: bool,
    last_hash: Option<u64>,
}

impl CursorShapeWatcher {
    pub fn new(dry_run: bool) -> Self {
        Self {
            dry_run,
            last_hash: None,
        }
    }

    pub fn reset_session_cache(&mut self) {
        self.last_hash = None;
    }

    pub fn poll_if_changed(&mut self) -> Option<CapturedCursor> {
        if self.dry_run {
            return None;
        }
        #[cfg(windows)]
        {
            match win_impl::capture_os_cursor() {
                Ok(Some(c)) => {
                    if self.last_hash == Some(c.image.cursor_hash) {
                        None
                    } else {
                        self.last_hash = Some(c.image.cursor_hash);
                        Some(c)
                    }
                }
                Ok(None) | Err(_) => None,
            }
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
}

/// Nearest-neighbor downscaler ensuring cursor RGBA fits within `MAX_CURSOR_DIM x MAX_CURSOR_DIM`.
pub fn clamp_cursor_rgba(
    rgba: Vec<u8>,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
) -> (Vec<u8>, u16, u16, u16, u16) {
    if width <= MAX_CURSOR_DIM && height <= MAX_CURSOR_DIM {
        let hx = hotspot_x.min(width.saturating_sub(1));
        let hy = hotspot_y.min(height.saturating_sub(1));
        return (rgba, width, height, hx, hy);
    }

    let nw = width.clamp(1, MAX_CURSOR_DIM);
    let nh = height.clamp(1, MAX_CURSOR_DIM);
    let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
    for y in 0..nh as usize {
        let sy = (y * height as usize) / nh as usize;
        for x in 0..nw as usize {
            let sx = (x * width as usize) / nw as usize;
            let src_i = (sy * width as usize + sx) * 4;
            let dst_i = (y * nw as usize + x) * 4;
            out[dst_i..dst_i + 4].copy_from_slice(&rgba[src_i..src_i + 4]);
        }
    }
    let hx = ((hotspot_x as usize * nw as usize) / width.max(1) as usize)
        .min(nw.saturating_sub(1) as usize) as u16;
    let hy = ((hotspot_y as usize * nh as usize) / height.max(1) as usize)
        .min(nh.saturating_sub(1) as usize) as u16;
    (out, nw, nh, hx, hy)
}

#[cfg(windows)]
mod win_impl {
    use std::ffi::c_void;

    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorInfo, GetIconInfo, GetSystemMetrics, CURSORINFO, CURSOR_SHOWING, ICONINFO,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    use super::*;

    struct GdiObjGuard(HBITMAP);
    impl Drop for GdiObjGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(self.0.0));
                }
            }
        }
    }

    pub fn capture_os_cursor() -> Result<Option<CapturedCursor>, ()> {
        unsafe {
            let mut ci = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut ci).is_err() {
                return Err(());
            }
            let visible = (ci.flags.0 & CURSOR_SHOWING.0) != 0;
            if !visible || ci.hCursor.is_invalid() {
                return Ok(None);
            }

            let mut ii = ICONINFO::default();
            if GetIconInfo(ci.hCursor.into(), &mut ii).is_err() {
                return Err(());
            }
            let _color_guard = GdiObjGuard(ii.hbmColor);
            let _mask_guard = GdiObjGuard(ii.hbmMask);

            let hdc = GetDC(None);
            if hdc.is_invalid() {
                return Err(());
            }

            let rgba_res = if !ii.hbmColor.is_invalid() {
                read_color_bitmap(hdc, ii.hbmColor)
            } else if !ii.hbmMask.is_invalid() {
                read_monochrome_mask(hdc, ii.hbmMask)
            } else {
                Err(())
            };
            let _ = ReleaseDC(None, hdc);

            let (raw_rgba, raw_w, raw_h) = rgba_res?;
            if raw_w == 0 || raw_h == 0 {
                return Ok(None);
            }
            let (rgba, width, height, hotspot_x, hotspot_y) = clamp_cursor_rgba(
                raw_rgba,
                raw_w,
                raw_h,
                ii.xHotspot as u16,
                ii.yHotspot as u16,
            );

            let cursor_hash = hash_frame_bytes(&rgba).max(1);
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2);
            let nx = (((ci.ptScreenPos.x - vx) as i64 * 65535) / (vw as i64 - 1)).clamp(0, 65535)
                as u16;
            let ny = (((ci.ptScreenPos.y - vy) as i64 * 65535) / (vh as i64 - 1)).clamp(0, 65535)
                as u16;

            let image = CursorImage {
                cursor_hash,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
            };
            if image.validate().is_err() {
                return Ok(None);
            }

            Ok(Some(CapturedCursor {
                state: CursorState {
                    visible: true,
                    x: nx,
                    y: ny,
                    cursor_hash,
                },
                image,
            }))
        }
    }

    unsafe fn read_color_bitmap(
        hdc: windows::Win32::Graphics::Gdi::HDC,
        hbm: HBITMAP,
    ) -> Result<(Vec<u8>, u16, u16), ()> {
        let mut bmp = BITMAP::default();
        if GetObjectW(
            HGDIOBJ(hbm.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bmp as *mut _ as *mut c_void),
        ) == 0
        {
            return Err(());
        }
        let w = bmp.bmWidth.max(0) as u16;
        let h = bmp.bmHeight.max(0) as u16;
        if w == 0 || h == 0 {
            return Err(());
        }

        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            hdc,
            hbm,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut bi,
            DIB_RGB_COLORS,
        );
        if lines == 0 {
            return Err(());
        }
        // BGRA -> RGBA
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Ok((buf, w, h))
    }

    unsafe fn read_monochrome_mask(
        hdc: windows::Win32::Graphics::Gdi::HDC,
        hbm_mask: HBITMAP,
    ) -> Result<(Vec<u8>, u16, u16), ()> {
        let mut bmp = BITMAP::default();
        if GetObjectW(
            HGDIOBJ(hbm_mask.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bmp as *mut _ as *mut c_void),
        ) == 0
        {
            return Err(());
        }
        let w = bmp.bmWidth.max(0) as u16;
        let full_h = bmp.bmHeight.max(0) as u16;
        let h = full_h / 2;
        if w == 0 || h == 0 {
            return Err(());
        }
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(full_h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut raw = vec![0u8; (w as usize) * (full_h as usize) * 4];
        if GetDIBits(
            hdc,
            hbm_mask,
            0,
            full_h as u32,
            Some(raw.as_mut_ptr() as *mut c_void),
            &mut bi,
            DIB_RGB_COLORS,
        ) == 0
        {
            return Err(());
        }
        let half = (w as usize) * (h as usize) * 4;
        let and_mask = &raw[..half];
        let xor_mask = &raw[half..];
        let mut rgba = vec![0u8; half];
        for i in (0..half).step_by(4) {
            let and_white = and_mask[i] > 128;
            let xor_white = xor_mask[i] > 128;
            if and_white && !xor_white {
                // Transparent
                rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 0]);
            } else if !and_white && xor_white {
                // White opaque
                rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else {
                // Black opaque (including inverted fallback)
                rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
        Ok((rgba, w, h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_downscales_oversized_bitmaps_to_max_cursor_dim() {
        let big = vec![0xffu8; 600 * 600 * 4];
        let (out, w, h, hx, hy) = clamp_cursor_rgba(big, 600, 600, 300, 300);
        assert_eq!((w, h), (MAX_CURSOR_DIM, MAX_CURSOR_DIM));
        assert_eq!(out.len(), (w as usize) * (h as usize) * 4);
        assert!(hx < w && hy < h);
    }
}
