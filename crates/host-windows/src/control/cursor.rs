use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use core_proto::frame::MAX_CURSOR_DIM;
use core_proto::{CursorImage, CursorState};

use crate::capture::CaptureBounds;

#[cfg(any(windows, test))]
const CURSOR_RECAPTURE_INTERVAL: Duration = Duration::from_millis(120);

/// Normalizes `(px, py)` relative to `bounds` and reports whether the cursor actually lies
/// within the captured monitor rectangle (preventing edge-clamped ghost cursors on multi-monitor setups).
pub(crate) fn cursor_pos_in_bounds(
    bounds: CaptureBounds,
    px: i32,
    py: i32,
) -> (u16, u16, bool) {
    let right = bounds.left.saturating_add(bounds.width.max(2));
    let bottom = bounds.top.saturating_add(bounds.height.max(2));
    let inside = px >= bounds.left && px < right && py >= bounds.top && py < bottom;
    let (nx, ny) = bounds.pixel_to_normalized(px, py);
    (nx, ny, inside)
}

/// Returns `true` when the cached cursor bitmap may be reused without re-reading GDI.
/// Forces periodic re-capture every `CURSOR_RECAPTURE_INTERVAL` so animated `.ani` cursors
/// and reused `HCURSOR` handles update smoothly.
#[cfg(any(windows, test))]
pub(crate) fn should_reuse_cached_os_cursor(
    has_cache: bool,
    last_hcursor: isize,
    current_hcursor: isize,
    last_flags: u32,
    current_flags: u32,
    last_capture_at: Option<Instant>,
    now: Instant,
) -> bool {
    has_cache
        && last_hcursor == current_hcursor
        && last_flags == current_flags
        && last_capture_at
            .is_some_and(|t| now.saturating_duration_since(t) < CURSOR_RECAPTURE_INTERVAL)
}

/// Converts a Windows monochrome cursor mask pair (`AND`, `XOR` expanded to 32bpp) into RGBA.
/// `AND=1, XOR=1` (standard XOR-invert cursors such as `IDC_IBEAM`) renders as high-contrast
/// white with a 1px dark outline so it stays clearly visible on both dark and light themes.
#[cfg(any(windows, test))]
pub(crate) fn decode_monochrome_mask_rgba(
    and_mask: &[u8],
    xor_mask: &[u8],
    w: u16,
    h: u16,
) -> Vec<u8> {
    let w_us = w as usize;
    let h_us = h as usize;
    let pixel_count = w_us * h_us;
    let half = pixel_count * 4;
    let mut rgba = vec![0u8; half];
    if and_mask.len() < half || xor_mask.len() < half {
        return rgba;
    }
    let mut invert_mask = vec![false; pixel_count];
    for (p, invert_slot) in invert_mask.iter_mut().enumerate().take(pixel_count) {
        let i = p * 4;
        let and_white = and_mask[i] > 128;
        let xor_white = xor_mask[i] > 128;
        if and_white && !xor_white {
            // Transparent
            rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 0]);
        } else if !and_white && xor_white {
            // White opaque
            rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
        } else if and_white && xor_white {
            // XOR-invert (e.g. IDC_IBEAM): render bright white core + dark outline pass below
            rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            *invert_slot = true;
        } else {
            // Black opaque
            rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
        }
    }
    if invert_mask.iter().any(|&v| v) {
        for y in 0..h_us {
            let y_min = y.saturating_sub(1);
            let y_max = (y + 1).min(h_us - 1);
            for x in 0..w_us {
                let p = y * w_us + x;
                if rgba[p * 4 + 3] != 0 {
                    continue;
                }
                let x_min = x.saturating_sub(1);
                let x_max = (x + 1).min(w_us - 1);
                let mut near_invert = false;
                'neighbors: for ny in y_min..=y_max {
                    for nx in x_min..=x_max {
                        if invert_mask[ny * w_us + nx] {
                            near_invert = true;
                            break 'neighbors;
                        }
                    }
                }
                if near_invert {
                    rgba[p * 4..p * 4 + 4].copy_from_slice(&[0, 0, 0, 255]);
                }
            }
        }
    }
    rgba
}

