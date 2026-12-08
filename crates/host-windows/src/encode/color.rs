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
}
