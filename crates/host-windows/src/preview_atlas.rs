//! Single-stream vertical composite atlas builder for live multi-monitor home preview.
//!
//! Uses CTU-aligned dimensions (`832 = 13 * 64`, `512 = 8 * 64`, `1024 = 16 * 64`) so one
//! hardware H.264/HEVC encoder session serves dual-monitor home preview cards seamlessly and
//! avoids exhausting hardware encoder contexts or Android `MediaCodec` instances.

use std::sync::Arc;

use crate::capture::CapturedFrame;

/// Maximum dimensions for a single-monitor live preview video stream (16:10, width CTU-aligned).
pub const PREVIEW_SINGLE_MAX_W: u16 = 960;
pub const PREVIEW_SINGLE_MAX_H: u16 = 600;

/// Per-tile dimensions for a vertically stacked dual-monitor preview atlas (both CTU-aligned).
pub const PREVIEW_DUAL_TILE_W: u16 = 832;
pub const PREVIEW_DUAL_TILE_H: u16 = 512;

/// Combined vertical atlas dimensions (`832 × 1024`, both divisible by 64).
pub const PREVIEW_DUAL_ATLAS_W: u16 = 832;
pub const PREVIEW_DUAL_ATLAS_H: u16 = 1024;

/// Dark fallback BGRA color (`#10141C`) used when a tile source frame is missing/invalid.
const FALLBACK_BGRA: [u8; 4] = [0x1C, 0x14, 0x10, 0xFF];