#[derive(Debug, Clone)]
pub struct CapturedCursor {
    pub state: CursorState,
    pub image: Option<CursorImage>,
}

/// Raw cursor observation from the OS (or test fixture) before change-deduplication.
#[derive(Debug, Clone)]
pub enum CursorSample {
    Hidden { x: u16, y: u16 },
    Visible { state: CursorState, image: CursorImage },
}

/// Computes a collision-resistant cursor cache hash covering RGBA pixels, dimensions, and hotspot
/// coordinates (`INP-07`) directly over `(meta, rgba)` with zero extra heap allocation.
pub fn compute_cursor_hash(
    rgba: &[u8],
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut meta = [0u8; 8];
    meta[0..2].copy_from_slice(&width.to_le_bytes());
    meta[2..4].copy_from_slice(&height.to_le_bytes());
    meta[4..6].copy_from_slice(&hotspot_x.to_le_bytes());
    meta[6..8].copy_from_slice(&hotspot_y.to_le_bytes());

    let mut h0: u64 = (OFFSET ^ u64::from_le_bytes(meta)).wrapping_mul(PRIME);
    let mut h1: u64 = OFFSET ^ 0x9e37_79b9_7f4a_7c15;
    let mut h2: u64 = OFFSET ^ 0xc2b2_ae3d_27d4_eb4f;
    let mut h3: u64 = OFFSET ^ 0x1656_67b1_9e37_79f9;

    let chunks32 = rgba.chunks_exact(32);
    let rem = chunks32.remainder();
    for chunk in chunks32 {
        let v0 = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let v1 = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        let v2 = u64::from_le_bytes(chunk[16..24].try_into().unwrap());
        let v3 = u64::from_le_bytes(chunk[24..32].try_into().unwrap());
        h0 = (h0 ^ v0).wrapping_mul(PRIME);
        h1 = (h1 ^ v1).wrapping_mul(PRIME);
        h2 = (h2 ^ v2).wrapping_mul(PRIME);
        h3 = (h3 ^ v3).wrapping_mul(PRIME);
    }

    let mut hash = h0
        ^ h1.rotate_left(13)
        ^ h2.rotate_left(29)
        ^ h3.rotate_left(47);
    hash = hash.wrapping_mul(PRIME);

    let chunks8 = rem.chunks_exact(8);
    let tail = chunks8.remainder();
    for chunk in chunks8 {
        let v = u64::from_le_bytes(chunk.try_into().unwrap());
        hash = (hash ^ v).wrapping_mul(PRIME);
    }
    for &b in tail {
        hash = (hash ^ b as u64).wrapping_mul(PRIME);
    }
    hash.max(1)
}

/// Repairs non-alpha 24bpp/indexed Win32 color cursors whose 32bpp `GetDIBits` readout yields
/// all-zero alpha bytes by applying the 1bpp AND mask (`hbmMask`).
///
/// Returns `true` if alpha bytes were synthesized from `and_mask_1bpp`.
pub fn apply_and_mask_1bpp_to_rgba(
    rgba: &mut [u8],
    and_mask_1bpp: &[u8],
    width: u16,
    height: u16,
    inverted_palette: bool,
) -> bool {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return false;
    }
    if rgba[..w * h * 4].chunks_exact(4).any(|px| px[3] != 0) {
        return false;
    }
    let row_stride = w.div_ceil(32) * 4;
    if and_mask_1bpp.len() < row_stride * h {
        return false;
    }

    let mut any_opaque = false;
    for y in 0..h {
        let mask_row = &and_mask_1bpp[y * row_stride..(y + 1) * row_stride];
        for x in 0..w {
            let bit = (mask_row[x / 8] >> (7 - (x % 8))) & 1;
            let is_transparent = if inverted_palette { bit == 0 } else { bit != 0 };
            let idx = (y * w + x) * 4;
            if !is_transparent {
                rgba[idx + 3] = 255;
                any_opaque = true;
            } else {
                rgba[idx + 3] = 0;
            }
        }
    }

    // Fallback for pure-XOR color cursors (AND=1 everywhere, non-zero RGB outlines).
    if !any_opaque {
        for px in rgba[..w * h * 4].chunks_exact_mut(4) {
            if (px[0] | px[1] | px[2]) != 0 {
                px[3] = 255;
                any_opaque = true;
            }
        }
    }
    any_opaque
}

