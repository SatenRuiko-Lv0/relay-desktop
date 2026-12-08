use crate::error::HostError;

/// Converts a BGRA8 image (even dimensions) into tightly packed NV12 (`Y` plane `w*h` followed
/// by interleaved `UV` plane `w*h/2`) using BT.709 limited-range integer arithmetic (HD standard).
pub fn bgra_to_nv12(
    bgra: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    out_nv12: &mut Vec<u8>,
) -> Result<(), HostError> {
    if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(HostError::Encode(format!(
            "NV12 requires even non-zero dimensions, got {width}x{height}"
        )));
    }
    let min_stride = width
        .checked_mul(4)
        .ok_or_else(|| HostError::Encode("stride overflow".into()))?;
    if stride < min_stride {
        return Err(HostError::Encode(format!(
            "BGRA stride {stride} < width*4 ({min_stride})"
        )));
    }
    let needed = stride
        .checked_mul(height)
        .ok_or_else(|| HostError::Encode("BGRA size overflow".into()))?;
    if bgra.len() < needed {
        return Err(HostError::Encode(format!(
            "BGRA buffer too small: {} < {needed}",
            bgra.len()
        )));
    }

    let y_len = width * height;
    let total_len = y_len + y_len / 2;
    out_nv12.resize(total_len, 0);
    let (y_plane, uv_plane) = out_nv12.split_at_mut(y_len);

    // Parallelize across 4 horizontal row-pair bands for HD/1600p/4K frames (~4x faster on multi-core CPUs).
    let total_pairs = height / 2;
    let num_bands = if total_pairs >= 128 { 4 } else { 1 };
    if num_bands == 1 {
        convert_bgra_band(bgra, width, stride, min_stride, 0, total_pairs, y_plane, uv_plane);
    } else {
        let pairs_per_band = total_pairs.div_ceil(num_bands);
        std::thread::scope(|s| {
            let mut y_rem = y_plane;
            let mut uv_rem = uv_plane;
            for band in 0..num_bands {
                let start_pair = band * pairs_per_band;
                if start_pair >= total_pairs {
                    break;
                }
                let end_pair = (start_pair + pairs_per_band).min(total_pairs);
                let band_pairs = end_pair - start_pair;
                let (y_chunk, y_next) = y_rem.split_at_mut(band_pairs * 2 * width);
                let (uv_chunk, uv_next) = uv_rem.split_at_mut(band_pairs * width);
                y_rem = y_next;
                uv_rem = uv_next;
                s.spawn(move || {
                    convert_bgra_band(
                        bgra,
                        width,
                        stride,
                        min_stride,
                        start_pair,
                        band_pairs,
                        y_chunk,
                        uv_chunk,
                    );
                });
            }
        });
    }

    Ok(())
}

/// Computes an aspect-ratio-preserving even encode resolution capped at `(max_w, max_h)`
/// for bandwidth-constrained WAN relays (e.g. `2560x1600 -> 1600x1000`, `1920x1080 -> 1600x900`).
/// Keeps dimensions unchanged if already within bounds.
pub fn compute_wan_encode_dims(src_w: u16, src_h: u16, max_w: u16, max_h: u16) -> (u16, u16) {
    let sw = (src_w.max(2) & !1).max(2);
    let sh = (src_h.max(2) & !1).max(2);
    if sw <= max_w && sh <= max_h {
        return (sw, sh);
    }
    let scale_w = max_w as f64 / sw as f64;
    let scale_h = max_h as f64 / sh as f64;
    let scale = scale_w.min(scale_h);
    let dw = (((sw as f64 * scale).round() as u16) & !1).clamp(2, sw);
    let dh = (((sh as f64 * scale).round() as u16) & !1).clamp(2, sh);
    (dw, dh)
}