/// Computes aspect-preserving even preview stream dimensions bounded by `(max_w, max_h)`
/// without upscaling smaller sources.
pub fn compute_preview_stream_dims(src_w: u16, src_h: u16, max_w: u16, max_h: u16) -> (u16, u16) {
    let sw = (src_w.max(2) & !1).max(2) as u64;
    let sh = (src_h.max(2) & !1).max(2) as u64;
    let mw = (max_w.max(2) & !1).max(2) as u64;
    let mh = (max_h.max(2) & !1).max(2) as u64;

    if sw <= mw && sh <= mh {
        return (sw as u16, sh as u16);
    }

    // Compare sw/sh against mw/mh without floating-point drift.
    let (mut ow, mut oh) = if sw.saturating_mul(mh) >= mw.saturating_mul(sh) {
        (mw, sh.saturating_mul(mw) / sw)
    } else {
        (sw.saturating_mul(mh) / sh, mh)
    };
    ow = (ow.clamp(2, mw) & !1).max(2);
    oh = (oh.clamp(2, mh) & !1).max(2);
    (ow as u16, oh as u16)
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[inline]
fn combine_dual_hash(top: &CapturedFrame, bottom: &CapturedFrame) -> u64 {
    let mut h = splitmix64(top.frame_hash ^ ((top.width as u64) << 16) ^ (top.height as u64));
    h = splitmix64(
        h ^ bottom
            .frame_hash
            .rotate_left(17)
            ^ ((bottom.width as u64) << 32)
            ^ ((bottom.height as u64) << 48),
    );
    h
}

/// Computes `(crop_x, crop_y, crop_w, crop_h)` for center-crop aspect-fill into `dst_w:dst_h`.
#[inline]
fn center_crop_rect(src_w: usize, src_h: usize, dst_w: usize, dst_h: usize) -> (usize, usize, usize, usize) {
    let lhs = src_w.saturating_mul(dst_h);
    let rhs = dst_w.saturating_mul(src_h);
    if lhs > rhs {
        // Source is wider than tile aspect: crop left/right evenly.
        let crop_w = (src_h.saturating_mul(dst_w) / dst_h).clamp(1, src_w);
        let crop_x = (src_w - crop_w) / 2;
        (crop_x, 0, crop_w, src_h)
    } else {
        // Source is taller than or equal to tile aspect: crop top/bottom evenly.
        let crop_h = (src_w.saturating_mul(dst_h) / dst_w).clamp(1, src_h);
        let crop_y = (src_h - crop_h) / 2;
        (0, crop_y, src_w, crop_h)
    }
}

/// Writes one center-cropped bilinearly scaled tile into `dst[dst_y_off..]`.
fn blit_tile_center_crop_bgra(
    src: &CapturedFrame,
    dst: &mut [u8],
    dst_stride: usize,
    dst_y_off: usize,
    dst_w: usize,
    dst_h: usize,
    x_spans: &mut Vec<(usize, usize, u32)>,
) {
    let min_src_stride = (src.width as usize).saturating_mul(4);
    let required_src = src.stride.saturating_mul(src.height as usize);
    if src.width == 0
        || src.height == 0
        || src.stride < min_src_stride
        || src.bgra.len() < required_src
    {
        for dy in 0..dst_h {
            let row_start = (dst_y_off + dy) * dst_stride;
            let row = &mut dst[row_start..row_start + dst_w * 4];
            for px in row.chunks_exact_mut(4) {
                px.copy_from_slice(&FALLBACK_BGRA);
            }
        }
        return;
    }

    let sw = src.width as usize;
    let sh = src.height as usize;
    let (crop_x, crop_y, crop_w, crop_h) = center_crop_rect(sw, sh, dst_w, dst_h);

    // Precompute horizontal bilinear spans in Q16.16 using a single reciprocal (no inner-loop div).
    let max_sx_q16 = ((crop_w.saturating_sub(1)) as u64) << 16;
    let x_step_q16 = if dst_w > 1 {
        let x_recip = (1u64 << 32) / ((dst_w - 1) as u64);
        (max_sx_q16.saturating_mul(x_recip)) >> 32
    } else {
        0
    };
    x_spans.clear();
    x_spans.reserve(dst_w);
    let crop_x_max = (crop_x + crop_w - 1).min(sw - 1);
    for dx in 0..dst_w {
        let pos_q16 = ((dx as u64).saturating_mul(x_step_q16)).min(max_sx_q16);
        let ix = crop_x + (pos_q16 >> 16) as usize;
        let x0 = ix.min(crop_x_max);
        let x1 = (x0 + 1).min(crop_x_max);
        let fx_q8 = ((pos_q16 & 0xFFFF) >> 8) as u32;
        x_spans.push((x0 * 4, x1 * 4, fx_q8));
    }

    let max_sy_q16 = ((crop_h.saturating_sub(1)) as u64) << 16;
    let y_step_q16 = if dst_h > 1 {
        let y_recip = (1u64 << 32) / ((dst_h - 1) as u64);
        (max_sy_q16.saturating_mul(y_recip)) >> 32
    } else {
        0
    };
    let crop_y_max = (crop_y + crop_h - 1).min(sh - 1);
    let src_bytes = src.bgra.as_slice();
    let src_stride = src.stride;

    for dy in 0..dst_h {
        let py_q16 = ((dy as u64).saturating_mul(y_step_q16)).min(max_sy_q16);
        let iy = crop_y + (py_q16 >> 16) as usize;
        let y0 = iy.min(crop_y_max);
        let y1 = (y0 + 1).min(crop_y_max);
        let fy = ((py_q16 & 0xFFFF) >> 8) as u32;
        let inv_fy = 256 - fy;

        let row0 = &src_bytes[y0 * src_stride..(y0 + 1) * src_stride];
        let row1 = &src_bytes[y1 * src_stride..(y1 + 1) * src_stride];
        let dst_row_start = (dst_y_off + dy) * dst_stride;
        let dst_row = &mut dst[dst_row_start..dst_row_start + dst_w * 4];

        for (dx, &(x0_off, x1_off, fx)) in x_spans.iter().enumerate() {
            let inv_fx = 256 - fx;
            let w00 = inv_fx * inv_fy;
            let w10 = fx * inv_fy;
            let w01 = inv_fx * fy;
            let w11 = fx * fy;

            let out = &mut dst_row[dx * 4..dx * 4 + 4];
            let b = (row0[x0_off] as u32 * w00
                + row0[x1_off] as u32 * w10
                + row1[x0_off] as u32 * w01
                + row1[x1_off] as u32 * w11
                + 32_768)
                >> 16;
            let g = (row0[x0_off + 1] as u32 * w00
                + row0[x1_off + 1] as u32 * w10
                + row1[x0_off + 1] as u32 * w01
                + row1[x1_off + 1] as u32 * w11
                + 32_768)
                >> 16;
            let r = (row0[x0_off + 2] as u32 * w00
                + row0[x1_off + 2] as u32 * w10
                + row1[x0_off + 2] as u32 * w01
                + row1[x1_off + 2] as u32 * w11
                + 32_768)
                >> 16;

            out[0] = b as u8;
            out[1] = g as u8;
            out[2] = r as u8;
            out[3] = 255;
        }
    }
}

/// Composes `top` (monitor 0) and `bottom` (monitor 1) into an `832 × 1024` BGRA buffer in-place,
/// reusing `out_bgra`'s allocation and returning the combined content hash.
pub fn compose_dual_vertical_atlas_into(
    top: &CapturedFrame,
    bottom: &CapturedFrame,
    out_bgra: &mut Vec<u8>,
    x_spans_scratch: &mut Vec<(usize, usize, u32)>,
) -> u64 {
    let atlas_w = PREVIEW_DUAL_ATLAS_W as usize;
    let atlas_h = PREVIEW_DUAL_ATLAS_H as usize;
    let tile_h = PREVIEW_DUAL_TILE_H as usize;
    let dst_stride = atlas_w * 4;
    let required = dst_stride * atlas_h;
    if out_bgra.len() != required {
        out_bgra.resize(required, 0);
    }

    blit_tile_center_crop_bgra(top, out_bgra, dst_stride, 0, atlas_w, tile_h, x_spans_scratch);
    blit_tile_center_crop_bgra(
        bottom,
        out_bgra,
        dst_stride,
        tile_h,
        atlas_w,
        tile_h,
        x_spans_scratch,
    );

    combine_dual_hash(top, bottom)
}

/// Composes `top` and `bottom` into a fresh `CapturedFrame` at `832 × 1024` using `scratch`
/// to avoid per-call allocation overhead inside the caller loop.
pub fn compose_dual_vertical_atlas_bgra(
    top: &CapturedFrame,
    bottom: &CapturedFrame,
    scratch: &mut Vec<u8>,
) -> CapturedFrame {
    let mut x_spans = Vec::with_capacity(PREVIEW_DUAL_ATLAS_W as usize);
    let hash = compose_dual_vertical_atlas_into(top, bottom, scratch, &mut x_spans);
    CapturedFrame {
        seq: top.seq.max(bottom.seq),
        timestamp_us: top.timestamp_us.max(bottom.timestamp_us),
        width: PREVIEW_DUAL_ATLAS_W,
        height: PREVIEW_DUAL_ATLAS_H,
        stride: (PREVIEW_DUAL_ATLAS_W as usize) * 4,
        bgra: Arc::new(scratch.clone()),
        #[cfg(windows)]
        gpu_surface: None,
        dirty: top.dirty || bottom.dirty,
        frame_hash: hash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_solid_frame(w: u16, h: u16, bgra: [u8; 4], seq: u64) -> CapturedFrame {
        let stride = (w as usize) * 4;
        let mut buf = Vec::with_capacity(stride * (h as usize));
        for _ in 0..(w as usize * h as usize) {
            buf.extend_from_slice(&bgra);
        }
        let hash = CapturedFrame::compute_hash(&buf);
        CapturedFrame {
            seq,
            timestamp_us: seq * 16_666,
            width: w,
            height: h,
            stride,
            bgra: Arc::new(buf),
            #[cfg(windows)]
            gpu_surface: None,
            dirty: true,
            frame_hash: hash,
        }
    }

    #[test]
    fn atlas_constants_are_ctu_aligned() {
        assert_eq!(PREVIEW_SINGLE_MAX_W % 64, 0);
        assert_eq!(PREVIEW_DUAL_TILE_W % 64, 0);
        assert_eq!(PREVIEW_DUAL_TILE_H % 64, 0);
        assert_eq!(PREVIEW_DUAL_ATLAS_W % 64, 0);
        assert_eq!(PREVIEW_DUAL_ATLAS_H % 64, 0);
        assert_eq!(PREVIEW_DUAL_ATLAS_H, PREVIEW_DUAL_TILE_H * 2);
    }

    #[test]
    fn preview_stream_dims_preserve_aspect_without_upscale() {
        assert_eq!(
            compute_preview_stream_dims(2560, 1600, PREVIEW_SINGLE_MAX_W, PREVIEW_SINGLE_MAX_H),
            (960, 600)
        );
        assert_eq!(
            compute_preview_stream_dims(1920, 1080, PREVIEW_SINGLE_MAX_W, PREVIEW_SINGLE_MAX_H),
            (960, 540)
        );
        assert_eq!(
            compute_preview_stream_dims(640, 360, PREVIEW_SINGLE_MAX_W, PREVIEW_SINGLE_MAX_H),
            (640, 360)
        );
        assert_eq!(
            compute_preview_stream_dims(1080, 1920, PREVIEW_SINGLE_MAX_W, PREVIEW_SINGLE_MAX_H),
            (336, 600)
        );
    }

    #[test]
    fn dual_atlas_separates_top_and_bottom_tiles_across_y512() {
        let top = make_solid_frame(320, 200, [0x00, 0x00, 0xFF, 0xFF], 1); // pure red
        let bottom = make_solid_frame(320, 180, [0xFF, 0x00, 0x00, 0xFF], 2); // pure blue
        let mut scratch = Vec::new();
        let atlas = compose_dual_vertical_atlas_bgra(&top, &bottom, &mut scratch);

        assert_eq!(atlas.width, PREVIEW_DUAL_ATLAS_W);
        assert_eq!(atlas.height, PREVIEW_DUAL_ATLAS_H);
        assert_eq!(atlas.stride, PREVIEW_DUAL_ATLAS_W as usize * 4);
        assert_eq!(atlas.bgra.len(), atlas.stride * atlas.height as usize);

        // Top tile last row (y = 511) must be pure red.
        let top_px_off = 511 * atlas.stride + 416 * 4;
        assert_eq!(&atlas.bgra[top_px_off..top_px_off + 4], &[0x00, 0x00, 0xFF, 0xFF]);

        // Bottom tile first row (y = 512) must be pure blue.
        let bot_px_off = 512 * atlas.stride + 416 * 4;
        assert_eq!(&atlas.bgra[bot_px_off..bot_px_off + 4], &[0xFF, 0x00, 0x00, 0xFF]);
    }

    #[test]
    fn dual_atlas_center_crops_wider_and_taller_sources() {
        // Wide source (400x100): outer 25% left/right is green, center is red.
        let w = 400usize;
        let h = 100usize;
        let mut wide = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                let color = if !(100..300).contains(&x) {
                    [0x00, 0xFF, 0x00, 0xFF] // green edges (cropped out)
                } else {
                    [0x00, 0x00, 0xFF, 0xFF] // red center (kept)
                };
                wide[off..off + 4].copy_from_slice(&color);
            }
        }
        let top = CapturedFrame {
            seq: 1,
            timestamp_us: 1,
            width: w as u16,
            height: h as u16,
            stride: w * 4,
            frame_hash: CapturedFrame::compute_hash(&wide),
            bgra: Arc::new(wide),
            #[cfg(windows)]
            gpu_surface: None,
            dirty: true,
        };
        let bottom = make_solid_frame(100, 200, [0xFF, 0x00, 0x00, 0xFF], 2);
        let mut scratch = Vec::new();
        let atlas = compose_dual_vertical_atlas_bgra(&top, &bottom, &mut scratch);

        // Even edge pixels of the top tile should be red (green left/right margins cropped out).
        let left_edge = 256 * atlas.stride;
        let right_edge = 256 * atlas.stride + (PREVIEW_DUAL_ATLAS_W as usize - 1) * 4;
        assert_eq!(&atlas.bgra[left_edge..left_edge + 4], &[0x00, 0x00, 0xFF, 0xFF]);
        assert_eq!(&atlas.bgra[right_edge..right_edge + 4], &[0x00, 0x00, 0xFF, 0xFF]);
    }

    #[test]
    fn dual_atlas_hash_is_stable_for_identical_frames_and_changes_on_either_tile() {
        let a = make_solid_frame(160, 100, [0x11, 0x22, 0x33, 0xFF], 1);
        let b = make_solid_frame(160, 100, [0x44, 0x55, 0x66, 0xFF], 2);
        let b_changed = make_solid_frame(160, 100, [0x44, 0x55, 0x77, 0xFF], 3);
        let mut scratch = Vec::new();

        let h1 = compose_dual_vertical_atlas_bgra(&a, &b, &mut scratch).frame_hash;
        let h2 = compose_dual_vertical_atlas_bgra(&a, &b, &mut scratch).frame_hash;
        let h3 = compose_dual_vertical_atlas_bgra(&a, &b_changed, &mut scratch).frame_hash;

        assert_eq!(h1, h2);
        assert_ne!(h1, h3);
    }
}