/// Queries the real OS cursor position and visibility (`CURSOR_SHOWING` and inside `bounds`)
/// normalized into `0..=65535` coordinates relative to `bounds` (the actively captured monitor).
pub fn query_os_cursor_info_in_bounds(bounds: CaptureBounds) -> Option<(u16, u16, bool)> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetCursorInfo, GetCursorPos, CURSORINFO, CURSOR_SHOWING,
        };
        unsafe {
            let mut ci = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut ci).is_ok() {
                let (nx, ny, inside) =
                    cursor_pos_in_bounds(bounds, ci.ptScreenPos.x, ci.ptScreenPos.y);
                let visible =
                    inside && (ci.flags.0 & CURSOR_SHOWING.0) != 0 && !ci.hCursor.is_invalid();
                return Some((nx, ny, visible));
            }
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_ok() {
                return Some(cursor_pos_in_bounds(bounds, pt.x, pt.y));
            }
        }
    }
    let _ = bounds;
    None
}

/// Queries the real OS cursor position normalized into `0..=65535` coordinates
/// relative to `bounds` (the actively captured monitor).
pub fn query_os_cursor_normalized_in_bounds(bounds: CaptureBounds) -> Option<(u16, u16)> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        unsafe {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_err() {
                return None;
            }
            Some(bounds.pixel_to_normalized(pt.x, pt.y))
        }
    }
    #[cfg(not(windows))]
    {
        let _ = bounds;
        None
    }
}

/// Queries the real OS cursor position normalized into `0..=65535` coordinates
/// relative to the primary display bounds.
pub fn query_os_cursor_normalized() -> Option<(u16, u16)> {
    query_os_cursor_normalized_in_bounds(CaptureBounds::primary_default())
}

/// Watches the Windows cursor shape (`GetCursorInfo` + `GetIconInfo` + `GetDIBits`)
/// and emits `CursorImage` / `CursorState` updates whenever shape or visibility changes.
pub struct CursorShapeWatcher {
    dry_run: bool,
    last_hash: Option<u64>,
    last_visible: Option<bool>,
    last_hcursor: isize,
    last_flags: u32,
    has_os_cursor_cache: bool,
    last_capture_at: Option<Instant>,
    last_pos: Option<(u16, u16)>,
    capture_bounds: Arc<RwLock<CaptureBounds>>,
}

impl CursorShapeWatcher {
    pub fn new(dry_run: bool) -> Self {
        Self::with_capture_bounds(dry_run, Arc::new(RwLock::new(CaptureBounds::primary_default())))
    }

    pub fn with_capture_bounds(
        dry_run: bool,
        capture_bounds: Arc<RwLock<CaptureBounds>>,
    ) -> Self {
        Self {
            dry_run,
            last_hash: None,
            last_visible: None,
            last_hcursor: 0,
            last_flags: 0,
            has_os_cursor_cache: false,
            last_capture_at: None,
            last_pos: None,
            capture_bounds,
        }
    }

    pub fn reset_session_cache(&mut self) {
        self.last_hash = None;
        self.last_visible = None;
        self.last_hcursor = 0;
        self.last_flags = 0;
        self.has_os_cursor_cache = false;
        self.last_capture_at = None;
        self.last_pos = None;
    }

