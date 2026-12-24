//! Single-stream vertical composite atlas builder for live multi-monitor home preview.
//!
//! Stacks both monitors at equal CTU-aligned width (`832 = 13 * 64`) with per-monitor proportional
//! even heights so heterogeneous aspect ratios (e.g. `2560×1600` 16:10 + `1920×1080` 16:9) render
//! completely with zero cropping and zero distortion. Extreme aspect ratios whose height would
//! exceed `[PREVIEW_DUAL_MIN_TILE_H, PREVIEW_DUAL_MAX_TILE_H]` fall back to aspect-fit inside
//! the clamped tile so every pixel remains visible.

use std::sync::Arc;

use crate::capture::CapturedFrame;

/// Maximum dimensions for a single-monitor live preview video stream (16:10, width CTU-aligned).
pub const PREVIEW_SINGLE_MAX_W: u16 = 960;
pub const PREVIEW_SINGLE_MAX_H: u16 = 600;

/// Fixed CTU-aligned width for dual-monitor stacked preview atlases (`13 * 64`).
pub const PREVIEW_DUAL_ATLAS_W: u16 = 832;

/// Minimum/maximum per-tile height bounds (caps combined atlas height at `1536` for HW encoders:
/// `760 + 16 + 760 = 1536`).
pub const PREVIEW_DUAL_MIN_TILE_H: u16 = 128;
pub const PREVIEW_DUAL_MAX_TILE_H: u16 = 760;

/// Macroblock-aligned vertical gap separating Screen 1 and Screen 2 inside a dual-monitor atlas
/// so zero pixels of Screen 1's taskbar or Screen 2's top edge are ever obscured by rounding/gaps.
pub const PREVIEW_DUAL_GAP_H: u16 = 16;

/// Legacy fallback constants kept for compatibility with fixed-height references.
pub const PREVIEW_DUAL_TILE_W: u16 = PREVIEW_DUAL_ATLAS_W;
pub const PREVIEW_DUAL_TILE_H: u16 = 512;
pub const PREVIEW_DUAL_ATLAS_H: u16 = 1024;

/// Dark fallback BGRA color (`#10141C`) used for missing frames or extreme-aspect letterboxing.
const FALLBACK_BGRA: [u8; 4] = [0x1C, 0x14, 0x10, 0xFF];

/// Equal-width, proportional-height vertical stacking layout for two preview monitors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualAtlasLayout {
    pub atlas_w: u16,
    pub atlas_h: u16,
    pub top_h: u16,
    pub gap_h: u16,
    pub bottom_h: u16,
}

/// Computes an even tile height for a monitor scaled to [`PREVIEW_DUAL_ATLAS_W`], clamped to
/// `[PREVIEW_DUAL_MIN_TILE_H, PREVIEW_DUAL_MAX_TILE_H]`.
pub fn compute_dual_tile_height(src_w: u16, src_h: u16) -> u16 {
    let sw = src_w.max(2) as u64;
    let sh = src_h.max(2) as u64;
    let aw = PREVIEW_DUAL_ATLAS_W as u64;
    let raw = (aw.saturating_mul(sh) + sw / 2) / sw;
    let even = ((raw + 1) & !1) as u16;
    even.clamp(PREVIEW_DUAL_MIN_TILE_H, PREVIEW_DUAL_MAX_TILE_H)
}

/// Computes the combined vertical dual-monitor atlas dimensions at equal width `832`.
pub fn compute_dual_atlas_layout(
    top_w: u16,
    top_h: u16,
    bot_w: u16,
    bot_h: u16,
) -> DualAtlasLayout {
    let th = compute_dual_tile_height(top_w, top_h);
    let bh = compute_dual_tile_height(bot_w, bot_h);
    DualAtlasLayout {
        atlas_w: PREVIEW_DUAL_ATLAS_W,
        atlas_h: th.saturating_add(PREVIEW_DUAL_GAP_H).saturating_add(bh),
        top_h: th,
        gap_h: PREVIEW_DUAL_GAP_H,
        bottom_h: bh,
    }
}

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
        h ^ bottom.frame_hash.rotate_left(17)
            ^ ((bottom.width as u64) << 32)
            ^ ((bottom.height as u64) << 48),
    );
    h
}