/// Converts and downscales (or copies 1:1) a BGRA8 image directly into tightly packed BT.709
/// limited-range NV12 across 4 parallel CPU threads with zero intermediate BGRA buffer allocation.
pub fn bgra_to_nv12_scaled(
    bgra: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_w: usize,
    dst_h: usize,
    out_nv12: &mut Vec<u8>,
) -> Result<(), HostError> {
    if src_w == dst_w && src_h == dst_h {
        return bgra_to_nv12(bgra, src_w, src_h, src_stride, out_nv12);
    }
    if src_w < 2 || src_h < 2 || dst_w < 2 || dst_h < 2 || !dst_w.is_multiple_of(2) || !dst_h.is_multiple_of(2) {
        return Err(HostError::Encode(format!(
            "scaled NV12 requires even non-zero destination dims, got {src_w}x{src_h} -> {dst_w}x{dst_h}"
        )));
    }
    let min_stride = src_w
        .checked_mul(4)
        .ok_or_else(|| HostError::Encode("stride overflow".into()))?;
    if src_stride < min_stride {
        return Err(HostError::Encode(format!(
            "BGRA stride {src_stride} < src_w*4 ({min_stride})"
        )));
    }
    let needed = src_stride
        .checked_mul(src_h)
        .ok_or_else(|| HostError::Encode("BGRA size overflow".into()))?;
    if bgra.len() < needed {
        return Err(HostError::Encode(format!(
            "BGRA buffer too small: {} < {needed}",
            bgra.len()
        )));
    }

    let y_len = dst_w * dst_h;
    let total_len = y_len + y_len / 2;
    out_nv12.resize(total_len, 0);
    let (y_plane, uv_plane) = out_nv12.split_at_mut(y_len);

    // Precompute source X byte offsets (2-tap midpoint sampling for crisp desktop text downscaling).
    let mut x_map: Vec<(usize, usize)> = Vec::with_capacity(dst_w);
    for dx in 0..dst_w {
        let sx0 = (dx * src_w) / dst_w;
        let sx1 = (sx0 + 1).min(src_w - 1);
        x_map.push((sx0 * 4, sx1 * 4));
    }
    let x_map_ref = &x_map[..];

    let total_pairs = dst_h / 2;
    let num_bands = if total_pairs >= 64 { 4 } else { 1 };
    if num_bands == 1 {
        convert_bgra_scaled_band(
            bgra,
            src_h,
            src_stride,
            dst_w,
            dst_h,
            x_map_ref,
            0,
            total_pairs,
            y_plane,
            uv_plane,
        );
    } else {
        let pairs_per_band = total_pairs.div_ceil(num_bands);
        std::thread::scope(|s| {
            let mut y_rem = y_plane;
            let mut uv_rem = uv_plane;
            for band in 0..num_bands {
                let start_pair = band * pairs_per_band;
                if start_pair >= total_pairs {
                    break;
                }
                let end_pair = (start_pair + pairs_per_band).min(total_pairs);
                let band_pairs = end_pair - start_pair;
                let (y_chunk, y_next) = y_rem.split_at_mut(band_pairs * 2 * dst_w);
                let (uv_chunk, uv_next) = uv_rem.split_at_mut(band_pairs * dst_w);
                y_rem = y_next;
                uv_rem = uv_next;
                s.spawn(move || {
                    convert_bgra_scaled_band(
                        bgra,
                        src_h,
                        src_stride,
                        dst_w,
                        dst_h,
                        x_map_ref,
                        start_pair,
                        band_pairs,
                        y_chunk,
                        uv_chunk,
                    );
                });
            }
        });
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn convert_bgra_scaled_band(
    bgra: &[u8],
    src_h: usize,
    src_stride: usize,
    dst_w: usize,
    dst_h: usize,
    x_map: &[(usize, usize)],
    start_pair: usize,
    band_pairs: usize,
    y_chunk: &mut [u8],
    uv_chunk: &mut [u8],
) {
    for local_pair in 0..band_pairs {
        let row_pair = start_pair + local_pair;
        let dy0 = row_pair * 2;
        let dy1 = dy0 + 1;
        let sy0 = ((dy0 * src_h) / dst_h).min(src_h - 1);
        let sy1 = ((dy1 * src_h) / dst_h).min(src_h - 1);
        let src0 = &bgra[sy0 * src_stride..sy0 * src_stride + src_stride];
        let src1 = &bgra[sy1 * src_stride..sy1 * src_stride + src_stride];

        let (dst_y0, dst_y1) = y_chunk[local_pair * 2 * dst_w..(local_pair + 1) * 2 * dst_w]
            .split_at_mut(dst_w);
        let dst_uv = &mut uv_chunk[local_pair * dst_w..(local_pair + 1) * dst_w];

        for col_pair in 0..(dst_w / 2) {
            let x0 = col_pair * 2;
            let x1 = x0 + 1;
            let (ox0a, ox0b) = x_map[x0];
            let (ox1a, ox1b) = x_map[x1];

            // 2-tap horizontal average per destination pixel reduces aliasing on thin desktop text
            let b00 = ((src0[ox0a] as u16 + src0[ox0b] as u16 + 1) >> 1) as u8;
            let g00 = ((src0[ox0a + 1] as u16 + src0[ox0b + 1] as u16 + 1) >> 1) as u8;
            let r00 = ((src0[ox0a + 2] as u16 + src0[ox0b + 2] as u16 + 1) >> 1) as u8;

            let b01 = ((src0[ox1a] as u16 + src0[ox1b] as u16 + 1) >> 1) as u8;
            let g01 = ((src0[ox1a + 1] as u16 + src0[ox1b + 1] as u16 + 1) >> 1) as u8;
            let r01 = ((src0[ox1a + 2] as u16 + src0[ox1b + 2] as u16 + 1) >> 1) as u8;

            let b10 = ((src1[ox0a] as u16 + src1[ox0b] as u16 + 1) >> 1) as u8;
            let g10 = ((src1[ox0a + 1] as u16 + src1[ox0b + 1] as u16 + 1) >> 1) as u8;
            let r10 = ((src1[ox0a + 2] as u16 + src1[ox0b + 2] as u16 + 1) >> 1) as u8;

            let b11 = ((src1[ox1a] as u16 + src1[ox1b] as u16 + 1) >> 1) as u8;
            let g11 = ((src1[ox1a + 1] as u16 + src1[ox1b + 1] as u16 + 1) >> 1) as u8;
            let r11 = ((src1[ox1a + 2] as u16 + src1[ox1b + 2] as u16 + 1) >> 1) as u8;

            dst_y0[x0] = rgb_to_y(r00, g00, b00);
            dst_y0[x1] = rgb_to_y(r01, g01, b01);
            dst_y1[x0] = rgb_to_y(r10, g10, b10);
            dst_y1[x1] = rgb_to_y(r11, g11, b11);

            let r_avg = (r00 as i32 + r01 as i32 + r10 as i32 + r11 as i32 + 2) >> 2;
            let g_avg = (g00 as i32 + g01 as i32 + g10 as i32 + g11 as i32 + 2) >> 2;
            let b_avg = (b00 as i32 + b01 as i32 + b10 as i32 + b11 as i32 + 2) >> 2;

            let u = ((-26 * r_avg - 86 * g_avg + 112 * b_avg + 128) >> 8) + 128;
            let v = ((112 * r_avg - 102 * g_avg - 10 * b_avg + 128) >> 8) + 128;

            dst_uv[x0] = u.clamp(16, 240) as u8;
            dst_uv[x1] = v.clamp(16, 240) as u8;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn convert_bgra_band(
    bgra: &[u8],
    width: usize,
    stride: usize,
    min_stride: usize,
    start_pair: usize,
    band_pairs: usize,
    y_chunk: &mut [u8],
    uv_chunk: &mut [u8],
) {
    for local_pair in 0..band_pairs {
        let row_pair = start_pair + local_pair;
        let y0 = row_pair * 2;
        let y1 = y0 + 1;
        let src0 = &bgra[y0 * stride..y0 * stride + min_stride];
        let src1 = &bgra[y1 * stride..y1 * stride + min_stride];
        let (dst_y0, dst_y1) = y_chunk[local_pair * 2 * width..(local_pair + 1) * 2 * width]
            .split_at_mut(width);
        let dst_uv = &mut uv_chunk[local_pair * width..(local_pair + 1) * width];

        for col_pair in 0..(width / 2) {
            let x0 = col_pair * 2;
            let x1 = x0 + 1;

            let p00 = &src0[x0 * 4..x0 * 4 + 4];
            let p01 = &src0[x1 * 4..x1 * 4 + 4];
            let p10 = &src1[x0 * 4..x0 * 4 + 4];
            let p11 = &src1[x1 * 4..x1 * 4 + 4];

            dst_y0[x0] = rgb_to_y(p00[2], p00[1], p00[0]);
            dst_y0[x1] = rgb_to_y(p01[2], p01[1], p01[0]);
            dst_y1[x0] = rgb_to_y(p10[2], p10[1], p10[0]);
            dst_y1[x1] = rgb_to_y(p11[2], p11[1], p11[0]);

            // 2x2 average chroma subsampling
            let r_avg = (p00[2] as i32 + p01[2] as i32 + p10[2] as i32 + p11[2] as i32 + 2) >> 2;
            let g_avg = (p00[1] as i32 + p01[1] as i32 + p10[1] as i32 + p11[1] as i32 + 2) >> 2;
            let b_avg = (p00[0] as i32 + p01[0] as i32 + p10[0] as i32 + p11[0] as i32 + 2) >> 2;

            // BT.709 limited-range chroma (weights sum to 0 so pure gray/white stays exact 128,128)
            let u = ((-26 * r_avg - 86 * g_avg + 112 * b_avg + 128) >> 8) + 128;
            let v = ((112 * r_avg - 102 * g_avg - 10 * b_avg + 128) >> 8) + 128;

            dst_uv[x0] = u.clamp(16, 240) as u8;
            dst_uv[x1] = v.clamp(16, 240) as u8;
        }
    }
}

#[inline(always)]
fn rgb_to_y(r: u8, g: u8, b: u8) -> u8 {
    // BT.709 limited-range luma (47 + 157 + 16 = 220 -> white maps to exact 235, black to 16)
    let y = ((47 * r as i32 + 157 * g as i32 + 16 * b as i32 + 128) >> 8) + 16;
    y.clamp(16, 235) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_nv12_converts_pure_colors_and_rejects_odd_dims() {
        let mut out = Vec::new();
        // Odd dimensions rejected
        assert!(bgra_to_nv12(&[0; 12], 3, 2, 12, &mut out).is_err());

        // 4x4 pure red BGRA (B=0, G=0, R=255, A=255)
        let mut bgra = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..16 {
            bgra.extend_from_slice(&[0, 0, 255, 255]);
        }
        bgra_to_nv12(&bgra, 4, 4, 16, &mut out).unwrap();
        assert_eq!(out.len(), 4 * 4 * 3 / 2);
        // BT.709 Y for pure red ~ 63, U ~ 102, V ~ 240
        assert!((out[0] as i32 - 63).abs() <= 2);
        assert!((out[16] as i32 - 102).abs() <= 2);
        assert!((out[17] as i32 - 240).abs() <= 2);

        // Pure white must remain neutral (Y=235, U=128, V=128) with zero color cast
        let white = vec![255u8; 4 * 4 * 4];
        bgra_to_nv12(&white, 4, 4, 16, &mut out).unwrap();
        assert_eq!(out[0], 235);
        assert_eq!(out[16], 128);
        assert_eq!(out[17], 128);
    }

    #[test]
    fn compute_wan_encode_dims_preserves_aspect_and_scales_bgra_to_nv12() {
        assert_eq!(compute_wan_encode_dims(2560, 1600, 1600, 1000), (1600, 1000));
        assert_eq!(compute_wan_encode_dims(1920, 1080, 1600, 1000), (1600, 900));
        assert_eq!(compute_wan_encode_dims(1280, 720, 1600, 1000), (1280, 720));

        // 8x8 pure white -> 4x4 scaled NV12 must stay neutral (Y=235, U=128, V=128)
        let white = vec![255u8; 8 * 8 * 4];
        let mut out = Vec::new();
        bgra_to_nv12_scaled(&white, 8, 8, 8 * 4, 4, 4, &mut out).unwrap();
        assert_eq!(out.len(), 4 * 4 * 3 / 2);
        assert_eq!(out[0], 235);
        assert_eq!(out[16], 128);
        assert_eq!(out[17], 128);
    }
}