    pub fn last_visible(&self) -> Option<bool> {
        self.last_visible
    }

    /// Processes a single cursor sample and returns a `CapturedCursor` update only when
    /// visibility or cursor shape hash changed since the last observation (`INP-07`).
    pub fn process_sample(&mut self, sample: CursorSample) -> Option<CapturedCursor> {
        match sample {
            CursorSample::Visible { state, image } => {
                let hash_changed = self.last_hash != Some(image.cursor_hash);
                let vis_changed = self.last_visible != Some(true);
                let pos_changed = self.last_pos != Some((state.x, state.y));
                if !hash_changed && !vis_changed && !pos_changed {
                    return None;
                }
                self.last_hash = Some(image.cursor_hash);
                self.last_visible = Some(true);
                self.last_pos = Some((state.x, state.y));
                Some(CapturedCursor {
                    state,
                    image: if hash_changed { Some(image) } else { None },
                })
            }
            CursorSample::Hidden { x, y } => {
                if self.last_visible == Some(false) {
                    return None;
                }
                self.last_visible = Some(false);
                self.last_pos = Some((x, y));
                Some(CapturedCursor {
                    state: CursorState {
                        visible: false,
                        x,
                        y,
                        cursor_hash: self.last_hash.unwrap_or(0),
                    },
                    image: None,
                })
            }
        }
    }

    pub fn poll_if_changed(&mut self) -> Option<CapturedCursor> {
        if self.dry_run {
            return None;
        }
        #[cfg(windows)]
        {
            let bounds = *self
                .capture_bounds
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let (ci, nx, ny, visible) = win_impl::query_cursor_info(bounds)?;
            if !visible {
                self.has_os_cursor_cache = false;
                self.last_capture_at = None;
                return self.process_sample(CursorSample::Hidden { x: nx, y: ny });
            }
            let hcur = ci.hCursor.0 as isize;
            let flags = ci.flags.0;
            let now = Instant::now();
            if should_reuse_cached_os_cursor(
                self.has_os_cursor_cache,
                self.last_hcursor,
                hcur,
                self.last_flags,
                flags,
                self.last_capture_at,
                now,
            ) {
                if let Some(cached_hash) = self.last_hash {
                    let vis_changed = self.last_visible != Some(true);
                    let pos_changed = self.last_pos != Some((nx, ny));
                    if !vis_changed && !pos_changed {
                        return None;
                    }
                    self.last_visible = Some(true);
                    self.last_pos = Some((nx, ny));
                    return Some(CapturedCursor {
                        state: CursorState {
                            visible: true,
                            x: nx,
                            y: ny,
                            cursor_hash: cached_hash,
                        },
                        image: None,
                    });
                }
            }
            match win_impl::capture_os_cursor_bitmap(ci, nx, ny) {
                Ok(sample) => {
                    self.last_hcursor = hcur;
                    self.last_flags = flags;
                    self.has_os_cursor_cache = true;
                    self.last_capture_at = Some(now);
                    self.process_sample(sample)
                }
                Err(_) => None,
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
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ, RGBQUAD,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, ICONINFO,
    };

    use super::*;

    #[repr(C)]
    struct BitmapInfo1Bpp {
        bmi_header: BITMAPINFOHEADER,
        bmi_colors: [RGBQUAD; 2],
    }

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

    pub fn query_cursor_info(bounds: CaptureBounds) -> Option<(CURSORINFO, u16, u16, bool)> {
        unsafe {
            let mut ci = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut ci).is_err() {
                return None;
            }
            let (nx, ny, inside) =
                cursor_pos_in_bounds(bounds, ci.ptScreenPos.x, ci.ptScreenPos.y);
            let visible =
                inside && (ci.flags.0 & CURSOR_SHOWING.0) != 0 && !ci.hCursor.is_invalid();
            Some((ci, nx, ny, visible))
        }
    }

    pub fn capture_os_cursor_bitmap(
        ci: CURSORINFO,
        nx: u16,
        ny: u16,
    ) -> Result<CursorSample, ()> {
        unsafe {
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
                read_color_bitmap(hdc, ii.hbmColor, ii.hbmMask)
            } else if !ii.hbmMask.is_invalid() {
                read_monochrome_mask(hdc, ii.hbmMask)
            } else {
                Err(())
            };
            let _ = ReleaseDC(None, hdc);

            let (raw_rgba, raw_w, raw_h) = rgba_res?;
            if raw_w == 0 || raw_h == 0 {
                return Err(());
            }
            let (rgba, width, height, hotspot_x, hotspot_y) = clamp_cursor_rgba(
                raw_rgba,
                raw_w,
                raw_h,
                ii.xHotspot as u16,
                ii.yHotspot as u16,
            );

            let cursor_hash = compute_cursor_hash(&rgba, width, height, hotspot_x, hotspot_y);

            let image = CursorImage {
                cursor_hash,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
            };
            if image.validate().is_err() {
                return Err(());
            }

            Ok(CursorSample::Visible {
                state: CursorState {
                    visible: true,
                    x: nx,
                    y: ny,
                    cursor_hash,
                },
                image,
            })
        }
    }