/// Computes `(fit_x, fit_y, fit_w, fit_h)` for zero-crop aspect-fit inside `dst_w × dst_h`.
#[inline]
fn compute_fit_rect(src_w: usize, src_h: usize, dst_w: usize, dst_h: usize) -> (usize, usize, usize, usize) {
    let raw_h = ((dst_w as u64).saturating_mul(src_h as u64) + (src_w as u64) / 2) / (src_w as u64);
    let dst_h64 = dst_h as u64;
    if raw_h >= dst_h64.saturating_sub(2) && raw_h <= dst_h64.saturating_add(2) {
        return (0, 0, dst_w, dst_h);
    }
    if (src_w as u64).saturating_mul(dst_h64) >= (dst_w as u64).saturating_mul(src_h as u64) {
        let fit_h = (raw_h as usize).clamp(1, dst_h);
        let fit_y = (dst_h - fit_h) / 2;
        (0, fit_y, dst_w, fit_h)
    } else {
        let fit_w = (((dst_h64).saturating_mul(src_w as u64) + (src_h as u64) / 2)
            / (src_h as u64)) as usize;
        let fit_w = fit_w.clamp(1, dst_w);
        let fit_x = (dst_w - fit_w) / 2;
        (fit_x, 0, fit_w, dst_h)
    }
}

/// Fills a tile rectangle with [`FALLBACK_BGRA`].
#[inline]
fn fill_tile_fallback(dst: &mut [u8], dst_stride: usize, dst_y_off: usize, dst_w: usize, dst_h: usize) {
    for dy in 0..dst_h {
        let row_start = (dst_y_off + dy) * dst_stride;
        let row = &mut dst[row_start..row_start + dst_w * 4];
        for px in row.chunks_exact_mut(4) {
            px.copy_from_slice(&FALLBACK_BGRA);
        }
    }
}

/// Writes one full-frame bilinearly scaled tile into `dst[dst_y_off..]` with zero cropping.
fn blit_tile_fit_bgra(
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
        fill_tile_fallback(dst, dst_stride, dst_y_off, dst_w, dst_h);
        return;
    }

    let sw = src.width as usize;
    let sh = src.height as usize;
    let (fit_x, fit_y, fit_w, fit_h) = compute_fit_rect(sw, sh, dst_w, dst_h);
    if fit_x > 0 || fit_y > 0 || fit_w < dst_w || fit_h < dst_h {
        fill_tile_fallback(dst, dst_stride, dst_y_off, dst_w, dst_h);
    }

    // Precompute horizontal bilinear spans in Q16.16 using a single reciprocal (no inner-loop div).
    let max_sx_q16 = ((sw.saturating_sub(1)) as u64) << 16;
    let x_step_q16 = if fit_w > 1 {
        let x_recip = (1u64 << 32) / ((fit_w - 1) as u64);
        (max_sx_q16.saturating_mul(x_recip)) >> 32
    } else {
        0
    };
    x_spans.clear();
    x_spans.reserve(fit_w);
    let max_x = sw - 1;
    for dx in 0..fit_w {
        let pos_q16 = ((dx as u64).saturating_mul(x_step_q16)).min(max_sx_q16);
        let ix = (pos_q16 >> 16) as usize;
        let x0 = ix.min(max_x);
        let x1 = (x0 + 1).min(max_x);
        let fx_q8 = ((pos_q16 & 0xFFFF) >> 8) as u32;
        x_spans.push((x0 * 4, x1 * 4, fx_q8));
    }

    let max_sy_q16 = ((sh.saturating_sub(1)) as u64) << 16;
    let y_step_q16 = if fit_h > 1 {
        let y_recip = (1u64 << 32) / ((fit_h - 1) as u64);
        (max_sy_q16.saturating_mul(y_recip)) >> 32
    } else {
        0
    };
    let max_y = sh - 1;
    let src_bytes = src.bgra.as_slice();
    let src_stride = src.stride;

    for dy in 0..fit_h {
        let py_q16 = ((dy as u64).saturating_mul(y_step_q16)).min(max_sy_q16);
        let iy = (py_q16 >> 16) as usize;
        let y0 = iy.min(max_y);
        let y1 = (y0 + 1).min(max_y);
        let fy = ((py_q16 & 0xFFFF) >> 8) as u32;
        let inv_fy = 256 - fy;

        let row0 = &src_bytes[y0 * src_stride..(y0 + 1) * src_stride];
        let row1 = &src_bytes[y1 * src_stride..(y1 + 1) * src_stride];
        let dst_row_start = (dst_y_off + fit_y + dy) * dst_stride + fit_x * 4;
        let dst_row = &mut dst[dst_row_start..dst_row_start + fit_w * 4];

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

/// Composes `top` (monitor 0) and `bottom` (monitor 1) into an equal-width proportional-height
/// vertical BGRA buffer in-place, reusing `out_bgra`'s allocation and returning `(layout, hash)`.
pub fn compose_dual_vertical_atlas_into(
    top: &CapturedFrame,
    bottom: &CapturedFrame,
    out_bgra: &mut Vec<u8>,
    x_spans_scratch: &mut Vec<(usize, usize, u32)>,
) -> (DualAtlasLayout, u64) {
    let layout = compute_dual_atlas_layout(top.width, top.height, bottom.width, bottom.height);
    let atlas_w = layout.atlas_w as usize;
    let atlas_h = layout.atlas_h as usize;
    let top_h = layout.top_h as usize;
    let gap_h = layout.gap_h as usize;
    let bot_h = layout.bottom_h as usize;
    let dst_stride = atlas_w * 4;
    let required = dst_stride * atlas_h;
    if out_bgra.len() != required {
        out_bgra.resize(required, 0);
    }

    blit_tile_fit_bgra(top, out_bgra, dst_stride, 0, atlas_w, top_h, x_spans_scratch);
    fill_tile_fallback(out_bgra, dst_stride, top_h, atlas_w, gap_h);
    blit_tile_fit_bgra(
        bottom,
        out_bgra,
        dst_stride,
        top_h + gap_h,
        atlas_w,
        bot_h,
        x_spans_scratch,
    );

    (layout, combine_dual_hash(top, bottom))
}

/// Composes `top` and `bottom` into a fresh `CapturedFrame` at equal width `832` and proportional
/// per-monitor heights using `scratch` to avoid per-call allocation overhead inside caller loops.
pub fn compose_dual_vertical_atlas_bgra(
    top: &CapturedFrame,
    bottom: &CapturedFrame,
    scratch: &mut Vec<u8>,
) -> CapturedFrame {
    let mut x_spans = Vec::with_capacity(PREVIEW_DUAL_ATLAS_W as usize);
    let (layout, hash) = compose_dual_vertical_atlas_into(top, bottom, scratch, &mut x_spans);
    CapturedFrame {
        seq: top.seq.max(bottom.seq),
        timestamp_us: top.timestamp_us.max(bottom.timestamp_us),
        width: layout.atlas_w,
        height: layout.atlas_h,
        stride: (layout.atlas_w as usize) * 4,
        bgra: Arc::new(scratch.clone()),
        #[cfg(windows)]
        gpu_surface: None,
        dirty: top.dirty || bottom.dirty,
        frame_hash: hash,
        is_dual_atlas: true,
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
            is_dual_atlas: false,
        }
    }

    fn make_bordered_frame(
        w: u16,
        h: u16,
        edge_bgra: [u8; 4],
        center_bgra: [u8; 4],
        seq: u64,
    ) -> CapturedFrame {
        let sw = w as usize;
        let sh = h as usize;
        let stride = sw * 4;
        let mut buf = vec![0u8; stride * sh];
        for y in 0..sh {
            for x in 0..sw {
                let is_edge = x < 4 || x >= sw - 4 || y < 4 || y >= sh - 4;
                let color = if is_edge { edge_bgra } else { center_bgra };
                let off = y * stride + x * 4;
                buf[off..off + 4].copy_from_slice(&color);
            }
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
            is_dual_atlas: false,
        }
    }

    #[test]
    fn atlas_constants_and_heterogeneous_layout() {
        assert_eq!(PREVIEW_SINGLE_MAX_W % 64, 0);
        assert_eq!(PREVIEW_DUAL_ATLAS_W % 64, 0);
        assert_eq!(PREVIEW_DUAL_MIN_TILE_H % 2, 0);
        assert_eq!(PREVIEW_DUAL_MAX_TILE_H % 2, 0);
        assert_eq!(PREVIEW_DUAL_GAP_H % 16, 0);
        const { assert!(PREVIEW_DUAL_MAX_TILE_H * 2 + PREVIEW_DUAL_GAP_H <= 1536) };

        assert_eq!(
            compute_dual_atlas_layout(2560, 1600, 1920, 1080),
            DualAtlasLayout {
                atlas_w: 832,
                atlas_h: 1004,
                top_h: 520,
                gap_h: 16,
                bottom_h: 468,
            }
        );
        assert_eq!(compute_dual_tile_height(1080, 1920), PREVIEW_DUAL_MAX_TILE_H);
        assert_eq!(compute_dual_tile_height(5120, 640), PREVIEW_DUAL_MIN_TILE_H);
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
    fn dual_atlas_separates_proportional_tiles_across_seam() {
        let top = make_solid_frame(2560, 1600, [0x00, 0x00, 0xFF, 0xFF], 1); // pure red (520 px)
        let bottom = make_solid_frame(1920, 1080, [0xFF, 0x00, 0x00, 0xFF], 2); // pure blue (468 px)
        let mut scratch = Vec::new();
        let atlas = compose_dual_vertical_atlas_bgra(&top, &bottom, &mut scratch);

        assert!(atlas.is_dual_atlas);
        assert_eq!(atlas.width, PREVIEW_DUAL_ATLAS_W);
        assert_eq!(atlas.height, 1004);
        assert_eq!(atlas.stride, PREVIEW_DUAL_ATLAS_W as usize * 4);
        assert_eq!(atlas.bgra.len(), atlas.stride * atlas.height as usize);

        // Top tile last row (y = 519) must be pure red.
        let top_px_off = 519 * atlas.stride + 416 * 4;
        assert_eq!(&atlas.bgra[top_px_off..top_px_off + 4], &[0x00, 0x00, 0xFF, 0xFF]);

        // Gap rows (y = 520..536) must be FALLBACK_BGRA.
        for gy in 520usize..536usize {
            let gap_px_off = gy * atlas.stride + 416 * 4;
            assert_eq!(&atlas.bgra[gap_px_off..gap_px_off + 4], &FALLBACK_BGRA);
        }

        // Bottom tile first row (y = 536) must be pure blue.
        let bot_px_off = 536 * atlas.stride + 416 * 4;
        assert_eq!(&atlas.bgra[bot_px_off..bot_px_off + 4], &[0xFF, 0x00, 0x00, 0xFF]);
    }

    #[test]
    fn dual_atlas_preserves_full_frame_for_wide_and_portrait_without_cropping() {
        let edge_green = [0x00, 0xFF, 0x00, 0xFF];
        let center_red = [0x00, 0x00, 0xFF, 0xFF];
        let wide_top = make_bordered_frame(400, 180, edge_green, center_red, 1); // 20:9 landscape
        let portrait_bot = make_bordered_frame(180, 320, edge_green, center_red, 2); // 9:16 portrait (clamped to 768)
        let layout = compute_dual_atlas_layout(wide_top.width, wide_top.height, portrait_bot.width, portrait_bot.height);
        let mut scratch = Vec::new();
        let atlas = compose_dual_vertical_atlas_bgra(&wide_top, &portrait_bot, &mut scratch);

        assert!(atlas.is_dual_atlas);
        assert_eq!((atlas.width, atlas.height), (layout.atlas_w, layout.atlas_h));

        // Top landscape tile must preserve left/right green borders at dx = 0 and dx = atlas_w - 1.
        let top_mid_y = (layout.top_h / 2) as usize;
        let top_left = top_mid_y * atlas.stride;
        let top_right = top_mid_y * atlas.stride + (layout.atlas_w as usize - 1) * 4;
        assert_eq!(&atlas.bgra[top_left..top_left + 4], &edge_green);
        assert_eq!(&atlas.bgra[top_right..top_right + 4], &edge_green);

        // Bottom portrait tile is clamped to 760 px high -> offset vertically by top_h + gap_h.
        let bot_y_off = layout.top_h as usize + layout.gap_h as usize;
        let bot_mid_y = bot_y_off + (layout.bottom_h / 2) as usize;
        let pillar_px = bot_mid_y * atlas.stride;
        assert_eq!(&atlas.bgra[pillar_px..pillar_px + 4], &FALLBACK_BGRA);

        let fit_w = (((layout.bottom_h as u64) * 180 + 160) / 320) as usize;
        let fit_x = (layout.atlas_w as usize - fit_w) / 2;
        let bot_fit_left = bot_mid_y * atlas.stride + fit_x * 4;
        let bot_fit_right = bot_mid_y * atlas.stride + (fit_x + fit_w - 1) * 4;
        assert_eq!(&atlas.bgra[bot_fit_left..bot_fit_left + 4], &edge_green);
        assert_eq!(&atlas.bgra[bot_fit_right..bot_fit_right + 4], &edge_green);

        // Top and bottom edges of portrait tile must also remain green (zero vertical crop).
        let bot_top_edge = bot_y_off * atlas.stride + (fit_x + fit_w / 2) * 4;
        let bot_bot_edge =
            (bot_y_off + layout.bottom_h as usize - 1) * atlas.stride + (fit_x + fit_w / 2) * 4;
        assert_eq!(&atlas.bgra[bot_top_edge..bot_top_edge + 4], &edge_green);
        assert_eq!(&atlas.bgra[bot_bot_edge..bot_bot_edge + 4], &edge_green);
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