    unsafe fn read_color_bitmap(
        hdc: windows::Win32::Graphics::Gdi::HDC,
        hbm: HBITMAP,
        hbm_mask: HBITMAP,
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
        // Non-alpha color cursors yield all-zero alpha bytes after 32bpp GetDIBits; recover
        // opacity from the 1bpp AND mask (`hbmMask`) so they never render invisible (`INP-07`).
        if !hbm_mask.is_invalid() && buf.chunks_exact(4).all(|px| px[3] == 0) {
            if let Ok((mask_1bpp, inverted)) = read_1bpp_and_mask(hdc, hbm_mask, w, h) {
                apply_and_mask_1bpp_to_rgba(&mut buf, &mask_1bpp, w, h, inverted);
            }
        }
        Ok((buf, w, h))
    }

    unsafe fn read_1bpp_and_mask(
        hdc: windows::Win32::Graphics::Gdi::HDC,
        hbm_mask: HBITMAP,
        expected_w: u16,
        expected_h: u16,
    ) -> Result<(Vec<u8>, bool), ()> {
        let mut bmp = BITMAP::default();
        if GetObjectW(
            HGDIOBJ(hbm_mask.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bmp as *mut _ as *mut c_void),
        ) == 0
        {
            return Err(());
        }
        let mask_w = bmp.bmWidth.max(0) as u16;
        let mask_h = bmp.bmHeight.max(0) as u16;
        if mask_w != expected_w || mask_h < expected_h || mask_w == 0 || mask_h == 0 {
            return Err(());
        }

        let mut bi = BitmapInfo1Bpp {
            bmi_header: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: mask_w as i32,
                biHeight: -(mask_h as i32), // top-down
                biPlanes: 1,
                biBitCount: 1,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmi_colors: [
                RGBQUAD {
                    rgbBlue: 0,
                    rgbGreen: 0,
                    rgbRed: 0,
                    rgbReserved: 0,
                },
                RGBQUAD {
                    rgbBlue: 255,
                    rgbGreen: 255,
                    rgbRed: 255,
                    rgbReserved: 0,
                },
            ],
        };
        let row_stride = (mask_w as usize).div_ceil(32) * 4;
        let mut buf = vec![0u8; row_stride * (mask_h as usize)];
        let lines = GetDIBits(
            hdc,
            hbm_mask,
            0,
            mask_h as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            (&mut bi as *mut BitmapInfo1Bpp).cast::<BITMAPINFO>(),
            DIB_RGB_COLORS,
        );
        if lines == 0 {
            return Err(());
        }
        let c0 = bi.bmi_colors[0];
        let c1 = bi.bmi_colors[1];
        let inverted = c0.rgbRed > 128 && c1.rgbRed <= 128;
        buf.truncate(row_stride * (expected_h as usize));
        Ok((buf, inverted))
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
        let rgba = decode_monochrome_mask_rgba(and_mask, xor_mask, w, h);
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

    #[test]
    fn compute_cursor_hash_distinguishes_hotspot_dims_and_pixels() {
        let rgba_a = vec![0x11u8; 32 * 32 * 4];
        let mut rgba_b = rgba_a.clone();
        rgba_b[127] ^= 0x01;

        let h1 = compute_cursor_hash(&rgba_a, 32, 32, 0, 0);
        let h2 = compute_cursor_hash(&rgba_a, 32, 32, 4, 4);
        let h3 = compute_cursor_hash(&rgba_b, 32, 32, 0, 0);
        let h4 = compute_cursor_hash(&rgba_a, 16, 64, 0, 0);
        assert_ne!(h1, 0);
        assert_ne!(h1, h2);
        assert_ne!(h1, h3);
        assert_ne!(h1, h4);
    }

    #[test]
    fn monochrome_mask_renders_invert_pixels_white_with_dark_outline() {
        let w = 3u16;
        let h = 3u16;
        // Start all transparent: AND=255, XOR=0
        let mut and_mask = vec![255u8; (w as usize) * (h as usize) * 4];
        let mut xor_mask = vec![0u8; (w as usize) * (h as usize) * 4];
        // Center pixel (1,1): AND=1, XOR=1 (IDC_IBEAM invert)
        let center = (3 + 1) * 4;
        and_mask[center..center + 4].copy_from_slice(&[255, 255, 255, 255]);
        xor_mask[center..center + 4].copy_from_slice(&[255, 255, 255, 255]);

        let rgba = decode_monochrome_mask_rgba(&and_mask, &xor_mask, w, h);
        // Center pixel is crisp white opaque.
        assert_eq!(&rgba[center..center + 4], &[255, 255, 255, 255]);
        // Surrounding transparent pixels receive a 1px dark outline.
        for y in 0..3usize {
            for x in 0..3usize {
                if (x, y) == (1, 1) {
                    continue;
                }
                let i = (y * 3 + x) * 4;
                assert_eq!(&rgba[i..i + 4], &[0, 0, 0, 255]);
            }
        }
    }

    #[test]
    fn out_of_bounds_cursor_reports_hidden() {
        let bounds = CaptureBounds::from_rect(0, 0, 1920, 1080);
        assert!(cursor_pos_in_bounds(bounds, 0, 0).2);
        assert!(cursor_pos_in_bounds(bounds, 1919, 1079).2);
        assert!(!cursor_pos_in_bounds(bounds, -1, 500).2);
        assert!(!cursor_pos_in_bounds(bounds, 1920, 500).2);
        assert!(!cursor_pos_in_bounds(bounds, 500, -10).2);
        assert!(!cursor_pos_in_bounds(bounds, 500, 1080).2);
    }

    #[test]
    fn os_cursor_cache_expires_for_animated_cursors() {
        let t0 = Instant::now();
        assert!(should_reuse_cached_os_cursor(
            true,
            0x1234,
            0x1234,
            1,
            1,
            Some(t0),
            t0 + Duration::from_millis(50)
        ));
        assert!(!should_reuse_cached_os_cursor(
            true,
            0x1234,
            0x1234,
            1,
            1,
            Some(t0),
            t0 + CURSOR_RECAPTURE_INTERVAL
        ));
        assert!(!should_reuse_cached_os_cursor(
            true,
            0x1234,
            0x5678,
            1,
            1,
            Some(t0),
            t0 + Duration::from_millis(10)
        ));
    }
}
